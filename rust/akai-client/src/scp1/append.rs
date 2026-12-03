use super::{
    cdb, invalid, reply_header, request_header, septets, SampleInfo, SampleListEntry, SampleMemory,
    Scp1Client, ENTER_BULK, LEAVE_BULK,
};
use crate::sample::{self, slot_septets, GroupedSampleEntry, ALPHABET, NO_HEADER};
use std::io::{self, Read, Write};
use std::thread;
use std::time::{Duration, Instant};

const ENTER_MIDI: [u8; 6] = [9, 0, 1, 0, 0, 0];
const LARGE_OUT: usize = 65536;
const MAX_SYSEX: usize = 4096;
const RAM_RESERVE: u32 = 8; // Leave room for the sampler's allocation overhead.
                            // Conservative write limit for the S2000/S3000 workflow. Read APIs still
                            // accept slot 255; it is not an append destination until verified on hardware.
const MAX_APPEND_SAMPLES: usize = 255;

#[derive(Clone, Copy)]
enum HeaderCheck {
    Mono,
    StereoLeft,
    StereoRight,
}

impl HeaderCheck {
    fn matches(self, header: &[u8]) -> bool {
        match self {
            Self::Mono => header[0] == 3 && header[136..138] == [255; 2],
            Self::StereoLeft => {
                header.len() == 192 && header[0] == 3 && header[136..138] == [255; 2]
            }
            // The sampler can set SSPAIR automatically when R is created.
            // The enclosing stereo operation must verify both links against the Zones.
            Self::StereoRight => header.len() == 192 && matches!(header[0], 3 | 0x83),
        }
    }
}

/// Read-only snapshot for a later mono append. It does not reserve RAM.
#[derive(Debug)]
pub struct PreparedAppend {
    target: u8,
    names: Vec<[u8; 12]>,
    entries: Vec<SampleListEntry>,
    slot: u8,
    max_frames: u32,
}

impl PreparedAppend {
    pub fn slot(&self) -> u8 {
        self.slot
    }

    pub fn max_frames(&self) -> u32 {
        self.max_frames
    }

    /// Current sample names, e.g. for choosing a unique destination name.
    pub fn entries(&self) -> &[SampleListEntry] {
        &self.entries
    }
}

/// Acknowledged progress for a prepared append, in mono PCM frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendProgress {
    BeforeWrite {
        total_frames: u32,
    },
    Writing {
        frames_written: u32,
        total_frames: u32,
        blocks_written: usize,
        total_blocks: usize,
    },
    Verifying {
        total_frames: u32,
    },
}

/// Successfully written and verified sample. `header` is decoded, not SysEx.
#[derive(Debug, PartialEq, Eq)]
pub struct AppendResult {
    pub slot: u8,
    pub header: Vec<u8>,
}

/// Failure of a prepared append. No failed append is retried or rolled back.
#[derive(Debug)]
pub struct AppendError {
    pub error: io::Error,
    pub ram_may_have_changed: bool,
    pub cancelled: bool,
}

impl std::fmt::Display for AppendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)?;
        if self.ram_may_have_changed {
            f.write_str("; sample RAM may have changed, reconnect and inspect it")?;
        }
        Ok(())
    }
}

impl std::error::Error for AppendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

#[derive(Default)]
struct AppendState {
    ram_may_have_changed: bool,
    cancelled: bool,
}

impl AppendState {
    fn cancel(&mut self) -> io::Error {
        self.cancelled = true;
        io::Error::new(io::ErrorKind::Interrupted, "SCP1 append cancelled")
    }

    fn error(&self, error: io::Error) -> AppendError {
        AppendError {
            error,
            ram_may_have_changed: self.ram_may_have_changed,
            cancelled: self.cancelled,
        }
    }
}

struct MonoAppend<'a> {
    name: [u8; 12],
    rate: u16,
    pcm: &'a [u8],
    frames: u32,
}

impl<'a> MonoAppend<'a> {
    fn new(name: &str, rate: u16, pcm: &'a [u8]) -> io::Result<Self> {
        let name = encode_name(name)?;
        let frames = pcm.len() / 2;
        if !matches!(rate, 11025 | 22050 | 44100)
            || pcm.len() & 1 != 0
            || frames == 0
            || frames > crate::MAX_SAMPLE_FRAMES as usize
        {
            return Err(input_error("invalid mono PCM length or sample rate"));
        }
        Ok(Self {
            name,
            rate,
            pcm,
            frames: frames as u32,
        })
    }
}

impl<P: Read + Write + ?Sized> Scp1Client<'_, P> {
    /// Read the current sample list in slot order without modifying sampler RAM.
    /// An empty inventory returns an empty vector. Does not read sample headers.
    pub fn list_samples(&mut self) -> io::Result<Vec<SampleListEntry>> {
        self.ensure_connected()?;
        let result = self.names().and_then(sample::list_entries);
        self.failed = result.is_err();
        result
    }

    /// Group uniquely named `-L`/`-R` candidates with two XL stereo tags at
    /// their first position in LIST. Only candidate headers are read; partner
    /// pointers are not verified. Keep the sampler inventory unchanged during the scan.
    pub fn list_samples_grouped(&mut self) -> io::Result<Vec<GroupedSampleEntry>> {
        let entries = self.list_samples()?;
        let result = sample::group_entries(entries, |slot| self.sample_info(slot));
        self.failed = result.is_err();
        result
    }

    /// Read one sample header. `None` requires the exact AKAI no-header reply.
    pub fn sample_info(&mut self, slot: u8) -> io::Result<Option<SampleInfo>> {
        self.ensure_connected()?;
        let result = self
            .metadata(0x0a, &slot_septets(slot))
            .and_then(|reply| sample::info(&reply, slot));
        self.failed = result.is_err();
        result
    }

    /// Read available sample RAM and header blocks.
    pub fn sample_memory(&mut self) -> io::Result<SampleMemory> {
        self.ensure_connected()?;
        let result = self
            .metadata(0, &[])
            .and_then(|reply| sample::memory(&reply));
        self.failed = result.is_err();
        result
    }

    /// Check the append slot and available RAM without modifying the sampler.
    /// The maximum accounts for the SCP1 frame limit and an eight-frame RAM
    /// margin. The caller must still ask for confirmation before trimming PCM.
    #[deprecated(
        note = "Preflight for deprecated direct SCP1 upload; use the SCP1WRITE split-control workflow"
    )]
    pub fn prepare_append(&mut self) -> io::Result<PreparedAppend> {
        self.ensure_connected()?;
        let result = (|| {
            let names = self.names()?;
            let entries = sample::list_entries(names.clone())?;
            if entries
                .iter()
                .any(|entry| entry.name.is_empty() || entry.name.contains('?'))
            {
                return Err(invalid("blank or unsupported name in AKAI sample list"));
            }
            let (slot, max_frames) = self.check_candidate(&names, 1, RAM_RESERVE)?;
            Ok(PreparedAppend {
                target: self.target,
                names,
                entries,
                slot,
                max_frames,
            })
        })();
        self.failed = result.is_err();
        result
    }

    /// Revalidate and execute an explicitly sized mono append. The caller must
    /// have exclusive control of the sampler during execution. The plan is
    /// not a reservation and may be used after reconnecting to the same sampler.
    ///
    /// Return `Break(())` from `progress` to stop before the header or after a
    /// non-final PCM block has been acknowledged. After the final block, the
    /// client always finishes verification. No rollback is attempted.
    #[deprecated(
        note = "Direct SCP1 header + PCM upload is deprecated; use SCP1WRITE for the header and SCP1 for PCM"
    )]
    pub fn append_prepared(
        &mut self,
        plan: &PreparedAppend,
        name: &str,
        sample_rate: u16,
        pcm: &[u8],
        mut progress: impl FnMut(AppendProgress) -> std::ops::ControlFlow<()>,
    ) -> Result<AppendResult, AppendError> {
        let mut state = AppendState::default();
        let mono = self
            .ensure_pcm()
            .and_then(|()| MonoAppend::new(name, sample_rate, pcm))
            .map_err(|error| state.error(error))?;
        if plan.target != self.target || mono.frames > plan.max_frames {
            return Err(state.error(input_error(
                "append does not match the prepared target or frame limit",
            )));
        }

        let result = (|| {
            let flags = self.capabilities()?;
            let names = self.names()?;
            if names != plan.names {
                return Err(invalid("sample list changed since append preparation"));
            }
            if names.contains(&mono.name) {
                return Err(invalid("sample name already exists"));
            }
            let (slot, _) = self.check_candidate(&names, mono.frames, RAM_RESERVE)?;
            let result = self.write_and_verify(
                slot,
                &mono,
                flags,
                HeaderCheck::Mono,
                &mut state,
                &mut progress,
                None,
            )?;
            let mut expected = names;
            expected.push(mono.name);
            if self.names()? != expected {
                return Err(invalid("sample list does not match verified append"));
            }
            Ok(result)
        })();
        self.failed = result.is_err();
        result.map_err(|error| state.error(error))
    }

    /// Append mono signed 16-bit little-endian PCM and return the new slot.
    ///
    /// `name` must be a unique AKAI name (1–12 characters, uppercase), and
    /// `sample_rate` must be 11025, 22050 or 44100 Hz. The sampler must be
    /// exclusively controlled by the caller for the duration of the operation.
    /// Success requires a matching sample header and complete PCM readback.
    /// A failed write may leave an incomplete sample: reconnect and inspect
    /// sampler RAM. This operation never retries, deletes, or rolls back.
    #[deprecated(
        note = "Direct SCP1 header + PCM upload is deprecated; use SCP1WRITE for the header and SCP1 for PCM"
    )]
    pub fn append_sample(&mut self, name: &str, sample_rate: u16, pcm: &[u8]) -> io::Result<u8> {
        self.ensure_pcm()?;
        let mono = MonoAppend::new(name, sample_rate, pcm)?;
        let mut state = AppendState::default();
        let result = (|| {
            let flags = self.capabilities()?;
            let names = self.names()?;
            if names.contains(&mono.name) {
                return Err(invalid("sample name already exists"));
            }
            let (slot, _) = self.check_candidate(&names, mono.frames, 0)?;
            self.write_and_verify(
                slot,
                &mono,
                flags,
                HeaderCheck::Mono,
                &mut state,
                &mut |_| std::ops::ControlFlow::Continue(()),
                None,
            )
            .map(|result| result.slot)
        })();
        self.failed = result.is_err();
        result.map_err(|error| {
            if state.ram_may_have_changed {
                io::Error::new(error.kind(), state.error(error).to_string())
            } else {
                error
            }
        })
    }

    /// Write one channel and return its actual slot in the sampler's updated LIST.
    /// `existing` is the full sample name list expected immediately before this write.
    /// Names must share a base and end in `-L` / `-R`; R requires a unique resident L.
    /// Success verifies the new header, full PCM and final sample list, not the
    /// complete stereo pair. In particular the caller must verify both SSPAIR
    /// links against the Program/Keygroup Zone addresses before reporting success.
    /// The caller must control the sampler exclusively until the whole transaction
    /// completes. Failures do not retry, delete, or roll back any samples.
    #[deprecated(
        note = "Direct SCP1 header + PCM upload is deprecated; use the SCP1WRITE split-control workflow for each channel"
    )]
    pub fn append_stereo_channel(
        &mut self,
        existing: &[String],
        name: &str,
        sample_rate: u16,
        pcm: &[u8],
        mut progress: impl FnMut(AppendProgress) -> std::ops::ControlFlow<()>,
    ) -> Result<AppendResult, AppendError> {
        let mut state = AppendState::default();
        let mono = self
            .ensure_pcm()
            .and_then(|()| MonoAppend::new(name, sample_rate, pcm))
            .map_err(|error| state.error(error))?;
        let check = match (name.strip_suffix("-L"), name.strip_suffix("-R")) {
            (Some(base), _)
                if !base.is_empty()
                    && !existing
                        .iter()
                        .any(|entry| entry.strip_suffix("-R") == Some(base)) =>
            {
                HeaderCheck::StereoLeft
            }
            (_, Some(base))
                if !base.is_empty()
                    && existing
                        .iter()
                        .filter(|entry| entry.strip_suffix("-L") == Some(base))
                        .count()
                        == 1 =>
            {
                HeaderCheck::StereoRight
            }
            _ => {
                return Err(state.error(input_error(
                    "expected an unpaired -L name or -R with its unique resident -L channel",
                )))
            }
        };
        let result = (|| {
            let flags = self.capabilities()?;
            let names = self.names()?;
            let entries = sample::list_entries(names.clone())?;
            if entries.len() != existing.len()
                || entries.iter().zip(existing).any(|(entry, name)| {
                    entry.name != *name || name.is_empty() || name.contains('?')
                })
            {
                return Err(invalid("sample list changed before stereo channel append"));
            }
            if names.contains(&mono.name) {
                return Err(invalid("sample name already exists"));
            }
            let (slot, _) = self.check_candidate(&names, mono.frames, RAM_RESERVE)?;
            self.write_and_verify(
                slot,
                &mono,
                flags,
                check,
                &mut state,
                &mut progress,
                Some(&names),
            )
        })();
        self.failed = result.is_err();
        result.map_err(|error| state.error(error))
    }

    fn check_candidate(
        &mut self,
        names: &[[u8; 12]],
        frames: u32,
        reserve: u32,
    ) -> io::Result<(u8, u32)> {
        if names.len() >= MAX_APPEND_SAMPLES {
            return Err(invalid(
                "no available sample slot within the 255-sample append limit",
            ));
        }
        let slot = names.len() as u8;
        for (index, name) in names.iter().enumerate() {
            let header = self.sample_header(index as u8)?;
            if &header[3..15] != name {
                return Err(invalid(format!(
                    "SDAT slot {index} does not match LIST; no sample written"
                )));
            }
            // LIST/SDAT vacancy is not proof of a safe SHDR selector when
            // resident stereo samples exist: a write has removed such a pair
            // despite passing the vacancy check on S2000 OS 1.02.
            if header[0] == 0x83
                || (header.len() == 192
                    && header[15] == 0x80
                    && !matches!([header[136], header[137]], [0, 0] | [0xff, 0xff]))
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "SCP1 append is disabled while a resident stereo sample is present (slot {index}, {:?}); no sample written",
                        sample::display_name(name)
                    ),
                ));
            }
        }
        if self.metadata(0x0a, &slot_septets(slot))? != NO_HEADER {
            return Err(invalid(format!(
                "append candidate did not return the expected no-header reply at slot {slot}; no sample written"
            )));
        }
        let memory = sample::memory(&self.metadata(0, &[])?)?;
        let max_frames = (memory.free_bytes / 2)
            .saturating_sub(reserve)
            .min(crate::MAX_SAMPLE_FRAMES);
        if memory.free_blocks == 0 || frames > max_frames || self.names()? != names {
            return Err(invalid(
                "insufficient sampler capacity or sample list changed",
            ));
        }

        Ok((slot, max_frames))
    }

    fn write_and_verify(
        &mut self,
        slot: u8,
        mono: &MonoAppend<'_>,
        flags: u8,
        check: HeaderCheck,
        state: &mut AppendState,
        progress: &mut impl FnMut(AppendProgress) -> std::ops::ControlFlow<()>,
        stereo_inventory: Option<&[[u8; 12]]>,
    ) -> io::Result<AppendResult> {
        let MonoAppend {
            name,
            rate,
            pcm,
            frames,
        } = *mono;
        if progress(AppendProgress::BeforeWrite {
            total_frames: frames,
        })
        .is_break()
        {
            return Err(state.cancel());
        }
        self.enter_mode(ENTER_BULK)?;
        // A short write or lost reply can still mean the sampler saw the header.
        state.ram_may_have_changed = true;
        self.send_sysex(&sample_request(slot, name, rate, frames))?;
        let ack = self.receive_sysex(Duration::from_secs(5), true)?;
        if !matches!(
            ack.as_slice(),
            b"\xf0\x47\x00\x16\x48\x00\xf7" | b"\xf0\x7e\x00\x7f\x00\xf7"
        ) {
            return self.leave_with_error(invalid("sampler rejected sample header"));
        }
        let stream = flags & 0x0f == 0x0f;
        let block_bytes = if stream {
            LARGE_OUT
        } else if self.buffered && flags & 1 != 0 {
            8192
        } else {
            MAX_SYSEX
        };
        let total_blocks = pcm.len().div_ceil(block_bytes);
        let mut frames_written = 0;
        for (index, block) in pcm.chunks(block_bytes).enumerate() {
            if block.len() > 8192 {
                let tag = self.tag();
                self.send(tag, cdb(0x0c, block.len(), true), 0, block, 0x0e)?;
                self.port.flush()?;
                let full = block.len() == LARGE_OUT;
                if self.header()?
                    != reply_header(tag, 0, 0, if full { 2 } else { 0 }, 0, block.len())
                {
                    return Err(invalid("SCP1 streaming DATA OUT did not complete in full"));
                }
            } else {
                self.control(cdb(0x0c, block.len(), true), block, &mut [])?;
            }
            frames_written += (block.len() / 2) as u32;
            let stop = progress(AppendProgress::Writing {
                frames_written,
                total_frames: frames,
                blocks_written: index + 1,
                total_blocks,
            });
            if frames_written != frames && stop.is_break() {
                // Only report a cancellation if leaving Bulk succeeded.
                self.control(LEAVE_BULK, &[], &mut [])?;
                return Err(state.cancel());
            }
        }
        let _ = progress(AppendProgress::Verifying {
            total_frames: frames,
        });
        self.control(LEAVE_BULK, &[], &mut [])?;
        // The write selector is not necessarily the resulting LIST index.
        let inventory = stereo_inventory
            .map(|before| self.resolve_written_channel(before, name, slot))
            .transpose()?;
        let slot = inventory.as_ref().map_or(slot, |(_, actual)| *actual);
        let header = self.sample_header(slot).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("uploaded sample header at slot {slot}: {error}"),
            )
        })?;
        if header.len() < 140
            || !check.matches(&header)
            || header[15] != 0x80
            || header[3..15] != name
            || header[26..30] != frames.to_le_bytes()
            || header[138..140] != rate.to_le_bytes()
        {
            return Err(invalid("uploaded sample header does not match"));
        }
        let window = if self.buffered {
            8192
        } else {
            super::WINDOW_FRAMES as usize
        };
        for (index, expected) in pcm.chunks(window * 2).enumerate() {
            if self.download(slot, (index * window) as u32, (expected.len() / 2) as u32)?
                != expected
            {
                return Err(invalid(format!(
                    "uploaded PCM differs on readback from frame {}",
                    index * window
                )));
            }
        }
        if let Some((expected, _)) = inventory {
            if self.names()? != expected {
                return Err(invalid("sample list changed after PCM readback"));
            }
        }
        Ok(AppendResult { slot, header })
    }

    fn resolve_written_channel(
        &mut self,
        before: &[[u8; 12]],
        name: [u8; 12],
        slot: u8,
    ) -> io::Result<(Vec<[u8; 12]>, u8)> {
        let actual = self.names().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("LIST after write using selector {slot}: {error}"),
            )
        })?;
        let locations: Vec<_> = actual
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| (*entry == name).then_some(index))
            .collect();
        if let [index] = locations.as_slice() {
            if actual
                .iter()
                .filter(|entry| **entry != name)
                .eq(before.iter())
            {
                return Ok((actual, *index as u8));
            }
        }
        Err(invalid(format!(
            "sample list does not preserve existing entries after write using selector {slot}: expected {} entries, got {} entries and new channel at slots {locations:?}",
            before.len() + 1, actual.len(),
        )))
    }

    pub(super) fn capabilities(&mut self) -> io::Result<u8> {
        if let Some(flags) = self.caps {
            return Ok(flags);
        }
        let tag = *b"CAP1";
        self.port.write_all(&request_header(tag, 0, 0, 0, 0, 0))?;
        self.port.flush()?;
        let reply = self.header()?;
        let flags = reply[11];
        if !matches!(flags, 0 | 1 | 3 | 7 | 15 | 23 | 31 | 55 | 63)
            || reply != reply_header(tag, 255, 255, flags, 0, 0)
        {
            return Err(invalid("invalid SCP1 capability reply"));
        }
        self.caps = Some(flags);
        Ok(flags)
    }

    fn enter_mode(&mut self, mode: [u8; 6]) -> io::Result<()> {
        self.control(mode, &[], &mut [])?;
        if self.pending(false)? != 0 {
            return self.leave_with_error(invalid("sampler MIDI queue is not empty"));
        }
        Ok(())
    }

    fn send_sysex(&mut self, message: &[u8]) -> io::Result<()> {
        self.control(cdb(0x0c, message.len(), false), message, &mut [])
    }

    fn receive_sysex(&mut self, timeout: Duration, accept_wait: bool) -> io::Result<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        let mut message = Vec::new();
        while Instant::now() < deadline {
            let size = self.pending(false)?;
            if size != 0 {
                if size > MAX_SYSEX - message.len() {
                    return self.leave_with_error(invalid("oversized sampler SysEx reply"));
                }
                let start = message.len();
                message.resize(start + size, 0);
                self.control(cdb(0x0e, size, false), &[], &mut message[start..])?;
                while accept_wait
                    && message.len() >= 6
                    && message.starts_with(b"\xf0\x7e\x00\x7c")
                    && (message[4] < 128 || message[4] == 255)
                    && message[5] == 0xf7
                {
                    message.drain(..6);
                }
                if message.last() == Some(&0xf7) {
                    return Ok(message);
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.leave_with_error(io::Error::new(
            io::ErrorKind::TimedOut,
            "incomplete sampler SysEx reply",
        ))
    }

    fn metadata(&mut self, opcode: u8, body: &[u8]) -> io::Result<Vec<u8>> {
        self.enter_mode(ENTER_MIDI)?;
        let mut request = vec![0xf0, 0x47, 0, opcode, 0x48];
        request.extend_from_slice(body);
        request.push(0xf7);
        self.send_sysex(&request)?;
        let response = self.receive_sysex(Duration::from_secs(2), false)?;
        self.control(LEAVE_BULK, &[], &mut [])?;
        Ok(response)
    }

    fn names(&mut self) -> io::Result<Vec<[u8; 12]>> {
        let reply = self.metadata(4, &[])?;
        sample::names(&reply)
    }

    fn sample_header(&mut self, slot: u8) -> io::Result<Vec<u8>> {
        let reply = self.metadata(0x0a, &slot_septets(slot))?;
        if reply == NO_HEADER {
            return Err(invalid(format!("sampler reports no header at slot {slot}")));
        }
        sample::header(&reply, slot).map_err(|error| {
            invalid(format!(
                "SDAT slot {slot}: {error}; {} reply bytes, prefix {:02x?}",
                reply.len(),
                &reply[..reply.len().min(8)],
            ))
        })
    }
}

fn input_error(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub(crate) fn encode_name(name: &str) -> io::Result<[u8; 12]> {
    if name.is_empty() || name.len() > 12 || name.ends_with(' ') {
        return Err(input_error(
            "use a nonblank AKAI name without trailing spaces",
        ));
    }
    let mut encoded = [10; 12];
    for (dst, src) in encoded.iter_mut().zip(name.bytes()) {
        *dst = ALPHABET
            .iter()
            .position(|&byte| byte == src)
            .ok_or_else(|| input_error("invalid AKAI name character"))? as u8;
    }
    Ok(encoded)
}

fn sample_request(slot: u8, name: [u8; 12], rate: u16, frames: u32) -> Vec<u8> {
    let mut raw = [0; 192];
    raw[..3].copy_from_slice(&[3, 1, 60]);
    raw[3..15].copy_from_slice(&name);
    raw[15] = 0x80;
    raw[19] = 3;
    raw[26..30].copy_from_slice(&frames.to_le_bytes());
    raw[34..38].copy_from_slice(&(frames - 1).to_le_bytes());
    raw[136..138].fill(255);
    raw[138..140].copy_from_slice(&rate.to_le_bytes());
    let mut request = vec![0xf0, 0x47, 0, 0x0b, 0x48];
    let mut index = [0; 2];
    septets(slot.into(), &mut index);
    request.extend(index);
    request.extend(raw.into_iter().flat_map(|byte| [byte & 15, byte >> 4]));
    request.push(0xf7);
    request
}
