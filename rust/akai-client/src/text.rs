use std::io::{self, Read, Write};

pub(crate) mod pcm;
mod program;
mod split;
pub(crate) mod timed_pcm;
mod xl_delete;
pub use program::{ProgramId, ReadError};
pub use split::{PreparedSplitAppend, SplitAppendResult, SplitSamplePcm, SplitSampleResult};

use crate::{
    invalid, panel,
    sample::{self, GroupedSampleEntry, SampleInfo, SampleListEntry, SampleMemory},
    PanelMode,
};

// The sampler's SysEx limit is 4096 bytes. Allow the hex envelope too.
const MAX_LINE: usize = 3 + 2 * 4096;

/// Read AKAI metadata over an already-open CDC port in AKAI text mode.
///
/// Set finite I/O timeouts before connecting. This client never switches
/// protocols or retries. Close the port before reconnecting after an error.
pub struct AkaiTextClient<'a, P: Read + Write + ?Sized> {
    port: &'a mut P,
    failed: bool,
    xl_mode: bool,
}

impl<'a, P: Read + Write + ?Sized> AkaiTextClient<'a, P> {
    /// Check the firmware's sample metadata capability without accessing RAM.
    pub fn connect(port: &'a mut P) -> io::Result<Self> {
        let mut client = Self {
            port,
            failed: false,
            xl_mode: false,
        };
        let reply = client.command(crate::Capability::Info.probe())?;
        if reply != crate::Capability::Info.reply() {
            let kind = if reply == b"ERR invalid-command" || reply.starts_with(b"AKAI-") {
                io::ErrorKind::Unsupported
            } else {
                io::ErrorKind::InvalidData
            };
            return Err(io::Error::new(
                kind,
                format!(
                    "INFOCAPS: expected {}, got {}",
                    crate::Capability::Info,
                    describe(&reply)
                ),
            ));
        }
        Ok(client)
    }

    /// Read the sample names and slots without fetching any headers.
    pub fn list_samples(&mut self) -> io::Result<Vec<SampleListEntry>> {
        self.metadata("LIST", |reply| sample::list_entries(sample::names(reply)?))
    }

    /// Group uniquely named fixed 12-byte `-L`/`-R` candidates at their first
    /// position in LIST when both headers are XL with valid, distinct reciprocal
    /// `SSPAIR` segment links in reverse LIST/segment order. The `0x03`/`0x83`
    /// leading tag bit is a separate attribute and is not used for grouping.
    /// Only candidate headers are read; the result is display grouping and does
    /// not prove reciprocal Zone/SBADD links or playback. Keep the sampler
    /// inventory unchanged during the scan.
    pub fn list_samples_grouped(&mut self) -> io::Result<Vec<GroupedSampleEntry>> {
        let entries = self.list_samples()?;
        let result = sample::group_entries(entries, |slot| self.sample_info(slot));
        self.failed = result.is_err();
        result
    }

    /// Read one sample header. `None` requires the exact AKAI no-header reply.
    pub fn sample_info(&mut self, slot: u8) -> io::Result<Option<SampleInfo>> {
        self.metadata(&format!("SDAT 00{slot:02x}"), |reply| {
            sample::info(reply, slot)
        })
    }

    /// Read available sample RAM and header blocks.
    pub fn sample_memory(&mut self) -> io::Result<SampleMemory> {
        self.metadata("STAT", sample::memory)
    }

    /// Identify the connected sampler from the INQUIRY metadata response.
    pub fn sampler_model(&mut self) -> io::Result<crate::SamplerModel> {
        self.metadata("INQUIRY", |reply| Ok(crate::inquiry::model(reply)))
    }

    /// Read the current front-panel mode without changing it. Requires firmware with `MODE`.
    pub fn panel_mode(&mut self) -> io::Result<PanelMode> {
        self.metadata("MODE", panel::parse)
    }

    /// Read the current panel mode and the page word for plain Single/Multi.
    /// These modes require firmware with `MODEPAGE` support.
    pub fn panel_state(&mut self) -> io::Result<crate::PanelState> {
        let mode = self.panel_mode()?;
        let page_word = if panel::has_page(mode) {
            Some(self.metadata("MODEPAGE", |reply| panel::parse_page(mode, reply))?)
        } else {
            None
        };
        Ok(crate::PanelState { mode, page_word })
    }

    /// Read the raw XL diagnostic `dword[51]`; not a switch safety check.
    /// Returns `None` if the command or register is explicitly unavailable.
    pub fn panel_flags(&mut self) -> io::Result<Option<u32>> {
        match self.metadata("MODEFLAGS", panel::parse_flags) {
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                // The firmware explicitly rejected the command, so framing is intact.
                self.failed = false;
                Ok(None)
            }
            result => result,
        }
    }

    /// Read a raw metadata frame after checking the required firmware capabilities.
    pub fn read_metadata_frame(&mut self, request: crate::MetadataRequest) -> io::Result<Vec<u8>> {
        if matches!(
            request,
            crate::MetadataRequest::Keygroup { group: 128.., .. }
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid Keygroup index",
            ));
        }
        self.metadata(&request.cdc_command(), |data| Ok(data.to_vec()))
    }

    fn metadata<T>(
        &mut self,
        command: &str,
        parse: impl FnOnce(&[u8]) -> io::Result<T>,
    ) -> io::Result<T> {
        if self.failed {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "AKAI text session failed; reconnect",
            ));
        }
        let result = self.command(command).and_then(|line| {
            let decoded = decode_hex(&line)?;
            parse(&decoded)
        });
        self.failed = result.is_err();
        result.map_err(|error| io::Error::new(error.kind(), format!("{command}: {error}")))
    }

    fn command(&mut self, command: &str) -> io::Result<Vec<u8>> {
        self.send_command(command)?;
        read_line(self.port, MAX_LINE)
    }

    fn send_command(&mut self, command: &str) -> io::Result<()> {
        self.port.write_all(format!("{command}\n").as_bytes())?;
        self.port.flush()
    }
}

/// Decode one CDC `OK <hex>` line without its line terminator.
pub fn decode_hex(line: &[u8]) -> io::Result<Vec<u8>> {
    let hex = line.strip_prefix(b"OK ").ok_or_else(|| {
        if line == b"ERR invalid-command" {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "AKAI metadata command unavailable",
            )
        } else {
            invalid(format!("unexpected reply: {}", describe(&line)))
        }
    })?;
    if hex.len() & 1 != 0 || !hex.iter().all(u8::is_ascii_hexdigit) {
        return Err(invalid("invalid hex metadata reply"));
    }
    Ok(hex
        .chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect())
}

pub(crate) fn read_line(port: &mut (impl Read + ?Sized), max: usize) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    for _ in 0..=max {
        let mut byte = [0];
        port.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            return Ok(line);
        }
        line.push(byte[0]);
    }
    Err(invalid("AKAI metadata reply line too long"))
}

fn describe(line: &[u8]) -> String {
    String::from_utf8_lossy(&line[..line.len().min(120)]).into_owned()
}
