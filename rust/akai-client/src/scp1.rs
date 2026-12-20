use std::io::{self, Read, Write};
use std::thread;
use std::time::{Duration, Instant};

use crate::{
    invalid,
    sample::{SampleInfo, SampleListEntry, SampleMemory},
    scsi_midi::{cdb, pending_bytes, DISABLE as LEAVE_BULK},
};

mod append;
pub(crate) use crate::sample::encode_name;
pub use append::{
    AppendError, AppendProgress, AppendResult, MetadataRequest, MidiSession, PreparedAppend,
    XlEffectsSnapshot,
};

const HEADER_BYTES: usize = 16;
const CHUNK_BYTES: usize = 2048;
const WINDOW_FRAMES: u32 = 32_768;
const BUFFERED_WINDOW_FRAMES: u32 = 8_192;
const PCM_FLAG: u16 = 0x40;
const FULL_PCM_FLAG: u16 = 0x80;
const PCM_64_BYTES: usize = 65_536;
const PCM_64_READ_CDB: [u8; 6] = [0x0e, 0, 1, 0, 0, 0x80];
const ENTER_BULK: [u8; 6] = [9, 0, 1, 1, 0, 0];

/// SCP1 PCM request window size for streaming downloads.
///
/// The default is 2 MiB. Larger windows change only the sampler SysEx request
/// range; SCSI reads still use the negotiated CP64 (64 KiB), CP32 (32 KiB),
/// CPI1 (16 KiB), or buffered fallback path. Buffered fallback keeps its
/// fixed 16 KiB window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PcmReadWindow {
    /// 64 KiB (32,768 mono 16-bit frames): the compatibility setting.
    KiB64,
    /// 128 KiB (65,536 frames).
    KiB128,
    /// 256 KiB (131,072 frames).
    KiB256,
    /// 512 KiB (262,144 frames).
    KiB512,
    /// 1 MiB (524,288 frames).
    MiB1,
    /// 2 MiB (1,048,576 frames): the default.
    #[default]
    MiB2,
}

impl PcmReadWindow {
    /// Window size in raw signed 16-bit mono PCM bytes.
    pub const fn bytes(self) -> usize {
        match self {
            Self::KiB64 => 64 * 1024,
            Self::KiB128 => 128 * 1024,
            Self::KiB256 => 256 * 1024,
            Self::KiB512 => 512 * 1024,
            Self::MiB1 => 1024 * 1024,
            Self::MiB2 => 2 * 1024 * 1024,
        }
    }

    /// Window size in signed 16-bit PCM frames.
    pub const fn frames(self) -> u32 {
        (self.bytes() / 2) as u32
    }
}

/// Number of SCP1 streaming PCM read CDBs sent before reading their replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PcmReadPipeline {
    /// One CDB per exchange (stop-and-wait).
    One,
    /// Two CDBs per exchange.
    Two,
    /// Four CDBs per exchange: the default.
    #[default]
    Four,
}

impl PcmReadPipeline {
    /// Pipeline depth as a CDB count.
    pub const fn depth(self) -> usize {
        match self {
            Self::One => 1,
            Self::Two => 2,
            Self::Four => 4,
        }
    }
}

/// SCP1 streaming PCM capability probe order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PcmReadProtocol {
    /// Probe CP64, then CP32, then CPI1. A probe is skipped only after a
    /// valid explicit unsupported reply. This is the default.
    #[default]
    Cp64Cp32Cpi1,
    /// Compatibility order: probe CP32, then CPI1, without probing CP64.
    Cp32Cpi1,
}

/// SCP1 connection policy selected before connecting or negotiating PCM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Scp1Config {
    /// Streaming capability probe order.
    pub pcm_protocol: PcmReadProtocol,
    /// Sampler SysEx request window for streaming reads.
    pub pcm_read_window: PcmReadWindow,
    /// Read CDB pipelining depth for streaming reads.
    pub pcm_read_pipeline: PcmReadPipeline,
}

impl Scp1Config {
    /// Previous behavior: CP32 then CPI1 probes, 64 KiB windows, pipeline 2.
    pub const fn compatibility() -> Self {
        Self {
            pcm_protocol: PcmReadProtocol::Cp32Cpi1,
            pcm_read_window: PcmReadWindow::KiB64,
            pcm_read_pipeline: PcmReadPipeline::Two,
        }
    }

    /// Set the streaming capability probe order.
    pub const fn with_pcm_protocol(mut self, protocol: PcmReadProtocol) -> Self {
        self.pcm_protocol = protocol;
        self
    }

    /// Set the streaming sampler request window.
    pub const fn with_pcm_read_window(mut self, window: PcmReadWindow) -> Self {
        self.pcm_read_window = window;
        self
    }

    /// Set the streaming read CDB pipeline depth.
    pub const fn with_pcm_read_pipeline(mut self, pipeline: PcmReadPipeline) -> Self {
        self.pcm_read_pipeline = pipeline;
        self
    }
}

/// Validated capabilities for an already-open SCP1 connection.
#[derive(Clone, Copy)]
pub struct Scp1Capabilities {
    target: u8,
    flags: u8,
    pcm_block_bytes: usize,
    buffered: bool,
    config: Scp1Config,
}

impl Scp1Capabilities {
    /// Whether SCP1 can stream large PIO DATA OUT commands.
    pub fn streaming_data_out(self) -> bool {
        self.flags & 0x0f == 0x0f
    }
}

/// SCP1 client borrowing an already-open, blocking raw CDC connection.
///
/// Set port I/O timeouts before connecting. Do not share the port with another
/// client. After a transfer error this client refuses further transfers: close and
/// reconnect the port before starting a new session. No transfer is retried.
pub struct Scp1Client<'a, P: Read + Write + ?Sized> {
    port: &'a mut P,
    target: u8,
    block_bytes: usize,
    next_tag: u32,
    failed: bool,
    caps: Option<u8>,
    buffered: bool,
    config: Scp1Config,
}

impl<'a, P: Read + Write + ?Sized> Scp1Client<'a, P> {
    /// Probe without selecting SCSI. Prefer 64 KiB streaming READs (CP64),
    /// then 32 KiB (CP32), then 16 KiB (CPI1), skipping only explicit negative
    /// replies. Legacy non-SCP1 and non-streaming firmware are not supported here.
    pub fn connect(port: &'a mut P, target: u8) -> io::Result<Self> {
        Self::connect_with_config(port, target, Scp1Config::default())
    }

    /// Like [`Self::connect`], with PCM negotiation/read settings selected
    /// before connecting. Use [`Scp1Config::compatibility`] for the previous
    /// CP32/CPI1, 64 KiB, pipeline-2 behavior.
    pub fn connect_with_config(
        port: &'a mut P,
        target: u8,
        config: Scp1Config,
    ) -> io::Result<Self> {
        let mut client = Self::new_with_config(port, target, config)?;
        client.negotiate_pcm(false)?;
        Ok(client)
    }

    /// Connect for metadata operations on a port already in SCP1 mode.
    /// Requires the base SCP1 protocol, not PCM streaming support. PCM methods
    /// on this connection return [`io::ErrorKind::Unsupported`].
    pub fn connect_metadata(port: &'a mut P, target: u8) -> io::Result<Self> {
        Self::connect_metadata_with_config(port, target, Scp1Config::default())
    }

    /// Like [`Self::connect_metadata`], retaining PCM read settings for a
    /// later [`Self::enable_pcm`] or session resume.
    pub fn connect_metadata_with_config(
        port: &'a mut P,
        target: u8,
        config: Scp1Config,
    ) -> io::Result<Self> {
        let mut client = Self::new_with_config(port, target, config)?;
        client.capabilities()?;
        Ok(client)
    }

    /// Switch a fresh idle Hybrid CDC port to SCP1 and connect without probing PCM.
    /// The caller still owns the port and must drop DTR and close it before using text again.
    pub fn connect_hybrid_metadata(port: &'a mut P, target: u8) -> io::Result<Self> {
        Self::connect_hybrid_metadata_with_config(port, target, Scp1Config::default())
    }

    /// Like [`Self::connect_hybrid_metadata`], with PCM read settings for a
    /// later [`Self::enable_pcm`] or session resume.
    pub fn connect_hybrid_metadata_with_config(
        port: &'a mut P,
        target: u8,
        config: Scp1Config,
    ) -> io::Result<Self> {
        Self::switch_to_scp1(port, target)?;
        Self::connect_metadata_with_config(port, target, config)
    }

    /// Obtain the validated base capabilities, plus the PCM mode if already
    /// negotiated, for adapters that temporarily release the client borrow.
    pub fn base_capabilities(&mut self) -> io::Result<Scp1Capabilities> {
        self.ensure_connected()?;
        let result = self.capabilities();
        self.failed = result.is_err();
        Ok(Scp1Capabilities {
            target: self.target,
            flags: result?,
            pcm_block_bytes: self.block_bytes,
            buffered: self.buffered,
            config: self.config,
        })
    }

    /// Resume metadata operations without probing base capabilities again.
    /// Only use the token from the *same* open port in SCP1 mode, after all
    /// previous requests completed successfully and left the sampler idle.
    pub fn resume_metadata(port: &'a mut P, caps: Scp1Capabilities) -> io::Result<Self> {
        let mut client = Self::new_with_config(port, caps.target, caps.config)?;
        client.caps = Some(caps.flags);
        Ok(client)
    }

    /// Resume a client with the PCM mode previously negotiated on this port.
    /// Like [`Self::resume_metadata`], the token is only valid on the same
    /// open, idle SCP1 port after successful operations. It does not recover
    /// a failed connection or perform any I/O. The selected window, pipeline
    /// and probe policy are retained.
    pub fn resume_session(port: &'a mut P, caps: Scp1Capabilities) -> io::Result<Self> {
        let mut client = Self::resume_metadata(port, caps)?;
        client.block_bytes = caps.pcm_block_bytes;
        client.buffered = caps.buffered;
        Ok(client)
    }

    /// Select the streaming PCM request window. The default is 2 MiB.
    /// This is host-side only and does not send any probe or command; it may be
    /// called before or after PCM negotiation. Buffered fallback keeps its
    /// fixed 16 KiB window. Resumed sessions retain the selected window.
    pub fn set_pcm_read_window(&mut self, window: PcmReadWindow) {
        self.config.pcm_read_window = window;
    }

    /// Return the selected streaming PCM request window, including on a
    /// metadata-only connection. Check [`Self::uses_buffered_pcm`] to see
    /// whether downloads currently use the buffered fallback.
    pub fn pcm_read_window(&self) -> PcmReadWindow {
        self.config.pcm_read_window
    }

    /// Select the streaming PCM read pipeline depth. The default is 4 CDBs.
    /// This is host-side only; buffered fallback remains sequential.
    pub fn set_pcm_read_pipeline(&mut self, pipeline: PcmReadPipeline) {
        self.config.pcm_read_pipeline = pipeline;
    }

    /// Return the selected streaming PCM read pipeline depth.
    pub fn pcm_read_pipeline(&self) -> PcmReadPipeline {
        self.config.pcm_read_pipeline
    }

    /// Return the configured streaming capability probe order.
    pub fn pcm_read_protocol(&self) -> PcmReadProtocol {
        self.config.pcm_protocol
    }

    /// Replace the PCM read settings before negotiation on a metadata-only
    /// connection. After PCM has been negotiated, use the individual window
    /// and pipeline setters; protocol changes require a new connection.
    pub fn set_pcm_read_config(&mut self, config: Scp1Config) -> io::Result<()> {
        if self.block_bytes != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "PCM already negotiated; reconnect to change the probe protocol",
            ));
        }
        self.config = config;
        Ok(())
    }

    /// True if PCM is enabled and every configured streaming probe selected
    /// buffered PCM.
    pub fn uses_buffered_pcm(&self) -> bool {
        self.buffered
    }

    /// Open a session on a port already in SCP1 mode. Use buffered PCM only
    /// if every configured streaming probe returns a valid negative reply.
    pub fn connect_session(port: &'a mut P, target: u8) -> io::Result<Self> {
        Self::connect_session_with_config(port, target, Scp1Config::default())
    }

    /// Like [`Self::connect_session`], with PCM negotiation/read settings
    /// selected before connecting.
    pub fn connect_session_with_config(
        port: &'a mut P,
        target: u8,
        config: Scp1Config,
    ) -> io::Result<Self> {
        let mut client = Self::new_with_config(port, target, config)?;
        client.capabilities()?;
        client.enable_pcm()?;
        Ok(client)
    }

    /// Enable PCM on an existing metadata session without reopening it. Useful
    /// after read-only preflight. Repeated calls do not probe again.
    pub fn enable_pcm(&mut self) -> io::Result<()> {
        self.ensure_connected()?;
        if self.block_bytes != 0 {
            return Ok(());
        }
        let negotiated = self.negotiate_pcm(true);
        self.failed = negotiated.is_err();
        negotiated
    }

    /// Switch a fresh Hybrid port to SCP1, then negotiate a full session.
    /// Close and drop DTR after use or failure; never fall back to text.
    pub fn connect_hybrid_session(port: &'a mut P, target: u8) -> io::Result<Self> {
        Self::connect_hybrid_session_with_config(port, target, Scp1Config::default())
    }

    /// Like [`Self::connect_hybrid_session`], with PCM negotiation/read
    /// settings selected before connecting.
    pub fn connect_hybrid_session_with_config(
        port: &'a mut P,
        target: u8,
        config: Scp1Config,
    ) -> io::Result<Self> {
        Self::switch_to_scp1(port, target)?;
        Self::connect_session_with_config(port, target, config)
    }

    fn new_with_config(port: &'a mut P, target: u8, config: Scp1Config) -> io::Result<Self> {
        if target > 7 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid SCSI target",
            ));
        }
        Ok(Self {
            port,
            target,
            block_bytes: 0,
            next_tag: 0,
            failed: false,
            caps: None,
            buffered: false,
            config,
        })
    }

    /// Enter SCP1 on a fresh, idle CDC connection to dual-mode firmware.
    /// On error, drop DTR and close the port before sending anything else.
    /// On success, drop DTR and close after the last SCP1 operation; only a
    /// new connection may send legacy AKAI commands again.
    pub fn connect_hybrid(port: &'a mut P, target: u8) -> io::Result<Self> {
        Self::connect_hybrid_with_config(port, target, Scp1Config::default())
    }

    /// Like [`Self::connect_hybrid`], with PCM negotiation/read settings
    /// selected before connecting.
    pub fn connect_hybrid_with_config(
        port: &'a mut P,
        target: u8,
        config: Scp1Config,
    ) -> io::Result<Self> {
        Self::switch_to_scp1(port, target)?;
        Self::connect_with_config(port, target, config)
    }

    /// Switch an idle Hybrid port to SCP1 without probing any capabilities.
    /// `SCP1BEGIN` is one-way: never send CDC text on this connection again,
    /// even when the acknowledgement is lost. Drop DTR, close the port and
    /// wait [`crate::HYBRID_TEARDOWN`] before reopening it.
    pub fn switch_to_scp1(port: &mut P, target: u8) -> io::Result<()> {
        if target > 7 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid SCSI target",
            ));
        }
        port.write_all(b"SCP1BEGIN\n")?;
        port.flush()?;
        let mut reply = [0; b"OK SCP1-1\n".len()];
        port.read_exact(&mut reply)?;
        if &reply != b"OK SCP1-1\n" {
            return Err(invalid(
                "dual-mode firmware did not acknowledge the SCP1 switch",
            ));
        }
        Ok(())
    }

    /// Download a range in sample frames as raw signed 16-bit little-endian PCM.
    /// Each sampler window is at most the selected [`PcmReadWindow`] (2 MiB by
    /// default; buffered fallback stays at 16 KiB). Up to the selected
    /// [`PcmReadPipeline`] read CDBs are pipelined per exchange (4 by default;
    /// buffered fallback stays sequential). No partial result is returned. The
    /// caller supplies the range from its sample inventory.
    pub fn download_pcm(
        &mut self,
        slot: u8,
        frame_offset: u32,
        frames: u32,
    ) -> io::Result<Vec<u8>> {
        self.ensure_pcm()?;
        check_range(frame_offset, frames)?;
        let result = self.download(slot, frame_offset, frames);
        self.failed = result.is_err();
        result
    }

    /// Verify a range against expected raw signed 16-bit little-endian PCM.
    /// `expected.len()` must be nonzero, even, and within the valid sample
    /// range. Data is compared one selected window at a time in a reusable
    /// bounded scratch buffer (at most the selected window size, 2 MiB worst
    /// case; 16 KiB for buffered fallback), never as a full-sample allocation.
    /// This keeps memory bounded when verifying many uploaded slots on one
    /// session. A mismatch returns [`io::ErrorKind::InvalidData`] naming the
    /// first differing absolute frame. A transfer error or mismatch invalidates
    /// the session; invalid input is rejected before any I/O.
    pub fn verify_pcm(&mut self, slot: u8, frame_offset: u32, expected: &[u8]) -> io::Result<()> {
        self.ensure_pcm()?;
        if expected.is_empty() || expected.len() & 1 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected PCM must be a nonempty, even byte count",
            ));
        }
        let frames = u32::try_from(expected.len() / 2)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid PCM frame range"))?;
        check_range(frame_offset, frames)?;
        let result = self.verify(slot, frame_offset, expected);
        self.failed = result.is_err();
        result
    }

    fn ensure_connected(&self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "SCP1 session failed; reconnect",
            ));
        }
        Ok(())
    }

    fn ensure_pcm(&self) -> io::Result<()> {
        self.ensure_connected()?;
        if self.block_bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "SCP1 connection is metadata-only",
            ));
        }
        Ok(())
    }

    fn negotiate_pcm(&mut self, allow_buffered: bool) -> io::Result<()> {
        let streaming = match self.config.pcm_protocol {
            PcmReadProtocol::Cp64Cp32Cpi1 => {
                if self.probe(*b"CP64", (PCM_FLAG | FULL_PCM_FLAG) as u8)? {
                    Some(PCM_64_BYTES)
                } else if self.probe(*b"CP32", PCM_FLAG as u8)? {
                    Some(32_768)
                } else if self.probe(*b"CPI1", PCM_FLAG as u8)? {
                    Some(16_384)
                } else {
                    None
                }
            }
            PcmReadProtocol::Cp32Cpi1 => {
                if self.probe(*b"CP32", PCM_FLAG as u8)? {
                    Some(32_768)
                } else if self.probe(*b"CPI1", PCM_FLAG as u8)? {
                    Some(16_384)
                } else {
                    None
                }
            }
        };
        if let Some(block_bytes) = streaming {
            self.block_bytes = block_bytes;
            self.buffered = false;
            Ok(())
        } else if allow_buffered {
            self.block_bytes = 4_096;
            self.buffered = true;
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "SCP1 PCM streaming unavailable",
            ))
        }
    }

    fn effective_window_frames(&self) -> u32 {
        if self.buffered {
            BUFFERED_WINDOW_FRAMES
        } else {
            self.config.pcm_read_window.frames()
        }
    }

    fn download(&mut self, slot: u8, mut offset: u32, mut frames: u32) -> io::Result<Vec<u8>> {
        let mut pcm = Vec::with_capacity(frames as usize * 2);
        let window = self.effective_window_frames();
        while frames != 0 {
            let count = frames.min(window);
            let bytes = count as usize * 2;
            let start = pcm.len();
            pcm.resize(start + bytes, 0);
            self.download_window(slot, offset, count, &mut pcm[start..])?;
            offset += count;
            frames -= count;
        }
        Ok(pcm)
    }

    fn verify(&mut self, slot: u8, mut frame_offset: u32, expected: &[u8]) -> io::Result<()> {
        let window_bytes = (self.effective_window_frames() as usize) * 2;
        let mut scratch = vec![0; expected.len().min(window_bytes)];
        let mut position = 0;
        while position < expected.len() {
            let bytes = (expected.len() - position).min(scratch.len());
            let count = (bytes / 2) as u32;
            self.download_window(slot, frame_offset, count, &mut scratch[..bytes])?;
            let actual = &scratch[..bytes];
            let expected_window = &expected[position..position + bytes];
            if actual != expected_window {
                let first = actual
                    .iter()
                    .zip(expected_window)
                    .position(|(actual, expected)| actual != expected)
                    .unwrap_or(0);
                return Err(invalid(format!(
                    "uploaded PCM differs on readback from frame {}",
                    frame_offset + (first / 2) as u32
                )));
            }
            position += bytes;
            frame_offset += count;
        }
        Ok(())
    }

    fn download_window(
        &mut self,
        slot: u8,
        offset: u32,
        count: u32,
        pcm: &mut [u8],
    ) -> io::Result<()> {
        debug_assert_eq!(pcm.len(), count as usize * 2);
        self.control(ENTER_BULK, &[], &mut [])?;
        if self.pending(false)? != 0 {
            return self.leave_with_error(invalid("sampler MIDI queue is not empty"));
        }

        let mut request = [0; 18];
        request[..5].copy_from_slice(&[0xf0, 0x47, 0, 0x0c, 0x48]);
        septets(slot.into(), &mut request[5..7]);
        septets(offset, &mut request[7..11]);
        septets(count, &mut request[11..15]);
        request[15..].copy_from_slice(&[1, 0, 0xf7]);
        self.control(cdb(0x0c, request.len(), false), &request, &mut [])?;

        let bytes = count as usize * 2;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let advertised = self.pending(true)?;
            if advertised == bytes {
                break;
            }
            if advertised != 0 {
                return self.leave_with_error(invalid(format!(
                    "sampler advertised {advertised} PCM bytes, expected {bytes}"
                )));
            }
            if Instant::now() >= deadline {
                return self.leave_with_error(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "sampler PCM not ready",
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }

        if self.buffered {
            for block in pcm.chunks_mut(self.block_bytes) {
                self.control(cdb(0x0e, block.len(), true), &[], block)?;
            }
        } else {
            let mut blocks = Vec::new();
            let mut start = 0;
            while start < pcm.len() {
                let remaining = pcm.len() - start;
                let (len, full) =
                    if self.block_bytes == PCM_64_BYTES && remaining >= PCM_64_BYTES {
                        (PCM_64_BYTES, true)
                    } else {
                        let limit = if self.block_bytes == PCM_64_BYTES {
                            PCM_64_BYTES / 2
                        } else {
                            self.block_bytes
                        };
                        (remaining.min(limit), false)
                    };
                blocks.push((start, len, full));
                start += len;
            }
            let pipeline = self.config.pcm_read_pipeline.depth();
            for batch in blocks.chunks(pipeline) {
                let mut sent = Vec::with_capacity(batch.len());
                for (index, &(start, len, full)) in batch.iter().enumerate() {
                    let tag = self.tag();
                    self.send_pcm_read(tag, len, full, index != 0)?;
                    sent.push((tag, start, len));
                }
                self.port.flush()?;
                for (tag, start, len) in sent {
                    self.receive_pcm(tag, &mut pcm[start..start + len])?;
                }
            }
        }
        self.control(LEAVE_BULK, &[], &mut [])?;
        Ok(())
    }

    fn leave_with_error<T>(&mut self, error: io::Error) -> io::Result<T> {
        // Only used after a fully validated reply with no requests in flight.
        if let Err(cleanup) = self.control(LEAVE_BULK, &[], &mut []) {
            return Err(io::Error::new(
                error.kind(),
                format!("{error}; leaving Bulk mode failed: {cleanup}"),
            ));
        }
        Err(error)
    }

    fn probe(&mut self, tag: [u8; 4], supported_flag: u8) -> io::Result<bool> {
        self.port.write_all(&request_header(tag, 0, 0, 0, 0, 0))?;
        self.port.flush()?;
        let reply = self.header()?;
        let flags = reply[11];
        if flags != 0 && flags != supported_flag {
            return Err(invalid("invalid SCP1 capability reply"));
        }
        if reply != reply_header(tag, 0xff, 0xff, flags, 0, 0) {
            return Err(invalid("invalid SCP1 capability reply"));
        }
        Ok(flags == supported_flag)
    }

    fn tag(&mut self) -> [u8; 4] {
        let tag = self.next_tag.to_le_bytes();
        self.next_tag = self.next_tag.wrapping_add(1);
        tag
    }

    fn header(&mut self) -> io::Result<[u8; HEADER_BYTES]> {
        let mut header = [0; HEADER_BYTES];
        self.port.read_exact(&mut header)?;
        Ok(header)
    }

    fn send(
        &mut self,
        tag: [u8; 4],
        cdb: [u8; 6],
        input: usize,
        output: &[u8],
        flags: u16,
    ) -> io::Result<()> {
        let mut frame = [0; HEADER_BYTES + 6];
        frame[..HEADER_BYTES].copy_from_slice(&request_header(
            tag,
            self.target,
            6,
            input,
            output.len(),
            flags,
        ));
        frame[HEADER_BYTES..].copy_from_slice(&cdb);
        self.port.write_all(&frame)?;
        if !output.is_empty() {
            self.port.write_all(output)?;
        }
        Ok(())
    }

    fn control(&mut self, cdb: [u8; 6], output: &[u8], input: &mut [u8]) -> io::Result<()> {
        self.ensure_connected()?;
        let result = self.control_request(cdb, output, input);
        self.failed = result.is_err();
        result
    }

    fn control_request(&mut self, cdb: [u8; 6], output: &[u8], input: &mut [u8]) -> io::Result<()> {
        let tag = self.tag();
        self.send(tag, cdb, input.len(), output, 0)?;
        self.port.flush()?;
        let reply = self.header()?;
        if reply != reply_header(tag, 0, 0, 0, input.len(), output.len()) {
            return Err(invalid(format!(
                "invalid SCP1 control reply for CDB {:02x}: {reply:02x?}",
                cdb[0]
            )));
        }
        self.port.read_exact(input)
    }

    fn pending(&mut self, bulk: bool) -> io::Result<usize> {
        let mut size = [0; 3];
        self.control(cdb(0x0d, 0, bulk), &[], &mut size)?;
        pending_bytes(&size).map(|size| size as usize)
    }

    fn send_pcm_read(
        &mut self,
        tag: [u8; 4],
        size: usize,
        full: bool,
        dependent: bool,
    ) -> io::Result<()> {
        let flags = PCM_FLAG | if full { FULL_PCM_FLAG } else { 0 } | u16::from(dependent);
        if full {
            debug_assert_eq!(size, PCM_64_BYTES);
            self.send(tag, PCM_64_READ_CDB, 0, &[], flags)
        } else {
            debug_assert!((1..=PCM_64_BYTES / 2).contains(&size));
            self.send(tag, cdb(0x0e, size, true), size, &[], flags)
        }
    }

    fn receive_pcm(&mut self, tag: [u8; 4], data: &mut [u8]) -> io::Result<()> {
        let full = data.len() == PCM_64_BYTES;
        let mut offset = 0;
        loop {
            let header = self.header()?;
            if &header[..4] != b"SPD1" {
                let expected = if full {
                    reply_header(tag, 0, 0, (PCM_FLAG | FULL_PCM_FLAG) as u8, 0, 0)
                } else {
                    reply_header(tag, 0, 0, PCM_FLAG as u8, offset, 0)
                };
                if offset == data.len() && header == expected {
                    return Ok(());
                }
                return Err(invalid(format!(
                    "SCP1 PCM not committed ({offset}/{} bytes): {header:02x?}",
                    data.len()
                )));
            }
            let size = usize::from(u16::from_le_bytes([header[12], header[13]]));
            let offset_matches = u16::try_from(offset)
                .is_ok_and(|expected| header[14..16] == expected.to_le_bytes());
            if header[4..8] != tag
                || header[8..12] != [0; 4]
                || !offset_matches
                || size == 0
                || size > CHUNK_BYTES
                || size > data.len() - offset
            {
                return Err(invalid(format!("invalid SCP1 PCM chunk: {header:02x?}")));
            }
            self.port.read_exact(&mut data[offset..offset + size])?;
            offset += size;
        }
    }
}

fn check_range(frame_offset: u32, frames: u32) -> io::Result<()> {
    if frames == 0
        || frames > super::MAX_SAMPLE_FRAMES
        || frame_offset > super::MAX_SAMPLE_FRAMES - frames
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid PCM frame range",
        ));
    }
    Ok(())
}

fn septets(mut value: u32, bytes: &mut [u8]) {
    for byte in bytes {
        *byte = (value & 0x7f) as u8;
        value >>= 7;
    }
}

fn request_header(
    tag: [u8; 4],
    target: u8,
    cdb_len: u8,
    input: usize,
    output: usize,
    flags: u16,
) -> [u8; HEADER_BYTES] {
    let mut h = [0; HEADER_BYTES];
    h[..4].copy_from_slice(b"SCP1");
    h[4..8].copy_from_slice(&tag);
    h[8..10].copy_from_slice(&[target, cdb_len]);
    h[10..12].copy_from_slice(&(input as u16).to_le_bytes());
    h[12..14].copy_from_slice(&(output as u16).to_le_bytes());
    h[14..16].copy_from_slice(&flags.to_le_bytes());
    h
}

fn reply_header(
    tag: [u8; 4],
    status: u8,
    message: u8,
    flags: u8,
    input: usize,
    output: usize,
) -> [u8; HEADER_BYTES] {
    let mut h = [0; HEADER_BYTES];
    h[..4].copy_from_slice(b"SPR1");
    h[4..8].copy_from_slice(&tag);
    h[9..12].copy_from_slice(&[status, message, flags]);
    h[12..14].copy_from_slice(&(input as u16).to_le_bytes());
    h[14..16].copy_from_slice(&(output as u16).to_le_bytes());
    h
}

/// Send only PCM in the session opened by SCP1WRITE. The firmware owns Bulk
/// mode and returns to text after the final successful reply.
pub(crate) const PREPARED_BLOCK_BYTES: usize = 65_536;

pub(crate) fn write_prepared_block(
    port: &mut (impl Read + Write + ?Sized),
    block_index: usize,
    block: &[u8],
) -> io::Result<()> {
    let tag = (block_index as u32 + 1).to_le_bytes();
    let flags = if block.len() > 8192 { 0x0e } else { 0 };
    let mut frame = [0; HEADER_BYTES + 6];
    frame[..HEADER_BYTES].copy_from_slice(&request_header(tag, 6, 6, 0, block.len(), flags));
    frame[HEADER_BYTES..].copy_from_slice(&cdb(0x0c, block.len(), true));
    port.write_all(&frame)?;
    port.write_all(block)?;
    port.flush()?;
    let mut reply = [0; HEADER_BYTES];
    port.read_exact(&mut reply)?;
    let full_count = if block.len() == PREPARED_BLOCK_BYTES {
        2
    } else {
        0
    };
    if reply != reply_header(tag, 0, 0, full_count, 0, block.len()) {
        return Err(invalid(format!(
            "SCP1 prepared PCM block {} or Bulk exit failed: {reply:02x?}",
            block_index + 1
        )));
    }
    Ok(())
}
