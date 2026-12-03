#![allow(deprecated)] // Exercise retained upload APIs for compatibility.

use bluescsi_akai_client::{
    probe_timed_pcm, read_timed_pcm_window, AkaiTextClient, AppendProgress, GroupedSampleEntry,
    SampleListEntry, SampleMemory, Scp1Client,
};
use std::fmt::Write as _;
use std::io::{self, Cursor, Read, Write};
use std::ops::ControlFlow::{Break, Continue};

struct Port {
    reply: Cursor<Vec<u8>>,
    sent: Vec<u8>,
    read_limit: usize,
    eof_error: Option<io::ErrorKind>,
    writes: Vec<(usize, u64)>,
}

impl Port {
    fn new(reply: Vec<u8>) -> Self {
        Self {
            reply: Cursor::new(reply),
            sent: Vec::new(),
            read_limit: 53,
            eof_error: None,
            writes: Vec::new(),
        }
    }
}

impl Read for Port {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let count = dst.len().min(self.read_limit);
        let read = self.reply.read(&mut dst[..count])?;
        match (read, self.eof_error) {
            (0, Some(kind)) => Err(kind.into()),
            _ => Ok(read),
        }
    }
}

impl Write for Port {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        self.writes.push((self.sent.len(), self.reply.position()));
        self.sent.write(&src[..src.len().min(79)])
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn scp_reply(tag: [u8; 4], status: u8, message: u8, flags: u8, input: u16, output: u16) -> Vec<u8> {
    [
        b"SPR1".as_slice(),
        &tag,
        &[0, status, message, flags],
        &input.to_le_bytes(),
        &output.to_le_bytes(),
    ]
    .concat()
}

fn scp_window(reply: &mut Vec<u8>, tag: u32, bytes: u32) {
    reply.extend(scp_reply(tag.to_le_bytes(), 0, 0, 0, 0, 0));
    reply.extend(scp_reply((tag + 1).to_le_bytes(), 0, 0, 0, 3, 0));
    reply.extend([0; 3]);
    reply.extend(scp_reply((tag + 2).to_le_bytes(), 0, 0, 0, 0, 18));
    reply.extend(scp_reply((tag + 3).to_le_bytes(), 0, 0, 0, 3, 0));
    reply.extend(&bytes.to_be_bytes()[1..]);
}

fn scp_chunk(reply: &mut Vec<u8>, tag: u32, offset: u16, data: &[u8]) {
    reply.extend(b"SPD1");
    reply.extend(tag.to_le_bytes());
    reply.extend([0; 4]);
    reply.extend((data.len() as u16).to_le_bytes());
    reply.extend(offset.to_le_bytes());
    reply.extend(data);
}

struct AppendFixture {
    reply: Vec<u8>,
    tag: u32,
}

impl AppendFixture {
    fn new(caps: u8) -> Self {
        Self {
            reply: [
                scp_reply(*b"CP32", 255, 255, 64, 0, 0),
                scp_reply(*b"CAP1", 255, 255, caps, 0, 0),
            ]
            .concat(),
            tag: 0,
        }
    }

    fn control(&mut self, input: &[u8], output: u16) {
        self.reply.extend(scp_reply(
            self.tag.to_le_bytes(),
            0,
            0,
            0,
            input.len() as u16,
            output,
        ));
        self.reply.extend(input);
        self.tag += 1;
    }

    fn announce(&mut self, message: &[u8]) {
        self.control(&(message.len() as u32).to_be_bytes()[1..], 0);
        self.control(message, 0);
    }

    fn metadata(&mut self, message: &[u8], sent: u16) {
        self.control(&[], 0);
        self.control(&[0; 3], 0);
        self.control(&[], sent);
        self.announce(message);
        self.control(&[], 0);
    }

    fn preflight(&mut self, have_room: bool) {
        let names = b"\xf0\x47\0\x05\x48\0\0\xf7";
        self.metadata(names, 6);
        self.metadata(b"\xf0\x47\0\x16\x48\x01\xf7", 8);
        let mut stat = b"\xf0\x47\0\x01\x48".to_vec();
        stat.extend([
            2,
            16,
            4,
            0,
            u8::from(have_room),
            0,
            0,
            0,
            32,
            0,
            0,
            0,
            32,
            0,
            0,
        ]);
        stat.push(0xf7);
        self.metadata(&stat, 6);
        if have_room {
            self.metadata(names, 6);
        }
    }

    fn start_write(&mut self, ack: &[u8]) {
        self.control(&[], 0);
        self.control(&[0; 3], 0);
        self.control(&[], 392);
        self.announce(ack);
    }

    fn verified_header(&mut self, frames: u32) {
        let mut raw = [0; 192];
        raw[0] = 3;
        raw[3..15].fill(10);
        raw[3] = 11; // A
        raw[15] = 0x80;
        raw[26..30].copy_from_slice(&frames.to_le_bytes());
        raw[136..138].fill(255);
        raw[138..140].copy_from_slice(&22050u16.to_le_bytes());
        let mut sysex = b"\xf0\x47\0\x0b\x48\0\0".to_vec();
        sysex.extend(raw.into_iter().flat_map(|b| [b & 15, b >> 4]));
        sysex.push(0xf7);
        self.metadata(&sysex, 8);
    }

    fn readback(&mut self, pcm: &[u8]) {
        for window in pcm.chunks(65536) {
            scp_window(&mut self.reply, self.tag, window.len() as u32);
            self.tag += 4;
            for block in window.chunks(32768) {
                for (i, chunk) in block.chunks(2048).enumerate() {
                    scp_chunk(&mut self.reply, self.tag, (i * 2048) as u16, chunk);
                }
                self.reply.extend(scp_reply(
                    self.tag.to_le_bytes(),
                    0,
                    0,
                    64,
                    block.len() as u16,
                    0,
                ));
                self.tag += 1;
            }
            self.control(&[], 0);
        }
    }
}

fn sent_commands(mut sent: &[u8]) -> Vec<(u16, Vec<u8>, Vec<u8>)> {
    let mut commands = Vec::new();
    while !sent.is_empty() {
        assert_eq!(&sent[..4], b"SCP1");
        let cdb_len = usize::from(sent[9]);
        let flags = u16::from_le_bytes([sent[14], sent[15]]);
        let mut size = usize::from(u16::from_le_bytes([sent[12], sent[13]]));
        if size == 0 && flags & 2 != 0 {
            size = 65536;
        }
        let start = 16 + cdb_len;
        commands.push((
            flags,
            sent[16..start].to_vec(),
            sent[start..start + size].to_vec(),
        ));
        sent = &sent[start + size..];
    }
    commands
}

#[test]
fn scp1_lists_samples_by_zero_based_slot_on_the_same_session() {
    let mut fixture = AppendFixture::new(31);
    fixture.reply.truncate(16); // Listing does not need the DATA OUT capability probe.
    let mut names = b"\xf0\x47\0\x05\x48\x02\0".to_vec();
    names.extend([29, 19, 24, 15]); // SINE
    names.extend([10; 8]);
    names.extend([10, 11, 127, 1]); // Leading space and an unknown character.
    names.extend([10; 8]);
    names.push(0xf7);
    fixture.metadata(&names, 6);
    fixture.metadata(b"\xf0\x47\0\x05\x48\0\0\xf7", 6);
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    assert_eq!(
        client.list_samples().unwrap(),
        [
            SampleListEntry {
                slot: 0,
                name: "SINE".into()
            },
            SampleListEntry {
                slot: 1,
                name: " A?1".into()
            },
        ]
    );
    assert!(client.list_samples().unwrap().is_empty());
    let commands = sent_commands(&port.sent);
    assert_eq!(commands.len(), 13);
    for seq in commands[1..].chunks(6) {
        assert_eq!(seq[2].2, b"\xf0\x47\0\x04\x48\xf7");
        assert_eq!(seq[5].1, [9, 0, 0, 0, 0, 0]);
    }
}

#[test]
fn scp1_rejects_invalid_sample_lists_without_reusing_the_session() {
    let mut oversized = b"\xf0\x47\0\x05\x48\x01\x02".to_vec(); // 257 slots.
    oversized.extend([10; 257 * 12]);
    oversized.push(0xf7);
    for names in [b"\xf0\x47\0\x05\x48\x01\0\xf7".as_slice(), &oversized] {
        let mut fixture = AppendFixture::new(31);
        fixture.reply.truncate(16);
        fixture.metadata(names, 6);
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect(&mut port, 6).unwrap();
        assert_eq!(
            client.list_samples().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            client.list_samples().unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert_eq!(sent_commands(&port.sent).len(), 7);
    }
}

const NO_SAMPLE: &[u8] = b"\xf0\x47\0\x16\x48\x01\xf7";
const SAMPLE_STATUS: &[u8] = b"\xf0\x47\0\x01\x48\0\0\x0a\0\x09\0\x64\0\0\0\x5a\0\0\0\0\xf7";

fn sample_reply(slot: [u8; 2], xl: bool) -> (Vec<u8>, Vec<u8>) {
    let mut raw = vec![0; if xl { 192 } else { 86 }];
    raw[0] = if xl { 0x83 } else { 3 };
    raw[2] = 60;
    raw[3..15].copy_from_slice(&[29, 19, 24, 15, 10, 10, 10, 10, 10, 10, 10, 10]);
    raw[26..30].copy_from_slice(&257u32.to_le_bytes());
    if xl {
        raw[15] = 0x80;
        raw[138..140].copy_from_slice(&44_100u16.to_le_bytes());
    }
    let mut message = b"\xf0\x47\0\x0b\x48".to_vec();
    message.extend(slot);
    message.extend(raw.iter().flat_map(|b| [b & 15, b >> 4]));
    message.push(0xf7);
    (message, raw)
}

fn text_replies(messages: &[&[u8]]) -> Vec<u8> {
    let mut reply = "AKAI-INFO-1\n".to_owned();
    for msg in messages {
        reply.push_str("OK ");
        for b in *msg {
            write!(reply, "{b:02x}").unwrap();
        }
        reply.push('\n');
    }
    reply.into_bytes()
}

const SPLIT_CAPS: &[u8] = b"SCP1WRITE-1\nAKAI-BULK-STREAM-TIMED-1\n";

#[test]
fn timed_pcm_reads_raw_bytes_without_consuming_the_next_reply() {
    let mut port =
        Port::new(b"AKAI-BULK-STREAM-TIMED-1\nOK\n\n\xff\0\nDONE PCM_US 42\nNEXT\n".to_vec());
    port.read_limit = 1;
    probe_timed_pcm(&mut port).unwrap();
    let mut pcm = [0; 4];
    assert_eq!(
        read_timed_pcm_window(&mut port, 255, 0xff_fffd, &mut pcm)
            .unwrap()
            .as_micros(),
        42
    );
    assert_eq!(pcm, [10, 255, 0, 10]);
    assert_eq!(port.sent, b"BPSRTCAPS\nBPSRT ff00fffffd0002\n");
    let mut next = Vec::new();
    port.read_to_end(&mut next).unwrap();
    assert_eq!(next, b"NEXT\n");
}

#[test]
fn timed_pcm_reports_firmware_errors_and_rejects_bad_ranges_and_replies() {
    let mut port = Port::new(vec![]);
    for pcm in [&mut [0; 0][..], &mut [0; 1], &mut [0; 16_386]] {
        assert_eq!(
            read_timed_pcm_window(&mut port, 0, 0, pcm)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
    assert_eq!(
        read_timed_pcm_window(&mut port, 0, 0xff_ffff, &mut [0; 2])
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(port.sent.is_empty());
    for (reply, problem) in [
        (&b"ERR bulk-read-data\n"[..], "ERR bulk-read-data"),
        (
            &b"OK\n\x01\x02DONE PCM_US 4294967296\n"[..],
            "invalid firmware PCM timing",
        ),
    ] {
        let mut port = Port::new(reply.to_vec());
        let error = read_timed_pcm_window(&mut port, 0, 0, &mut [0; 2]).unwrap_err();
        assert!(error.to_string().contains(problem));
        assert_eq!(port.sent, b"BPSRT 00000000000001\n");
    }
    let mut port = Port::new(b"OK\n\x01".to_vec());
    assert_eq!(
        read_timed_pcm_window(&mut port, 0, 0, &mut [0; 2])
            .unwrap_err()
            .kind(),
        io::ErrorKind::UnexpectedEof
    );
}
const SPLIT_PREFLIGHT: &[u8] = b"LIST\nSDAT 0000\nSTAT\nLIST\n";

#[test]
fn split_right_channel_verifies_pcm_even_with_sampler_stereo_fields() {
    let (_, mut left) = sample_reply([0, 0], true);
    left[0] = 3;
    left[3..15].copy_from_slice(&[29, 19, 24, 15, 39, 22, 10, 10, 10, 10, 10, 10]); // SINE-L
    left[136..138].fill(0xff);
    let mut right = left.clone();
    right[0] = 0x83;
    right[8] = 28; // SINE-R
    right[26..30].copy_from_slice(&1u32.to_le_bytes());
    right[136..138].copy_from_slice(&[1, 2]);
    let sysex_header = |slot, raw: &[u8]| {
        [0xf0, 0x47, 0, 0x0b, 0x48, slot, 0]
            .into_iter()
            .chain(raw.iter().flat_map(|b| [b & 15, b >> 4]))
            .chain([0xf7])
            .collect::<Vec<_>>()
    };
    let list = |include_right| {
        let mut list = vec![0xf0, 0x47, 0, 5, 0x48, if include_right { 2 } else { 1 }, 0];
        list.extend(&left[3..15]);
        if include_right {
            list.extend(&right[3..15]);
        }
        list.push(0xf7);
        list
    };
    let before = list(false);
    let after = list(true);
    let intro = b"AKAI-INFO-1\n";
    let snapshot = text_replies(&[
        &before,
        &sysex_header(0, &left),
        NO_SAMPLE,
        SAMPLE_STATUS,
        &before,
    ]);
    let mut reply = [
        intro.as_slice(),
        SPLIT_CAPS,
        &snapshot[intro.len()..],
        &snapshot[intro.len()..],
    ]
    .concat();
    reply.extend(b"OK SCP1WRITE-1\n");
    reply.extend(scp_reply(1u32.to_le_bytes(), 0, 0, 0, 0, 2));
    reply.extend(&text_replies(&[&after, &sysex_header(1, &right)])[intro.len()..]);
    reply.extend(b"OK\n\x01\x02DONE PCM_US 1\nPCM_US 2\n");
    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let plan = client.prepare_split_mono_append().unwrap();
    let result = client
        .append_split_right_channel(&plan, "SINE-R", 44_100, &[1, 2], |_| Continue(()))
        .unwrap();
    assert_eq!(result.sample.header, right);
    assert!(port.sent.ends_with(b"BPSRT 01000000000001\nSCP1PCMTIME\n"));
}

#[test]
fn split_standalone_mono_preserves_native_stereo_header_after_list_reordering() {
    let (native, raw) = sample_reply([0, 0], true);
    let mut shifted = native.clone();
    shifted[5] = 1;
    let mut mono_raw = raw.clone();
    mono_raw[0] = 3;
    mono_raw[3] = 30; // TINE, distinct from SINE
    mono_raw[26..30].copy_from_slice(&1u32.to_le_bytes());
    mono_raw[136..138].fill(0xff);
    let mono: Vec<_> = native[..7]
        .iter()
        .copied()
        .chain(mono_raw.iter().flat_map(|b| [b & 15, b >> 4]))
        .chain([0xf7])
        .collect();
    let list = |count, names: &[&[u8]]| {
        let mut bytes = vec![0xf0, 0x47, 0, 5, 0x48, count, 0];
        for name in names {
            bytes.extend_from_slice(name);
        }
        bytes.push(0xf7);
        bytes
    };
    let before = list(1, &[&raw[3..15]]);
    let after = list(2, &[&mono_raw[3..15], &raw[3..15]]);
    let intro = b"AKAI-INFO-1\n";
    let snapshot = text_replies(&[&before, &native, NO_SAMPLE, SAMPLE_STATUS, &before]);
    let caps = [intro.as_slice(), SPLIT_CAPS].concat();
    let mut guard_port = Port::new([caps.as_slice(), &snapshot[intro.len()..]].concat());
    let mut client = AkaiTextClient::connect(&mut guard_port).unwrap();
    let err = client.prepare_split_append().unwrap_err().to_string();
    assert!(err.contains("SINE") && err.contains("slot 0"));
    assert!(guard_port.sent.ends_with(b"LIST\nSDAT 0000\n"));

    for changed in [false, true] {
        let mut resident = shifted.clone();
        if changed {
            resident[8] = 0;
        } // Valid header but no longer native-tagged.
        let mut reply = [
            caps.as_slice(),
            &snapshot[intro.len()..],
            &snapshot[intro.len()..],
        ]
        .concat();
        reply.extend(b"OK SCP1WRITE-1\n");
        reply.extend(scp_reply(1u32.to_le_bytes(), 0, 0, 0, 0, 2));
        reply.extend(&text_replies(&[&after, &mono])[intro.len()..]);
        reply.extend(b"OK\n\x01\x02DONE PCM_US 1\n");
        reply.extend(&text_replies(&[&after, &resident])[intro.len()..]);
        if !changed {
            reply.extend(b"PCM_US 2\n");
        }
        let mut port = Port::new(reply);
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        let plan = client.prepare_split_mono_append().unwrap();
        let result = client.append_split_prepared(&plan, "TINE", 44_100, &[1, 2], |_| Continue(()));
        if changed {
            let err = result.unwrap_err();
            assert!(
                err.ram_may_have_changed
                    && err
                        .to_string()
                        .contains("resident stereo header changed at slot 1")
            );
            assert!(port.sent.ends_with(b"LIST\nSDAT 0001\n"));
        } else {
            assert_eq!(result.unwrap().sample.slot, 0);
            assert!(port.sent.ends_with(b"LIST\nSDAT 0001\nSCP1PCMTIME\n"));
        }
    }
}

fn split_fixture() -> Vec<u8> {
    let empty = b"\xf0\x47\0\x05\x48\0\0\xf7";
    let mut status = SAMPLE_STATUS.to_vec();
    // 65,550 free words: room for a full 64 KiB block plus a tail.
    status[11..19].copy_from_slice(&[0, 0, 8, 0, 14, 0, 4, 0]);
    let snapshot = text_replies(&[empty, NO_SAMPLE, &status, empty]);
    let (info, snapshot) = snapshot.split_at(b"AKAI-INFO-1\n".len());
    [info, SPLIT_CAPS, snapshot, snapshot].concat()
}

#[test]
fn split_upload_checks_framing_and_every_readback_window() {
    check_split_upload_framing(false);
}

#[test]
fn split_fast_upload_checks_framing_and_header_without_reading_pcm() {
    check_split_upload_framing(true);
}

fn check_split_upload_framing(fast: bool) {
    let (header, mut raw) = sample_reply([0, 0], true);
    let pcm: Vec<u8> = (0..65_538).map(|i| (i % 251) as u8).collect();
    raw[0] = 3;
    raw[26..30].copy_from_slice(&32_769u32.to_le_bytes());
    let header = [
        &header[..7],
        &raw.iter()
            .flat_map(|b| [b & 15, b >> 4])
            .collect::<Vec<_>>(),
        &[0xf7],
    ]
    .concat();
    let names = [&b"\xf0\x47\0\x05\x48\x01\0"[..], &raw[3..15], &[0xf7]].concat();
    let mut reply = split_fixture();
    reply.extend(b"OK SCP1WRITE-1\n");
    reply.extend(scp_reply(1u32.to_le_bytes(), 0, 0, 2, 0, 0));
    reply.extend(scp_reply(2u32.to_le_bytes(), 0, 0, 0, 0, 2));
    reply.extend(&text_replies(&[&names, &header])[b"AKAI-INFO-1\n".len()..]);
    if !fast {
        for window in pcm.chunks(16_384) {
            reply.extend(b"OK\n");
            reply.extend(window);
            reply.extend(b"DONE PCM_US 15\n");
        }
    }
    reply.extend(b"PCM_US 123\n");
    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let plan = client.prepare_split_append().unwrap();
    let mut progress = Vec::new();
    let on_progress = |event| {
        progress.push(event);
        Continue(())
    };
    let verified = if fast {
        client.append_split_prepared_fast(&plan, "SINE", 44_100, &pcm, on_progress)
    } else {
        client.append_split_prepared(&plan, "SINE", 44_100, &pcm, on_progress)
    }
    .unwrap();
    assert_eq!(verified.sample.slot, 0);
    assert_eq!(verified.sample.header, raw);
    assert_eq!(verified.upload_pcm.as_micros(), 123);
    assert_eq!(verified.readback_pcm.as_micros(), if fast { 0 } else { 75 });
    assert_eq!(progress.len(), 4);
    assert!(matches!(
        progress[1],
        AppendProgress::Writing {
            frames_written: 32_768,
            total_blocks: 2,
            ..
        }
    ));
    let mut expected = b"INFOCAPS\nSCP1WRITECAPS\nBPSRTCAPS\n".to_vec();
    expected.extend(SPLIT_PREFLIGHT.repeat(2));
    expected.extend(b"SCP1WRITE 0001800044ac1d13180f0a0a0a0a0a0a0a0a\n");
    let first_pcm = expected.len();
    let ready_end = split_fixture().len() + b"OK SCP1WRITE-1\n".len();
    expected.extend(b"SCP1\x01\0\0\0\x06\x06\0\0\0\0\x0e\0\x0c\0\x01\0\0\x80");
    expected.extend(&pcm[..65_536]);
    expected.extend(b"SCP1\x02\0\0\0\x06\x06\0\0\x02\0\0\0\x0c\0\0\0\x02\x80");
    expected.extend(&pcm[65_536..]);
    expected.extend(b"LIST\nSDAT 0000\n");
    if !fast {
        for (index, chunk) in pcm.chunks(16_384).enumerate() {
            expected
                .extend(format!("BPSRT 00{:08x}{:04x}\n", index * 8192, chunk.len() / 2).bytes());
        }
    }
    expected.extend(b"SCP1PCMTIME\n");
    assert_eq!(port.sent, expected);
    assert!(port.writes.contains(&(first_pcm, ready_end as u64)));
}

#[test]
fn split_upload_never_sends_pcm_without_complete_ack_or_continues_on_bad_final_reply() {
    for (ready, binary, payload_sent) in [
        (&b"ERR sampler-rejected\n"[..], vec![], false),
        (&b"OK SCP1WRITE-1"[..], vec![], false),
        (
            &b"OK SCP1WRITE-1\n"[..],
            {
                let mut reply = scp_reply(1u32.to_le_bytes(), 0, 0, 0, 0, 2);
                reply[8] = 5;
                reply
            },
            true,
        ),
    ] {
        let mut port = Port::new([split_fixture(), ready.to_vec(), binary].concat());
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        let plan = client.prepare_split_append().unwrap();
        let error = client
            .append_split_prepared(&plan, "SINE", 44_100, &[1, 2], |_| Continue(()))
            .unwrap_err();
        assert!(error.ram_may_have_changed && !error.cancelled);
        assert_eq!(
            client.list_samples().unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert_eq!(port.sent.ends_with(&[1, 2]), payload_sent);
        assert!(!port.sent.windows(6).any(|bytes| bytes == b"BPSRT "));
        assert!(!port.sent.ends_with(b"LIST\n"));
    }
}

#[test]
fn split_upload_refuses_missing_capability_and_can_cancel_before_preparation() {
    let mut port = Port::new(b"AKAI-INFO-1\nSCP1WRITE-1\nERR wide-stream-unavailable\n".to_vec());
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    assert_eq!(
        client.prepare_split_append().unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(port.sent, b"INFOCAPS\nSCP1WRITECAPS\nBPSRTCAPS\n");

    let mut port = Port::new(split_fixture());
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let plan = client.prepare_split_append().unwrap();
    let cancelled = client
        .append_split_prepared(&plan, "SINE", 44_100, &[1, 2], |event| {
            assert_eq!(event, AppendProgress::BeforeWrite { total_frames: 1 });
            Break(())
        })
        .unwrap_err();
    assert!(cancelled.cancelled && !cancelled.ram_may_have_changed);
    assert_eq!(
        port.sent,
        [
            b"INFOCAPS\nSCP1WRITECAPS\nBPSRTCAPS\n".as_slice(),
            &SPLIT_PREFLIGHT.repeat(2)
        ]
        .concat()
    );
}

#[test]
fn text_reads_list_single_header_and_memory_with_fragmented_io() {
    let names = b"\xf0\x47\0\x05\x48\x01\0\x1d\x13\x18\x0f\x0a\x0a\x0a\x0a\x0a\x0a\x0a\x0a\xf7";
    let (message, raw) = sample_reply([0, 0], true);
    let mut port = Port::new(text_replies(&[names, &message, NO_SAMPLE, SAMPLE_STATUS]));
    port.read_limit = 1;
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    assert_eq!(
        client.list_samples().unwrap(),
        [SampleListEntry {
            slot: 0,
            name: "SINE".into()
        }]
    );
    let info = client.sample_info(0).unwrap().unwrap();
    assert_eq!(
        (
            info.slot,
            &*info.name,
            info.frames,
            info.sample_rate,
            info.root_note
        ),
        (0, "SINE", 257, Some(44_100), 60)
    );
    assert_eq!(info.into_header(), raw);
    assert_eq!(client.sample_info(1).unwrap(), None);
    assert_eq!(
        client.sample_memory().unwrap(),
        SampleMemory {
            free_bytes: 180,
            free_blocks: 9
        }
    );
    assert_eq!(port.sent, b"INFOCAPS\nLIST\nSDAT 0000\nSDAT 0001\nSTAT\n");
}

#[test]
fn scp1_metadata_uses_base_capability_and_distinguishes_vacancy() {
    let mut fixture = AppendFixture::new(0);
    fixture.reply.drain(..16);
    let (message, raw) = sample_reply([0, 8], false); // slot 128, nibble selectors
    fixture.metadata(&message, 8);
    fixture.metadata(NO_SAMPLE, 8);
    fixture.metadata(SAMPLE_STATUS, 6);
    let mut port = Port::new(fixture.reply);
    port.read_limit = 1;
    let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
    assert_eq!(
        client.download_pcm(0, 0, 1).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        client
            .append_sample("SINE", 44_100, &[0, 0])
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    let info = client.sample_info(128).unwrap().unwrap();
    assert_eq!((info.slot, info.sample_rate, info.frames), (128, None, 257));
    assert_eq!(info.into_header(), raw);
    assert_eq!(client.sample_info(255).unwrap(), None);
    assert_eq!(client.sample_memory().unwrap().free_bytes, 180);
    let commands = sent_commands(&port.sent);
    assert_eq!(commands.len(), 19);
    assert_eq!(commands[3].2, b"\xf0\x47\0\x0a\x48\0\x01\xf7");
    assert_eq!(commands[9].2, b"\xf0\x47\0\x0a\x48\x7f\x01\xf7");
}

#[test]
fn metadata_errors_do_not_retry_or_allow_reuse() {
    use io::ErrorKind::{InvalidData, NotConnected, UnexpectedEof, Unsupported};

    let mut port = Port::new(b"ERR invalid-command\n".to_vec());
    assert_eq!(
        AkaiTextClient::connect(&mut port).err().unwrap().kind(),
        Unsupported
    );
    assert_eq!(port.sent, b"INFOCAPS\n");

    for (line, kind) in [
        (b"OK ff".as_slice(), UnexpectedEof),
        (b"OK fG\n", InvalidData),
        (b"OK f04700164802f7\n", InvalidData),
        (b"ERR invalid-command\n", Unsupported),
        (&[b'a'; 8200], InvalidData),
    ] {
        let mut port = Port::new([b"AKAI-INFO-1\n".as_slice(), line].concat());
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        assert_eq!(client.sample_info(0).unwrap_err().kind(), kind);
        assert_eq!(client.list_samples().unwrap_err().kind(), NotConnected);
        assert_eq!(port.sent, b"INFOCAPS\nSDAT 0000\n");
    }

    let (wrong_slot, mut bad_nibble) =
        (sample_reply([1, 0], false).0, sample_reply([0, 0], false).0);
    bad_nibble[7] = 16;
    for reply in [
        &wrong_slot[..],
        &bad_nibble[..],
        b"\xf0\x47\0\x0b\x48\0\0\x03\0\xf7",
    ] {
        let mut fixture = AppendFixture::new(0);
        fixture.reply.truncate(16);
        fixture.metadata(reply, 8);
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect(&mut port, 6).unwrap();
        assert_eq!(client.sample_info(0).unwrap_err().kind(), InvalidData);
        assert_eq!(client.sample_memory().unwrap_err().kind(), NotConnected);
        assert_eq!(sent_commands(&port.sent).len(), 7);
    }
}

#[test]
fn scp1_append_streams_64k_and_checks_readback() {
    let pcm: Vec<_> = (0..65536u32).map(|i| (i ^ (i >> 8)) as u8).collect();
    let mut fixture = AppendFixture::new(31);
    fixture.preflight(true);
    fixture.control(&[], 0);
    fixture.control(&[0; 3], 0);
    fixture.control(&[], 392);
    fixture.control(&[0; 3], 0); // Sampler not ready to ACK yet.
    fixture.announce(b"\xf0\x7e\0\x7c\0\xf7"); // WAIT in a separate response.
    fixture.announce(b"\xf0\x7e\0\x7f\0\xf7");
    let ack_end = fixture.reply.len() as u64;
    fixture
        .reply
        .extend(scp_reply(fixture.tag.to_le_bytes(), 0, 0, 2, 0, 0));
    fixture.tag += 1;
    fixture.control(&[], 0);
    fixture.verified_header(32768);
    fixture.readback(&pcm);
    let mut port = Port::new(fixture.reply);
    assert_eq!(
        Scp1Client::connect(&mut port, 6)
            .unwrap()
            .append_sample("A", 22050, &pcm)
            .unwrap(),
        0
    );
    let commands = sent_commands(&port.sent);
    let sample = commands
        .iter()
        .find(|(_, _, data)| data.starts_with(b"\xf0\x47\0\x0b\x48"))
        .unwrap();
    assert_eq!(sample.2.len(), 392);
    assert_eq!(&sample.2[13..15], &[11, 0]);
    let bulk: Vec<_> = commands
        .iter()
        .filter(|(_, cdb, _)| cdb.first() == Some(&0x0c) && cdb[5] == 128)
        .collect();
    assert_eq!(bulk.len(), 1);
    assert_eq!(bulk[0], &(14, vec![0x0c, 0, 1, 0, 0, 128], pcm));
    let bulk_start = commands
        .iter()
        .take_while(|command| *command != bulk[0])
        .map(|(_, cdb, data)| 16 + cdb.len() + data.len())
        .sum::<usize>();
    assert!(port
        .writes
        .iter()
        .any(|&(offset, read)| offset == bulk_start && read == ack_end));
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn append_preflight_refuses_unsafe_slot_mapping_without_writing() {
    for scenario in ["wrong first slot", "unlisted at candidate", "full"] {
        let mut fixture = AppendFixture::new(0);
        fixture.reply.drain(..16); // Metadata session, no streaming probe.
        let count = match scenario {
            "wrong first slot" => 3usize,
            "full" => 255,
            _ => 1,
        };
        let encoded_name = |index| {
            let mut name = [10; 12];
            name[0] = 11 + (index % 26) as u8;
            name
        };
        let mut list = vec![
            0xf0,
            0x47,
            0,
            5,
            0x48,
            (count & 127) as u8,
            (count >> 7) as u8,
        ];
        for index in 0..count {
            list.extend(encoded_name(index));
        }
        list.push(0xf7);
        fixture.metadata(&list, 6);
        let header = |slot: u8, name_index, tag| {
            let mut raw = [0; 192];
            raw[0] = tag;
            raw[3..15].copy_from_slice(&encoded_name(name_index));
            raw[15] = 0x80;
            let mut message = vec![0xf0, 0x47, 0, 11, 0x48, slot, 0];
            message.extend(raw.into_iter().flat_map(|b| [b & 15, b >> 4]));
            message.push(0xf7);
            message
        };
        let expected = match scenario {
            "wrong first slot" => {
                fixture.metadata(&header(0, 1, 3), 8);
                "SDAT slot 0 does not match LIST"
            }
            "unlisted at candidate" => {
                fixture.metadata(&header(0, 0, 3), 8);
                fixture.metadata(&header(1, 1, 3), 8);
                "expected no-header reply at slot 1"
            }
            _ => "255-sample append limit",
        };
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
        let error = client.prepare_append().unwrap_err();
        assert!(error.to_string().contains(expected), "{scenario}: {error}");
        assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
        assert!(sent_commands(&port.sent).iter().all(|(_, cdb, data)| {
            cdb != &[9, 0, 1, 1, 0, 0] && !data.starts_with(b"\xf0\x47\0\x0b\x48")
        }));
    }
}

mod sample_messages {
    fn name(text: &str) -> [u8; 12] {
        let alphabet = b"0123456789 ABCDEFGHIJKLMNOPQRSTUVWXYZ#+-.";
        let mut raw = [10; 12];
        for (out, byte) in raw.iter_mut().zip(text.bytes()) {
            *out = alphabet.iter().position(|&value| value == byte).unwrap() as u8;
        }
        raw
    }

    pub(super) fn list(names: &[&str]) -> Vec<u8> {
        let mut reply = vec![0xf0, 0x47, 0, 5, 0x48, names.len() as u8, 0];
        reply.extend(names.iter().flat_map(|text| name(text)));
        reply.push(0xf7);
        reply
    }

    pub(super) fn header(slot: u8, text: &str, tag: u8, partner: u16) -> Vec<u8> {
        let mut raw = [0; 192];
        raw[0] = tag;
        raw[3..15].copy_from_slice(&name(text));
        raw[15] = 0x80;
        raw[26] = 1;
        raw[136..138].copy_from_slice(&partner.to_le_bytes());
        raw[138..140].copy_from_slice(&22050u16.to_le_bytes());
        let mut reply = vec![0xf0, 0x47, 0, 11, 0x48, slot, 0];
        reply.extend(raw.into_iter().flat_map(|byte| [byte & 15, byte >> 4]));
        reply.push(0xf7);
        reply
    }
}

#[test]
fn grouped_list_keeps_first_position_and_only_reads_unique_name_candidates() {
    use sample_messages::{header, list};

    let names = list(&[
        "A", "D-R", "C", "D-L", "M-L", "M-R", "Q-L", "Q-L", "Q-R", "X-L",
    ]);
    let headers = [
        header(3, "D-L", 0x83, 200),
        header(1, "D-R", 0x83, 100),
        header(4, "M-L", 0x83, 200),
        header(5, "M-R", 0x03, 0xffff),
    ];
    let single = |slot, name: &str| {
        GroupedSampleEntry::Single(SampleListEntry {
            slot,
            name: name.into(),
        })
    };
    let expected = [
        single(0, "A"),
        GroupedSampleEntry::Stereo {
            name: "D".into(),
            left_slot: 3,
            right_slot: 1,
        },
        single(2, "C"),
        single(4, "M-L"),
        single(5, "M-R"),
        single(6, "Q-L"),
        single(7, "Q-L"),
        single(8, "Q-R"),
        single(9, "X-L"),
    ];
    let messages: Vec<&[u8]> = std::iter::once(names.as_slice())
        .chain(headers.iter().map(Vec::as_slice))
        .collect();
    let mut port = Port::new(text_replies(&messages));
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    assert_eq!(client.list_samples_grouped().unwrap(), expected);
    assert_eq!(
        port.sent,
        b"INFOCAPS\nLIST\nSDAT 0003\nSDAT 0001\nSDAT 0004\nSDAT 0005\n"
    );

    let mut fixture = AppendFixture::new(31);
    fixture.reply.truncate(16); // Only the initial CP32 probe is used.
    fixture.metadata(&names, 6);
    for header in &headers {
        fixture.metadata(header, 8);
    }
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    assert_eq!(client.list_samples_grouped().unwrap(), expected);
    let slots: Vec<_> = sent_commands(&port.sent)
        .into_iter()
        .filter_map(|(_, _, data)| data.starts_with(b"\xf0\x47\0\x0a\x48").then(|| data[5]))
        .collect();
    assert_eq!(slots, [3, 1, 4, 5]);
}

#[test]
fn grouped_list_rejects_header_that_no_longer_matches_list() {
    use sample_messages::{header, list};

    let mut port = Port::new(text_replies(&[
        &list(&["D-L", "D-R"]),
        &header(0, "OTHER", 0x83, 200),
    ]));
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    assert_eq!(
        client.list_samples_grouped().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        client.list_samples().unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    assert_eq!(port.sent, b"INFOCAPS\nLIST\nSDAT 0000\n");
}

#[test]
fn append_paths_refuse_resident_stereo_before_sending_shdr_or_pcm() {
    use sample_messages::{header, list};

    let names = ["SINE", "FIRST-L", "FIRST-R"];
    let before = list(&names);
    let existing = names.map(String::from);
    for (tag, partner) in [(0x83, 0xffff), (3, 0x2345)] {
        for operation in ["prepare", "prepared", "mono", "stereo"] {
            let mut fixture = AppendFixture::new(31);
            fixture.reply.rotate_left(16);
            if operation == "prepared" {
                fixture.metadata(&before, 6);
                for (slot, name) in names.iter().enumerate() {
                    fixture.metadata(&header(slot as u8, name, 3, 0xffff), 8);
                }
                fixture.metadata(NO_SAMPLE, 8);
                fixture.metadata(SAMPLE_STATUS, 6);
                fixture.metadata(&before, 6);
            }
            fixture.metadata(&before, 6);
            fixture.metadata(&header(0, names[0], 3, 0xffff), 8);
            fixture.metadata(&header(1, names[1], tag, partner), 8);

            let mut port = Port::new(fixture.reply);
            let mut client = Scp1Client::connect_session(&mut port, 6).unwrap();
            client.enable_pcm().unwrap();
            let pcm = [0x34, 0x12];
            let error = match operation {
                "prepare" => client.prepare_append().unwrap_err(),
                "prepared" => {
                    let plan = client.prepare_append().unwrap();
                    let error = client
                        .append_prepared(&plan, "NEXT", 22050, &pcm, |_| panic!("write started"))
                        .unwrap_err();
                    assert!(!error.ram_may_have_changed);
                    error.error
                }
                "mono" => client.append_sample("NEXT", 22050, &pcm).unwrap_err(),
                "stereo" => {
                    let error = client
                        .append_stereo_channel(&existing, "NEXT-L", 22050, &pcm, |_| {
                            panic!("write started")
                        })
                        .unwrap_err();
                    assert!(!error.ram_may_have_changed);
                    error.error
                }
                _ => unreachable!(),
            };
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert!(error.to_string().contains("no sample written"));
            assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
            assert!(sent_commands(&port.sent).iter().all(|(_, cdb, data)| {
                cdb != &[9, 0, 1, 1, 0, 0]
                    && (cdb.first() != Some(&0x0c)
                        || data.starts_with(b"\xf0\x47\0\x04\x48")
                        || data.starts_with(b"\xf0\x47\0\x0a\x48")
                        || data.starts_with(b"\xf0\x47\0\x00\x48"))
            }));
        }
    }
}

#[test]
fn prepared_append_revalidates_and_returns_verified_header_in_one_session() {
    let pcm = [0x34, 0x12];
    let mut fixture = AppendFixture::new(31);
    fixture.reply.rotate_left(16); // Session negotiates CAP1 before CP32.
    fixture.preflight(true);
    fixture.preflight(true);
    fixture.start_write(b"\xf0\x47\0\x16\x48\0\xf7");
    fixture.control(&[], 2);
    fixture.control(&[], 0);
    fixture.verified_header(1);
    fixture.readback(&pcm);
    fixture.metadata(
        b"\xf0\x47\0\x05\x48\x01\0\x0b\x0a\x0a\x0a\x0a\x0a\x0a\x0a\x0a\x0a\x0a\x0a\xf7",
        6,
    );
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect_session(&mut port, 6).unwrap();
    client.enable_pcm().unwrap(); // No more probes.
    let plan = client.prepare_append().unwrap();
    assert_eq!((plan.slot(), plan.max_frames()), (0, (32 << 14) - 8));
    assert!(plan.entries().is_empty());
    let mut events = Vec::new();
    let result = client
        .append_prepared(&plan, "A", 22050, &pcm, |event| {
            events.push(event);
            if matches!(event, AppendProgress::BeforeWrite { .. }) {
                Continue(())
            } else {
                Break(())
            }
        })
        .unwrap();
    assert_eq!(result.slot, 0);
    assert_eq!(result.header[138..140], 22050u16.to_le_bytes());
    assert_eq!(
        events,
        [
            AppendProgress::BeforeWrite { total_frames: 1 },
            AppendProgress::Writing {
                frames_written: 1,
                total_frames: 1,
                blocks_written: 1,
                total_blocks: 1
            },
            AppendProgress::Verifying { total_frames: 1 },
        ]
    );
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn stereo_append_accepts_left_in_a_reused_position_and_right_at_the_end() {
    use sample_messages::{header, list};

    let mut fixture = AppendFixture::new(31);
    fixture.reply.rotate_left(16);
    let pcm = [1, 2];
    for (before, after, name, actual_slot) in [
        (&["A", "C"][..], &["A", "D-L", "C"][..], "D-L", 1),
        (
            &["A", "D-L", "C"][..],
            &["A", "D-L", "C", "D-R"][..],
            "D-R",
            3,
        ),
    ] {
        fixture.metadata(&list(before), 6);
        for (slot, name) in before.iter().enumerate() {
            fixture.metadata(&header(slot as u8, name, 3, 0xffff), 8);
        }
        fixture.metadata(NO_SAMPLE, 8);
        fixture.metadata(SAMPLE_STATUS, 6);
        fixture.metadata(&list(before), 6);
        fixture.start_write(b"\xf0\x47\0\x16\x48\0\xf7");
        fixture.control(&[], 2);
        fixture.control(&[], 0);
        fixture.metadata(&list(after), 6);
        fixture.metadata(&header(actual_slot, name, 3, 0xffff), 8);
        fixture.readback(&pcm);
        fixture.metadata(&list(after), 6);
    }

    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect_session(&mut port, 6).unwrap();
    for (before, name, slot) in [
        (&["A", "C"][..], "D-L", 1),
        (&["A", "D-L", "C"][..], "D-R", 3),
    ] {
        let names: Vec<_> = before.iter().map(|name| (*name).to_owned()).collect();
        let written = client
            .append_stereo_channel(&names, name, 22050, &pcm, |_| Continue(()))
            .unwrap();
        assert_eq!(written.slot, slot);
    }
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn stereo_channel_rejects_ambiguous_or_missing_partners_without_io() {
    let fixture = AppendFixture::new(31);
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    for (name, existing) in [
        ("A-L", vec!["A-R".into()]),
        ("A-R", vec!["B".into()]),
        ("A-R", vec!["A-L".into(), "A-L".into()]),
    ] {
        let error = client
            .append_stereo_channel(&existing, name, 22050, &[1, 2], |_| Continue(()))
            .unwrap_err();
        assert_eq!(error.error.kind(), io::ErrorKind::InvalidInput);
        assert!(!error.ram_may_have_changed);
    }
    assert_eq!(port.sent.len(), 16); // CP32 only.
}

#[test]
fn stereo_right_accepts_native_header_but_still_verifies_pcm_and_inventory() {
    for scenario in [
        "verified",
        "pcm mismatch",
        "replaced",
        "reordered",
        "missing header",
        "late change",
    ] {
        let mut fixture = AppendFixture::new(31);
        fixture.reply.rotate_left(16);
        let left = [11, 39, 22, 10, 10, 10, 10, 10, 10, 10, 10, 10]; // A-L
        let mut right = left;
        right[2] = 28; // A-R
        let list = |names: &[[u8; 12]]| {
            let mut msg = vec![0xf0, 0x47, 0, 5, 0x48, names.len() as u8, 0];
            msg.extend(names.iter().flatten());
            msg.push(0xf7);
            msg
        };
        let header = |slot, name: [u8; 12], tag, partner: u16| {
            let mut raw = [0; 192];
            raw[0] = tag;
            raw[3..15].copy_from_slice(&name);
            raw[15] = 0x80;
            raw[26] = 1;
            raw[136..138].copy_from_slice(&partner.to_le_bytes());
            raw[138..140].copy_from_slice(&22050u16.to_le_bytes());
            let mut msg = vec![0xf0, 0x47, 0, 11, 0x48, slot, 0];
            msg.extend(raw.into_iter().flat_map(|b| [b & 15, b >> 4]));
            msg.push(0xf7);
            msg
        };
        let before = list(&[left]);
        fixture.metadata(&before, 6);
        fixture.metadata(&header(0, left, 3, 0xffff), 8);
        fixture.metadata(NO_SAMPLE, 8);
        fixture.metadata(SAMPLE_STATUS, 6);
        fixture.metadata(&before, 6);
        fixture.start_write(b"\xf0\x47\0\x16\x48\0\xf7");
        fixture.control(&[], 2);
        fixture.control(&[], 0);
        let inventory = list(&[left, right]);
        let actual = match scenario {
            "replaced" => list(&[right]),
            "reordered" => list(&[right, left]),
            _ => inventory.clone(),
        };
        fixture.metadata(&actual, 6);
        if scenario == "missing header" {
            fixture.metadata(NO_SAMPLE, 8);
        } else if scenario != "replaced" {
            let slot = if scenario == "reordered" { 0 } else { 1 };
            fixture.metadata(&header(slot, right, 0x83, 0x1234), 8);
            fixture.readback(&[if scenario == "pcm mismatch" { 3 } else { 1 }, 2]);
            if scenario != "pcm mismatch" {
                fixture.metadata(
                    if scenario == "late change" {
                        &before
                    } else {
                        &actual
                    },
                    6,
                );
            }
        }
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect_session(&mut port, 6).unwrap();
        let result =
            client.append_stereo_channel(&["A-L".into()], "A-R", 22050, &[1, 2], |_| Continue(()));
        match scenario {
            "verified" | "reordered" => {
                let verified = result.unwrap();
                assert_eq!(verified.slot, if scenario == "reordered" { 0 } else { 1 });
                assert_eq!(verified.header[0], 0x83);
                assert_eq!(verified.header[136..138], 0x1234u16.to_le_bytes());
            }
            _ => {
                let error = result.unwrap_err();
                assert!(error.ram_may_have_changed);
                let expected = match scenario {
                    "pcm mismatch" => "PCM differs",
                    "replaced" => "got 1 entries and new channel at slots [0]",
                    "missing header" => "sampler reports no header at slot 1",
                    _ => "after PCM readback",
                };
                assert!(error.to_string().contains(expected));
                assert_eq!(
                    client.list_samples().unwrap_err().kind(),
                    io::ErrorKind::NotConnected
                );
            }
        }
        if scenario == "replaced" {
            let commands = sent_commands(&port.sent);
            assert_eq!(commands.last().unwrap().1, [9, 0, 0, 0, 0, 0]);
            assert_eq!(
                commands
                    .iter()
                    .filter(|(_, _, bytes)| bytes.starts_with(b"\xf0\x47\0\x0a\x48"))
                    .count(),
                2
            ); // Preflight only.
            assert!(!commands
                .iter()
                .any(|(_, _, bytes)| bytes.starts_with(b"\xf0\x47\0\x0c\x48")));
        }
        assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
    }
}

#[test]
fn prepared_append_reports_stale_plan_and_safe_cancellation_boundaries() {
    let pcm = vec![0; 8192];
    for scenario in [
        "stale list",
        "no capacity",
        "before header",
        "after block",
        "failed exit",
    ] {
        let mut fixture = AppendFixture::new(0);
        fixture.reply.rotate_left(16);
        fixture.preflight(true);
        match scenario {
            "stale list" => fixture.metadata(
                b"\xf0\x47\0\x05\x48\x01\0\x0b\x0a\x0a\x0a\x0a\x0a\x0a\x0a\x0a\x0a\x0a\x0a\xf7",
                6,
            ),
            "no capacity" => fixture.preflight(false),
            "before header" => fixture.preflight(true),
            _ => {
                fixture.preflight(true);
                fixture.start_write(b"\xf0\x47\0\x16\x48\0\xf7");
                fixture.control(&[], 4096);
                if scenario == "after block" {
                    fixture.control(&[], 0);
                }
            }
        }
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect_session(&mut port, 6).unwrap();
        let plan = client.prepare_append().unwrap();
        let mut seen = Vec::new();
        let err = client
            .append_prepared(&plan, "A", 22050, &pcm, |progress| {
                seen.push(progress);
                if scenario == "before header" || matches!(progress, AppendProgress::Writing { .. })
                {
                    Break(())
                } else {
                    Continue(())
                }
            })
            .unwrap_err();
        assert_eq!(
            err.cancelled,
            matches!(scenario, "before header" | "after block"),
            "{scenario}"
        );
        let wrote = matches!(scenario, "after block" | "failed exit");
        assert_eq!(err.ram_may_have_changed, wrote, "{scenario}");
        assert_eq!(
            client.list_samples().unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        let commands = sent_commands(&port.sent);
        assert_eq!(
            commands
                .iter()
                .filter(|(_, cdb, _)| cdb.first() == Some(&12) && cdb[5] == 128)
                .count(),
            usize::from(wrote)
        );
        assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
    }
}

#[test]
fn hybrid_session_does_not_use_buffered_pcm_on_a_malformed_probe() {
    let reply = [
        b"OK SCP1-1\n".to_vec(),
        scp_reply(*b"CAP1", 255, 255, 0, 0, 0),
        scp_reply(*b"CP32", 255, 255, 1, 0, 0),
    ]
    .concat();
    let mut port = Port::new(reply);
    let error = Scp1Client::connect_hybrid_session(&mut port, 6)
        .err()
        .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(port.sent.starts_with(b"SCP1BEGIN\n"));
    assert_eq!(sent_commands(&port.sent[b"SCP1BEGIN\n".len()..]).len(), 2);
}

#[test]
fn scp1_reads_16k_fallback_with_fragmented_headers_and_not_ready_poll() {
    let mut reply = [
        scp_reply(*b"CP32", 255, 255, 0, 0, 0),
        scp_reply(*b"CPI1", 255, 255, 64, 0, 0),
    ]
    .concat();
    scp_window(&mut reply, 0, 0);
    reply.extend(scp_reply(4u32.to_le_bytes(), 0, 0, 0, 3, 0));
    reply.extend([0, 0x40, 2]);
    let pcm: Vec<_> = (0..16386u32).map(|i| (i ^ (i >> 8)) as u8).collect();
    for (i, data) in pcm[..16384].chunks(2048).enumerate() {
        scp_chunk(&mut reply, 5, (i * 2048) as u16, data);
    }
    reply.extend(scp_reply(5u32.to_le_bytes(), 0, 0, 64, 16384, 0));
    scp_chunk(&mut reply, 6, 0, &pcm[16384..]);
    reply.extend(scp_reply(6u32.to_le_bytes(), 0, 0, 64, 2, 0));
    reply.extend(scp_reply(7u32.to_le_bytes(), 0, 0, 0, 0, 0));
    let mut port = Port::new(reply);
    port.read_limit = 7;
    assert_eq!(
        Scp1Client::connect(&mut port, 6)
            .unwrap()
            .download_pcm(1, 0, 8193)
            .unwrap(),
        pcm
    );
    let commands = sent_commands(&port.sent);
    assert_eq!(&commands[7], &(64, vec![0x0e, 0, 0, 0x40, 0, 128], vec![]));
    assert_eq!(&commands[8], &(65, vec![0x0e, 0, 0, 0, 2, 128], vec![]));
}

#[test]
fn scp1_timeout_or_failed_bulk_exit_never_returns_pcm() {
    for timeout in [false, true] {
        let mut reply = scp_reply(*b"CP32", 255, 255, 64, 0, 0);
        scp_window(&mut reply, 0, 2);
        scp_chunk(&mut reply, 4, 0, &[1, 2]);
        reply.extend(scp_reply(4u32.to_le_bytes(), 0, 0, 64, 2, 0));
        if !timeout {
            reply.extend(scp_reply(5u32.to_le_bytes(), 2, 0, 0, 0, 0));
        }
        let mut port = Port::new(reply);
        port.eof_error = Some(io::ErrorKind::TimedOut);
        let mut client = Scp1Client::connect(&mut port, 6).unwrap();
        let expected = if timeout {
            io::ErrorKind::TimedOut
        } else {
            io::ErrorKind::InvalidData
        };
        assert_eq!(client.download_pcm(0, 0, 1).unwrap_err().kind(), expected);
        assert_eq!(
            client.download_pcm(0, 0, 1).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert_eq!(sent_commands(&port.sent).len(), 7);
    }
}

#[test]
fn scp1_append_stops_on_no_capacity_rejected_ack_or_pcm_mismatch() {
    for failure in 0..4 {
        let mut fixture = AppendFixture::new(15);
        fixture.preflight(failure != 0);
        if failure != 0 {
            fixture.start_write(if failure == 1 {
                b"\xf0\x47\0\x16\x48\x01\xf7"
            } else {
                b"\xf0\x47\0\x16\x48\0\xf7"
            });
            if failure == 1 {
                fixture.control(&[], 0);
            } else if failure == 2 {
                fixture.control(&[], 2); // Short DATA OUT reply: no next command.
            } else {
                fixture.control(&[], 4);
                fixture.control(&[], 0);
                fixture.verified_header(2);
                fixture.readback(&[1, 2, 3, 5]);
            }
        }
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect(&mut port, 6).unwrap();
        assert!(client.append_sample("A", 22050, &[1, 2, 3, 4]).is_err());
        assert_eq!(
            client
                .append_sample("A", 22050, &[1, 2, 3, 4])
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotConnected
        );
        let commands = sent_commands(&port.sent);
        assert_eq!(
            commands
                .iter()
                .filter(|(_, cdb, _)| cdb.first() == Some(&0x0c) && cdb[5] == 128)
                .count(),
            usize::from(failure >= 2)
        );
        if failure == 2 {
            assert_eq!(commands.last().unwrap().2, [1, 2, 3, 4]);
        }
    }
}

#[test]
fn scp1_append_checks_the_final_short_window_of_a_large_roundtrip() {
    let pcm: Vec<_> = (0..524290u32)
        .map(|i| (i ^ (i >> 8) ^ (i >> 16)) as u8)
        .collect();
    for corrupt_tail in [false, true] {
        let mut fixture = AppendFixture::new(31);
        fixture.preflight(true);
        fixture.start_write(b"\xf0\x47\0\x16\x48\0\xf7");
        for _ in 0..8 {
            fixture
                .reply
                .extend(scp_reply(fixture.tag.to_le_bytes(), 0, 0, 2, 0, 0));
            fixture.tag += 1;
        }
        fixture.control(&[], 2);
        fixture.control(&[], 0);
        fixture.verified_header(262145);
        let mut readback = pcm.clone();
        if corrupt_tail {
            *readback.last_mut().unwrap() ^= 1;
        }
        fixture.readback(&readback);
        let mut port = Port::new(fixture.reply);
        let result = Scp1Client::connect(&mut port, 6)
            .unwrap()
            .append_sample("A", 22050, &pcm);
        if corrupt_tail {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("differs on readback"));
        } else {
            assert_eq!(result.unwrap(), 0);
        }
        let commands = sent_commands(&port.sent);
        let writes: Vec<_> = commands
            .iter()
            .filter(|(_, cdb, _)| cdb.first() == Some(&0x0c) && cdb[5] == 128)
            .collect();
        assert_eq!(writes.len(), 9);
        for ((flags, _, sent), expected) in writes.into_iter().zip(pcm.chunks(65536)) {
            assert_eq!(*flags, if expected.len() == 65536 { 14 } else { 0 });
            assert_eq!(sent, expected);
        }
        assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
    }
}

#[test]
fn scp1_append_rejects_duplicate_names_and_occupied_slots_before_writing() {
    for duplicate in [true, false] {
        let mut fixture = AppendFixture::new(31);
        if duplicate {
            let mut names = b"\xf0\x47\0\x05\x48\x01\0".to_vec();
            names.push(11); // A
            names.extend([10; 11]);
            names.push(0xf7);
            fixture.metadata(&names, 6);
        } else {
            fixture.metadata(b"\xf0\x47\0\x05\x48\0\0\xf7", 6);
            fixture.verified_header(2); // The proposed slot isn't empty.
        }
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect(&mut port, 6).unwrap();
        for (name, rate, bytes) in [
            ("a", 22050, &[1, 2][..]),
            ("A", 48000, &[1, 2]),
            ("A", 22050, &[1]),
        ] {
            assert_eq!(
                client.append_sample(name, rate, bytes).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let expected = if duplicate {
            "already exists"
        } else {
            "no-header"
        };
        assert!(client
            .append_sample("A", 22050, &[1, 2])
            .unwrap_err()
            .to_string()
            .contains(expected));
        let commands = sent_commands(&port.sent);
        assert_eq!(commands.len(), if duplicate { 8 } else { 14 });
        assert!(!commands
            .iter()
            .any(|(_, cdb, data)| cdb == &[9, 0, 1, 1, 0, 0]
                || data.starts_with(b"\xf0\x47\0\x0b\x48")));
    }
}

#[test]
fn scp1_reads_two_32k_cdbs_and_a_short_window_with_frame_offsets() {
    let mut reply = scp_reply(*b"CP32", 255, 255, 64, 0, 0);
    let pcm: Vec<_> = (0..65538u32).map(|i| (i ^ (i >> 8)) as u8).collect();
    scp_window(&mut reply, 0, 65536);
    for (index, block) in pcm[..65536].chunks(32768).enumerate() {
        let tag = 4 + index as u32;
        for (chunk, data) in block.chunks(2048).enumerate() {
            scp_chunk(&mut reply, tag, (chunk * 2048) as u16, data);
        }
        reply.extend(scp_reply(tag.to_le_bytes(), 0, 0, 64, 32768, 0));
    }
    reply.extend(scp_reply(6u32.to_le_bytes(), 0, 0, 0, 0, 0));
    scp_window(&mut reply, 7, 2);
    scp_chunk(&mut reply, 11, 0, &pcm[65536..]);
    reply.extend(scp_reply(11u32.to_le_bytes(), 0, 0, 64, 2, 0));
    reply.extend(scp_reply(12u32.to_le_bytes(), 0, 0, 0, 0, 0));
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    assert_eq!(client.download_pcm(3, 129, 32769).unwrap(), pcm);
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
    assert_eq!(port.sent.len(), 16 + 13 * 22 + 36);
    assert_eq!(&port.sent[4..8], b"CP32");
    let first_sysex = 16 + 3 * 22;
    let second_sysex = 16 + 10 * 22 + 18;
    assert_eq!(
        &port.sent[first_sysex..first_sysex + 18],
        &[0xf0, 0x47, 0, 0x0c, 0x48, 3, 0, 1, 1, 0, 0, 0, 0, 2, 0, 1, 0, 0xf7]
    );
    assert_eq!(
        &port.sent[second_sysex..second_sysex + 18],
        &[0xf0, 0x47, 0, 0x0c, 0x48, 3, 0, 1, 1, 2, 0, 1, 0, 0, 0, 1, 0, 0xf7]
    );
    let first_read = 16 + 4 * 22 + 18;
    assert_eq!(
        &port.sent[first_read + 14..first_read + 22],
        &[64, 0, 0x0e, 0, 0, 0x80, 0, 0x80]
    );
    assert_eq!(
        &port.sent[first_read + 22 + 14..first_read + 44],
        &[65, 0, 0x0e, 0, 0, 0x80, 0, 0x80]
    );
}

#[test]
fn scp1_hybrid_waits_for_the_exact_switch_ack_before_probing() {
    let mut reply = b"OK SCP1-1\n".to_vec();
    reply.extend(scp_reply(*b"CP32", 255, 255, 64, 0, 0));
    let mut port = Port::new(reply);
    port.read_limit = 1;
    assert!(Scp1Client::connect_hybrid(&mut port, 6).is_ok());
    assert_eq!(&port.sent[..18], b"SCP1BEGIN\nSCP1CP32");
    assert_eq!(port.writes[1].1, 10);

    let mut port = Port::new(b"ERR transfer-active\n".to_vec());
    assert!(Scp1Client::connect_hybrid(&mut port, 6).is_err());
    assert_eq!(port.sent, b"SCP1BEGIN\n");
}

#[test]
fn scp1_capability_fallback_is_only_for_a_valid_negative_probe() {
    let mut reply = scp_reply(*b"CP32", 255, 255, 0, 0, 0);
    reply.extend(scp_reply(*b"CPI1", 255, 255, 64, 0, 0));
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    assert_eq!(
        client.download_pcm(0, 0xffffff, 1).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(port.sent.len(), 32);
    assert_eq!(&port.sent[20..24], b"CPI1");

    let mut port = Port::new(scp_reply(*b"WRNG", 255, 255, 0, 0, 0));
    assert!(Scp1Client::connect(&mut port, 6).is_err());
    assert_eq!(port.sent.len(), 16);
    let mut port = Port::new(
        [
            scp_reply(*b"CP32", 255, 255, 0, 0, 0),
            scp_reply(*b"CPI1", 255, 255, 0, 0, 0),
        ]
        .concat(),
    );
    assert!(
        matches!(Scp1Client::connect(&mut port, 6), Err(err) if err.kind() == io::ErrorKind::Unsupported)
    );
    assert_eq!(port.sent.len(), 32);
}

#[test]
fn scp1_invalid_chunks_and_terminal_failures_do_not_retry_or_return_pcm() {
    for failure in 0..6 {
        let mut reply = scp_reply(*b"CP32", 255, 255, 64, 0, 0);
        scp_window(&mut reply, 0, 4);
        scp_chunk(
            &mut reply,
            if failure == 0 { 8 } else { 4 },
            u16::from(failure == 1),
            &[1, 2, 3, 4],
        );
        if failure != 2 {
            let mut tail = scp_reply(
                4u32.to_le_bytes(),
                u8::from(failure == 3),
                0,
                64,
                if failure == 4 { 2 } else { 4 },
                0,
            );
            if failure == 5 {
                tail[8] = 3;
            }
            reply.extend(tail);
        }
        let mut port = Port::new(reply);
        let mut client = Scp1Client::connect(&mut port, 6).unwrap();
        assert!(client.download_pcm(0, 0, 2).is_err());
        assert_eq!(
            client.download_pcm(0, 0, 2).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert_eq!(port.sent.len(), 16 + 5 * 22 + 18);
    }
}

#[test]
fn scp1_wrong_advertised_length_leaves_bulk_without_reading_pcm() {
    let mut reply = scp_reply(*b"CP32", 255, 255, 64, 0, 0);
    scp_window(&mut reply, 0, 16);
    reply.extend(scp_reply(4u32.to_le_bytes(), 0, 0, 0, 0, 0));
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    assert!(client
        .download_pcm(0, 0, 2)
        .unwrap_err()
        .to_string()
        .contains("advertised 16"));
    assert_eq!(port.sent.len(), 16 + 5 * 22 + 18);
    assert!(port.sent.ends_with(&[9, 0, 0, 0, 0, 0]));
}

#[test]
#[allow(deprecated)] // Exercise the legacy CDC API for compatibility.
fn reads_wide_window_and_raw_tail_without_consuming_next_reply() {
    use bluescsi_akai_client::{download_pcm, ReadMode};

    let pcm = [0, b'\n', 0xff, b'\r'].repeat(4096);
    let mut reply = b"AKAI-BULK-STREAM-WIDE-1\nOK\n".to_vec();
    reply.extend(&pcm);
    reply.extend(b"OK\n\xff\nDONE\nNEXT\n");
    let mut port = Port::new(reply);
    let result = download_pcm(&mut port, ReadMode::Wide, 3, 1, 8193).unwrap();
    assert_eq!(result, [pcm, vec![0xff, b'\n']].concat());
    assert_eq!(port.sent, b"BPSRWCAPS\nBPSRW 03000000012001\n");
    let mut rest = Vec::new();
    port.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"NEXT\n");
}

#[test]
#[allow(deprecated)]
fn unsupported_mode_malformed_reply_and_truncation_do_not_retry() {
    use bluescsi_akai_client::{download_pcm, ReadMode};

    let mut port = Port::new(b"ERR invalid-command\n".to_vec());
    assert!(download_pcm(&mut port, ReadMode::Wide, 0, 0, 1).is_err());
    assert_eq!(port.sent, b"BPSRWCAPS\n");
    for tail in [b"OK\n\x01".as_slice(), b"OK\n\x01\x02ERR cleanup\n"] {
        let mut port = Port::new([b"AKAI-BULK-STREAM-4K-1\n".as_slice(), tail].concat());
        assert!(download_pcm(&mut port, ReadMode::Block4KiB, 0, 0, 1).is_err());
        assert_eq!(port.sent, b"BPSR4CAPS\nBPSR4 00000000000001\n");
    }
    let mut port = Port::new(vec![]);
    assert!(download_pcm(&mut port, ReadMode::Standard, 0, 0xffffff, 1).is_err());
    assert!(port.sent.is_empty());
}

#[test]
#[allow(deprecated)]
fn writes_binary_windows_and_checks_both_offsets_before_continuing() {
    use bluescsi_akai_client::upload_pcm;

    const CAPS: &[u8] = b"AKAI-BULK-UPLOAD-3\nAKAI-BULK-BINARY-1\n";
    let mut pcm = vec![b'\n'; 8192];
    pcm.extend([0xff, 0]);
    let name = [0x0a; 12];
    let mut port = Port::new(
        [
            CAPS,
            b"ACK; received=8192 scsi_done=8192\nDONE; received=8194 scsi_done=8194\n",
        ]
        .concat(),
    );
    upload_pcm(&mut port, 4, &name, 22050, &pcm).unwrap();
    let mut expected =
        b"BULKUPLOADCAPS\nBULKBCAPS\nBBHD 0401100022560a0a0a0a0a0a0a0a0a0a0a0a\n".to_vec();
    expected.extend(&pcm[..8192]);
    assert_eq!(
        port.sent,
        [expected.as_slice(), b"BBDT 00002000\n", &pcm[8192..]].concat()
    );

    let mut port = Port::new([CAPS, b"ACK; received=8192 scsi_done=4096\n"].concat());
    assert!(upload_pcm(&mut port, 4, &name, 22050, &pcm).is_err());
    assert_eq!(port.sent, expected);
}
