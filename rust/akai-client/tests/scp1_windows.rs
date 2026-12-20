use bluescsi_akai_client::{
    PcmReadPipeline, PcmReadProtocol, PcmReadWindow, Scp1Client, Scp1Config,
};
use std::io::{self, Cursor, Read, Write};

struct Port {
    reply: Cursor<Vec<u8>>,
    sent: Vec<u8>,
    writes: Vec<(Vec<u8>, u64)>,
}

impl Port {
    fn new(reply: Vec<u8>) -> Self {
        Self {
            reply: Cursor::new(reply),
            sent: Vec::new(),
            writes: Vec::new(),
        }
    }
}

impl Read for Port {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.reply.read(dst)
    }
}

impl Write for Port {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        self.writes.push((src.to_vec(), self.reply.position()));
        self.sent.extend_from_slice(src);
        Ok(src.len())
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

fn push_control(reply: &mut Vec<u8>, tag: &mut u32, input: &[u8], output: u16) {
    reply.extend(scp_reply(
        tag.to_le_bytes(),
        0,
        0,
        0,
        input.len() as u16,
        output,
    ));
    reply.extend(input);
    *tag += 1;
}

fn push_pending(reply: &mut Vec<u8>, tag: &mut u32, bytes: u32) {
    reply.extend(scp_reply(tag.to_le_bytes(), 0, 0, 0, 3, 0));
    reply.extend(&bytes.to_be_bytes()[1..]);
    *tag += 1;
}

fn push_chunk(reply: &mut Vec<u8>, tag: u32, offset: u16, data: &[u8]) {
    reply.extend(b"SPD1");
    reply.extend(tag.to_le_bytes());
    reply.extend([0; 4]);
    reply.extend((data.len() as u16).to_le_bytes());
    reply.extend(offset.to_le_bytes());
    reply.extend(data);
}

fn push_streaming_block(reply: &mut Vec<u8>, tag: &mut u32, block: &[u8], full_sentinel: bool) {
    for (index, chunk) in block.chunks(2048).enumerate() {
        push_chunk(reply, *tag, (index * 2048) as u16, chunk);
    }
    if full_sentinel {
        assert_eq!(block.len(), 65_536);
        reply.extend(scp_reply((*tag).to_le_bytes(), 0, 0, 0xc0, 0, 0));
    } else {
        reply.extend(scp_reply(
            (*tag).to_le_bytes(),
            0,
            0,
            0x40,
            block.len() as u16,
            0,
        ));
    }
    *tag += 1;
}

fn push_download_window(
    reply: &mut Vec<u8>,
    tag: &mut u32,
    data: &[u8],
    block_bytes: usize,
    buffered: bool,
) {
    push_control(reply, tag, &[], 0); // ENTER_BULK
    push_pending(reply, tag, 0); // MIDI queue empty
    push_control(reply, tag, &[], 18); // PCM range SysEx request
    push_pending(reply, tag, data.len() as u32);
    if buffered {
        for block in data.chunks(block_bytes) {
            reply.extend(scp_reply(
                (*tag).to_le_bytes(),
                0,
                0,
                0,
                block.len() as u16,
                0,
            ));
            reply.extend(block);
            *tag += 1;
        }
    } else {
        for window in data.chunks(block_bytes) {
            if block_bytes == 65_536 && window.len() < 65_536 {
                for block in window.chunks(32_768) {
                    push_streaming_block(reply, tag, block, false);
                }
            } else {
                push_streaming_block(reply, tag, window, block_bytes == 65_536);
            }
        }
    }
    push_control(reply, tag, &[], 0); // LEAVE_BULK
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

fn pcm_requests(sent: &[u8]) -> Vec<(u32, u32)> {
    sent_commands(sent)
        .into_iter()
        .filter_map(|(_, _, data)| {
            (data.starts_with(b"\xf0\x47\0\x0c\x48") && data.len() == 18).then(|| {
                let offset = data[7..11]
                    .iter()
                    .enumerate()
                    .fold(0u32, |value, (shift, &byte)| {
                        value | (u32::from(byte) << (7 * shift))
                    });
                let count = data[11..15]
                    .iter()
                    .enumerate()
                    .fold(0u32, |value, (shift, &byte)| {
                        value | (u32::from(byte) << (7 * shift))
                    });
                (offset, count)
            })
        })
        .collect()
}

fn read_blocks(sent: &[u8]) -> Vec<(u16, Vec<u8>, usize)> {
    sent_commands(sent)
        .into_iter()
        .filter_map(|(flags, cdb, _)| {
            (cdb.first() == Some(&0x0e) && cdb[5] == 0x80).then(|| {
                let size =
                    (usize::from(cdb[2]) << 16) | (usize::from(cdb[3]) << 8) | usize::from(cdb[4]);
                (flags, cdb, size)
            })
        })
        .collect()
}

fn data(bytes: usize, seed: u32) -> Vec<u8> {
    (0..bytes as u32)
        .map(|i| (i ^ (i >> 8) ^ seed) as u8)
        .collect()
}

#[test]
fn pcm_read_settings_defaults_and_compatibility_values() {
    assert_eq!(PcmReadWindow::default(), PcmReadWindow::MiB2);
    assert_eq!(PcmReadWindow::KiB64.bytes(), 65_536);
    assert_eq!(PcmReadWindow::KiB128.bytes(), 131_072);
    assert_eq!(PcmReadWindow::KiB256.bytes(), 262_144);
    assert_eq!(PcmReadWindow::KiB512.bytes(), 524_288);
    assert_eq!(PcmReadWindow::MiB1.bytes(), 1_048_576);
    assert_eq!(PcmReadWindow::MiB2.bytes(), 2_097_152);
    assert_eq!(PcmReadWindow::MiB2.frames(), 1_048_576);

    assert_eq!(PcmReadPipeline::default(), PcmReadPipeline::Four);
    assert_eq!(PcmReadPipeline::One.depth(), 1);
    assert_eq!(PcmReadPipeline::Two.depth(), 2);
    assert_eq!(PcmReadPipeline::Four.depth(), 4);
    assert_eq!(PcmReadProtocol::default(), PcmReadProtocol::Cp64Cp32Cpi1);

    let config = Scp1Config::default();
    assert_eq!(config.pcm_protocol, PcmReadProtocol::Cp64Cp32Cpi1);
    assert_eq!(config.pcm_read_window, PcmReadWindow::MiB2);
    assert_eq!(config.pcm_read_pipeline, PcmReadPipeline::Four);

    let compatibility = Scp1Config::compatibility();
    assert_eq!(compatibility.pcm_protocol, PcmReadProtocol::Cp32Cpi1);
    assert_eq!(compatibility.pcm_read_window, PcmReadWindow::KiB64);
    assert_eq!(compatibility.pcm_read_pipeline, PcmReadPipeline::Two);

    let tuned = Scp1Config::default()
        .with_pcm_protocol(PcmReadProtocol::Cp32Cpi1)
        .with_pcm_read_window(PcmReadWindow::KiB256)
        .with_pcm_read_pipeline(PcmReadPipeline::One);
    assert_eq!(tuned.pcm_protocol, PcmReadProtocol::Cp32Cpi1);
    assert_eq!(tuned.pcm_read_window, PcmReadWindow::KiB256);
    assert_eq!(tuned.pcm_read_pipeline, PcmReadPipeline::One);
}

#[test]
fn default_cp64_uses_two_mib_window_and_pipeline_four() {
    let pcm = data(262_150, 1); // Four full 64 KiB CP64 reads plus a 6-byte tail.
    let mut reply = scp_reply(*b"CP64", 255, 255, 0xc0, 0, 0);
    let mut tag = 0;
    push_download_window(&mut reply, &mut tag, &pcm, 65_536, false);
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    assert_eq!(client.pcm_read_protocol(), PcmReadProtocol::Cp64Cp32Cpi1);
    assert_eq!(client.pcm_read_window(), PcmReadWindow::MiB2);
    assert_eq!(client.pcm_read_pipeline(), PcmReadPipeline::Four);
    assert!(!client.uses_buffered_pcm());
    assert_eq!(
        client.download_pcm(7, 11, 131_075).unwrap(),
        pcm
    );
    assert_eq!(pcm_requests(&port.sent), [(11, 131_075)]);
    let blocks = read_blocks(&port.sent);
    assert_eq!(
        blocks
            .iter()
            .map(|(flags, _, size)| (*flags, *size))
            .collect::<Vec<_>>(),
        [
            (0xc0, 65_536),
            (0xc1, 65_536),
            (0xc1, 65_536),
            (0xc1, 65_536),
            (0x40, 6)
        ]
    );
    for (_, cdb, _) in blocks.iter().take(4) {
        assert_eq!(cdb.as_slice(), &[0x0e, 0, 1, 0, 0, 0x80]);
    }
    assert_eq!(blocks[4].1.as_slice(), &[0x0e, 0, 0, 0, 6, 0x80]);

    // All four CP64 headers are written before reading their replies. The
    // tail header belongs to a new batch after those replies were consumed.
    let read_header_positions: Vec<u64> = port
        .writes
        .iter()
        .filter(|(bytes, _)| bytes.len() == 22 && bytes[16] == 0x0e && bytes[21] == 0x80)
        .map(|(_, position)| *position)
        .collect();
    assert_eq!(read_header_positions.len(), 5);
    assert!(read_header_positions[..4].windows(2).all(|pair| pair[0] == pair[1]));
    assert!(read_header_positions[4] > read_header_positions[0]);
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn default_window_splits_requests_by_two_mib() {
    let window = PcmReadWindow::MiB2;
    let pcm = data(window.bytes() + 6, 3);
    let mut reply = scp_reply(*b"CP64", 255, 255, 0xc0, 0, 0);
    let mut tag = 0;
    push_download_window(&mut reply, &mut tag, &pcm[..window.bytes()], 65_536, false);
    push_download_window(&mut reply, &mut tag, &pcm[window.bytes()..], 65_536, false);
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    assert_eq!(client.download_pcm(2, 5, window.frames() + 3).unwrap(), pcm);
    assert_eq!(
        pcm_requests(&port.sent),
        [(5, window.frames()), (5 + window.frames(), 3)]
    );
    let blocks = read_blocks(&port.sent);
    assert_eq!(blocks.len(), 33);
    assert!(blocks[..32]
        .iter()
        .all(|(_, cdb, size)| *size == 65_536 && cdb.as_slice() == [0x0e, 0, 1, 0, 0, 0x80]));
    for (index, (flags, _, size)) in blocks.iter().take(32).enumerate() {
        assert_eq!((*flags, *size), (if index % 4 == 0 { 0xc0 } else { 0xc1 }, 65_536));
    }
    assert_eq!((blocks[32].0, blocks[32].2), (0x40, 6));
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn compatibility_config_skips_cp64_and_uses_cp32_64k_pipeline_two() {
    let pcm = data(65_538, 5);
    let mut reply = scp_reply(*b"CP32", 255, 255, 64, 0, 0);
    let mut tag = 0;
    push_download_window(&mut reply, &mut tag, &pcm[..65_536], 32_768, false);
    push_download_window(&mut reply, &mut tag, &pcm[65_536..], 32_768, false);
    let mut port = Port::new(reply);
    let mut client =
        Scp1Client::connect_with_config(&mut port, 6, Scp1Config::compatibility()).unwrap();
    assert_eq!(client.pcm_read_protocol(), PcmReadProtocol::Cp32Cpi1);
    assert_eq!(client.pcm_read_window(), PcmReadWindow::KiB64);
    assert_eq!(client.pcm_read_pipeline(), PcmReadPipeline::Two);
    assert_eq!(client.download_pcm(3, 129, 32_769).unwrap(), pcm);
    assert_eq!(pcm_requests(&port.sent), [(129, 32_768), (32_897, 1)]);
    assert_eq!(&port.sent[4..8], b"CP32");
    let blocks = read_blocks(&port.sent);
    assert_eq!(
        blocks
            .iter()
            .map(|(flags, _, size)| (*flags, *size))
            .collect::<Vec<_>>(),
        [(0x40, 32_768), (0x41, 32_768), (0x40, 2)]
    );
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn individual_window_and_pipeline_settings_work_with_cp32_and_cpi1() {
    for pipeline in [
        PcmReadPipeline::One,
        PcmReadPipeline::Two,
        PcmReadPipeline::Four,
    ] {
        let window = PcmReadWindow::KiB128;
        let pcm = data(window.bytes() + 4, 17);
        let mut reply = [
            scp_reply(*b"CP64", 255, 255, 0, 0, 0),
            scp_reply(*b"CP32", 255, 255, 0, 0, 0),
            scp_reply(*b"CPI1", 255, 255, 64, 0, 0),
        ]
        .concat();
        let mut tag = 0;
        push_download_window(&mut reply, &mut tag, &pcm[..window.bytes()], 16_384, false);
        push_download_window(&mut reply, &mut tag, &pcm[window.bytes()..], 16_384, false);
        let mut port = Port::new(reply);
        let config = Scp1Config::default()
            .with_pcm_read_window(window)
            .with_pcm_read_pipeline(pipeline);
        let mut client = Scp1Client::connect_with_config(&mut port, 6, config).unwrap();
        assert_eq!(client.pcm_read_window(), window);
        assert_eq!(client.download_pcm(1, 0, window.frames() + 2).unwrap(), pcm);
        assert_eq!(
            pcm_requests(&port.sent),
            [(0, window.frames()), (window.frames(), 2)]
        );
        let blocks = read_blocks(&port.sent);
        assert_eq!(blocks.len(), 9, "{pipeline:?}");
        for (index, (flags, cdb, size)) in blocks.iter().take(8).enumerate() {
            let batch_index = index % pipeline.depth();
            assert_eq!(
                (*flags, *size),
                (if batch_index == 0 { 0x40 } else { 0x41 }, 16_384),
                "{pipeline:?} block {index}"
            );
            assert_eq!(cdb[0], 0x0e);
            assert_eq!(cdb[5], 0x80);
        }
        assert_eq!((blocks[8].0, blocks[8].2), (0x40, 4));
        assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
    }
}

#[test]
fn broken_probe_responses_fail_without_fallback_or_retry() {
    for (reply, sent_bytes) in [
        (scp_reply(*b"CP64", 255, 255, 64, 0, 0), 16),
        (
            [
                scp_reply(*b"CP64", 255, 255, 0, 0, 0),
                scp_reply(*b"CP32", 255, 255, 0xc0, 0, 0),
            ]
            .concat(),
            32,
        ),
        (
            [
                scp_reply(*b"CP64", 255, 255, 0, 0, 0),
                scp_reply(*b"CP32", 255, 255, 0, 0, 0),
                scp_reply(*b"CPI1", 255, 255, 0xc0, 0, 0),
            ]
            .concat(),
            48,
        ),
    ] {
        let mut port = Port::new(reply);
        let error = Scp1Client::connect(&mut port, 6).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(port.sent.len(), sent_bytes);
    }
}

#[test]
fn malformed_probe_with_capability_session_does_not_use_buffered_fallback() {
    let reply = [
        scp_reply(*b"CAP1", 255, 255, 0, 0, 0),
        scp_reply(*b"CP64", 255, 255, 64, 0, 0),
    ]
    .concat();
    let mut port = Port::new(reply);
    let error = Scp1Client::connect_session(&mut port, 6).err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(port.sent.len(), 32);
}

#[test]
fn cp64_full_sentinel_final_reply_variants_are_strict() {
    let size = 65_536;
    let pcm = data(size, 9);
    for outcome in [
        "short-40",
        "short-c0",
        "bad-size",
        "bad-status",
        "bad-message",
        "bad-tag",
        "bad-out",
        "bad-chunk-tag",
        "bad-chunk-offset",
        "ordinary-c0",
    ] {
        let mut reply = scp_reply(*b"CP64", 255, 255, 0xc0, 0, 0);
        let mut tag = 0;
        push_control(&mut reply, &mut tag, &[], 0);
        push_pending(&mut reply, &mut tag, 0);
        push_control(&mut reply, &mut tag, &[], 18);
        push_pending(&mut reply, &mut tag, size as u32);
        let data_tag = 4u32;
        if outcome == "ordinary-c0" {
            push_chunk(&mut reply, data_tag, 0, &pcm[..2]);
            reply.extend(scp_reply(data_tag.to_le_bytes(), 0, 0, 0xc0, 0, 0));
        } else {
            let payload_len = if outcome.starts_with("short") { 2048 } else { size };
            for (index, chunk) in pcm[..payload_len].chunks(2048).enumerate() {
                let chunk_tag = if outcome == "bad-chunk-tag" && index == 0 {
                    data_tag + 1
                } else {
                    data_tag
                };
                let offset = if outcome == "bad-chunk-offset" && index == 0 {
                    1
                } else {
                    (index * 2048) as u16
                };
                push_chunk(&mut reply, chunk_tag, offset, chunk);
            }
            let header = match outcome {
                "short-40" => scp_reply(data_tag.to_le_bytes(), 0, 0, 0x40, 2048, 0),
                "short-c0" => scp_reply(data_tag.to_le_bytes(), 0, 0, 0xc0, 0, 0),
                "bad-size" => scp_reply(data_tag.to_le_bytes(), 0, 0, 0xc0, 1, 0),
                "bad-status" => scp_reply(data_tag.to_le_bytes(), 3, 0, 0xc0, 0, 0),
                "bad-message" => scp_reply(data_tag.to_le_bytes(), 0, 2, 0xc0, 0, 0),
                "bad-tag" => scp_reply((data_tag + 1).to_le_bytes(), 0, 0, 0xc0, 0, 0),
                "bad-out" => scp_reply(data_tag.to_le_bytes(), 0, 0, 0xc0, 0, 2),
                "bad-chunk-tag" | "bad-chunk-offset" => {
                    scp_reply(data_tag.to_le_bytes(), 0, 0, 0xc0, 0, 0)
                }
                _ => panic!("unexpected outcome {outcome}"),
            };
            reply.extend(header);
        }
        let mut port = Port::new(reply);
        let mut client = Scp1Client::connect(&mut port, 6).unwrap();
        let frames = if outcome == "ordinary-c0" { 1 } else { 32_768 };
        let error = client.download_pcm(0, 0, frames).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{outcome}");
        assert_eq!(
            client.download_pcm(0, 0, 1).unwrap_err().kind(),
            io::ErrorKind::NotConnected,
            "{outcome}"
        );
        let commands = sent_commands(&port.sent);
        assert_eq!(commands.len(), 6, "{outcome}");
    }
}

#[test]
fn cp64_full_sentinel_requires_exact_request_encoding() {
    let pcm = data(65_538, 13);
    let mut reply = scp_reply(*b"CP64", 255, 255, 0xc0, 0, 0);
    let mut tag = 0;
    push_download_window(&mut reply, &mut tag, &pcm, 65_536, false);
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    assert_eq!(client.download_pcm(1, 2, 32_769).unwrap(), pcm);
    let commands = sent_commands(&port.sent);
    let reads: Vec<_> = commands
        .iter()
        .filter(|(_, cdb, _)| cdb.first() == Some(&0x0e) && cdb[5] == 0x80)
        .collect();
    assert_eq!(reads.len(), 2);
    assert_eq!(reads[0].0, 0xc0);
    assert_eq!(reads[0].1, vec![0x0e, 0, 1, 0, 0, 0x80]);
    assert_eq!(reads[1].0, 0x41);
    assert_eq!(reads[1].1, vec![0x0e, 0, 0, 0, 2, 0x80]);
    let raw = &port.sent;
    let mut position = 0;
    let mut read_header_words = Vec::new();
    while position < raw.len() {
        assert_eq!(&raw[position..position + 4], b"SCP1");
        let cdb_len = usize::from(raw[position + 9]);
        let flags = u16::from_le_bytes([raw[position + 14], raw[position + 15]]);
        let input = u16::from_le_bytes([raw[position + 10], raw[position + 11]]);
        let mut size = usize::from(u16::from_le_bytes([
            raw[position + 12],
            raw[position + 13],
        ]));
        if size == 0 && flags & 2 != 0 {
            size = 65536;
        }
        let cdb = &raw[position + 16..position + 16 + cdb_len];
        if cdb.first() == Some(&0x0e) && cdb.get(5) == Some(&0x80) {
            read_header_words.push((flags, input, cdb.to_vec()));
        }
        position += 16 + cdb_len + size;
    }
    assert_eq!(
        read_header_words,
        [
            (0xc0, 0, vec![0x0e, 0, 1, 0, 0, 0x80]),
            (0x41, 2, vec![0x0e, 0, 0, 0, 2, 0x80])
        ]
    );
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn metadata_connection_config_applies_before_enable_pcm() {
    let pcm = data(4, 29);
    let mut reply = [
        scp_reply(*b"CAP1", 255, 255, 0, 0, 0),
        scp_reply(*b"CP32", 255, 255, 64, 0, 0),
    ]
    .concat();
    let mut tag = 0;
    push_download_window(&mut reply, &mut tag, &pcm, 32_768, false);
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect_metadata(&mut port, 6).unwrap();
    assert_eq!(client.pcm_read_protocol(), PcmReadProtocol::Cp64Cp32Cpi1);
    let config = Scp1Config::default()
        .with_pcm_protocol(PcmReadProtocol::Cp32Cpi1)
        .with_pcm_read_window(PcmReadWindow::KiB64)
        .with_pcm_read_pipeline(PcmReadPipeline::One);
    client.set_pcm_read_config(config).unwrap();
    assert_eq!(client.pcm_read_protocol(), PcmReadProtocol::Cp32Cpi1);
    assert_eq!(client.pcm_read_window(), PcmReadWindow::KiB64);
    assert_eq!(client.pcm_read_pipeline(), PcmReadPipeline::One);
    client.enable_pcm().unwrap();
    assert_eq!(
        client
            .set_pcm_read_config(Scp1Config::default())
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(client.download_pcm(0, 0, 2).unwrap(), pcm);
    assert_eq!(&port.sent[4..8], b"CAP1");
    assert_eq!(&port.sent[20..24], b"CP32");
    assert!(!port.sent.windows(4).any(|window| window == b"CP64"));
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn buffered_fallback_keeps_16k_windows_and_sequential_reads() {
    let pcm = data(16_388, 23);
    let mut reply = [
        scp_reply(*b"CAP1", 255, 255, 0, 0, 0),
        scp_reply(*b"CP64", 255, 255, 0, 0, 0),
        scp_reply(*b"CP32", 255, 255, 0, 0, 0),
        scp_reply(*b"CPI1", 255, 255, 0, 0, 0),
    ]
    .concat();
    let mut tag = 0;
    push_download_window(&mut reply, &mut tag, &pcm[..16_384], 4096, true);
    push_download_window(&mut reply, &mut tag, &pcm[16_384..], 4096, true);
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect_session(&mut port, 6).unwrap();
    assert!(client.uses_buffered_pcm());
    assert_eq!(client.pcm_read_window(), PcmReadWindow::MiB2);
    client.set_pcm_read_window(PcmReadWindow::KiB512);
    client.set_pcm_read_pipeline(PcmReadPipeline::One);
    assert_eq!(client.pcm_read_window(), PcmReadWindow::KiB512);
    assert_eq!(client.download_pcm(2, 0, 8194).unwrap(), pcm);
    assert_eq!(pcm_requests(&port.sent), [(0, 8_192), (8_192, 2)]);
    assert_eq!(
        read_blocks(&port.sent)
            .iter()
            .map(|(flags, cdb, size)| (*flags, cdb.clone(), *size))
            .collect::<Vec<_>>(),
        [
            (0, vec![0x0e, 0, 0, 0x10, 0, 0x80], 4096),
            (0, vec![0x0e, 0, 0, 0x10, 0, 0x80], 4096),
            (0, vec![0x0e, 0, 0, 0x10, 0, 0x80], 4096),
            (0, vec![0x0e, 0, 0, 0x10, 0, 0x80], 4096),
            (0, vec![0x0e, 0, 0, 0, 4, 0x80], 4),
        ]
    );
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn resumed_session_preserves_window_pipeline_and_protocol_config() {
    let config = Scp1Config::default()
        .with_pcm_protocol(PcmReadProtocol::Cp32Cpi1)
        .with_pcm_read_window(PcmReadWindow::KiB256)
        .with_pcm_read_pipeline(PcmReadPipeline::One);
    let window = config.pcm_read_window;
    let window_bytes = window.bytes();
    let pcm = data(window_bytes + 6, 31);
    let mut reply = [
        scp_reply(*b"CAP1", 255, 255, 0, 0, 0),
        scp_reply(*b"CP32", 255, 255, 64, 0, 0),
    ]
    .concat();
    let mut tag = 0;
    push_download_window(&mut reply, &mut tag, &pcm[..window_bytes], 32_768, false);
    push_download_window(&mut reply, &mut tag, &pcm[window_bytes..], 32_768, false);
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect_session_with_config(&mut port, 6, config).unwrap();
    assert_eq!(client.pcm_read_window(), PcmReadWindow::KiB256);
    assert_eq!(client.pcm_read_pipeline(), PcmReadPipeline::One);
    assert_eq!(client.pcm_read_protocol(), PcmReadProtocol::Cp32Cpi1);
    let caps = client.base_capabilities().unwrap();
    drop(client);
    let mut resumed = Scp1Client::resume_session(&mut port, caps).unwrap();
    assert_eq!(resumed.pcm_read_window(), PcmReadWindow::KiB256);
    assert_eq!(resumed.pcm_read_pipeline(), PcmReadPipeline::One);
    assert_eq!(resumed.pcm_read_protocol(), PcmReadProtocol::Cp32Cpi1);
    assert_eq!(
        resumed.download_pcm(4, 9, window.frames() + 3).unwrap(),
        pcm
    );
    assert_eq!(
        pcm_requests(&port.sent),
        [(9, window.frames()), (9 + window.frames(), 3)]
    );
    let blocks = read_blocks(&port.sent);
    assert_eq!(blocks.len(), 9);
    assert!(blocks.iter().all(|(flags, _, _)| *flags == 0x40));
    assert_eq!(&port.sent[20..24], b"CP32");
    assert!(!port.sent.windows(4).any(|window| window == b"CP64"));
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn resumed_session_reads_with_retained_settings() {
    let window = PcmReadWindow::KiB128;
    let window_bytes = window.bytes();
    let pcm = data(window_bytes + 6, 41);
    let mut reply = [
        scp_reply(*b"CAP1", 255, 255, 0, 0, 0),
        scp_reply(*b"CP64", 255, 255, 0, 0, 0),
        scp_reply(*b"CP32", 255, 255, 64, 0, 0),
    ]
    .concat();
    let mut tag = 0;
    push_download_window(&mut reply, &mut tag, &pcm[..window_bytes], 32_768, false);
    push_download_window(&mut reply, &mut tag, &pcm[window_bytes..], 32_768, false);
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect_session(&mut port, 6).unwrap();
    client.set_pcm_read_window(window);
    client.set_pcm_read_pipeline(PcmReadPipeline::Two);
    let caps = client.base_capabilities().unwrap();
    drop(client);
    let mut resumed = Scp1Client::resume_session(&mut port, caps).unwrap();
    assert_eq!(resumed.pcm_read_window(), window);
    assert_eq!(resumed.pcm_read_pipeline(), PcmReadPipeline::Two);
    assert_eq!(resumed.download_pcm(4, 9, window.frames() + 3).unwrap(), pcm);
    assert_eq!(
        pcm_requests(&port.sent),
        [(9, window.frames()), (9 + window.frames(), 3)]
    );
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn verify_pcm_streams_bounded_windows_across_many_slots() {
    let window = PcmReadWindow::KiB128;
    let first = data(window.bytes() + 6, 41);
    let second = data(258, 57);
    let mut reply = [
        scp_reply(*b"CP64", 255, 255, 0, 0, 0),
        scp_reply(*b"CP32", 255, 255, 64, 0, 0),
    ]
    .concat();
    let mut tag = 0;
    push_download_window(
        &mut reply,
        &mut tag,
        &first[..window.bytes()],
        32_768,
        false,
    );
    push_download_window(
        &mut reply,
        &mut tag,
        &first[window.bytes()..],
        32_768,
        false,
    );
    push_download_window(&mut reply, &mut tag, &second, 32_768, false);
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    assert_eq!(
        client.verify_pcm(0, 10, &first[..1]).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        client.verify_pcm(0, 10, &[]).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    client.set_pcm_read_window(window);
    client.set_pcm_read_pipeline(PcmReadPipeline::Two);
    client.verify_pcm(0, 10, &first).unwrap();
    client.verify_pcm(5, 0, &second).unwrap();
    assert_eq!(
        pcm_requests(&port.sent),
        [(10, window.frames()), (10 + window.frames(), 3), (0, 129)]
    );
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}

#[test]
fn verify_pcm_reports_first_differing_frame_and_fails_session() {
    let window = PcmReadWindow::KiB128;
    let actual = data(window.bytes() + 6, 73);
    let mut expected = actual.clone();
    expected[window.bytes() + 4] ^= 0x80;
    let mut reply = [
        scp_reply(*b"CP64", 255, 255, 0, 0, 0),
        scp_reply(*b"CP32", 255, 255, 64, 0, 0),
    ]
    .concat();
    let mut tag = 0;
    push_download_window(
        &mut reply,
        &mut tag,
        &actual[..window.bytes()],
        32_768,
        false,
    );
    push_download_window(
        &mut reply,
        &mut tag,
        &actual[window.bytes()..],
        32_768,
        false,
    );
    let mut port = Port::new(reply);
    let mut client = Scp1Client::connect(&mut port, 6).unwrap();
    client.set_pcm_read_window(window);
    client.set_pcm_read_pipeline(PcmReadPipeline::Two);
    let error = client.verify_pcm(0, 10, &expected).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(
        error
            .to_string()
            .contains(&format!("frame {}", 10 + window.frames() + 2)),
        "{error}"
    );
    assert_eq!(
        client.verify_pcm(0, 10, &actual).unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    assert_eq!(port.reply.position(), port.reply.get_ref().len() as u64);
}
