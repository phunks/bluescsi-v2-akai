#![allow(deprecated)] // Exercise retained upload APIs for compatibility.

use bluescsi_akai_client::{
    probe_timed_pcm, read_timed_pcm_window, AkaiTextClient, AppendProgress, GroupedSampleEntry,
    MultiPage, PcmReadWindow, PanelMode, PanelPage, PanelState, ProgramEditPage, SampleListEntry,
    SampleMemory, Scp1Client, Scp1Config, SinglePage,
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
                scp_reply(*b"CP64", 255, 255, 0, 0, 0),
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
        raw[19] = 3;
        raw[26..30].copy_from_slice(&frames.to_le_bytes());
        raw[34..38].copy_from_slice(&(frames - 1).to_le_bytes());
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
    fixture.reply.truncate(32); // Listing does not need the DATA OUT capability probe.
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
    assert_eq!(commands.len(), 14);
    for seq in commands[2..].chunks(6) {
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
        fixture.reply.truncate(32);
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
        assert_eq!(sent_commands(&port.sent).len(), 8);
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
    right[19] = 3;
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
fn split_prepare_rejects_native_stereo_before_any_write() {
    let (native, raw) = sample_reply([0, 0], true);
    let mut list_bytes = vec![0xf0, 0x47, 0, 5, 0x48, 1, 0];
    list_bytes.extend_from_slice(&raw[3..15]);
    list_bytes.push(0xf7);
    let intro = b"AKAI-INFO-1\n";
    let snapshot = text_replies(&[&list_bytes, &native, NO_SAMPLE, SAMPLE_STATUS, &list_bytes]);
    let caps = [intro.as_slice(), SPLIT_CAPS].concat();
    for mono in [false, true] {
        let mut port = Port::new([caps.as_slice(), &snapshot[intro.len()..]].concat());
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        let error = if mono {
            client.prepare_split_mono_append().unwrap_err()
        } else {
            client.prepare_split_append().unwrap_err()
        };
        let message = error.to_string();
        assert!(message.contains("native stereo"), "{message}");
        assert!(message.contains("SINE") && message.contains("slot 0"), "{message}");
        assert!(!String::from_utf8_lossy(&port.sent).contains("SCP1WRITE "));
        assert!(port.sent.ends_with(b"LIST\nSDAT 0000\n"));
    }
}

fn split_fixture() -> Vec<u8> {
    split_fixture_with_batch_list(None)
}

fn split_fixture_with_batch_list(batch_list: Option<&[u8]>) -> Vec<u8> {
    let empty = b"\xf0\x47\0\x05\x48\0\0\xf7";
    let mut status = SAMPLE_STATUS.to_vec();
    // 65,550 free words: room for a full 64 KiB block plus a tail.
    status[11..19].copy_from_slice(&[0, 0, 8, 0, 14, 0, 4, 0]);
    let snapshot = text_replies(&[empty, NO_SAMPLE, &status, empty]);
    let (info, snapshot) = snapshot.split_at(b"AKAI-INFO-1\n".len());
    let prewrite = batch_list.map(|list| text_replies(&[list, NO_SAMPLE, &status, list]));
    let prewrite = prewrite
        .as_ref()
        .map_or(snapshot, |bytes| &bytes[info.len()..]);
    [info, SPLIT_CAPS, snapshot, prewrite].concat()
}

#[test]
fn split_upload_checks_framing_and_every_readback_window() {
    for bytes in [16_384, 32_768, 65_536] {
        check_split_upload_framing(false, bytes);
    }
}

#[test]
fn split_fast_upload_checks_framing_and_header_without_reading_pcm() {
    check_split_upload_framing(true, 65_536);
}

#[test]
fn split_batch_reuses_snapshot_but_checks_each_slot_and_final_list() {
    let empty = b"\xf0\x47\0\x05\x48\0\0\xf7";
    let (_, mut raw) = sample_reply([0, 0], true);
    raw[0] = 3;
    raw[19] = 3;
    raw[26..30].copy_from_slice(&1u32.to_le_bytes());
    raw[136..138].fill(255);
    let mut names = empty.to_vec();
    let mut reply = split_fixture_with_batch_list(Some(empty));
    let mut second = raw.clone();
    second[3] = 1;
    let packet_for = |slot: u8, header: &[u8]| {
        [
            &[0xf0, 0x47, 0, 0x0b, 0x48, slot, 0][..],
            &header
                .iter()
                .flat_map(|b| [b & 15, b >> 4])
                .collect::<Vec<_>>(),
            &[0xf7],
        ]
        .concat()
    };
    let first_packet = packet_for(0, &raw);
    for (slot, header) in [raw, second].iter().enumerate() {
        if slot != 0 {
            reply.extend(
                &text_replies(&[&names, &first_packet, NO_SAMPLE, SAMPLE_STATUS, &names])
                    [b"AKAI-INFO-1\n".len()..],
            );
        }
        names.pop();
        names[5] += 1;
        names.extend(&header[3..15]);
        names.push(0xf7);
        let packet = packet_for(slot as u8, header);
        reply.extend(b"OK SCP1WRITE-1\n");
        reply.extend(scp_reply(1u32.to_le_bytes(), 0, 0, 0, 0, 2));
        reply.extend(&text_replies(&[&names, &packet])[b"AKAI-INFO-1\n".len()..]);
        reply.extend(b"PCM_US 123\n");
    }
    for final_matches in [true, false] {
        let mut bytes = reply.clone();
        bytes.extend(
            &text_replies(&[if final_matches { &names } else { empty }])[b"AKAI-INFO-1\n".len()..],
        );
        let mut port = Port::new(bytes);
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        let mut plan = client.prepare_split_mono_append().unwrap();
        for (slot, name) in ["SINE", "1INE"].into_iter().enumerate() {
            let written = client
                .append_split_batch_fast(&mut plan, name, 44_100, &[0, 0], |_| Continue(()))
                .unwrap();
            assert_eq!(written.sample.slot as usize, slot);
            assert!(written.readback_pcm.is_zero());
        }
        assert_eq!(client.verify_split_batch(&plan).is_ok(), final_matches);
        let sent = String::from_utf8_lossy(&port.sent);
        assert_eq!(sent.matches("SCP1WRITECAPS\n").count(), 1);
        assert_eq!(sent.matches("SDAT 0000\n").count(), 4);
        assert_eq!(sent.matches("SDAT 0001\n").count(), 2);
        assert_eq!(sent.matches("LIST\n").count(), 9);
        assert!(!sent.contains("BPSRT "));
    }
}

#[test]
fn split_batch_rejects_changed_list_before_sending_write() {
    let mut changed = b"\xf0\x47\0\x05\x48\x01\0".to_vec();
    changed.extend([10; 12]);
    changed.push(0xf7);
    let mut port = Port::new(split_fixture_with_batch_list(Some(&changed)));
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let mut plan = client.prepare_split_mono_append().unwrap();
    let err = client
        .append_split_batch_fast(&mut plan, "SINE", 44_100, &[0, 0], |_| Continue(()))
        .unwrap_err();
    assert!(!err.ram_may_have_changed);
    assert!(err.error.to_string().contains("LIST"), "{err}");
    assert!(err.error.to_string().contains("nothing written"), "{err}");
    assert!(!String::from_utf8_lossy(&port.sent).contains("SCP1WRITE "));
}

#[test]
fn split_upload_reports_duplicate_target_instead_of_only_generic_list_error() {
    let mut duplicate = b"\xf0\x47\0\x05\x48\x02\0".to_vec();
    duplicate.extend([29, 19, 24, 15, 10, 10, 10, 10, 10, 10, 10, 10]);
    duplicate.extend([29, 19, 24, 15, 10, 10, 10, 10, 10, 10, 10, 10]);
    duplicate.push(0xf7);
    let mut reply = split_fixture();
    reply.extend(b"OK SCP1WRITE-1\n");
    reply.extend(scp_reply(1u32.to_le_bytes(), 0, 0, 0, 0, 2));
    reply.extend(&text_replies(&[&duplicate])[b"AKAI-INFO-1\n".len()..]);
    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let plan = client.prepare_split_append().unwrap();
    let err = client
        .append_split_prepared_fast(&plan, "SINE", 44_100, &[0, 0], |_| Continue(()))
        .unwrap_err();
    assert!(err.ram_may_have_changed);
    let message = err.to_string();
    assert!(
        message.contains("sample list changed unexpectedly after split upload"),
        "{message}"
    );
    assert!(
        message.contains("expected 0 slots, actual 2 slots"),
        "{message}"
    );
    assert!(
        message.contains("duplicate target \"SINE\" 2 times at slots [0, 1]"),
        "{message}"
    );
}

#[test]
fn split_batch_accepts_middle_insertions_and_tracks_shifted_slots() {
    let (_, mut raw) = sample_reply([1, 0], true);
    raw[0] = 3;
    raw[19] = 3;
    raw[26..30].copy_from_slice(&1u32.to_le_bytes());
    raw[136..138].fill(0xff);
    let mono = |first_char| {
        let mut header = raw.clone();
        header[0] = 3;
        header[3] = first_char;
        header[19] = 3;
        header[26..30].copy_from_slice(&1u32.to_le_bytes());
        header[136..138].fill(0xff);
        header
    };
    let existing = mono(0);
    let first = mono(1);
    let second = mono(2);
    let header_reply = |slot, header: &[u8]| {
        [0xf0, 0x47, 0, 0x0b, 0x48, slot, 0]
            .into_iter()
            .chain(header.iter().flat_map(|b| [b & 15, b >> 4]))
            .chain([0xf7])
            .collect::<Vec<_>>()
    };
    let list_reply = |headers: &[&[u8]]| {
        [0xf0, 0x47, 0, 0x05, 0x48, headers.len() as u8, 0]
            .into_iter()
            .chain(
                headers
                    .iter()
                    .flat_map(|header| header[3..15].iter().copied()),
            )
            .chain([0xf7])
            .collect::<Vec<_>>()
    };
    let before = list_reply(&[&existing, &raw]);
    let after_first = list_reply(&[&existing, &first, &raw]);
    let after_second = list_reply(&[&existing, &second, &first, &raw]);
    let intro = b"AKAI-INFO-1\n";
    let mut reply = [intro.as_slice(), SPLIT_CAPS].concat();
    reply.extend(
        &text_replies(&[
            &before,
            &header_reply(0, &existing),
            &header_reply(1, &raw),
            NO_SAMPLE,
            SAMPLE_STATUS,
            &before,
        ])[intro.len()..],
    );
    for (index, (previous, after, written)) in [
        (&before, &after_first, &first),
        (&after_first, &after_second, &second),
    ]
    .into_iter()
    .enumerate()
    {
        reply.extend(&text_replies(&[previous])[intro.len()..]);
        if index == 0 {
            reply.extend(
                &text_replies(&[&header_reply(0, &existing), &header_reply(1, &raw)])[intro.len()..],
            );
        } else {
            reply.extend(
                &text_replies(&[
                    &header_reply(0, &existing),
                    &header_reply(1, &first),
                    &header_reply(2, &raw),
                ])[intro.len()..],
            );
        }
        reply.extend(&text_replies(&[NO_SAMPLE, SAMPLE_STATUS, previous])[intro.len()..]);
        reply.extend(b"OK SCP1WRITE-1\n");
        reply.extend(scp_reply(1u32.to_le_bytes(), 0, 0, 0, 0, 2));
        reply.extend(&text_replies(&[after, &header_reply(1, written)])[intro.len()..]);
        reply.extend(b"PCM_US 123\n");
    }
    reply.extend(&text_replies(&[&after_second])[intro.len()..]);
    reply.extend(b"OK SCP1-1\n");
    reply.extend(scp_reply(*b"CP64", 255, 255, 0, 0, 0));
    reply.extend(scp_reply(*b"CP32", 255, 255, 64, 0, 0));
    for (tag, pcm) in [(0u32, [1, 0]), (6, [2, 0])] {
        scp_window(&mut reply, tag, 2);
        scp_chunk(&mut reply, tag + 4, 0, &pcm);
        reply.extend(scp_reply((tag + 4).to_le_bytes(), 0, 0, 64, 2, 0));
        reply.extend(scp_reply((tag + 5).to_le_bytes(), 0, 0, 0, 0, 0));
    }
    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let mut plan = client.prepare_split_mono_append().unwrap();
    let sources: [(&str, &[u8]); 2] = [("1INE", &[1, 0]), ("2INE", &[2, 0])];
    for (name, pcm) in sources {
        let result = client
            .append_split_batch_fast(&mut plan, name, 44_100, pcm, |_| Continue(()))
            .unwrap();
        assert_eq!(result.sample.slot, 1);
        assert!(result.readback_pcm.is_zero());
    }
    client
        .finish_split_batch_scp1(&plan, &sources, bluescsi_akai_client::PcmReadWindow::KiB512)
        .unwrap();
    let entries: Vec<_> = plan
        .entries()
        .iter()
        .map(|entry| (entry.slot, entry.name.as_str()))
        .collect();
    assert_eq!(
        entries,
        [(0, "0INE"), (1, "2INE"), (2, "1INE"), (3, "SINE")]
    );
    let sent = String::from_utf8_lossy(&port.sent);
    assert!(sent.contains("SCP1WRITE 02"));
    assert!(sent.contains("SCP1WRITE 03"));
    assert!(sent.contains("LIST\nSCP1BEGIN\n"));
    let slots: Vec<_> = port
        .sent
        .windows(6)
        .filter(|bytes| bytes[..5] == [0xf0, 0x47, 0, 0x0c, 0x48])
        .map(|bytes| bytes[5])
        .collect();
    assert_eq!(slots, [2, 1]);
    assert!(!sent.contains("BPSRT "));
}

fn check_split_upload_framing(fast: bool, request_bytes: usize) {
    let (header, mut raw) = sample_reply([0, 0], true);
    let pcm: Vec<u8> = (0..65_538).map(|i| (i % 251) as u8).collect();
    raw[0] = 3;
    raw[19] = 3;
    raw[26..30].copy_from_slice(&32_769u32.to_le_bytes());
    raw[34..38].copy_from_slice(&32_768u32.to_le_bytes());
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
        for request in pcm.chunks(request_bytes) {
            for window in request.chunks(16_384) {
                reply.extend(b"OK\n");
                reply.extend(window);
            }
            reply.extend(b"DONE PCM_US 15\n");
        }
    }
    reply.extend(b"PCM_US 123\n");
    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let mut plan = client.prepare_split_append().unwrap();
    assert!(plan.set_readback_request_bytes(131_072).is_err());
    if request_bytes != 16_384 {
        plan.set_readback_request_bytes(request_bytes).unwrap();
    }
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
    let requests = if fast {
        0
    } else {
        pcm.len().div_ceil(request_bytes)
    };
    assert_eq!(verified.readback_pcm.as_micros(), requests as u128 * 15);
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
        for (index, chunk) in pcm.chunks(request_bytes).enumerate() {
            let offset = index * request_bytes / 2;
            expected.extend(format!("BPSRT 00{offset:08x}{:04x}\n", chunk.len() / 2).bytes());
        }
    }
    expected.extend(b"SCP1PCMTIME\n");
    assert_eq!(port.sent, expected);
    assert!(port.writes.contains(&(first_pcm, ready_end as u64)));
}

#[test]
fn uploads_reject_incorrect_playback_fields_before_pcm_readback() {
    let pcm = [1, 2, 3, 4];
    let names = sample_messages::list(&["SINE"]);
    for (offset, wrong_value) in [(19, 0), (30, 1), (34, 0)] {
        let (header, mut raw) = sample_reply([0, 0], true);
        raw[0] = 3;
        raw[19] = 3;
        raw[26..30].copy_from_slice(&2u32.to_le_bytes());
        raw[34..38].copy_from_slice(&1u32.to_le_bytes());
        raw[136..138].fill(0xff);
        raw[offset] = wrong_value;
        let mut header = header[..7].to_vec();
        header.extend(raw.into_iter().flat_map(|b| [b & 15, b >> 4]));
        header.push(0xf7);

        let mut fixture = AppendFixture::new(31);
        fixture.preflight(true);
        fixture.start_write(b"\xf0\x47\0\x16\x48\0\xf7");
        fixture.control(&[], 4);
        fixture.control(&[], 0);
        fixture.metadata(&names, 6);
        fixture.metadata(&header, 8);
        let mut port = Port::new(fixture.reply);
        let error = Scp1Client::connect(&mut port, 6)
            .unwrap()
            .append_sample("SINE", 44_100, &pcm)
            .unwrap_err();
        assert!(error.to_string().contains("playback settings"), "{error}");
        assert_eq!(scp1_sysex_requests(&port.sent).last().unwrap()[3], 0x0a);

        for fast in [false, true] {
            let mut reply = split_fixture();
            reply.extend(b"OK SCP1WRITE-1\n");
            reply.extend(scp_reply(1u32.to_le_bytes(), 0, 0, 0, 0, 4));
            reply.extend(&text_replies(&[&names, &header])[b"AKAI-INFO-1\n".len()..]);
            let mut port = Port::new(reply);
            let mut client = AkaiTextClient::connect(&mut port).unwrap();
            let plan = client.prepare_split_append().unwrap();
            let result = if fast {
                client.append_split_prepared_fast(&plan, "SINE", 44_100, &pcm, |_| Continue(()))
            } else {
                client.append_split_prepared(&plan, "SINE", 44_100, &pcm, |_| Continue(()))
            };
            let error = result.unwrap_err();
            assert!(error.ram_may_have_changed);
            assert!(error.to_string().contains("playback settings"), "{error}");
            assert!(port.sent.ends_with(b"LIST\nSDAT 0000\n"));
        }
    }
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
    fixture.reply.drain(..32);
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
        fixture.reply.truncate(32);
        fixture.metadata(reply, 8);
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect(&mut port, 6).unwrap();
        assert_eq!(client.sample_info(0).unwrap_err().kind(), InvalidData);
        assert_eq!(client.sample_memory().unwrap_err().kind(), NotConnected);
        assert_eq!(sent_commands(&port.sent).len(), 8);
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
    let names = sample_messages::list(&["A"]);
    fixture.metadata(&names, 6);
    fixture.verified_header(32768);
    fixture.readback(&pcm);
    fixture.metadata(&names, 6);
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
        fixture.reply.drain(..32); // Metadata session, no streaming probe.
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

const MODE_REQUEST: &[u8] = b"\xf0\x47\0\x33\x48\x5b\0\x01\0\0\x01\0\xf7";
const PAGE_REQUEST: &[u8] = b"\xf0\x47\0\x33\x48\x0f\0\x02\0\0\x02\0\xf7";

#[test]
fn typed_panel_pages_distinguish_parent_modes_and_preserve_unknown_words() {
    let cases = [
        (
            PanelMode::Single,
            Some(0x0100),
            Some(PanelPage::Single(SinglePage::Mix)),
            Some("MIX"),
            false,
        ),
        (
            PanelMode::Multi,
            Some(0x0002),
            Some(PanelPage::Multi(MultiPage::Mix)),
            Some("MIX"),
            true,
        ),
        (
            PanelMode::Multi,
            Some(0x0102),
            Some(PanelPage::Multi(MultiPage::Out)),
            Some("OUT"),
            false,
        ),
        (
            PanelMode::SingleEdit,
            Some(0x0401),
            Some(PanelPage::SingleEdit(ProgramEditPage::Kgrp)),
            Some("KGRP"),
            false,
        ),
        (
            PanelMode::MultiEdit,
            Some(0x0403),
            Some(PanelPage::MultiEdit(ProgramEditPage::Kgrp)),
            Some("KGRP"),
            false,
        ),
        (PanelMode::MultiEdit, Some(0x0703), None, None, false),
        (PanelMode::Single, Some(0x0102), None, None, false),
        (PanelMode::Multi, None, None, None, false),
    ];
    for (mode, page_word, page, name, base) in cases {
        let state = PanelState { mode, page_word };
        assert_eq!(state.page(), page);
        assert_eq!(state.page_name(), name);
        assert_eq!(state.page_word, page_word);
        assert_eq!(state.is_mode_switch_base(), base);
    }
}

#[test]
fn panel_state_reads_plain_pages_on_both_transports_and_edit_pages_on_scp1() {
    for (mode, page, name, base) in [
        (0, Some(0), Some("SLCT"), true),
        (0, Some(0x0600), Some("RNUM"), false),
        (2, Some(2), Some("MIX"), true),
        (2, Some(0x0502), Some("RNUM"), false),
        (2, Some(0xa502), None, false),
        (1, None, None, false),
        (3, None, None, false),
        (4, None, None, false),
    ] {
        let mut page_reply = *b"\xf0\x47\0\x34\x48\x0f\0\x02\0\0\x02\0\0\0\0\0\xf7";
        let reply = mode_reply(mode);
        let mut text = mode_text_reply(&reply);
        let mut fixture = AppendFixture::new(0);
        fixture.reply.drain(..32); // Metadata uses CAP1, not CP32.
        fixture.metadata(&reply, MODE_REQUEST.len() as u16);
        if let Some(word) = page {
            for (i, nibble) in page_reply[12..16].iter_mut().enumerate() {
                *nibble = ((word >> (4 * i)) & 15) as u8;
            }
            text.extend_from_slice(&mode_text_reply(&page_reply)[b"AKAI-INFO-1\n".len()..]);
            fixture.metadata(&page_reply, PAGE_REQUEST.len() as u16);
        }

        let mut text_port = Port::new(text);
        let text_state = AkaiTextClient::connect(&mut text_port)
            .unwrap()
            .panel_state()
            .unwrap();
        assert_eq!(
            text_port.sent,
            if page.is_some() {
                &b"INFOCAPS\nMODE\nMODEPAGE\n"[..]
            } else {
                &b"INFOCAPS\nMODE\n"[..]
            }
        );
        assert_eq!(
            (
                text_state.page_word,
                text_state.page_name(),
                text_state.is_mode_switch_base()
            ),
            (page, name, base)
        );

        let edit_page = match mode {
            1 => Some((0x0401, "KGRP")),
            3 => Some((0x0003, "MAIN")),
            _ => None,
        };
        if let Some((word, _)) = edit_page {
            fixture.metadata(
                &xl_page_reply(mode, (word >> 8) as u8),
                PAGE_REQUEST.len() as u16,
            );
        }
        let mut scp1_port = Port::new(fixture.reply);
        let scp1_state = Scp1Client::connect_metadata(&mut scp1_port, 6)
            .unwrap()
            .panel_state()
            .unwrap();
        if let Some((word, name)) = edit_page {
            assert_eq!(scp1_state.mode, text_state.mode);
            assert_eq!(scp1_state.page_word, Some(word));
            assert_eq!(scp1_state.page_name(), Some(name));
            assert_eq!(
                scp1_state.page(),
                Some(if mode == 1 {
                    PanelPage::SingleEdit(ProgramEditPage::Kgrp)
                } else {
                    PanelPage::MultiEdit(ProgramEditPage::Main)
                })
            );
            assert!(!scp1_state.is_mode_switch_base());
        } else {
            assert_eq!(scp1_state, text_state);
        }
        let payloads: Vec<_> = sent_commands(&scp1_port.sent[16..])
            .into_iter()
            .filter_map(|(_, _, bytes)| (!bytes.is_empty()).then_some(bytes))
            .collect();
        assert_eq!(
            payloads,
            if page.is_some() || edit_page.is_some() {
                vec![MODE_REQUEST, PAGE_REQUEST]
            } else {
                vec![MODE_REQUEST]
            }
        );
    }
}

fn mode_reply(raw: u8) -> [u8; 15] {
    let mut reply = *b"\xf0\x47\0\x34\x48\x5b\0\x01\0\0\x01\0\0\0\xf7";
    reply[12] = raw & 15;
    reply[13] = raw >> 4;
    reply
}

fn mode_text_reply(reply: &[u8]) -> Vec<u8> {
    let mut text = String::from("AKAI-INFO-1\nOK ");
    for byte in reply {
        write!(text, "{byte:02x}").unwrap();
    }
    text.push('\n');
    text.into_bytes()
}

#[test]
fn panel_mode_is_read_only_over_text_and_scp1() {
    for (raw, expected) in [
        (0, PanelMode::Single),
        (1, PanelMode::SingleEdit),
        (2, PanelMode::Multi),
        (3, PanelMode::MultiEdit),
        (4, PanelMode::Sample),
        (5, PanelMode::SampleEdit),
        (6, PanelMode::Effects),
        (7, PanelMode::EffectsEdit),
        (8, PanelMode::Global),
        (9, PanelMode::Save),
        (10, PanelMode::Load),
        (11, PanelMode::Other(11)),
        (0xa5, PanelMode::Other(0xa5)),
    ] {
        let reply = mode_reply(raw);
        let mut port = Port::new(mode_text_reply(&reply));
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        assert_eq!(client.panel_mode().unwrap(), expected);
        assert_eq!(port.sent, b"INFOCAPS\nMODE\n");

        let mut fixture = AppendFixture::new(0);
        fixture.reply.drain(..32); // Metadata uses CAP1, not CP32.
        fixture.metadata(&reply, MODE_REQUEST.len() as u16);
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
        assert_eq!(client.panel_mode().unwrap(), expected);
        let commands = sent_commands(&port.sent[16..]); // Skip the CAP1 probe.
        assert_eq!(commands.len(), 6);
        assert_eq!(commands[2].2, MODE_REQUEST);
        assert!(commands
            .iter()
            .enumerate()
            .all(|(i, c)| i == 2 || c.2.is_empty()));
        assert_eq!(commands[5].1, [9, 0, 0, 0, 0, 0]);
    }
}

#[test]
fn panel_mode_rejects_malformed_or_unsupported_responses() {
    for (index, bad) in [
        (3, 0x16),
        (5, 90),
        (7, 2),
        (8, 1),
        (10, 2),
        (12, 16),
        (14, 0),
    ] {
        let mut reply = mode_reply(0);
        reply[index] = bad;
        let mut port = Port::new(mode_text_reply(&reply));
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        assert_eq!(
            client.panel_mode().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            client.panel_mode().unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert_eq!(port.sent, b"INFOCAPS\nMODE\n");
    }
    let mut port = Port::new(b"AKAI-INFO-1\nERR invalid-command\n".to_vec());
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    assert_eq!(
        client.panel_mode().unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
}

fn register_reply(index: u8, number: u8) -> [u8; 15] {
    let mut reply = mode_reply(number);
    reply[5] = index;
    reply
}

fn metadata_fixture() -> AppendFixture {
    let mut fixture = AppendFixture::new(0);
    fixture.reply.drain(..32); // Keep CAP1 only.
    fixture
}

#[test]
fn midi_session_note_on_and_off_send_raw_midi_and_reject_invalid_arguments() {
    let mut fixture = metadata_fixture();
    fixture.control(&[], 0); // Enter MIDI mode.
    fixture.control(&[0; 3], 0); // Queue is empty.
    for _ in 0..4 {
        fixture.control(&[], 3); // Four note sends.
    }
    fixture.control(&[], 0); // Leave MIDI mode.
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
    client
        .midi_session(|session| {
            for (channel, note, velocity) in [
                (0, 60, 100),
                (17, 60, 100),
                (1, 128, 100),
                (1, 60, 0),
                (1, 60, 128),
            ] {
                assert_eq!(
                    session.note_on(channel, note, velocity).unwrap_err().kind(),
                    io::ErrorKind::InvalidInput
                );
            }
            for (channel, note, velocity) in
                [(0, 60, 0), (17, 60, 0), (1, 128, 0), (1, 60, 128)]
            {
                assert_eq!(
                    session
                        .note_off(channel, note, velocity)
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidInput
                );
            }
            session.note_on(1, 60, 100)?;
            session.note_on(16, 127, 127)?;
            session.note_off(1, 60, 0)?;
            session.note_off(16, 127, 64)?;
            Ok(())
        })
        .unwrap();
    let commands = sent_commands(&port.sent[16..]); // Skip the CAP1 probe.
    assert_eq!(commands.len(), 7);
    assert_eq!(commands[0], (0, vec![9, 0, 1, 0, 0, 0], vec![]));
    assert_eq!(commands[1], (0, vec![13, 0, 0, 0, 0, 0], vec![]));
    let send = vec![12, 0, 0, 0, 3, 0];
    assert_eq!(commands[2], (0, send.clone(), vec![0x90, 60, 100]));
    assert_eq!(commands[3], (0, send.clone(), vec![0x9f, 127, 127]));
    assert_eq!(commands[4], (0, send.clone(), vec![0x80, 60, 0]));
    assert_eq!(commands[5], (0, send, vec![0x8f, 127, 64]));
    assert_eq!(commands[6], (0, vec![9, 0, 0, 0, 0, 0], vec![]));
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn midi_session_note_off_and_mode_cleanup_attempt_after_uncertain_send_failure() {
    let send = vec![12, 0, 0, 0, 3, 0];
    let leave = vec![9, 0, 0, 0, 0, 0];

    let mut fixture = metadata_fixture();
    fixture.control(&[], 0); // Enter MIDI mode.
    fixture.control(&[0; 3], 0); // Queue is empty.
    fixture
        .reply
        .extend(scp_reply(99u32.to_le_bytes(), 0, 0, 0, 0, 3));
    fixture.tag += 1; // Malformed SEND reply leaves Note On outcome uncertain.
    fixture.control(&[], 3); // Note Off is still attempted.
    fixture.control(&[], 0); // Leave MIDI mode.
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
    let error = client
        .midi_session(|session| {
            let on = session.note_on(1, 60, 127);
            assert_eq!(
                on.as_ref().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            session.note_off(1, 60, 0)?;
            on?;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    let commands = sent_commands(&port.sent[16..]); // Skip the CAP1 probe.
    assert_eq!(commands.len(), 5);
    assert_eq!(commands[0], (0, vec![9, 0, 1, 0, 0, 0], vec![]));
    assert_eq!(commands[1], (0, vec![13, 0, 0, 0, 0, 0], vec![]));
    assert_eq!(commands[2], (0, send.clone(), vec![0x90, 60, 127]));
    assert_eq!(commands[3], (0, send.clone(), vec![0x80, 60, 0]));
    assert_eq!(commands[4], (0, leave.clone(), vec![]));
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);

    let mut fixture = metadata_fixture();
    fixture.control(&[], 0); // Enter MIDI mode.
    fixture.control(&[0; 3], 0); // Queue is empty.
    fixture.control(&[], 3); // Note On succeeds.
    fixture
        .reply
        .extend(scp_reply(99u32.to_le_bytes(), 0, 0, 0, 0, 3));
    fixture.tag += 1; // Uncertain Note Off is not retried.
    fixture.control(&[], 0); // Leave MIDI mode.
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
    let error = client
        .midi_session(|session| {
            session.note_on(1, 60, 127)?;
            session.note_off(1, 60, 0)
        })
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    let commands = sent_commands(&port.sent[16..]); // Skip the CAP1 probe.
    assert_eq!(commands.len(), 5);
    assert_eq!(commands[0], (0, vec![9, 0, 1, 0, 0, 0], vec![]));
    assert_eq!(commands[1], (0, vec![13, 0, 0, 0, 0, 0], vec![]));
    assert_eq!(commands[2], (0, send.clone(), vec![0x90, 60, 127]));
    assert_eq!(commands[3], (0, send, vec![0x80, 60, 0]));
    assert_eq!(commands[4], (0, leave, vec![]));
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

fn scp1_sysex_requests(sent: &[u8]) -> Vec<Vec<u8>> {
    sent_commands(&sent[16..]) // Skip CAP1.
        .into_iter()
        .filter_map(|(_, _, data)| (!data.is_empty()).then_some(data))
        .collect()
}

const NUMBER_REQUEST: &[u8] = b"\xf0\x47\0\x33\x48\x37\0\x01\0\0\x01\0\xf7";
const PLAYBACK_REQUEST: &[u8] = b"\xf0\x47\0\x33\x48\x4b\0\x01\0\0\x01\0\xf7";
const ERROR_ACK: &[u8] = b"\xf0\x47\0\x16\x48\x01\xf7";

#[test]
fn scp1_hybrid_selects_single_number_and_verifies_it() {
    let mut fixture = metadata_fixture();
    fixture.metadata(&mode_reply(1), 13);
    fixture.metadata(&register_reply(75, 0), 13);
    fixture.metadata(&register_reply(55, 0), 13);
    fixture.metadata(ERROR_ACK, 15);
    fixture.metadata(&register_reply(55, 127), 13);
    fixture.metadata(&register_reply(75, 0), 13);
    fixture.metadata(&register_reply(55, 127), 13);
    let mut port = Port::new([b"OK SCP1-1\n".as_slice(), &fixture.reply].concat());
    let mut client = Scp1Client::connect_hybrid_metadata(&mut port, 6).unwrap();
    assert_eq!(client.set_single_program_number(127).unwrap(), 127);
    assert_eq!(client.single_program_number().unwrap(), 127);
    assert!(port.sent.starts_with(b"SCP1BEGIN\n"));
    assert_eq!(
        scp1_sysex_requests(&port.sent[10..]),
        [
            MODE_REQUEST,
            PLAYBACK_REQUEST,
            NUMBER_REQUEST,
            &register_reply(55, 127),
            NUMBER_REQUEST,
            PLAYBACK_REQUEST,
            NUMBER_REQUEST
        ]
    );
}

#[test]
fn scp1_program_selection_guards_inputs_mode_ack_and_readback() {
    for scenario in [
        "multi",
        "noop",
        "bad ACK",
        "wrong readback",
        "wrong register",
    ] {
        let mut fixture = metadata_fixture();
        fixture.metadata(&mode_reply(if scenario == "multi" { 2 } else { 0 }), 13);
        if scenario != "multi" {
            fixture.metadata(&register_reply(75, 0), 13);
            fixture.metadata(
                &register_reply(55, if scenario == "noop" { 1 } else { 0 }),
                13,
            );
        }
        if scenario == "noop" {
            fixture.metadata(&register_reply(75, 0), 13);
        }
        if !matches!(scenario, "multi" | "noop") {
            let bad_ack = mode_reply(0);
            fixture.metadata(
                if scenario == "bad ACK" {
                    &bad_ack
                } else {
                    ERROR_ACK
                },
                15,
            );
            if scenario != "bad ACK" {
                fixture.metadata(
                    &register_reply(if scenario == "wrong register" { 91 } else { 55 }, 0),
                    13,
                );
            }
        }
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
        assert_eq!(
            client.set_single_program_number(128).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        match scenario {
            "multi" => assert_eq!(
                client.set_single_program_number(1).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            ),
            "noop" => assert_eq!(client.set_single_program_number(1).unwrap(), 1),
            _ => {
                assert_eq!(
                    client.set_single_program_number(1).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
                assert_eq!(
                    client.single_program_number().unwrap_err().kind(),
                    io::ErrorKind::NotConnected
                );
            }
        }
        let mut expected = vec![MODE_REQUEST];
        let write = register_reply(55, 1);
        if scenario != "multi" {
            expected.extend([PLAYBACK_REQUEST, NUMBER_REQUEST]);
        }
        if scenario == "noop" {
            expected.push(PLAYBACK_REQUEST);
        }
        if !matches!(scenario, "multi" | "noop") {
            expected.push(&write);
        }
        if matches!(scenario, "wrong readback" | "wrong register") {
            expected.push(NUMBER_REQUEST);
        }
        assert_eq!(scp1_sysex_requests(&port.sent), expected);
    }
}

#[test]
fn scp1_program_selection_rejects_non_single_playback_before_touching_number() {
    for (playback, kind) in [
        (1, io::ErrorKind::InvalidInput),
        (2, io::ErrorKind::InvalidData),
    ] {
        let mut fixture = metadata_fixture();
        fixture.metadata(&mode_reply(0), 13);
        fixture.metadata(&register_reply(75, playback), 13);
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
        assert_eq!(
            client.set_single_program_number(1).unwrap_err().kind(),
            kind
        );
        assert_eq!(
            scp1_sysex_requests(&port.sent),
            [MODE_REQUEST, PLAYBACK_REQUEST]
        );
    }
}

#[test]
fn scp1_program_selection_rejects_playback_change_even_if_number_matches() {
    for already_selected in [false, true] {
        let mut fixture = metadata_fixture();
        fixture.metadata(&mode_reply(0), 13);
        fixture.metadata(&register_reply(75, 0), 13);
        fixture.metadata(&register_reply(55, u8::from(already_selected)), 13);
        if !already_selected {
            fixture.metadata(ERROR_ACK, 15);
            fixture.metadata(&register_reply(55, 1), 13);
        }
        fixture.metadata(&register_reply(75, 1), 13);
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
        let error = client.set_single_program_number(1).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("playback readback mismatch"));
        assert_eq!(
            client.single_program_number().unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        let write = register_reply(55, 1);
        let mut expected = vec![MODE_REQUEST, PLAYBACK_REQUEST, NUMBER_REQUEST];
        if !already_selected {
            expected.extend([write.as_slice(), NUMBER_REQUEST]);
        }
        expected.push(PLAYBACK_REQUEST);
        assert_eq!(scp1_sysex_requests(&port.sent), expected);
    }
}

fn xl_page_reply(mode: u8, page: u8) -> [u8; 17] {
    let mut reply = *b"\xf0\x47\0\x34\x48\x0f\0\x02\0\0\x02\0\0\0\0\0\xf7";
    reply[12] = mode;
    reply[14] = page;
    reply
}

#[test]
fn scp1_edit_page_rejects_mode_mismatch_and_preserves_unknown_page() {
    for page_mode in [1, 3] {
        let mut fixture = metadata_fixture();
        fixture.metadata(&mode_reply(1), 13);
        fixture.metadata(&xl_page_reply(page_mode, 7), 13);
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
        if page_mode == 1 {
            let state = client.panel_state().unwrap();
            assert_eq!(state.page_word, Some(0x0701));
            assert_eq!(state.page_name(), None);
            assert!(!state.is_mode_switch_base());
        } else {
            assert_eq!(
                client.panel_state().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert_eq!(
            scp1_sysex_requests(&port.sent),
            [MODE_REQUEST, PAGE_REQUEST]
        );
    }
}

fn panel_key_controls(fixture: &mut AppendFixture) {
    fixture.control(&[], 0); // Enter normal MIDI mode.
    fixture.control(&[0; 3], 0); // Queue must be empty.
    fixture.control(&[], 8); // Press.
    fixture.control(&[], 8); // Release (no SysEx ACK for either edge).
    fixture.control(&[], 0); // Leave MIDI mode.
}

#[test]
fn scp1_page_keys_do_not_continue_if_playback_changes_after_exit() {
    let mut fixture = metadata_fixture();
    fixture.metadata(&mode_reply(2), 13);
    fixture.metadata(&xl_page_reply(2, 5), 13); // Multi / RNUM.
    fixture.metadata(&register_reply(75, 1), 13);
    panel_key_controls(&mut fixture);
    fixture.metadata(&mode_reply(2), 13);
    fixture.metadata(&xl_page_reply(2, 4), 13); // EXIT returned to PRIO.
    fixture.metadata(&register_reply(75, 0), 13); // Unexpected playback change.
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
    let err = client
        .select_panel_page(PanelPage::Multi(MultiPage::Out))
        .unwrap_err();
    assert!(
        err.to_string().contains("F7") && err.to_string().contains("playback readback mismatch")
    );
    assert_eq!(
        client.panel_state().unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    assert_eq!(
        scp1_sysex_requests(&port.sent),
        [
            MODE_REQUEST,
            PAGE_REQUEST,
            PLAYBACK_REQUEST,
            b"\xf0\x47\0\x20\x48\x19\0\xf7",
            b"\xf0\x47\0\x20\x48\x19\x01\xf7",
            MODE_REQUEST,
            PAGE_REQUEST,
            PLAYBACK_REQUEST,
        ]
    );
}

#[test]
fn scp1_mode_key_uses_press_and_release_even_when_display_already_matches() {
    for (target, mode, key) in [(2, PanelMode::Multi, 4), (0, PanelMode::Single, 0)] {
        let mut fixture = metadata_fixture();
        panel_key_controls(&mut fixture);
        fixture.metadata(&mode_reply(target), 13);
        fixture.metadata(&xl_page_reply(target, 0), 13);
        fixture.metadata(&register_reply(75, target / 2), 13);
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
        assert_eq!(client.set_panel_mode(mode).unwrap(), mode);
        let key_frame = |edge| [0xf0, 0x47, 0, 0x20, 0x48, key, edge, 0xf7];
        assert_eq!(
            scp1_sysex_requests(&port.sent),
            [
                &key_frame(0),
                &key_frame(1),
                MODE_REQUEST,
                PAGE_REQUEST,
                PLAYBACK_REQUEST,
            ]
        );
    }
}

#[test]
fn scp1_sample_key_uses_press_and_release_and_confirms_sample_mode_only() {
    let mut fixture = metadata_fixture();
    panel_key_controls(&mut fixture);
    fixture.metadata(&mode_reply(4), MODE_REQUEST.len() as u16);
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
    assert_eq!(
        client.set_panel_mode(PanelMode::Sample).unwrap(),
        PanelMode::Sample
    );
    let key_frame = |edge| [0xf0, 0x47, 0, 0x20, 0x48, 8, edge, 0xf7];
    assert_eq!(
        scp1_sysex_requests(&port.sent),
        [&key_frame(0), &key_frame(1), MODE_REQUEST]
    );
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn scp1_sample_key_rejects_unconfirmed_readback() {
    let mut fixture = metadata_fixture();
    panel_key_controls(&mut fixture);
    fixture.metadata(&mode_reply(0), MODE_REQUEST.len() as u16);
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
    let err = client.set_panel_mode(PanelMode::Sample).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("panel key Sample"));
    assert_eq!(
        client.panel_mode().unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    let key_frame = |edge| [0xf0, 0x47, 0, 0x20, 0x48, 8, edge, 0xf7];
    assert_eq!(
        scp1_sysex_requests(&port.sent),
        [&key_frame(0), &key_frame(1), MODE_REQUEST]
    );
}

#[test]
fn scp1_mode_key_rejects_unsupported_target_and_sends_effects_key_without_source_check() {
    let mut fixture = metadata_fixture();
    panel_key_controls(&mut fixture);
    fixture.metadata(&mode_reply(6), 13);
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
    assert_eq!(
        client
            .set_panel_mode(PanelMode::MultiEdit)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        client.set_panel_mode(PanelMode::Effects).unwrap(),
        PanelMode::Effects
    );
    assert_eq!(
        scp1_sysex_requests(&port.sent),
        [
            b"\xf0\x47\0\x20\x48\x0c\0\xf7",
            b"\xf0\x47\0\x20\x48\x0c\x01\xf7",
            MODE_REQUEST
        ]
    );
}

#[test]
fn scp1_mode_key_stops_on_unconfirmed_release() {
    let mut fixture = metadata_fixture();
    fixture.control(&[], 0);
    fixture.control(&[0; 3], 0);
    fixture.control(&[], 8); // Press succeeds; release reply is missing.
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
    let err = client.set_panel_mode(PanelMode::Single).unwrap_err();
    assert!(err.to_string().contains("release is unconfirmed"));
    assert_eq!(
        client.panel_state().unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    assert_eq!(
        scp1_sysex_requests(&port.sent),
        [
            b"\xf0\x47\0\x20\x48\0\0\xf7",
            b"\xf0\x47\0\x20\x48\0\x01\xf7",
        ]
    );
}

#[test]
fn scp1_mode_key_does_not_fall_back_or_retry_after_playback_mismatch() {
    let mut fixture = metadata_fixture();
    panel_key_controls(&mut fixture);
    fixture.metadata(&mode_reply(2), 13);
    fixture.metadata(&xl_page_reply(2, 0), 13);
    fixture.metadata(&register_reply(75, 0), 13);
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
    let err = client.set_panel_mode(PanelMode::Multi).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("playback readback mismatch"));
    assert_eq!(
        client.set_panel_mode(PanelMode::Multi).unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    assert_eq!(
        scp1_sysex_requests(&port.sent),
        [
            b"\xf0\x47\0\x20\x48\x04\0\xf7",
            b"\xf0\x47\0\x20\x48\x04\x01\xf7",
            MODE_REQUEST,
            PAGE_REQUEST,
            PLAYBACK_REQUEST,
        ]
    );
}

#[test]
fn scp1_audition_playback_mode_matches_mode_key_readbacks_and_only_accepts_single_multi() {
    for (target, mode, key) in [(2, PanelMode::Multi, 4), (0, PanelMode::Single, 0)] {
        let mut fixture = metadata_fixture();
        panel_key_controls(&mut fixture);
        fixture.metadata(&mode_reply(target), 13);
        fixture.metadata(&xl_page_reply(target, 0), 13);
        fixture.metadata(&register_reply(75, target / 2), 13);
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
        assert_eq!(client.set_audition_playback_mode(mode).unwrap(), mode);
        let key_frame = |edge| [0xf0, 0x47, 0, 0x20, 0x48, key, edge, 0xf7];
        assert_eq!(
            scp1_sysex_requests(&port.sent),
            [
                &key_frame(0),
                &key_frame(1),
                MODE_REQUEST,
                PAGE_REQUEST,
                PLAYBACK_REQUEST,
            ]
        );
    }
    for mode in [PanelMode::Sample, PanelMode::Effects, PanelMode::MultiEdit] {
        let mut fixture = metadata_fixture();
        let mut port = Port::new(fixture.reply);
        let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
        assert_eq!(
            client
                .set_audition_playback_mode(mode)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(scp1_sysex_requests(&port.sent).is_empty());
    }
}

#[test]
fn scp1_audition_playback_mode_does_not_fall_back_or_retry_after_playback_mismatch() {
    let mut fixture = metadata_fixture();
    panel_key_controls(&mut fixture);
    fixture.metadata(&mode_reply(2), 13);
    fixture.metadata(&xl_page_reply(2, 0), 13);
    fixture.metadata(&register_reply(75, 0), 13);
    let mut port = Port::new(fixture.reply);
    let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
    let err = client.set_audition_playback_mode(PanelMode::Multi).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("playback readback mismatch"));
    assert_eq!(
        client.panel_state().unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    assert_eq!(
        scp1_sysex_requests(&port.sent),
        [
            b"\xf0\x47\0\x20\x48\x04\0\xf7",
            b"\xf0\x47\0\x20\x48\x04\x01\xf7",
            MODE_REQUEST,
            PAGE_REQUEST,
            PLAYBACK_REQUEST,
        ]
    );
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
        raw[19] = 3;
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
        "A",
        "D         -R",
        "C",
        "D         -L",
        "M         -L",
        "M         -R",
        "Q         -L",
        "Q         -L",
        "Q         -R",
        "X         -L",
    ]);
    let headers = [
        header(3, "D         -L", 0x03, 0x9048),
        header(1, "D         -R", 0x03, 0x9054),
        header(4, "M         -L", 0x83, 0xffff),
        header(5, "M         -R", 0x83, 0xffff),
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
        single(4, "M         -L"),
        single(5, "M         -R"),
        single(6, "Q         -L"),
        single(7, "Q         -L"),
        single(8, "Q         -R"),
        single(9, "X         -L"),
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
    fixture.reply.truncate(32); // Only the initial CP32 probe is used.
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
        &list(&["D         -L", "D         -R"]),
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
            fixture.reply.rotate_left(32);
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
    fixture.reply.rotate_left(32); // Session negotiates CAP1 before CP32.
    fixture.preflight(true);
    fixture.preflight(true);
    fixture.start_write(b"\xf0\x47\0\x16\x48\0\xf7");
    fixture.control(&[], 2);
    fixture.control(&[], 0);
    let names = sample_messages::list(&["A"]);
    fixture.metadata(&names, 6);
    fixture.verified_header(1);
    fixture.readback(&pcm);
    fixture.metadata(&names, 6);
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
fn scp1_mono_append_verifies_and_returns_the_middle_list_index() {
    use sample_messages::{header, list};

    let pcm = [1, 2];
    let before = list(&["A", "C"]);
    let after = list(&["A", "B", "C"]);
    for prepared in [false, true] {
        let mut fixture = AppendFixture::new(31);
        if prepared {
            fixture.reply.rotate_left(32);
        }
        for _ in 0..=usize::from(prepared) {
            fixture.metadata(&before, 6);
            fixture.metadata(&header(0, "A", 3, 0xffff), 8);
            fixture.metadata(&header(1, "C", 3, 0xffff), 8);
            fixture.metadata(NO_SAMPLE, 8);
            fixture.metadata(SAMPLE_STATUS, 6);
            fixture.metadata(&before, 6);
        }
        fixture.start_write(b"\xf0\x47\0\x16\x48\0\xf7");
        fixture.control(&[], 2);
        fixture.control(&[], 0);
        fixture.metadata(&after, 6);
        fixture.metadata(&header(1, "B", 3, 0xffff), 8);
        fixture.readback(&pcm);
        fixture.metadata(&after, 6);

        let mut port = Port::new(fixture.reply);
        let slot = if prepared {
            let mut client = Scp1Client::connect_session(&mut port, 6).unwrap();
            let plan = client.prepare_append().unwrap();
            assert_eq!(plan.slot(), 2);
            client
                .append_prepared(&plan, "B", 22050, &pcm, |_| Continue(()))
                .unwrap()
                .slot
        } else {
            Scp1Client::connect(&mut port, 6)
                .unwrap()
                .append_sample("B", 22050, &pcm)
                .unwrap()
        };
        assert_eq!(slot, 1);
        let requests: Vec<_> = scp1_sysex_requests(&port.sent)
            .into_iter()
            .filter(|request| request.starts_with(b"\xf0\x47\0"))
            .collect();
        let write = requests
            .iter()
            .position(|request| request[3] == 0x0b)
            .unwrap();
        let post_write = &requests[write..];
        assert_eq!(
            post_write
                .iter()
                .map(|request| request[3])
                .collect::<Vec<_>>(),
            [0x0b, 4, 0x0a, 0x0c, 4]
        );
        assert_eq!(&post_write[0][5..7], &[2, 0]);
        assert_eq!(&post_write[2][5..7], &[1, 0]);
        assert_eq!(&post_write[3][5..7], &[1, 0]);
        assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
    }
}

#[test]
fn stereo_append_accepts_left_in_a_reused_position_and_right_at_the_end() {
    use sample_messages::{header, list};

    let mut fixture = AppendFixture::new(31);
    fixture.reply.rotate_left(32);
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
    assert_eq!(port.sent.len(), 32); // CP64 (negative) and CP32 probes only.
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
        fixture.reply.rotate_left(32);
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
            raw[19] = 3;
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
                    "replaced" => "got 1 entries and new sample at slots [0]",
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
        fixture.reply.rotate_left(32);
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
        scp_reply(*b"CP64", 255, 255, 0, 0, 0),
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
    assert_eq!(&commands[8], &(64, vec![0x0e, 0, 0, 0x40, 0, 128], vec![]));
    assert_eq!(&commands[9], &(65, vec![0x0e, 0, 0, 0, 2, 128], vec![]));
}

#[test]
fn scp1_timeout_or_failed_bulk_exit_never_returns_pcm() {
    for timeout in [false, true] {
        let mut reply = [
            scp_reply(*b"CP64", 255, 255, 0, 0, 0),
            scp_reply(*b"CP32", 255, 255, 64, 0, 0),
        ]
        .concat();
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
        assert_eq!(sent_commands(&port.sent).len(), 8);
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
                fixture.metadata(&sample_messages::list(&["A"]), 6);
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
        let names = sample_messages::list(&["A"]);
        fixture.metadata(&names, 6);
        fixture.verified_header(262145);
        let mut readback = pcm.clone();
        if corrupt_tail {
            *readback.last_mut().unwrap() ^= 1;
        }
        fixture.readback(&readback);
        if !corrupt_tail {
            fixture.metadata(&names, 6);
        }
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
        assert_eq!(commands.len(), if duplicate { 9 } else { 15 });
        assert!(!commands
            .iter()
            .any(|(_, cdb, data)| cdb == &[9, 0, 1, 1, 0, 0]
                || data.starts_with(b"\xf0\x47\0\x0b\x48")));
    }
}

#[test]
fn scp1_reads_two_32k_cdbs_and_a_short_window_with_frame_offsets() {
    let mut reply = [
        scp_reply(*b"CP64", 255, 255, 0, 0, 0),
        scp_reply(*b"CP32", 255, 255, 64, 0, 0),
    ]
    .concat();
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
    let mut client = Scp1Client::connect_with_config(
        &mut port,
        6,
        Scp1Config {
            pcm_read_window: PcmReadWindow::KiB64,
            ..Scp1Config::default()
        },
    )
    .unwrap();
    assert_eq!(client.download_pcm(3, 129, 32769).unwrap(), pcm);
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
    assert_eq!(port.sent.len(), 32 + 13 * 22 + 36);
    assert_eq!(&port.sent[4..8], b"CP64");
    assert_eq!(&port.sent[20..24], b"CP32");
    let first_sysex = 32 + 3 * 22;
    let second_sysex = 32 + 10 * 22 + 18;
    assert_eq!(
        &port.sent[first_sysex..first_sysex + 18],
        &[0xf0, 0x47, 0, 0x0c, 0x48, 3, 0, 1, 1, 0, 0, 0, 0, 2, 0, 1, 0, 0xf7]
    );
    assert_eq!(
        &port.sent[second_sysex..second_sysex + 18],
        &[0xf0, 0x47, 0, 0x0c, 0x48, 3, 0, 1, 1, 2, 0, 1, 0, 0, 0, 1, 0, 0xf7]
    );
    let first_read = 32 + 4 * 22 + 18;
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
    reply.extend(scp_reply(*b"CP64", 255, 255, 0, 0, 0));
    reply.extend(scp_reply(*b"CP32", 255, 255, 64, 0, 0));
    let mut port = Port::new(reply);
    port.read_limit = 1;
    assert!(Scp1Client::connect_hybrid(&mut port, 6).is_ok());
    assert_eq!(&port.sent[..18], b"SCP1BEGIN\nSCP1CP64");
    assert_eq!(port.writes[1].1, 10);

    let mut port = Port::new(b"ERR transfer-active\n".to_vec());
    assert!(Scp1Client::connect_hybrid(&mut port, 6).is_err());
    assert_eq!(port.sent, b"SCP1BEGIN\n");
}

#[test]
fn scp1_capability_fallback_is_only_for_a_valid_negative_probe() {
    let mut reply = scp_reply(*b"CP64", 255, 255, 0, 0, 0);
    reply.extend(scp_reply(*b"CP32", 255, 255, 0, 0, 0));
    reply.extend(scp_reply(*b"CPI1", 255, 255, 64, 0, 0));
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    assert_eq!(
        client.download_pcm(0, 0xffffff, 1).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(port.sent.len(), 48);
    assert_eq!(&port.sent[36..40], b"CPI1");

    let mut port = Port::new(scp_reply(*b"WRNG", 255, 255, 0, 0, 0));
    assert!(Scp1Client::connect(&mut port, 6).is_err());
    assert_eq!(port.sent.len(), 16);
    let mut port = Port::new(
        [
            scp_reply(*b"CP64", 255, 255, 0, 0, 0),
            scp_reply(*b"CP32", 255, 255, 0, 0, 0),
            scp_reply(*b"CPI1", 255, 255, 0, 0, 0),
        ]
        .concat(),
    );
    assert!(
        matches!(Scp1Client::connect(&mut port, 6), Err(err) if err.kind() == io::ErrorKind::Unsupported)
    );
    assert_eq!(port.sent.len(), 48);
}

#[test]
fn scp1_invalid_chunks_and_terminal_failures_do_not_retry_or_return_pcm() {
    for failure in 0..6 {
        let mut reply = [
            scp_reply(*b"CP64", 255, 255, 0, 0, 0),
            scp_reply(*b"CP32", 255, 255, 64, 0, 0),
        ]
        .concat();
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
        assert_eq!(port.sent.len(), 32 + 5 * 22 + 18);
    }
}

#[test]
fn scp1_wrong_advertised_length_leaves_bulk_without_reading_pcm() {
    let mut reply = [
        scp_reply(*b"CP64", 255, 255, 0, 0, 0),
        scp_reply(*b"CP32", 255, 255, 64, 0, 0),
    ]
    .concat();
    scp_window(&mut reply, 0, 16);
    reply.extend(scp_reply(4u32.to_le_bytes(), 0, 0, 0, 0, 0));
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    assert!(client
        .download_pcm(0, 0, 2)
        .unwrap_err()
        .to_string()
        .contains("advertised 16"));
    assert_eq!(port.sent.len(), 32 + 5 * 22 + 18);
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

mod split_sample_support {
    use super::*;

    pub(super) const INTRO: &[u8] = b"AKAI-INFO-1\n";
    pub(super) const CAPS: &[u8] = b"SCP1WRITE-1\nAKAI-BULK-STREAM-TIMED-1\n";
    pub(super) const INQUIRY_S3200XL: &[u8] =
        &[0xc7, 0x00, 0x00, 0x00, 0x06, 0x01, 0x48, 0x10, 0x32, 0x0c, 0x00];
    pub(super) const INQUIRY_CD3000XL_LEGACY: &[u8] =
        &[0xc7, 0x00, 0x00, 0x00, 0x06, 0x01, 0x48, 0x10, 0x34, 0x0d, 0x00];
    pub(super) const INQUIRY_CD3000XL_STANDARD: &[u8] =
        b"\x03\x00\x01\x01\x20\x00\x00\x00AKAI EMICD3000XL SAMPLER2.00";

    fn septets(value: u32) -> [u8; 4] {
        [
            (value & 0x7f) as u8,
            ((value >> 7) & 0x7f) as u8,
            ((value >> 14) & 0x7f) as u8,
            ((value >> 21) & 0x7f) as u8,
        ]
    }

    pub(super) fn status(free_words: u32) -> Vec<u8> {
        let total_words = free_words + 16;
        let mut reply = b"\xf0\x47\x00\x01\x48".to_vec();
        reply.extend([0, 0, 10, 0, 9, 0]);
        reply.extend(septets(total_words));
        reply.extend(septets(free_words));
        reply.push(0);
        reply.push(0xf7);
        reply
    }

    pub(super) fn extend_metadata(reply: &mut Vec<u8>, message: &[u8]) {
        let mut line = String::from("OK ");
        for byte in message {
            write!(&mut line, "{byte:02x}").unwrap();
        }
        line.push('\n');
        reply.extend(line.bytes());
    }

    pub(super) fn extend_list(reply: &mut Vec<u8>, names: &[&str]) {
        extend_metadata(reply, &super::sample_messages::list(names));
    }

    pub(super) fn extend_header_reply(reply: &mut Vec<u8>, header: &[u8]) {
        extend_metadata(reply, header);
    }

    pub(super) fn extend_no_header(reply: &mut Vec<u8>) {
        extend_metadata(reply, super::NO_SAMPLE);
    }

    pub(super) fn extend_snapshot(
        reply: &mut Vec<u8>,
        names: &[&str],
        headers: &[Vec<u8>],
        status: &[u8],
    ) {
        assert_eq!(names.len(), headers.len());
        extend_list(reply, names);
        for header in headers {
            extend_header_reply(reply, header);
        }
        extend_no_header(reply);
        extend_metadata(reply, status);
        extend_list(reply, names);
    }

    pub(super) fn extend_snapshot_inquiry(
        reply: &mut Vec<u8>,
        names: &[&str],
        headers: &[Vec<u8>],
        status: &[u8],
        inquiry: &[u8],
    ) {
        assert_eq!(names.len(), headers.len());
        extend_list(reply, names);
        for header in headers {
            extend_header_reply(reply, header);
        }
        extend_metadata(reply, inquiry);
        extend_no_header(reply);
        extend_metadata(reply, status);
        extend_list(reply, names);
    }

    pub(super) fn extend_ready_and_block(reply: &mut Vec<u8>, pcm: &[u8]) {
        reply.extend(b"OK SCP1WRITE-1\n");
        reply.extend(scp_reply(
            1u32.to_le_bytes(),
            0,
            0,
            0,
            0,
            pcm.len() as u16,
        ));
    }

    pub(super) fn extend_readback(reply: &mut Vec<u8>, pcm: &[u8], micros: u32) {
        reply.extend(b"OK\n");
        reply.extend(pcm);
        reply.extend(format!("DONE PCM_US {micros}\n").bytes());
    }

    pub(super) fn extend_pcm_time(reply: &mut Vec<u8>, micros: u32) {
        reply.extend(format!("PCM_US {micros}\n").bytes());
    }

    pub(super) fn split_write_command(slot: u8, frames: u32, rate: u16, name: &str) -> String {
        let encoded = bluescsi_akai_client::sysex::encode_name(name).unwrap();
        let frame_bytes = frames.to_le_bytes();
        let rate_bytes = rate.to_le_bytes();
        let mut line = format!("SCP1WRITE {slot:02x}");
        for byte in frame_bytes[..3]
            .iter()
            .chain(rate_bytes.iter())
            .chain(encoded.iter())
        {
            write!(&mut line, "{byte:02x}").unwrap();
        }
        line.push('\n');
        line
    }

    pub(super) fn decoded_header(reply: &[u8], slot: u8) -> Vec<u8> {
        bluescsi_akai_client::sysex::sample_header(reply, slot).unwrap()
    }

    pub(super) fn stereo_until_right_pcm_time() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let h_a = super::sample_messages::header(0, "A", 3, 0xffff);
        let h_left = super::sample_messages::header(1, "DUP-L", 3, 0xffff);
        let h_right = super::sample_messages::header(1, "DUP-R", 3, 0xffff);
        let st = status(100);
        let left_pcm = [1u8, 2];
        let right_pcm = [3u8, 4];
        let mut reply = Vec::new();
        reply.extend(INTRO);
        reply.extend(CAPS);
        extend_snapshot(&mut reply, &["A"], &[h_a.clone()], &st);
        extend_no_header(&mut reply);
        extend_snapshot(&mut reply, &["A"], &[h_a.clone()], &st);
        extend_ready_and_block(&mut reply, &left_pcm);
        extend_list(&mut reply, &["A", "DUP-L"]);
        extend_header_reply(&mut reply, &h_left);
        extend_readback(&mut reply, &left_pcm, 1);
        extend_pcm_time(&mut reply, 2);
        reply.extend(CAPS);
        let after_left = [h_a, h_left.clone()];
        extend_snapshot(&mut reply, &["A", "DUP-L"], &after_left, &st);
        extend_snapshot(&mut reply, &["A", "DUP-L"], &after_left, &st);
        extend_ready_and_block(&mut reply, &right_pcm);
        extend_list(&mut reply, &["A", "DUP-R", "DUP-L"]);
        extend_header_reply(&mut reply, &h_right);
        extend_readback(&mut reply, &right_pcm, 3);
        extend_pcm_time(&mut reply, 4);
        (reply, h_left, h_right)
    }
}

#[test]
fn split_sample_mono_rejects_native_stereo_pair_before_write() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::SplitSamplePcm;

    let h0 = sample_messages::header(0, "PAIR-L", 0x83, 100);
    let h1 = sample_messages::header(1, "PAIR-R", 0x83, 100);
    let h2 = sample_messages::header(2, "MONO", 3, 0xffff);
    let st = status(100);
    let pcm = [1u8, 2];
    let mut reply = Vec::new();
    reply.extend(INTRO);
    reply.extend(CAPS);
    let headers = [h0, h1, h2];
    extend_snapshot(
        &mut reply,
        &["PAIR-L", "PAIR-R", "MONO"],
        &headers,
        &st,
    );

    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let err = client
        .append_split_sample(
            "NEW",
            22050,
            SplitSamplePcm::Mono(&pcm),
            |_| panic!("write started"),
        )
        .unwrap_err();
    assert!(!err.ram_may_have_changed);
    assert!(!err.cancelled);
    let message = err.to_string();
    assert!(message.contains("native stereo"), "{message}");
    assert!(message.contains("PAIR-L") && message.contains("slot 0"), "{message}");
    let sent = String::from_utf8_lossy(&port.sent);
    assert!(!sent.contains("SCP1WRITE "), "{sent}");
    assert!(sent.ends_with("LIST\nSDAT 0000\n"), "{sent}");
}

#[test]
fn split_sample_mono_rejects_stale_plan_after_deletion_and_refetches_tail_slot() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::{SplitSamplePcm, SplitSampleResult};

    let h_a = sample_messages::header(0, "A", 3, 0xffff);
    let h_b = sample_messages::header(1, "B", 3, 0xffff);
    let h_c = sample_messages::header(1, "C", 3, 0xffff);
    let st = status(100);
    let both = [h_a.clone(), h_b];
    let only_a = [h_a];

    let mut stale_reply = Vec::new();
    stale_reply.extend(INTRO);
    stale_reply.extend(CAPS);
    extend_snapshot(&mut stale_reply, &["A", "B"], &both, &st);
    extend_snapshot(&mut stale_reply, &["A"], &only_a, &st);
    let mut stale_port = Port::new(stale_reply);
    let mut stale_client = AkaiTextClient::connect(&mut stale_port).unwrap();
    let err = stale_client
        .append_split_sample(
            "C",
            22050,
            SplitSamplePcm::Mono(&[3, 4]),
            |_| Continue(()),
        )
        .unwrap_err();
    assert!(!err.ram_may_have_changed);
    assert!(!err.cancelled);
    assert!(err.error.to_string().contains("changed"), "{err}");
    drop(stale_client);
    assert!(!String::from_utf8_lossy(&stale_port.sent).contains("SCP1WRITE "));

    let pcm = [3u8, 4];
    let mut reply = Vec::new();
    reply.extend(INTRO);
    reply.extend(CAPS);
    extend_snapshot(&mut reply, &["A"], &only_a, &st);
    extend_snapshot(&mut reply, &["A"], &only_a, &st);
    extend_ready_and_block(&mut reply, &pcm);
    extend_list(&mut reply, &["A", "C"]);
    extend_header_reply(&mut reply, &h_c);
    extend_readback(&mut reply, &pcm, 1);
    extend_pcm_time(&mut reply, 2);
    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let result = client
        .append_split_sample("C", 22050, SplitSamplePcm::Mono(&pcm), |_| Continue(()))
        .unwrap();
    let SplitSampleResult::Mono(done) = result else {
        panic!("expected mono result");
    };
    assert_eq!(done.sample.slot, 1);
    assert_eq!(done.sample.header, decoded_header(&h_c, 1));
    let sent = String::from_utf8_lossy(&port.sent);
    assert_eq!(sent.matches("SCP1WRITE ").count(), 1);
    let expected = split_write_command(1, 1, 22050, "C");
    assert!(sent.contains(expected.as_str()), "{sent}");
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn split_sample_stereo_corrects_left_slot_after_right_insertion_in_the_middle() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::{SplitSamplePcm, SplitSampleResult};

    let (mut reply, h_left, h_right) = stereo_until_right_pcm_time();
    let h_left_final = sample_messages::header(2, "DUP-L", 3, 0xffff);
    extend_list(&mut reply, &["A", "DUP-R", "DUP-L"]);
    extend_header_reply(&mut reply, &h_left_final);

    let left_pcm = [1u8, 2];
    let right_pcm = [3u8, 4];
    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let result = client
        .append_split_sample(
            "DUP",
            22050,
            SplitSamplePcm::Stereo {
                left: &left_pcm,
                right: &right_pcm,
            },
            |_| Continue(()),
        )
        .unwrap();
    let SplitSampleResult::Stereo { left, right } = result else {
        panic!("expected stereo result");
    };
    assert_eq!(left.sample.slot, 2);
    assert_eq!(left.sample.header, decoded_header(&h_left, 1));
    assert_eq!(right.sample.slot, 1);
    assert_eq!(right.sample.header, decoded_header(&h_right, 1));
    assert_eq!(left.readback_pcm.as_micros(), 1);
    assert_eq!(left.upload_pcm.as_micros(), 2);
    assert_eq!(right.readback_pcm.as_micros(), 3);
    assert_eq!(right.upload_pcm.as_micros(), 4);
    let sent = String::from_utf8_lossy(&port.sent);
    assert_eq!(sent.matches("SCP1WRITE ").count(), 2);
    let left_command = split_write_command(1, 1, 22050, "DUP-L");
    let right_command = split_write_command(2, 1, 22050, "DUP-R");
    assert!(sent.contains(left_command.as_str()), "{sent}");
    assert!(sent.contains(right_command.as_str()), "{sent}");
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn split_sample_stereo_does_not_write_left_when_next_slot_is_occupied() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::SplitSamplePcm;

    let h_a = sample_messages::header(0, "A", 3, 0xffff);
    let occupied = sample_messages::header(2, "BLOCK", 3, 0xffff);
    let st = status(100);
    let mut reply = Vec::new();
    reply.extend(INTRO);
    reply.extend(CAPS);
    extend_snapshot(&mut reply, &["A"], &[h_a], &st);
    extend_header_reply(&mut reply, &occupied);
    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let left_pcm = [1u8, 2];
    let right_pcm = [3u8, 4];
    let err = client
        .append_split_sample(
            "DUP",
            22050,
            SplitSamplePcm::Stereo {
                left: &left_pcm,
                right: &right_pcm,
            },
            |_| Continue(()),
        )
        .unwrap_err();
    assert!(!err.ram_may_have_changed);
    assert!(!err.cancelled);
    let sent = String::from_utf8_lossy(&port.sent);
    assert!(sent.contains("SDAT 0002\n"), "{sent}");
    assert!(!sent.contains("SCP1WRITE "), "{sent}");
}

#[test]
fn split_sample_stereo_does_not_write_left_when_right_name_is_taken() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::SplitSamplePcm;

    let h_r = sample_messages::header(0, "DUP-R", 3, 0xffff);
    let st = status(100);
    let mut reply = Vec::new();
    reply.extend(INTRO);
    reply.extend(CAPS);
    extend_snapshot(&mut reply, &["DUP-R"], &[h_r], &st);
    extend_no_header(&mut reply);
    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let left_pcm = [1u8, 2];
    let right_pcm = [3u8, 4];
    let err = client
        .append_split_sample(
            "DUP",
            22050,
            SplitSamplePcm::Stereo {
                left: &left_pcm,
                right: &right_pcm,
            },
            |_| Continue(()),
        )
        .unwrap_err();
    assert!(!err.ram_may_have_changed);
    assert!(!err.cancelled);
    assert!(!String::from_utf8_lossy(&port.sent).contains("SCP1WRITE "));
}

#[test]
fn split_sample_stereo_does_not_write_left_when_right_pcm_is_insufficient() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::SplitSamplePcm;

    let st = status(100);
    let two_frame_left = [1u8, 2, 3, 4];
    for (left_pcm, right_pcm) in [
        (&[1u8, 2][..], &[][..]),
        (&[1u8, 2][..], &[3][..]),
        (&[1u8, 2][..], &[3, 4, 5, 6][..]),
        (&two_frame_left[..], &[5u8, 6][..]),
    ] {
        let mut reply = Vec::new();
        reply.extend(INTRO);
        reply.extend(CAPS);
        extend_snapshot(&mut reply, &[], &[], &st);
        extend_no_header(&mut reply);
        let mut port = Port::new(reply);
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        let err = client
            .append_split_sample(
                "DUP",
                22050,
                SplitSamplePcm::Stereo {
                    left: left_pcm,
                    right: right_pcm,
                },
                |_| Continue(()),
            )
            .unwrap_err();
        assert!(!err.ram_may_have_changed);
        assert!(!err.cancelled);
        assert!(!String::from_utf8_lossy(&port.sent).contains("SCP1WRITE "));
    }
}

#[test]
fn split_sample_stereo_does_not_write_left_when_both_channels_exceed_capacity() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::SplitSamplePcm;

    // 1 + 1 frames plus 8 reserved frames per channel need 18 free words.
    let st = status(17);
    let left_pcm = [1u8, 2];
    let right_pcm = [3u8, 4];
    let mut reply = Vec::new();
    reply.extend(INTRO);
    reply.extend(CAPS);
    extend_snapshot(&mut reply, &[], &[], &st);
    extend_no_header(&mut reply);
    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let err = client
        .append_split_sample(
            "DUP",
            22050,
            SplitSamplePcm::Stereo {
                left: &left_pcm,
                right: &right_pcm,
            },
            |_| Continue(()),
        )
        .unwrap_err();
    assert!(!err.ram_may_have_changed);
    assert!(!err.cancelled);
    assert!(
        err.error
            .to_string()
            .contains("insufficient sampler RAM for stereo append"),
        "{err}"
    );
    let sent = String::from_utf8_lossy(&port.sent);
    assert!(!sent.contains("SCP1WRITE "), "{sent}");
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn split_sample_stereo_stops_with_ram_changed_after_list_change_following_left() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::SplitSamplePcm;

    let h_a = sample_messages::header(0, "A", 3, 0xffff);
    let h_l_at1 = sample_messages::header(1, "DUP-L", 3, 0xffff);
    let h_l_at0 = sample_messages::header(0, "DUP-L", 3, 0xffff);
    let st = status(100);
    let left_pcm = [1u8, 2];
    let right_pcm = [3u8, 4];
    let mut reply = Vec::new();
    reply.extend(INTRO);
    reply.extend(CAPS);
    extend_snapshot(&mut reply, &["A"], &[h_a.clone()], &st);
    extend_no_header(&mut reply);
    extend_snapshot(&mut reply, &["A"], &[h_a], &st);
    extend_ready_and_block(&mut reply, &left_pcm);
    extend_list(&mut reply, &["A", "DUP-L"]);
    extend_header_reply(&mut reply, &h_l_at1);
    extend_readback(&mut reply, &left_pcm, 1);
    extend_pcm_time(&mut reply, 2);
    reply.extend(CAPS);
    extend_snapshot(&mut reply, &["DUP-L"], &[h_l_at0], &st);

    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let err = client
        .append_split_sample(
            "DUP",
            22050,
            SplitSamplePcm::Stereo {
                left: &left_pcm,
                right: &right_pcm,
            },
            |_| Continue(()),
        )
        .unwrap_err();
    assert!(err.ram_may_have_changed);
    assert!(!err.cancelled);
    let message = err.to_string().to_ascii_lowercase();
    assert!(
        message.contains("list") || message.contains("changed"),
        "{message}"
    );
    let sent = String::from_utf8_lossy(&port.sent);
    assert_eq!(sent.matches("SCP1WRITE ").count(), 1);
    let left_command = split_write_command(1, 1, 22050, "DUP-L");
    assert!(sent.contains(left_command.as_str()), "{sent}");
    let right_command = split_write_command(2, 1, 22050, "DUP-R");
    assert!(!sent.contains(right_command.as_str()), "{sent}");
}

#[test]
fn split_sample_stereo_rejects_final_list_or_left_header_change_with_ram_changed() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::SplitSamplePcm;

    for scenario in ["final list", "left header"] {
        let (mut reply, _, _) = stereo_until_right_pcm_time();
        let h_left_final = sample_messages::header(2, "DUP-L", 3, 0xffff);
        if scenario == "final list" {
            extend_list(&mut reply, &["A", "DUP-R", "DUP-L", "EXTRA"]);
            extend_header_reply(&mut reply, &h_left_final);
        } else {
            extend_list(&mut reply, &["A", "DUP-R", "DUP-L"]);
            let changed = sample_messages::header(2, "DUP-L", 3, 0x1234);
            extend_header_reply(&mut reply, &changed);
        }
        let left_pcm = [1u8, 2];
        let right_pcm = [3u8, 4];
        let mut port = Port::new(reply);
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        let err = client
            .append_split_sample(
                "DUP",
                22050,
                SplitSamplePcm::Stereo {
                    left: &left_pcm,
                    right: &right_pcm,
                },
                |_| Continue(()),
            )
            .unwrap_err();
        assert!(err.ram_may_have_changed, "{scenario}");
        assert!(!err.cancelled, "{scenario}");
        let message = err.to_string().to_ascii_lowercase();
        assert!(
            message.contains("list")
                || message.contains("changed")
                || message.contains("header")
                || message.contains("left"),
            "{scenario}: {message}"
        );
        let sent = String::from_utf8_lossy(&port.sent);
        assert_eq!(sent.matches("SCP1WRITE ").count(), 2, "{scenario}");
        if scenario == "left header" {
            assert!(
                sent.ends_with("LIST\nSDAT 0002\n"),
                "{scenario}: {sent}"
            );
        }
    }
}

#[test]
fn split_rejects_resident_stereo_and_valid_sspair_on_all_entry_paths() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::SplitSamplePcm;

    let st = status(100);
    let mono_pcm = [1u8, 2];
    let left = [1u8, 2];
    let right = [3u8, 4];
    for (tag, partner) in [(0x83, 0xffff), (3, 0x1234)] {
        let header = sample_messages::header(0, "PAIR", tag, partner);
        let build_reply = || {
            let mut reply = Vec::new();
            reply.extend(INTRO);
            reply.extend(CAPS);
            extend_snapshot(&mut reply, &["PAIR"], &[header.clone()], &st);
            reply
        };
        for mono in [false, true] {
            let mut port = Port::new(build_reply());
            let mut client = AkaiTextClient::connect(&mut port).unwrap();
            let error = if mono {
                client.prepare_split_mono_append().unwrap_err()
            } else {
                client.prepare_split_append().unwrap_err()
            };
            assert!(error.to_string().contains("native stereo"), "{error}");
            assert!(error.to_string().contains("PAIR"), "{error}");
            assert!(!String::from_utf8_lossy(&port.sent).contains("SCP1WRITE "));
        }
        for pcm in [
            SplitSamplePcm::Mono(&mono_pcm),
            SplitSamplePcm::Stereo {
                left: &left,
                right: &right,
            },
        ] {
            let mut port = Port::new(build_reply());
            let mut client = AkaiTextClient::connect(&mut port).unwrap();
            let error = client
                .append_split_sample("NEW", 22050, pcm, |_| panic!("write started"))
                .unwrap_err();
            assert!(!error.ram_may_have_changed);
            assert!(!error.cancelled);
            assert!(error.to_string().contains("native stereo"), "{error}");
            assert!(!String::from_utf8_lossy(&port.sent).contains("SCP1WRITE "));
        }
    }
}

#[test]
fn split_prepared_right_and_fast_reject_native_tag_before_write() {
    use crate::split_sample_support::*;

    let st = status(100);
    let mono = sample_messages::header(0, "A-L", 3, 0xffff);
    let pcm = [1u8, 2];
    for (tag, partner) in [(0x83, 0xffff), (3, 0x1234)] {
        let native = sample_messages::header(0, "A-L", tag, partner);
        let build_reply = || {
            let mut reply = Vec::new();
            reply.extend(INTRO);
            reply.extend(CAPS);
            extend_snapshot(&mut reply, &["A-L"], &[mono.clone()], &st);
            extend_list(&mut reply, &["A-L"]);
            extend_header_reply(&mut reply, &native);
            reply
        };
        for fast in [false, true] {
            let mut port = Port::new(build_reply());
            let mut client = AkaiTextClient::connect(&mut port).unwrap();
            let plan = client.prepare_split_mono_append().unwrap();
            let error = if fast {
                client.append_split_prepared_fast(
                    &plan,
                    "NEW",
                    22050,
                    &pcm,
                    |_| panic!("write started"),
                )
            } else {
                client.append_split_prepared(&plan, "NEW", 22050, &pcm, |_| {
                    panic!("write started")
                })
            }
            .unwrap_err();
            assert!(!error.ram_may_have_changed);
            assert!(error.to_string().contains("native stereo"), "{error}");
            assert!(!String::from_utf8_lossy(&port.sent).contains("SCP1WRITE "));

            let mut port = Port::new(build_reply());
            let mut client = AkaiTextClient::connect(&mut port).unwrap();
            let plan = client.prepare_split_mono_append().unwrap();
            let error = if fast {
                client.append_split_right_channel_fast(
                    &plan,
                    "A-R",
                    22050,
                    &pcm,
                    |_| panic!("write started"),
                )
            } else {
                client.append_split_right_channel(&plan, "A-R", 22050, &pcm, |_| {
                    panic!("write started")
                })
            }
            .unwrap_err();
            assert!(!error.ram_may_have_changed);
            assert!(error.to_string().contains("native stereo"), "{error}");
            assert!(!String::from_utf8_lossy(&port.sent).contains("SCP1WRITE "));
        }
    }
}

#[test]
fn split_batch_fresh_scan_rejects_same_name_retag_before_second_write() {
    use crate::split_sample_support::*;

    let st = status(1000);
    let mono = sample_messages::header(0, "SINE", 3, 0xffff);
    let pcm = [1u8, 2];
    for (tag, partner) in [(0x83, 0xffff), (3, 0x1234)] {
        let tagged = sample_messages::header(0, "SINE", tag, partner);
        let mut reply = Vec::new();
        reply.extend(INTRO);
        reply.extend(CAPS);
        extend_snapshot(&mut reply, &[], &[], &st);
        extend_snapshot(&mut reply, &[], &[], &st);
        extend_ready_and_block(&mut reply, &pcm);
        extend_list(&mut reply, &["SINE"]);
        extend_header_reply(&mut reply, &mono);
        extend_pcm_time(&mut reply, 1);
        extend_list(&mut reply, &["SINE"]);
        extend_header_reply(&mut reply, &tagged);

        let mut port = Port::new(reply);
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        let mut plan = client.prepare_split_mono_append().unwrap();
        client
            .append_split_batch_fast(&mut plan, "SINE", 22050, &pcm, |_| Continue(()))
            .unwrap();
        let error = client
            .append_split_batch_fast(&mut plan, "NEXT", 22050, &pcm, |_| {
                panic!("second write started")
            })
            .unwrap_err();
        assert!(!error.ram_may_have_changed);
        assert!(error.to_string().contains("native stereo"), "{error}");
        assert!(error.to_string().contains("SINE"), "{error}");
        let sent = String::from_utf8_lossy(&port.sent);
        assert_eq!(sent.matches("SCP1WRITE ").count(), 1, "{sent}");
    }
}

#[test]
fn xl_stereo_corrects_padded_left_slot_after_right_insertion_in_the_middle() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::{SplitSamplePcm, SplitSampleResult};

    let h_a = sample_messages::header(0, "A", 3, 0xffff);
    let left_name = "DUP       -L";
    let right_name = "DUP       -R";
    let h_left = sample_messages::header(1, left_name, 3, 0xffff);
    let h_right = sample_messages::header(1, right_name, 3, 0x9054);
    let h_left_final = sample_messages::header(2, left_name, 3, 0x9048);
    let st = status(100);
    let left_pcm = [1u8, 2];
    let right_pcm = [3u8, 4];
    for fast in [false, true] {
        let mut reply = Vec::new();
        reply.extend(INTRO);
        reply.extend(CAPS);
        extend_snapshot(&mut reply, &["A"], &[h_a.clone()], &st);
        extend_no_header(&mut reply);
        extend_snapshot(&mut reply, &["A"], &[h_a.clone()], &st);
        extend_ready_and_block(&mut reply, &left_pcm);
        extend_list(&mut reply, &["A", left_name]);
        extend_header_reply(&mut reply, &h_left);
        if !fast {
            extend_readback(&mut reply, &left_pcm, 1);
        }
        extend_pcm_time(&mut reply, 2);
        reply.extend(CAPS);
        let after_left = [h_a.clone(), h_left.clone()];
        extend_snapshot(&mut reply, &["A", left_name], &after_left, &st);
        extend_snapshot(&mut reply, &["A", left_name], &after_left, &st);
        extend_ready_and_block(&mut reply, &right_pcm);
        extend_list(&mut reply, &["A", right_name, left_name]);
        extend_header_reply(&mut reply, &h_right);
        if !fast {
            extend_readback(&mut reply, &right_pcm, 3);
        }
        extend_pcm_time(&mut reply, 4);
        extend_list(&mut reply, &["A", right_name, left_name]);
        extend_header_reply(&mut reply, &h_left_final);
        extend_header_reply(&mut reply, &h_a);
        extend_header_reply(&mut reply, &h_right);
        extend_header_reply(&mut reply, &h_left_final);

        let mut port = Port::new(reply);
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        let pcm = SplitSamplePcm::Stereo {
            left: &left_pcm,
            right: &right_pcm,
        };
        let result = if fast {
            client.append_xl_sample_fast("DUP", 22050, pcm, |_| Continue(()))
        } else {
            client.append_xl_sample("DUP", 22050, pcm, |_| Continue(()))
        }
        .unwrap();
        let SplitSampleResult::Stereo { left, right } = result else {
            panic!("expected stereo result");
        };
        assert_eq!(left.sample.slot, 2);
        assert_eq!(left.sample.header, decoded_header(&h_left_final, 2));
        assert_eq!(right.sample.slot, 1);
        assert_eq!(right.sample.header, decoded_header(&h_right, 1));
        assert_eq!(left.readback_pcm.as_micros(), if fast { 0 } else { 1 });
        assert_eq!(left.upload_pcm.as_micros(), 2);
        assert_eq!(right.readback_pcm.as_micros(), if fast { 0 } else { 3 });
        assert_eq!(right.upload_pcm.as_micros(), 4);
        let sent = String::from_utf8_lossy(&port.sent);
        assert_eq!(sent.matches("SCP1WRITE ").count(), 2);
        assert_eq!(sent.matches("BPSRTCAPS\n").count(), 2);
        assert_eq!(sent.matches("SCP1PCMTIME\n").count(), 2);
        assert_eq!(
            sent.matches("BPSRT ").count(),
            if fast { 0 } else { 2 },
            "{sent}"
        );
        let left_command = split_write_command(1, 1, 22050, left_name);
        let right_command = split_write_command(2, 1, 22050, right_name);
        assert!(sent.contains(left_command.as_str()), "{sent}");
        assert!(sent.contains(right_command.as_str()), "{sent}");
        assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
    }
}

#[test]
fn xl_append_rejects_unrelated_resident_0x83_before_any_write() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::SplitSamplePcm;

    let st = status(100);
    let names = ["A", "OTHER"];
    let headers = [
        sample_messages::header(0, "A", 3, 0xffff),
        sample_messages::header(1, "OTHER", 0x83, 0xffff),
    ];
    let pcm = [1u8, 2];
    for pcm in [
        SplitSamplePcm::Mono(&pcm),
        SplitSamplePcm::Stereo {
            left: &pcm,
            right: &pcm,
        },
    ] {
        let mut reply = Vec::new();
        reply.extend(INTRO);
        reply.extend(CAPS);
        extend_snapshot_inquiry(&mut reply, &names, &headers, &st, INQUIRY_S3200XL);
        let mut port = Port::new(reply);
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        let error = client
            .append_xl_sample("NEW", 22050, pcm, |_| panic!("write started"))
            .unwrap_err();
        assert!(!error.ram_may_have_changed);
        assert!(!error.cancelled);
        let message = error.to_string();
        assert!(message.contains("0x83"), "{message}");
        assert!(message.contains("OTHER") && message.contains("slot 1"), "{message}");
        assert!(message.contains("nothing written"), "{message}");
        let sent = String::from_utf8_lossy(&port.sent);
        assert!(sent.contains("INQUIRY\n"), "{sent}");
        assert_eq!(sent.matches("SCP1WRITE ").count(), 0, "{sent}");
        assert!(!sent.contains("SDEL"), "{sent}");
    }
}

#[test]
fn xl_stereo_right_preflight_rejects_resident_0x83_before_second_write() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::SplitSamplePcm;

    let h_a = sample_messages::header(0, "A", 3, 0xffff);
    let left_name = "NEW       -L";
    let h_left = sample_messages::header(1, left_name, 3, 0xffff);
    let h_a_tagged = sample_messages::header(0, "A", 0x83, 0xffff);
    let st = status(100);
    let left_pcm = [1u8, 2];
    let right_pcm = [3u8, 4];
    let mut reply = Vec::new();
    reply.extend(INTRO);
    reply.extend(CAPS);
    extend_snapshot(&mut reply, &["A"], &[h_a.clone()], &st);
    extend_no_header(&mut reply);
    extend_snapshot(&mut reply, &["A"], &[h_a], &st);
    extend_ready_and_block(&mut reply, &left_pcm);
    extend_list(&mut reply, &["A", left_name]);
    extend_header_reply(&mut reply, &h_left);
    extend_readback(&mut reply, &left_pcm, 1);
    extend_pcm_time(&mut reply, 2);
    reply.extend(CAPS);
    extend_snapshot_inquiry(
        &mut reply,
        &["A", left_name],
        &[h_a_tagged, h_left],
        &st,
        INQUIRY_S3200XL,
    );

    let mut port = Port::new(reply);
    let mut client = AkaiTextClient::connect(&mut port).unwrap();
    let error = client
        .append_xl_sample(
            "NEW",
            22050,
            SplitSamplePcm::Stereo {
                left: &left_pcm,
                right: &right_pcm,
            },
            |_| Continue(()),
        )
        .unwrap_err();
    assert!(error.ram_may_have_changed);
    assert!(!error.cancelled);
    let message = error.to_string();
    assert!(message.contains("0x83"), "{message}");
    assert!(message.contains("A") && message.contains("slot 0"), "{message}");
    assert!(message.contains("nothing written"), "{message}");
    let sent = String::from_utf8_lossy(&port.sent);
    assert!(sent.contains("INQUIRY\n"), "{sent}");
    assert_eq!(sent.matches("SCP1WRITE ").count(), 1, "{sent}");
}

#[test]
fn xl_cd3000xl_mixed_0x83_append_allows_guarded_write() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::{SplitSamplePcm, SplitSampleResult};

    let names = ["A", "OTHER"];
    let h_a = sample_messages::header(0, "A", 3, 0xffff);
    let h_other = sample_messages::header(1, "OTHER", 0x83, 0xffff);
    let h_new = sample_messages::header(2, "NEW", 3, 0xffff);
    let st = status(100);
    let pcm = [1u8, 2];
    for inquiry in [INQUIRY_CD3000XL_LEGACY, INQUIRY_CD3000XL_STANDARD] {
        for fast in [false, true] {
            let headers = [h_a.clone(), h_other.clone()];
            let mut reply = Vec::new();
            reply.extend(INTRO);
            reply.extend(CAPS);
            extend_snapshot_inquiry(&mut reply, &names, &headers, &st, inquiry);
            extend_snapshot_inquiry(&mut reply, &names, &headers, &st, inquiry);
            extend_ready_and_block(&mut reply, &pcm);
            extend_list(&mut reply, &["A", "OTHER", "NEW"]);
            extend_header_reply(&mut reply, &h_new);
            if !fast {
                extend_readback(&mut reply, &pcm, 1);
            }
            extend_list(&mut reply, &["A", "OTHER", "NEW"]);
            extend_header_reply(&mut reply, &h_other);
            extend_pcm_time(&mut reply, 2);

            let mut port = Port::new(reply);
            let mut client = AkaiTextClient::connect(&mut port).unwrap();
            let pcm = SplitSamplePcm::Mono(&pcm);
            let result = if fast {
                client.append_xl_sample_fast("NEW", 22050, pcm, |_| Continue(()))
            } else {
                client.append_xl_sample("NEW", 22050, pcm, |_| Continue(()))
            }
            .unwrap();
            let SplitSampleResult::Mono(done) = result else {
                panic!("expected mono result");
            };
            assert_eq!(done.sample.slot, 2);
            assert_eq!(done.sample.header, decoded_header(&h_new, 2));
            assert_eq!(done.readback_pcm.as_micros(), if fast { 0 } else { 1 });
            assert_eq!(done.upload_pcm.as_micros(), 2);
            let sent = String::from_utf8_lossy(&port.sent);
            assert_eq!(sent.matches("INQUIRY\n").count(), 2, "{sent}");
            assert_eq!(sent.matches("SCP1WRITE ").count(), 1, "{sent}");
            assert_eq!(sent.matches("BPSRTCAPS\n").count(), 1, "{sent}");
            assert_eq!(sent.matches("SCP1PCMTIME\n").count(), 1, "{sent}");
            assert_eq!(
                sent.matches("BPSRT ").count(),
                if fast { 0 } else { 1 },
                "{sent}"
            );
            assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
        }
    }
}

#[test]
fn xl_mono_append_reverifies_existing_padded_stereo_pair_after_write() {
    use crate::split_sample_support::*;
    use bluescsi_akai_client::{SplitSamplePcm, SplitSampleResult};

    let left_name = "PAIR      -L";
    let right_name = "PAIR      -R";
    let h_left = sample_messages::header(0, left_name, 3, 0x9054);
    let h_right = sample_messages::header(1, right_name, 3, 0x9048);
    let h_c = sample_messages::header(2, "C", 3, 0xffff);
    let st = status(100);
    let pcm = [3u8, 4];
    let existing_names = [left_name, right_name];
    let existing_headers = [h_left.clone(), h_right.clone()];
    for fast in [false, true] {
        let mut reply = Vec::new();
        reply.extend(INTRO);
        reply.extend(CAPS);
        extend_snapshot(&mut reply, &existing_names, &existing_headers, &st);
        extend_snapshot(&mut reply, &existing_names, &existing_headers, &st);
        extend_ready_and_block(&mut reply, &pcm);
        extend_list(&mut reply, &[left_name, right_name, "C"]);
        extend_header_reply(&mut reply, &h_c);
        if !fast {
            extend_readback(&mut reply, &pcm, 1);
        }
        extend_list(&mut reply, &[left_name, right_name, "C"]);
        extend_header_reply(&mut reply, &h_left);
        extend_header_reply(&mut reply, &h_right);
        extend_pcm_time(&mut reply, 2);

        let mut port = Port::new(reply);
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        let pcm = SplitSamplePcm::Mono(&pcm);
        let result = if fast {
            client.append_xl_sample_fast("C", 22050, pcm, |_| Continue(()))
        } else {
            client.append_xl_sample("C", 22050, pcm, |_| Continue(()))
        }
        .unwrap();
        let SplitSampleResult::Mono(done) = result else {
            panic!("expected mono result");
        };
        assert_eq!(done.sample.slot, 2);
        assert_eq!(done.sample.header, decoded_header(&h_c, 2));
        assert_eq!(done.readback_pcm.as_micros(), if fast { 0 } else { 1 });
        assert_eq!(done.upload_pcm.as_micros(), 2);
        let sent = String::from_utf8_lossy(&port.sent);
        assert_eq!(sent.matches("SCP1WRITE ").count(), 1);
        assert_eq!(sent.matches("BPSRTCAPS\n").count(), 1);
        assert_eq!(sent.matches("SCP1PCMTIME\n").count(), 1);
        assert_eq!(
            sent.matches("BPSRT ").count(),
            if fast { 0 } else { 1 },
            "{sent}"
        );
        let expected = split_write_command(2, 1, 22050, "C");
        assert!(sent.contains(expected.as_str()), "{sent}");
        assert!(
            sent.ends_with("LIST\nSDAT 0000\nSDAT 0001\nSCP1PCMTIME\n"),
            "{sent}"
        );
        assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
    }
}
