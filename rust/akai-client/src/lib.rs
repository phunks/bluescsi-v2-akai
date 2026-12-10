//! AKAI sampler client API for an already-open, raw BlueSCSI CDC connection.
//!
//! The caller owns the port, timeouts and sampler inventory. Use exclusively
//! during each transfer. On transfer errors, stop and reconnect before sending
//! more commands; after a failed upload, inspect sampler RAM before retrying.

use std::fmt::Write as _;
use std::io::{self, Read, Write};

mod panel;
mod sample;
mod scp1;
mod text;
pub use panel::{MultiPage, PanelMode, PanelPage, PanelState, ProgramEditPage, SinglePage};
pub use sample::{GroupedSampleEntry, SampleInfo, SampleListEntry, SampleMemory};
pub use scp1::{
    AppendError, AppendProgress, AppendResult, PreparedAppend, Scp1Capabilities, Scp1Client,
};
pub use text::timed_pcm::{probe_timed_pcm, read_timed_pcm_window, TIMED_PCM_WINDOW_FRAMES};
pub use text::{AkaiTextClient, PreparedSplitAppend, ProgramId, ReadError, SplitAppendResult};

const MAX_STREAM_FRAMES: u32 = 32_768;
const MAX_SAMPLE_FRAMES: u32 = 0xff_ffff;
const MAX_LINE: usize = 384;
const UPLOAD_WINDOW: usize = 8192;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[deprecated(
    note = "Legacy AKAI CDC read mode; use probe_timed_pcm/read_timed_pcm_window in CDC mode or Scp1Client::download_pcm in SCP1 mode"
)]
pub enum ReadMode {
    /// 8 KiB sampler windows, 2 KiB SCSI data commands (`BPSR`).
    Standard,
    /// 8 KiB sampler windows, 4 KiB SCSI data commands (`BPSR4`).
    Block4KiB,
    /// 16 KiB sampler windows, 4 KiB SCSI data commands (`BPSRW`).
    Wide,
}

#[allow(deprecated)] // Implementation of the legacy CDC API.
impl ReadMode {
    fn protocol(self) -> (&'static str, &'static str, &'static [u8], usize) {
        match self {
            Self::Standard => ("BPSR", "BPSRCAPS", b"AKAI-BULK-STREAM-1", 8192),
            Self::Block4KiB => ("BPSR4", "BPSR4CAPS", b"AKAI-BULK-STREAM-4K-1", 8192),
            Self::Wide => ("BPSRW", "BPSRWCAPS", b"AKAI-BULK-STREAM-WIDE-1", 16384),
        }
    }
}

fn read_line(port: &mut (impl Read + ?Sized)) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    for _ in 0..MAX_LINE {
        let mut byte = [0];
        port.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            return Ok(line);
        }
        line.push(byte[0]);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "CDC reply line too long",
    ))
}

fn expect(port: &mut (impl Read + ?Sized), expected: &[u8]) -> io::Result<()> {
    let reply = read_line(port)?;
    if reply == expected {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "expected {:?}, got {:?}",
            String::from_utf8_lossy(expected),
            String::from_utf8_lossy(&reply)
        ),
    ))
}

fn require(
    port: &mut (impl Read + Write + ?Sized),
    query: &str,
    capability: &[u8],
) -> io::Result<()> {
    writeln!(port, "{query}")?;
    port.flush()?;
    expect(port, capability)
}

/// Read at most 32,768 frames (64 KiB) with one CDC stream request.
/// Returns raw signed 16-bit little-endian PCM only after `DONE`.
/// The requested mode must be supported; there is no automatic fallback.
#[deprecated(
    note = "Legacy AKAI CDC download; use probe_timed_pcm/read_timed_pcm_window in CDC mode or Scp1Client::download_pcm in SCP1 mode"
)]
#[allow(deprecated)] // Preserve the legacy signature with ReadMode.
pub fn download_pcm(
    port: &mut (impl Read + Write + ?Sized),
    mode: ReadMode,
    index: u8,
    frame_offset: u32,
    frames: u32,
) -> io::Result<Vec<u8>> {
    if !(1..=MAX_STREAM_FRAMES).contains(&frames) || frame_offset > MAX_SAMPLE_FRAMES - frames {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid stream frame range",
        ));
    }
    let (command, query, capability, window_bytes) = mode.protocol();
    require(port, query, capability)?;
    writeln!(port, "{command} {index:02x}{frame_offset:08x}{frames:04x}")?;
    port.flush()?;
    let mut pcm = vec![0; frames as usize * 2];
    for window in pcm.chunks_mut(window_bytes) {
        expect(port, b"OK")?;
        port.read_exact(window)?;
    }
    expect(port, b"DONE")?;
    Ok(pcm)
}

/// Upload signed 16-bit little-endian mono PCM to an explicitly selected slot.
/// `name` is the already-encoded 12-byte AKAI name, not ASCII.
///
/// The caller must verify the slot is vacant and the name is unique before
/// calling. This transport does not delete, resume, retry, or roll back.
#[deprecated(note = "Legacy AKAI CDC upload; use SCP1WRITE for the header and SCP1 for PCM")]
pub fn upload_pcm(
    port: &mut (impl Read + Write + ?Sized),
    slot: u8,
    name: &[u8; 12],
    sample_rate: u16,
    pcm: &[u8],
) -> io::Result<()> {
    if !matches!(sample_rate, 22050 | 44100)
        || pcm.is_empty()
        || pcm.len() & 1 != 0
        || pcm.len() / 2 > MAX_SAMPLE_FRAMES as usize
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid upload rate or PCM length",
        ));
    }
    require(port, "BULKUPLOADCAPS", b"AKAI-BULK-UPLOAD-3")?;
    require(port, "BULKBCAPS", b"AKAI-BULK-BINARY-1")?;
    let frames = (pcm.len() as u32 / 2).to_le_bytes();
    for (i, window) in pcm.chunks(UPLOAD_WINDOW).enumerate() {
        let offset = i * UPLOAD_WINDOW;
        if offset == 0 {
            let mut header = format!("BBHD {slot:02x}");
            for byte in frames[..3]
                .iter()
                .chain(sample_rate.to_le_bytes().iter())
                .chain(name)
            {
                write!(&mut header, "{byte:02x}").expect("writing into a String cannot fail");
            }
            header.push('\n');
            port.write_all(header.as_bytes())?;
        } else {
            writeln!(port, "BBDT {offset:08x}")?;
        }
        port.write_all(window)?;
        port.flush()?;
        let end = offset + window.len();
        let status = if end == pcm.len() { "DONE" } else { "ACK" };
        expect(
            port,
            format!("{status}; received={end} scsi_done={end}").as_bytes(),
        )?;
    }
    Ok(())
}
