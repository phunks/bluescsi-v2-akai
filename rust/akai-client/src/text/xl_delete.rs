use super::{decode_hex, AkaiTextClient};
use crate::{
    metadata::{program_names, Exchange},
    operations::{self, Change},
    sysex::sample_memory,
    Capability,
};
use std::io::{self, Read, Write};

impl<P: Read + Write + ?Sized> AkaiTextClient<'_, P> {
    /// Delete one unique, unpaired XL Sample by Mono or Stereo base name that
    /// no Program references.
    ///
    /// Program-referenced targets are rejected first. Then any resident sample
    /// header carrying the exact `0x83` leading tag requires a lazy `INQUIRY`
    /// mixed-tag check before `SDEL`, even when the sample is unrelated; a query
    /// error, unsupported command or negative result rejects the deletion.
    /// CD3000XL mixed 0x03/0x83 tag support is ROM-based and has not been
    /// hardware tested. Header tags are never rewritten.
    /// Requires `DELCAPS`. Reads a preflight snapshot and delegates the guarded
    /// `SDEL` write and verification to [`Change::DeleteXlSample`]. Deletion is
    /// not atomic. Never retries. After any error, drop the client and reconnect
    /// before use.
    pub fn delete_xl_sample(&mut self, name: &str) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "AKAI text session failed; reconnect",
            ));
        }
        let result = (|| {
            let reply = self.command(Capability::SampleDelete.probe())?;
            if reply != Capability::SampleDelete.reply() {
                let kind = if reply == b"ERR invalid-command" || reply.starts_with(b"AKAI-") {
                    io::ErrorKind::Unsupported
                } else {
                    io::ErrorKind::InvalidData
                };
                return Err(io::Error::new(
                    kind,
                    format!(
                        "{}: expected {}, got {}",
                        Capability::SampleDelete.probe(),
                        Capability::SampleDelete,
                        super::describe(&reply)
                    ),
                ));
            }
            let mut exchange = |command: &str| -> Result<Vec<u8>, String> {
                let line = self.command(command).map_err(|error| error.to_string())?;
                decode_hex(&line).map_err(|error| error.to_string())
            };
            let x: &mut Exchange<'_> = &mut exchange;
            let names = operations::sample_list(x).map_err(operation_error)?;
            let headers = operations::sample_headers(x, &names).map_err(operation_error)?;
            let programs = program_names(x).map_err(operation_error)?;
            let tree = operations::program_tree(x, &programs).map_err(operation_error)?;
            let stat = x("STAT").map_err(operation_error)?;
            let memory =
                sample_memory(&stat).map_err(|error| operation_error(error.to_string()))?;
            Change::DeleteXlSample {
                names,
                headers,
                programs,
                tree,
                free: memory.free_bytes,
                name: name.to_owned(),
            }
            .execute(x)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }
}

fn operation_error(error: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sysex::encode_name;
    use std::fmt::Write as _;

    struct MockPort {
        output: Vec<u8>,
        read_at: usize,
        pending: Vec<u8>,
        sent: Vec<u8>,
        deleted: bool,
        sdel_count: usize,
        caps_reply: &'static [u8],
        bad_sdel_ack: bool,
        bad_stat: bool,
    }

    impl MockPort {
        fn new() -> Self {
            Self {
                output: Vec::new(),
                read_at: 0,
                pending: Vec::new(),
                sent: Vec::new(),
                deleted: false,
                sdel_count: 0,
                caps_reply: b"AKAI-SDEL-1",
                bad_sdel_ack: false,
                bad_stat: false,
            }
        }

        fn push_line(&mut self, line: &str) {
            self.output.extend_from_slice(line.as_bytes());
            self.output.push(b'\n');
        }

        fn push_hex_frame(&mut self, frame: &[u8]) {
            let mut line = String::from("OK ");
            for byte in frame {
                write!(&mut line, "{byte:02x}").unwrap();
            }
            self.push_line(&line);
        }

        fn handle(&mut self, command: &str) {
            match command {
                "INFOCAPS" => self.push_line("AKAI-INFO-1"),
                "DELCAPS" => {
                    let reply = String::from_utf8_lossy(self.caps_reply).into_owned();
                    self.push_line(&reply);
                }
                "LIST" => {
                    let names: &[&str] = if self.deleted { &[] } else { &["TARGET"] };
                    let mut data = vec![names.len() as u8, 0];
                    for name in names {
                        data.extend(encode_name(name).unwrap());
                    }
                    self.push_hex_frame(&frame(0x05, &data));
                }
                "SDAT 0000" => {
                    if self.deleted {
                        self.push_hex_frame(crate::sysex::NO_HEADER);
                    } else {
                        let mut data = vec![0, 0];
                        data.extend(
                            target_header()
                                .into_iter()
                                .flat_map(|byte| [byte & 15, byte >> 4]),
                        );
                        self.push_hex_frame(&frame(0x0b, &data));
                    }
                }
                "PLIST" => self.push_hex_frame(&frame(0x03, &[0, 0])),
                "STAT" => {
                    if self.bad_stat {
                        self.push_hex_frame(&frame(0x01, &[0, 0, 0]));
                    } else {
                        let free_words = if self.deleted { 200 } else { 100 };
                        self.push_hex_frame(&stat_reply(free_words, 9));
                    }
                }
                "SDEL 00" => {
                    self.sdel_count += 1;
                    self.deleted = true;
                    let status = if self.bad_sdel_ack { 1 } else { 0 };
                    self.push_hex_frame(&frame(0x16, &[status]));
                }
                command if command.starts_with("SDEL ") => {
                    self.sdel_count += 1;
                    let status = if self.bad_sdel_ack { 1 } else { 0 };
                    self.push_hex_frame(&frame(0x16, &[status]));
                }
                _ => self.push_line("ERR invalid-command"),
            }
        }
    }

    impl Read for MockPort {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let remaining = &self.output[self.read_at..];
            let count = remaining.len().min(out.len());
            out[..count].copy_from_slice(&remaining[..count]);
            self.read_at += count;
            if count == 0 && !out.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mock port input exhausted",
                ));
            }
            Ok(count)
        }
    }

    impl Write for MockPort {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.sent.extend_from_slice(bytes);
            self.pending.extend_from_slice(bytes);
            while let Some(end) = self.pending.iter().position(|&byte| byte == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                let command = std::str::from_utf8(&line[..line.len() - 1]).unwrap();
                self.handle(command);
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        [&[0xf0, 0x47, 0, opcode, 0x48][..], payload, &[0xf7]].concat()
    }

    fn stat_reply(free_words: u32, free_blocks: u32) -> Vec<u8> {
        let mut data = vec![0, 0];
        for value in [10u32, free_blocks] {
            for shift in 0..2 {
                data.push(((value >> (7 * shift)) & 0x7f) as u8);
            }
        }
        for value in [free_words + 10, free_words] {
            for shift in 0..4 {
                data.push(((value >> (7 * shift)) & 0x7f) as u8);
            }
        }
        data.push(0);
        frame(0x01, &data)
    }

    fn target_header() -> [u8; 192] {
        let mut raw = [0; 192];
        raw[0] = 3;
        raw[2] = 60;
        raw[3..15].copy_from_slice(&encode_name("TARGET").unwrap());
        raw[15] = 0x80;
        raw[19] = 3;
        raw[26..30].copy_from_slice(&32u32.to_le_bytes());
        raw[34..38].copy_from_slice(&31u32.to_le_bytes());
        raw[136..138].fill(0xff);
        raw[138..140].copy_from_slice(&22_050u16.to_le_bytes());
        raw
    }

    #[test]
    fn delete_xl_sample_requires_raw_delcaps_without_retry() {
        let mut port = MockPort::new();
        port.caps_reply = b"ERR invalid-command";
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        let error = client.delete_xl_sample("TARGET").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(client.port.sent, b"INFOCAPS\nDELCAPS\n");
        assert_eq!(
            client.delete_xl_sample("TARGET").unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert_eq!(client.port.sent, b"INFOCAPS\nDELCAPS\n");
    }

    #[test]
    fn delete_xl_sample_snapshots_then_executes_one_sdel() {
        let mut port = MockPort::new();
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        client.delete_xl_sample("TARGET").unwrap();
        let sent = String::from_utf8_lossy(&client.port.sent);
        assert!(sent.starts_with("INFOCAPS\nDELCAPS\nLIST\nSDAT 0000\nPLIST\nSTAT\n"));
        assert_eq!(sent.matches("SDEL 00\n").count(), 1);
        assert!(client.port.deleted);
    }

    #[test]
    fn delete_xl_sample_marks_uncertain_result_failed_without_resend() {
        let mut port = MockPort::new();
        port.bad_sdel_ack = true;
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        assert!(client.delete_xl_sample("TARGET").is_err());
        let after_error = client.port.sent.clone();
        assert_eq!(client.port.sdel_count, 1);
        assert_eq!(
            client.delete_xl_sample("TARGET").unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert_eq!(client.port.sent, after_error);
        assert_eq!(client.port.sdel_count, 1);
    }

    #[test]
    fn delete_xl_sample_rejects_bad_stat_before_any_sdel() {
        let mut port = MockPort::new();
        port.bad_stat = true;
        let mut client = AkaiTextClient::connect(&mut port).unwrap();
        let error = client.delete_xl_sample("TARGET").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(client.port.sdel_count, 0);
        assert!(!String::from_utf8_lossy(&client.port.sent).contains("SDEL"));
        let after_error = client.port.sent.clone();
        assert_eq!(
            client.delete_xl_sample("TARGET").unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert_eq!(client.port.sent, after_error);
    }
}
