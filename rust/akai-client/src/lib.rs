//! AKAI sampler client API for an already-open, raw BlueSCSI CDC connection.
//!
//! The caller owns the port and timeouts. Use exclusively
//! during each transfer. On transfer errors, stop and reconnect before sending
//! more commands; after a failed upload, inspect sampler RAM before retrying.

use std::fmt::Write as _;
use std::io::{self, Read, Write};

pub mod editing;
mod firmware;
mod hardware;
mod inquiry;
#[cfg(all(feature = "macos-transport", target_os = "macos"))]
pub mod macos_transport;
pub mod metadata;
pub mod operations;
mod panel;
pub mod program;
mod sample;
mod sample_header;
mod scp1;
pub mod settings;
mod text;
pub mod transfer;
pub mod waveform;
pub use firmware::{
    CancelOutcome, Capability, FirmwareVersion, UploadBoundary, UploadSession, HYBRID_TEARDOWN,
};
pub use hardware::{HardwareStatus, Presence};
pub use inquiry::SamplerModel;
pub use panel::{MultiPage, PanelMode, PanelPage, PanelState, ProgramEditPage, SinglePage};
pub use sample::{
    scan_inventory, select_sample_for_play, AkaiCatalog, AuditionFrame, GroupedSampleEntry,
    SampleInfo, SampleInventory, SampleListEntry, SampleMemory,
};
pub use sample_header::{edit_cdc_sample, HeaderEdit, LoopSlot, SampleHeader, TRIM_LOOP_CONFLICT};
pub use scp1::{
    AppendError, AppendProgress, AppendResult, MetadataRequest, MidiSession, PcmReadPipeline,
    PcmReadProtocol, PcmReadWindow, PreparedAppend, Scp1Capabilities, Scp1Client, Scp1Config,
    XlEffectsSnapshot,
};
pub use text::decode_hex;
pub use text::pcm::{select_cdc_sample_for_play, CdcPcmMode};
pub use text::timed_pcm::{probe_timed_pcm, read_timed_pcm_window, TIMED_PCM_WINDOW_FRAMES};
pub use text::{
    AkaiTextClient, PreparedSplitAppend, ProgramId, ReadError, SplitAppendResult, SplitSamplePcm,
    SplitSampleResult,
};

/// Wire codecs for clients that still handle raw AKAI SysEx replies.
pub mod sysex {
    pub use crate::sample::{
        decode_header, decode_name, decode_names, decode_nibbles, decode_sample_list, display_name,
        encode_name, encode_nibbles, header as sample_header, info as sample_info,
        memory as sample_memory, payload, ALPHABET, NO_HEADER,
    };
}

/// Non-bulk AKAI MIDI-over-SCSI CDBs, also usable by direct SCSI transports.
pub mod scsi_midi {
    use std::io;

    /// Enable the sampler's MIDI-over-SCSI mode.
    pub const ENABLE: [u8; 6] = [9, 0, 1, 0, 0, 0];
    /// Disable the sampler's MIDI-over-SCSI mode.
    pub const DISABLE: [u8; 6] = [9, 0, 0, 0, 0, 0];
    /// Query the pending byte count; decode the reply with [`pending_bytes`].
    pub const POLL: [u8; 6] = [13, 0, 0, 0, 0, 0];

    pub(crate) fn cdb(op: u8, size: usize, bulk: bool) -> [u8; 6] {
        let [_, a, b, c] = (size as u32).to_be_bytes();
        [op, 0, a, b, c, if bulk { 0x80 } else { 0 }]
    }

    fn length_cdb(op: u8, size: usize) -> io::Result<[u8; 6]> {
        if size == 0 || size > 0xff_ffff {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "AKAI transfer length must be 1..=16777215 bytes",
            ));
        }
        Ok(cdb(op, size, false))
    }

    /// Build a CDB to send `size` MIDI bytes. Valid lengths are `1..=0xff_ffff`.
    pub fn send(size: usize) -> io::Result<[u8; 6]> {
        length_cdb(12, size)
    }
    /// Build a CDB to read `size` queued MIDI bytes. Valid lengths are `1..=0xff_ffff`.
    pub fn read(size: usize) -> io::Result<[u8; 6]> {
        length_cdb(14, size)
    }

    /// Decode the exactly three-byte, big-endian reply to [`POLL`].
    pub fn pending_bytes(data: &[u8]) -> io::Result<u32> {
        let [a, b, c] = *data else {
            return Err(crate::invalid(format!(
                "AKAI poll requires exactly 3 bytes, received {}",
                data.len()
            )));
        };
        Ok(u32::from_be_bytes([0, a, b, c]))
    }
}

const MAX_STREAM_FRAMES: u32 = 32_768;
/// Largest frame count encoded by the 24-bit sample transfer protocol.
pub const MAX_SAMPLE_FRAMES: u32 = 0xff_ffff;
/// Frames per channel reserved for sampler allocation overhead.
pub const RAM_RESERVE: usize = 8;
/// Target ID supported by the Hybrid CDC/SCP1 firmware.
pub const HYBRID_TARGET: u8 = 6;
const MAX_LINE: usize = 384;
const UPLOAD_WINDOW: usize = 8192;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Sampler window and SCSI block sizes for legacy CDC bulk PCM streaming.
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
    fn protocol(self) -> (&'static str, Capability, usize) {
        match self {
            Self::Standard => ("BPSR", Capability::BulkStream, 8192),
            Self::Block4KiB => ("BPSR4", Capability::BulkStream4k, 8192),
            Self::Wide => ("BPSRW", Capability::BulkStreamWide, 16384),
        }
    }
}

fn read_line(port: &mut (impl Read + ?Sized)) -> io::Result<Vec<u8>> {
    text::read_line(port, MAX_LINE - 1)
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

fn require(port: &mut (impl Read + Write + ?Sized), capability: Capability) -> io::Result<()> {
    writeln!(port, "{}", capability.probe())?;
    port.flush()?;
    expect(port, capability.reply())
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
    let (command, capability, window_bytes) = mode.protocol();
    require(port, capability)?;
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
    require(port, Capability::BulkUpload3)?;
    require(port, Capability::BulkBinary)?;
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
