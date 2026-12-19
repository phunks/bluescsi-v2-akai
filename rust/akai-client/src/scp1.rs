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
const PCM_FLAG: u16 = 0x40;
const ENTER_BULK: [u8; 6] = [9, 0, 1, 1, 0, 0];

/// Validated capabilities for an already-open SCP1 connection.
#[derive(Clone, Copy)]
pub struct Scp1Capabilities {
    target: u8,
    flags: u8,
    pcm_block_bytes: usize,
    buffered: bool,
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
}

impl<'a, P: Read + Write + ?Sized> Scp1Client<'a, P> {
    /// Probe without selecting SCSI. Prefer 32 KiB streaming READs, and use
    /// 16 KiB streaming READs only if the 32 KiB capability is explicitly absent.
    /// Legacy non-SCP1 and non-streaming firmware are not supported here.
    pub fn connect(port: &'a mut P, target: u8) -> io::Result<Self> {
        let mut client = Self::new(port, target)?;
        client.block_bytes = if client.probe(*b"CP32")? {
            32768
        } else if client.probe(*b"CPI1")? {
            16384
        } else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "SCP1 PCM streaming unavailable",
            ));
        };
        Ok(client)
    }

    /// Connect for metadata operations on a port already in SCP1 mode.
    /// Requires the base SCP1 protocol, not PCM streaming support. PCM methods
    /// on this connection return [`io::ErrorKind::Unsupported`].
    pub fn connect_metadata(port: &'a mut P, target: u8) -> io::Result<Self> {
        let mut client = Self::new(port, target)?;
        client.capabilities()?;
        Ok(client)
    }

    /// Switch a fresh idle Hybrid CDC port to SCP1 and connect without probing PCM.
    /// The caller still owns the port and must drop DTR and close it before using text again.
    pub fn connect_hybrid_metadata(port: &'a mut P, target: u8) -> io::Result<Self> {
        Self::switch_to_scp1(port, target)?;
        Self::connect_metadata(port, target)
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
        })
    }

    /// Resume metadata operations without probing base capabilities again.
    /// Only use the token from the *same* open port in SCP1 mode, after all
    /// previous requests completed successfully and left the sampler idle.
    pub fn resume_metadata(port: &'a mut P, caps: Scp1Capabilities) -> io::Result<Self> {
        let mut client = Self::new(port, caps.target)?;
        client.caps = Some(caps.flags);
        Ok(client)
    }

    /// Resume a client with the PCM mode previously negotiated on this port.
    /// Like [`Self::resume_metadata`], the token is only valid on the same
    /// open, idle SCP1 port after successful operations. It does not recover
    /// a failed connection or perform any I/O.
    pub fn resume_session(port: &'a mut P, caps: Scp1Capabilities) -> io::Result<Self> {
        let mut client = Self::resume_metadata(port, caps)?;
        client.block_bytes = caps.pcm_block_bytes;
        client.buffered = caps.buffered;
        Ok(client)
    }

    /// True if PCM is enabled and both streaming probes selected buffered PCM.
    pub fn uses_buffered_pcm(&self) -> bool {
        self.buffered
    }

    /// Open a session on a port already in SCP1 mode. Use buffered PCM only
    /// if both streaming probes return valid negative replies.
    pub fn connect_session(port: &'a mut P, target: u8) -> io::Result<Self> {
        let mut client = Self::new(port, target)?;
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
        let negotiated: io::Result<_> = (|| {
            if self.probe(*b"CP32")? {
                Ok((32768, false))
            } else if self.probe(*b"CPI1")? {
                Ok((16384, false))
            } else {
                Ok((4096, true))
            }
        })();
        self.failed = negotiated.is_err();
        (self.block_bytes, self.buffered) = negotiated?;
        Ok(())
    }

    /// Switch a fresh Hybrid port to SCP1, then negotiate a full session.
    /// Close and drop DTR after use or failure; never fall back to text.
    pub fn connect_hybrid_session(port: &'a mut P, target: u8) -> io::Result<Self> {
        Self::switch_to_scp1(port, target)?;
        Self::connect_session(port, target)
    }

    fn new(port: &'a mut P, target: u8) -> io::Result<Self> {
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
        })
    }

    /// Enter SCP1 on a fresh, idle CDC connection to dual-mode firmware.
    /// On error, drop DTR and close the port before sending anything else.
    /// On success, drop DTR and close after the last SCP1 operation; only a
    /// new connection may send legacy AKAI commands again.
    pub fn connect_hybrid(port: &'a mut P, target: u8) -> io::Result<Self> {
        Self::switch_to_scp1(port, target)?;
        Self::connect(port, target)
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
    /// Each sampler window is at most 64 KiB; no partial result is returned.
    /// The caller supplies the range from its sample inventory.
    pub fn download_pcm(
        &mut self,
        slot: u8,
        frame_offset: u32,
        frames: u32,
    ) -> io::Result<Vec<u8>> {
        self.ensure_pcm()?;
        if frames == 0
            || frames > super::MAX_SAMPLE_FRAMES
            || frame_offset > super::MAX_SAMPLE_FRAMES - frames
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid PCM frame range",
            ));
        }
        let result = self.download(slot, frame_offset, frames);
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

    fn download(&mut self, slot: u8, mut offset: u32, mut frames: u32) -> io::Result<Vec<u8>> {
        let mut pcm = Vec::with_capacity(frames as usize * 2);
        while frames != 0 {
            let count = frames.min(if self.buffered { 8192 } else { WINDOW_FRAMES });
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

            let start = pcm.len();
            pcm.resize(start + bytes, 0);
            let mut blocks = pcm[start..].chunks_mut(self.block_bytes);
            while let Some(first) = blocks.next() {
                if self.buffered {
                    self.control(cdb(0x0e, first.len(), true), &[], first)?;
                } else {
                    self.read_pair(first, blocks.next())?;
                }
            }
            self.control(LEAVE_BULK, &[], &mut [])?;
            offset += count;
            frames -= count;
        }
        Ok(pcm)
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

    fn probe(&mut self, tag: [u8; 4]) -> io::Result<bool> {
        self.port.write_all(&request_header(tag, 0, 0, 0, 0, 0))?;
        self.port.flush()?;
        let reply = self.header()?;
        if !matches!(reply[11], 0 | 64) || reply != reply_header(tag, 0xff, 0xff, reply[11], 0, 0) {
            return Err(invalid("invalid SCP1 capability reply"));
        }
        Ok(reply[11] != 0)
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

    fn read_pair(&mut self, first: &mut [u8], second: Option<&mut [u8]>) -> io::Result<()> {
        let first_tag = self.tag();
        self.send(
            first_tag,
            cdb(0x0e, first.len(), true),
            first.len(),
            &[],
            PCM_FLAG,
        )?;
        // Only two small request headers are sent before reading replies. The
        // second CDB depends on final GOOD and exact length of the first.
        let second = if let Some(data) = second {
            let tag = self.tag();
            self.send(
                tag,
                cdb(0x0e, data.len(), true),
                data.len(),
                &[],
                PCM_FLAG | 1,
            )?;
            Some((tag, data))
        } else {
            None
        };
        self.port.flush()?;
        self.receive_pcm(first_tag, first)?;
        if let Some((tag, data)) = second {
            self.receive_pcm(tag, data)?;
        }
        Ok(())
    }

    fn receive_pcm(&mut self, tag: [u8; 4], data: &mut [u8]) -> io::Result<()> {
        let mut offset = 0;
        loop {
            let header = self.header()?;
            if &header[..4] != b"SPD1" {
                if offset == data.len()
                    && header == reply_header(tag, 0, 0, PCM_FLAG as u8, offset, 0)
                {
                    return Ok(());
                }
                return Err(invalid(format!(
                    "SCP1 PCM not committed ({offset}/{} bytes): {header:02x?}",
                    data.len()
                )));
            }
            let size = usize::from(u16::from_le_bytes([header[12], header[13]]));
            if header[4..8] != tag
                || header[8..12] != [0; 4]
                || header[14..16] != (offset as u16).to_le_bytes()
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
