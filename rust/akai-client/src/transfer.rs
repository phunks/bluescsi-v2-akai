//! CDC Bulk/SDS transfers, upload naming and post-upload bandwidth verification.
//!
//! Callers own append-slot preflight and final inventory verification. These
//! helpers only format and send the upload commands and validate the replies.

use crate::{metadata::Exchange, Capability, MetadataRequest};
use std::{fmt::Write as _, time::Instant};

/// Acknowledged upload progress, in mono PCM frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BulkProgress {
    /// Acknowledged PCM frames.
    pub frames: usize,
    /// Total PCM frames to upload.
    pub total_frames: usize,
    /// Acknowledged protocol blocks or SDS packets.
    pub blocks: usize,
    /// Total protocol blocks or SDS packets.
    pub total_blocks: usize,
}

/// Quantize a normalized sample to signed 16-bit PCM.
pub fn pcm16(value: f32) -> i16 {
    (value * 32768.0).round() as i16
}

/// PCM frames in one SDS data packet.
pub const PACKET_FRAMES: usize = 40;
/// PCM frames in one Bulk upload block.
pub const BULK_FRAMES: usize = 2048;
/// Largest frame count encoded by the Bulk upload header (`MAX_SAMPLE_FRAMES`).
pub const BULK_MAX_FRAMES: usize = crate::MAX_SAMPLE_FRAMES as usize;

/// Choose the upload protocol advertised by BlueSCSI.
///
/// Returns `(bulk, named_bulk, transport_limit, transport_reason)`. `named_bulk`
/// is true only for Bulk Upload 3 (`BHDR`/`BNHD`) and picks the filename-based
/// destination naming path instead of the legacy `VST BULK nnn` name.
pub fn probe_upload(
    exchange: &mut Exchange<'_>,
    rate: u32,
) -> Result<(bool, bool, usize, &'static str), String> {
    let caps = exchange(Capability::BulkUpload3.probe())?;
    let advertised = Capability::parse(&caps);
    let named_bulk = advertised == Some(Capability::BulkUpload3);
    let (bulk, transport_limit, transport_reason) = match advertised {
        Some(Capability::BulkUpload2 | Capability::BulkUpload3) => {
            (true, BULK_MAX_FRAMES, "Bulk SCSI frame limit")
        }
        Some(Capability::BulkUpload1) => (
            true,
            2 * rate as usize,
            "Legacy BlueSCSI firmware limit (2 seconds)",
        ),
        _ if matches!(
            caps.as_slice(),
            b"ERR invalid-command" | b"ERR bulk-upload-disabled"
        ) =>
        {
            (false, 2 * rate as usize, "SDS transfer limit (2 seconds)")
        }
        _ => {
            return Err(format!(
                "Unexpected bulk capability reply: {}",
                String::from_utf8_lossy(&caps)
            ));
        }
    };
    if !bulk {
        let caps = exchange(Capability::Sds2.probe())?;
        if caps != Capability::Sds2.reply() && !(rate == 22_050 && caps == Capability::Sds1.reply())
        {
            return Err("Enable InitiatorAkaiBulkUpload or InitiatorAkaiSdsUpload on BlueSCSI to upload samples".into());
        }
    }
    Ok((bulk, named_bulk, transport_limit, transport_reason))
}

/// Send a complete SDS upload (`HDR` and `DAT` packets).
///
/// Returns the elapsed time until the `HDR` acknowledgement. `transfer` is the
/// Instant taken immediately before sending the first command.
pub fn send_sds(
    samples: &[f32],
    rate: u32,
    index: usize,
    exchange: &mut Exchange<'_>,
    transfer: Instant,
    mut publish: impl FnMut(BulkProgress),
) -> Result<std::time::Duration, String> {
    let frames = samples.len();
    if !matches!(rate, 22050 | 44100) || index > 255 || frames == 0 || frames > 2 * rate as usize {
        return Err("Invalid SDS transfer".into());
    }
    let total = frames.div_ceil(PACKET_FRAMES);
    let mut status = BulkProgress {
        frames: 0,
        total_frames: frames,
        blocks: 0,
        total_blocks: total,
    };
    publish(status);
    expect(
        exchange,
        &hex("HDR ", &dump_header(index, frames, rate)),
        b"ACK",
    )?;
    let first_reply = transfer.elapsed();

    for (i, chunk) in samples.chunks(PACKET_FRAMES).enumerate() {
        let expected: &[u8] = if i + 1 == total { b"DONE" } else { b"ACK" };
        expect(exchange, &hex("DAT ", &data_packet(i, chunk)), expected)
            .map_err(|error| format!("SDS packet {}/{total}: {error}", i + 1))?;
        status.frames += chunk.len();
        status.blocks += 1;
        publish(status);
    }
    Ok(first_reply)
}

/// Some BlueSCSI firmware writes full bandwidth even for half-rate PCM.
/// Correct only the verified, newly uploaded header, using an exact before
/// image so the firmware can refuse a change to a stale slot.
pub fn verify_upload_bandwidth(
    x: &mut Exchange<'_>,
    rate: u32,
    index: usize,
    before: Vec<u8>,
) -> Result<Vec<u8>, String> {
    if rate != 22_050 || before.get(1) == Some(&0) {
        return Ok(before);
    }
    let mut fix = || -> Result<Vec<u8>, String> {
        if !matches!(before.as_slice(), [3, 1, ..])
            || before.len() != 192
            || before[15] != 0x80
            || !matches!(&before[136..138], [0, 0] | [255, 255])
        {
            return Err("Expected an unlinked XL Sample header".into());
        }
        let slot = u8::try_from(index).map_err(|_| "Sample slot is out of range")?;
        let mut target = before.clone();
        target[1] = 0;
        let mut payload = vec![slot];
        payload.extend_from_slice(&before);
        payload.extend_from_slice(&target);
        crate::operations::cap(x, Capability::SampleEdit)?;
        let reply = sample_bytes(&x(&hex("XSET ", &payload))?, slot)?;
        let actual = sample_bytes(&x(&MetadataRequest::Sample(slot).cdc_command())?, slot)?;
        if reply != target || actual != target {
            return Err("Bandwidth edit did not match the expected header".into());
        }
        Ok(actual)
    };
    fix().map_err(|err| {
        format!("Write not verified: 22.05 kHz PCM was uploaded to sample #{index}, but bandwidth=0 could not be verified: {err}. Check InitiatorAkaiSampleEdit=true and inspect Akai RAM before retrying.")
    })
}

/// Send a complete Bulk upload (`BHDR`/`BNHD` and `BDAT` blocks).
///
/// `bulk_name` is only used for Bulk Upload 3 named headers. Returns the
/// elapsed time until the first block acknowledgement. `start` is the Instant
/// taken immediately before sending the first command.
pub fn send_bulk(
    samples: &[f32],
    rate: u32,
    index: usize,
    bulk_name: Option<&str>,
    exchange: &mut Exchange<'_>,
    start: Instant,
    mut publish: impl FnMut(BulkProgress),
) -> Result<std::time::Duration, String> {
    if !matches!(rate, 22050 | 44100)
        || index > 255
        || samples.is_empty()
        || samples.len() > BULK_MAX_FRAMES
    {
        return Err("Invalid Bulk transfer".into());
    }
    let mut first_reply = std::time::Duration::ZERO;
    let frames = samples.len();
    let total = frames.div_ceil(BULK_FRAMES);
    let mut status = BulkProgress {
        frames: 0,
        total_frames: frames,
        blocks: 0,
        total_blocks: total,
    };
    publish(status);
    for (i, chunk) in samples.chunks(BULK_FRAMES).enumerate() {
        let mut data = Vec::with_capacity(18 + 2 * chunk.len());
        let prefix = if i == 0 {
            data.push(index as u8);
            data.extend_from_slice(&(frames as u32).to_le_bytes()[..3]);
            data.extend_from_slice(&(rate as u16).to_le_bytes());
            if let Some(name) = bulk_name {
                data.extend(
                    crate::sysex::encode_name(&name.trim().to_ascii_uppercase())
                        .map_err(|e| e.to_string())?,
                );
                "BNHD "
            } else {
                "BHDR "
            }
        } else {
            "BDAT "
        };
        for &value in chunk {
            data.extend_from_slice(&pcm16(value).to_le_bytes());
        }
        let expected: &[u8] = if i + 1 == total { b"DONE" } else { b"ACK" };
        expect(exchange, &hex(prefix, &data), expected)
            .map_err(|error| format!("Bulk block {}/{total}: {error}", i + 1))?;
        if i == 0 {
            first_reply = start.elapsed();
        }
        status.frames += chunk.len();
        status.blocks += 1;
        publish(status);
    }
    Ok(first_reply)
}

fn dump_header(index: usize, frames: usize, rate: u32) -> [u8; 21] {
    let mut header = [
        0xf0, 0x7e, 0, 1, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x7f, 0xf7,
    ];
    for (range, value) in [
        (4..6, index as u32),
        (7..10, 1_000_000_000 / rate),
        (10..13, frames as u32),
    ] {
        for (i, dest) in header[range].iter_mut().enumerate() {
            *dest = ((value >> (7 * i)) & 127) as u8;
        }
    }
    header
}

fn data_packet(i: usize, chunk: &[f32]) -> [u8; 127] {
    let mut packet = [0; 127];
    packet[..5].copy_from_slice(&[0xf0, 0x7e, 0, 2, (i & 127) as u8]);
    for (i, dest) in packet[5..125].as_chunks_mut::<3>().0.iter_mut().enumerate() {
        let pcm = pcm16(chunk.get(i).copied().unwrap_or(0.0));
        let raw = (i32::from(pcm) + 32768) as u16;
        dest.copy_from_slice(&[
            (raw >> 9) as u8,
            ((raw >> 2) & 127) as u8,
            ((raw << 5) & 0x60) as u8,
        ]);
    }
    packet[125] = packet[1..125].iter().fold(0, |a, b| a ^ b);
    packet[126] = 0xf7;
    packet
}

/// Format a command prefix followed by lowercase hexadecimal bytes.
pub fn hex(prefix: &str, bytes: &[u8]) -> String {
    let mut result = String::with_capacity(prefix.len() + 2 * bytes.len());
    result.push_str(prefix);
    for b in bytes {
        write!(result, "{b:02x}").unwrap();
    }
    result
}

fn expect(exchange: &mut Exchange<'_>, command: &str, expected: &[u8]) -> Result<(), String> {
    let actual = exchange(command)?;
    if actual != expected {
        return Err(format!(
            "Unexpected {} reply: {}",
            &command[..3],
            String::from_utf8_lossy(&actual)
        ));
    }
    Ok(())
}

fn sample_bytes(reply: &[u8], slot: u8) -> Result<Vec<u8>, String> {
    crate::sysex::sample_header(reply, slot).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editing::{self, EditSample, HeaderTransport, SampleEdit};
    use crate::metadata::MetadataSource;
    use std::time::Duration;

    fn sysex(opcode: u8, data: &[u8]) -> Vec<u8> {
        [&[0xf0, 0x47, 0, opcode, 0x48][..], data, &[0xf7]].concat()
    }

    fn encoded_name(value: &str) -> Vec<u8> {
        format!("{value:12}")
            .bytes()
            .map(|b| crate::sysex::ALPHABET.iter().position(|&c| c == b).unwrap() as u8)
            .collect()
    }

    fn encoded_header(opcode: u8, prefix: &[u8], data: &[u8]) -> Vec<u8> {
        let body: Vec<_> = prefix
            .iter()
            .copied()
            .chain(crate::sysex::encode_nibbles(data))
            .collect();
        sysex(opcode, &body)
    }

    fn list(names: &[&str]) -> Vec<u8> {
        let mut data = vec![names.len() as u8, 0];
        data.extend(names.iter().flat_map(|name| encoded_name(name)));
        sysex(5, &data)
    }

    fn upload_header(frames: usize, rate: u16) -> Vec<u8> {
        let mut header = vec![0; 192];
        header[0] = 3;
        header[3..15].copy_from_slice(&encoded_name("SINE"));
        header[15] = 0x80;
        header[19] = 3;
        header[26..30].copy_from_slice(&(frames as u32).to_le_bytes());
        header[34..38].copy_from_slice(&((frames - 1) as u32).to_le_bytes());
        header[136..138].fill(0xff);
        header[138..140].copy_from_slice(&rate.to_le_bytes());
        header
    }

    #[test]
    fn sds_wire_format_matches_reference() {
        assert_eq!(
            hex("", &dump_header(4, 800, 22050)),
            "f07e00010400102762022006000000000000007ff7"
        );
        let packet = data_packet(129, &[-1.0, 0.0, 32767.0 / 32768.0]);
        assert_eq!(
            &packet[..17],
            &[0xf0, 0x7e, 0, 2, 1, 0, 0, 0, 64, 0, 0, 127, 127, 96, 64, 0, 0]
        );
        assert_eq!(packet[1..126].iter().fold(0, |a, b| a ^ b), 0);
    }

    #[test]
    fn probe_upload_selects_bulk_versions_and_sds_limits() {
        let check = |caps: &[u8], sds: Option<&[u8]>, rate| {
            let mut commands = 0;
            let result = probe_upload(
                &mut |command| {
                    commands += 1;
                    Ok(match command {
                        "BULKUPLOADCAPS" => caps.to_vec(),
                        "CAPS" => sds.unwrap().to_vec(),
                        _ => panic!("unexpected query: {command}"),
                    })
                },
                rate,
            );
            (result, commands)
        };
        assert_eq!(
            check(b"AKAI-BULK-UPLOAD-3", None, 44_100).0.unwrap(),
            (true, true, BULK_MAX_FRAMES, "Bulk SCSI frame limit")
        );
        assert_eq!(
            check(b"AKAI-BULK-UPLOAD-2", None, 44_100).0.unwrap(),
            (true, false, BULK_MAX_FRAMES, "Bulk SCSI frame limit")
        );
        assert_eq!(
            check(b"AKAI-BULK-UPLOAD-1", None, 22_050).0.unwrap(),
            (
                true,
                false,
                44_100,
                "Legacy BlueSCSI firmware limit (2 seconds)"
            )
        );
        assert_eq!(
            check(b"ERR invalid-command", Some(b"SDS-2"), 22_050)
                .0
                .unwrap(),
            (false, false, 44_100, "SDS transfer limit (2 seconds)")
        );
        assert_eq!(
            check(b"ERR bulk-upload-disabled", Some(b"SDS-1"), 22_050)
                .0
                .unwrap(),
            (false, false, 44_100, "SDS transfer limit (2 seconds)")
        );
        assert!(check(b"ERR bulk-upload-disabled", Some(b"SDS-1"), 44_100)
            .0
            .is_err());
        assert!(check(b"ERR bulk-upload-disabled", Some(b"ERR"), 22_050)
            .0
            .unwrap_err()
            .contains("InitiatorAkaiBulkUpload"));
        assert!(check(b"unexpected", None, 44_100)
            .0
            .unwrap_err()
            .contains("Unexpected bulk capability"));
        assert_eq!(check(b"AKAI-BULK-UPLOAD-3", None, 44_100).1, 1);
    }

    #[test]
    fn send_sds_frames_packets_and_reports_only_acknowledged_progress() {
        let samples = vec![0.25; PACKET_FRAMES * 2 + 1];
        let mut commands = 0;
        let mut published = Vec::new();
        let error = send_sds(
            &samples,
            44_100,
            2,
            &mut |command| {
                commands += 1;
                Ok(match commands {
                    1 => {
                        assert_eq!(
                            command,
                            hex("HDR ", &dump_header(2, PACKET_FRAMES * 2 + 1, 44_100))
                        );
                        b"ACK".to_vec()
                    }
                    2 | 3 => {
                        assert!(command.starts_with(if commands == 2 {
                            "DAT f07e000200"
                        } else {
                            "DAT f07e000201"
                        }));
                        b"ACK".to_vec()
                    }
                    _ => {
                        assert!(command.starts_with("DAT f07e000202"));
                        b"ERR sds".to_vec()
                    }
                })
            },
            Instant::now(),
            |status| published.push(status),
        )
        .unwrap_err();
        assert!(error.starts_with("SDS packet 3/3:"));
        assert_eq!(
            published,
            [
                BulkProgress {
                    frames: 0,
                    total_frames: PACKET_FRAMES * 2 + 1,
                    blocks: 0,
                    total_blocks: 3,
                },
                BulkProgress {
                    frames: PACKET_FRAMES,
                    total_frames: PACKET_FRAMES * 2 + 1,
                    blocks: 1,
                    total_blocks: 3,
                },
                BulkProgress {
                    frames: PACKET_FRAMES * 2,
                    total_frames: PACKET_FRAMES * 2 + 1,
                    blocks: 2,
                    total_blocks: 3,
                },
            ]
        );
        assert!(send_sds(&[], 44_100, 0, &mut |_| panic!(), Instant::now(), |_| {}).is_err());
        assert!(send_sds(
            &[0.0],
            22_050,
            256,
            &mut |_| panic!(),
            Instant::now(),
            |_| {}
        )
        .is_err());
        assert!(send_sds(
            &vec![0.0; 44_101],
            22_050,
            0,
            &mut |_| panic!(),
            Instant::now(),
            |_| {}
        )
        .is_err());
    }

    #[test]
    fn send_bulk_formats_named_and_legacy_blocks_and_ignores_rejected_progress() {
        let frames = BULK_FRAMES + 1;
        let samples = vec![0.0; frames];
        let mut commands = Vec::new();
        let mut published = Vec::new();
        let error = send_bulk(
            &samples,
            44_100,
            1,
            Some("SINE"),
            &mut |command| {
                commands.push(command.to_owned());
                Ok(if commands.len() == 1 {
                    b"ACK".to_vec()
                } else {
                    b"ERR bulk-write".to_vec()
                })
            },
            Instant::now(),
            |status| published.push(status),
        )
        .unwrap_err();
        assert!(error.starts_with("Bulk block 2/2:"));
        assert!(commands[0].starts_with(&format!(
            "BNHD 0101080044ac{}0000",
            hex("", &encoded_name("SINE"))
        )));
        assert!(commands[1].starts_with("BDAT 0000"));
        assert_eq!(
            published.last(),
            Some(&BulkProgress {
                frames: BULK_FRAMES,
                total_frames: frames,
                blocks: 1,
                total_blocks: 2,
            })
        );
        assert!(send_bulk(
            &vec![0.0; BULK_MAX_FRAMES + 1],
            44_100,
            0,
            None,
            &mut |_| panic!(),
            Instant::now(),
            |_| {}
        )
        .is_err());
        assert!(send_bulk(
            &[],
            44_100,
            0,
            None,
            &mut |_| panic!(),
            Instant::now(),
            |_| {}
        )
        .is_err());
        assert!(send_bulk(
            &[0.0],
            48_000,
            0,
            None,
            &mut |_| panic!(),
            Instant::now(),
            |_| {}
        )
        .is_err());
        assert!(send_bulk(
            &[0.0],
            44_100,
            256,
            None,
            &mut |_| panic!(),
            Instant::now(),
            |_| {}
        )
        .is_err());
    }

    #[test]
    fn verify_upload_bandwidth_fixes_only_half_rate_bandwidth() {
        let mut header = upload_header(80, 22_050);
        header[1] = 1;
        let mut target = header.clone();
        target[1] = 0;
        for stale in [false, true] {
            let mut commands = 0;
            let result = verify_upload_bandwidth(
                &mut |command| {
                    commands += 1;
                    Ok(match commands {
                        1 if command == "XSETCAPS" => b"AKAI-SAMPLE-EDIT-1".to_vec(),
                        2 if command.starts_with("XSET ") => {
                            assert_eq!(
                                command,
                                hex("XSET ", &[vec![1], header.clone(), target.clone()].concat())
                            );
                            encoded_header(0x0b, &[1, 0], &target)
                        }
                        3 if command == "SDAT 0001" => {
                            encoded_header(0x0b, &[1, 0], if stale { &header } else { &target })
                        }
                        _ => panic!("Unexpected command: {command}"),
                    })
                },
                22_050,
                1,
                header.clone(),
            );
            assert_eq!(commands, 3);
            if stale {
                assert!(result
                    .unwrap_err()
                    .contains("bandwidth=0 could not be verified"));
            } else {
                assert_eq!(result.unwrap(), target);
            }
        }
        let mut no_commands = |command: &str| panic!("Unexpected command: {command}");
        assert_eq!(
            verify_upload_bandwidth(&mut no_commands, 22_050, 1, target.clone()).unwrap(),
            target
        );
        assert_eq!(
            verify_upload_bandwidth(&mut no_commands, 44_100, 1, header.clone()).unwrap(),
            header
        );
        let err = verify_upload_bandwidth(
            &mut |command| {
                assert_eq!(command, "XSETCAPS");
                Ok(b"ERR sample-edit-disabled".to_vec())
            },
            22_050,
            1,
            header,
        )
        .unwrap_err();
        assert!(err.contains("InitiatorAkaiSampleEdit=true"));
    }

    struct MockEditor {
        names: Vec<&'static str>,
        programs: Vec<&'static str>,
        program: Vec<u8>,
        keygroup: Vec<u8>,
        headers: Vec<Vec<u8>>,
        supports_loop: bool,
        writes: Vec<(u8, crate::HeaderEdit)>,
    }

    impl MockEditor {
        fn new() -> Self {
            let mut left = vec![0; 192];
            left[0] = 0x83;
            left[3..15].copy_from_slice(&encoded_name("LEFT"));
            left[15] = 0x80;
            left[19] = 2;
            left[26..30].copy_from_slice(&80_u32.to_le_bytes());
            left[34..38].copy_from_slice(&79_u32.to_le_bytes());
            left[136..138].copy_from_slice(&[22, 0]);
            left[138..140].copy_from_slice(&44_100_u16.to_le_bytes());
            let mut right = left.clone();
            right[3..15].copy_from_slice(&encoded_name("RIGHT"));
            right[136..138].copy_from_slice(&[11, 0]);
            let mut program = vec![0; 192];
            program[0] = 1;
            program[3..15].copy_from_slice(&encoded_name("PAIR"));
            program[42] = 1;
            let mut keygroup = vec![10; 192];
            keygroup[0] = 2;
            keygroup[34..46].copy_from_slice(&left[3..15]);
            keygroup[56..58].copy_from_slice(&[11, 0]);
            keygroup[58..70].copy_from_slice(&right[3..15]);
            keygroup[80..82].copy_from_slice(&[22, 0]);
            Self {
                names: vec!["LEFT", "RIGHT"],
                programs: vec!["PAIR"],
                program,
                keygroup,
                headers: vec![left, right],
                supports_loop: true,
                writes: Vec::new(),
            }
        }
    }

    impl MetadataSource for MockEditor {
        fn frame(&mut self, request: MetadataRequest) -> Result<Vec<u8>, String> {
            Ok(match request {
                MetadataRequest::Samples => list(&self.names),
                MetadataRequest::Programs => {
                    let mut data = vec![self.programs.len() as u8, 0];
                    data.extend(self.programs.iter().flat_map(|name| encoded_name(name)));
                    sysex(3, &data)
                }
                MetadataRequest::Program(0) => encoded_header(7, &[0, 0], &self.program),
                MetadataRequest::Keygroup {
                    program: 0,
                    group: 0,
                } => encoded_header(9, &[0, 0, 0], &self.keygroup),
                MetadataRequest::Sample(slot) => {
                    let header = &self.headers[usize::from(slot)];
                    encoded_header(0x0b, &[slot & 15, slot >> 4], header)
                }
                other => panic!("unexpected metadata request: {other:?}"),
            })
        }
    }

    impl HeaderTransport for MockEditor {
        fn supports(&mut self, cap: Capability) -> Result<bool, String> {
            Ok(cap == Capability::Loop && self.supports_loop
                || matches!(
                    cap,
                    Capability::Trim | Capability::ClearLoop | Capability::LoopPair
                ))
        }

        fn edit_header(
            &mut self,
            edit: crate::HeaderEdit,
            slot: u8,
            before: &[u8],
            target: &[u8],
            _bulk: bool,
        ) -> Result<Vec<u8>, String> {
            let index = usize::from(slot);
            assert_eq!(before, self.headers[index]);
            crate::SampleHeader::new(before)
                .validate_edit(crate::SampleHeader::new(target), edit)
                .map_err(|e| e.to_string())?;
            self.headers[index] = target.to_vec();
            self.writes.push((slot, edit));
            Ok(target.to_vec())
        }
    }

    #[test]
    fn guarded_stereo_loop_edit_writes_both_channels_and_verifies_the_pair() {
        let mut sampler = MockEditor::new();
        let expected_left = crate::SampleHeader::new(&sampler.headers[0])
            .with_loop(2, 64)
            .unwrap();
        let expected_right = crate::SampleHeader::new(&sampler.headers[1])
            .with_loop(2, 64)
            .unwrap();
        let left = EditSample {
            index: 0,
            name: "LEFT".into(),
            header: sampler.headers[0].clone(),
            bulk: false,
        };
        let (left, partner) =
            editing::edit(left, SampleEdit::Loop { start: 2, end: 64 }, &mut sampler).unwrap();
        let partner = partner.expect("reciprocal partner");
        assert_eq!(partner.index, 1);
        assert_eq!(partner.name, "RIGHT");
        let writes: Vec<_> = sampler
            .writes
            .iter()
            .map(|(slot, edit)| (*slot, edit.command()))
            .collect();
        assert_eq!(writes, [(0, "SSET"), (1, "SSET")]);
        assert_eq!(left.header, expected_left);
        assert_eq!(partner.header, expected_right);
    }

    #[test]
    fn guarded_loop_and_trim_reject_lone_0x83_tag_without_writes() {
        for partner in [[0, 0], [0xff, 0xff]] {
            for operation in [
                SampleEdit::Loop { start: 2, end: 64 },
                SampleEdit::Trim {
                    start: 0,
                    end: 64,
                    allow_clear: false,
                },
            ] {
                let mut sampler = MockEditor::new();
                sampler.headers[0][136..138].copy_from_slice(&partner);
                let left = EditSample {
                    index: 0,
                    name: "LEFT".into(),
                    header: sampler.headers[0].clone(),
                    bulk: false,
                };
                let error = editing::edit(left, operation, &mut sampler).unwrap_err();
                assert!(error.contains("0x83"), "{error}");
                assert!(error.contains("SSPAIR"), "{error}");
                assert!(error.contains("nothing written"), "{error}");
                assert!(sampler.writes.is_empty());
            }
        }
    }

    #[test]
    fn guarded_loop_and_trim_reject_unresolved_sspair_fffe() {
        for tag in [0x83, 3] {
            for operation in [
                SampleEdit::Loop { start: 2, end: 64 },
                SampleEdit::Trim {
                    start: 0,
                    end: 64,
                    allow_clear: false,
                },
            ] {
                let mut sampler = MockEditor::new();
                sampler.headers[0][0] = tag;
                sampler.headers[0][136..138].copy_from_slice(&[0xfe, 0xff]);
                let left = EditSample {
                    index: 0,
                    name: "LEFT".into(),
                    header: sampler.headers[0].clone(),
                    bulk: false,
                };
                let error = editing::edit(left, operation, &mut sampler).unwrap_err();
                assert!(error.contains("0xfffe"), "{error}");
                assert!(error.contains("SSPAIR"), "{error}");
                assert!(error.contains("nothing written"), "{error}");
                assert!(sampler.writes.is_empty());
            }
        }
        let mut sampler = MockEditor::new();
        sampler.headers[1][136..138].copy_from_slice(&[0xfe, 0xff]);
        let left = EditSample {
            index: 0,
            name: "LEFT".into(),
            header: sampler.headers[0].clone(),
            bulk: false,
        };
        let error = editing::edit(
            left,
            SampleEdit::Loop { start: 2, end: 64 },
            &mut sampler,
        )
        .unwrap_err();
        assert!(error.contains("0xfffe"), "{error}");
        assert!(sampler.writes.is_empty());
    }

    #[test]
    fn guarded_sspair_with_0x03_tag_still_requires_zone_cross_check() {
        let mut sampler = MockEditor::new();
        sampler.headers[0][0] = 3;
        sampler.headers[1][0] = 3;
        let left = EditSample {
            index: 0,
            name: "LEFT".into(),
            header: sampler.headers[0].clone(),
            bulk: false,
        };
        let (left, partner) =
            editing::edit(left, SampleEdit::Loop { start: 2, end: 64 }, &mut sampler).unwrap();
        assert_eq!(left.header[0], 3);
        assert_eq!(partner.as_ref().map(|entry| entry.index), Some(1));
        assert_eq!(partner.as_ref().map(|entry| entry.header[0]), Some(3));
        let writes: Vec<_> = sampler
            .writes
            .iter()
            .map(|(slot, edit)| (*slot, edit.command()))
            .collect();
        assert_eq!(writes, [(0, "SSET"), (1, "SSET")]);

        let mut sampler = MockEditor::new();
        sampler.headers[0][0] = 3;
        sampler.headers[1][0] = 3;
        sampler.keygroup[56..58].copy_from_slice(&[99, 0]);
        let left = EditSample {
            index: 0,
            name: "LEFT".into(),
            header: sampler.headers[0].clone(),
            bulk: false,
        };
        let error = editing::edit(
            left,
            SampleEdit::Loop { start: 2, end: 64 },
            &mut sampler,
        )
        .unwrap_err();
        assert!(
            error.contains("Cannot verify the reciprocal stereo pair"),
            "{error}"
        );
        assert!(sampler.writes.is_empty());
    }

    #[test]
    fn guarded_edit_requires_capability_before_metadata_or_writes() {
        let mut sampler = MockEditor::new();
        sampler.supports_loop = false;
        let left = EditSample {
            index: 0,
            name: "LEFT".into(),
            header: sampler.headers[0].clone(),
            bulk: false,
        };
        let error =
            editing::edit(left, SampleEdit::Loop { start: 2, end: 64 }, &mut sampler).unwrap_err();
        assert!(error.contains("AKAI-LOOP-1"));
        assert!(sampler.writes.is_empty());
    }

    #[test]
    fn send_bulk_returns_first_reply_elapsed_and_final_progress() {
        let start = Instant::now();
        let frames = BULK_FRAMES + 1;
        let mut commands = 0;
        let mut progress = Vec::new();
        let elapsed = send_bulk(
            &vec![0.0; frames],
            44_100,
            0,
            None,
            &mut |command| {
                commands += 1;
                assert!(command.starts_with(if commands == 1 { "BHDR " } else { "BDAT " }));
                Ok(if commands == 1 {
                    b"ACK".to_vec()
                } else {
                    b"DONE".to_vec()
                })
            },
            start,
            |status| progress.push(status),
        )
        .unwrap();
        assert!(elapsed < Duration::from_secs(1));
        assert_eq!(commands, 2);
        assert_eq!(
            progress.last(),
            Some(&BulkProgress {
                frames,
                total_frames: frames,
                blocks: 2,
                total_blocks: 2,
            })
        );
    }
}
