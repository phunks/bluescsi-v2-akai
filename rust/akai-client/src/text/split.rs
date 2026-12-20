use super::timed_pcm::{pcm_time, probe_timed_pcm, verify_timed_pcm, TIMED_PCM_WINDOW_FRAMES};
use super::AkaiTextClient;
use crate::{
    invalid,
    sample::{self, SampleInfo, SampleListEntry},
    scp1::{encode_name, write_prepared_block, PREPARED_BLOCK_BYTES},
    AppendError, AppendProgress, AppendResult, MAX_SAMPLE_FRAMES,
};
use std::{
    fmt::Write as _,
    io::{self, Read, Write},
    ops::ControlFlow,
    time::{Duration, Instant},
};

/// Read-only snapshot, not a reservation. Use with the same sampler.
#[derive(Debug)]
pub struct PreparedSplitAppend {
    names: Vec<[u8; 12]>,
    entries: Vec<SampleListEntry>,
    max_frames: u32,
    readback_request_bytes: usize,
    standalone_mono: bool,
    native_headers: Vec<(usize, Vec<u8>)>,
    // Final slot and PCM byte count, in append order (not LIST order).
    batch_uploads: Vec<(usize, usize)>,
}

impl PreparedSplitAppend {
    /// Select 16 (default), 32 or 64 KiB per verified BPSRT request, in bytes.
    /// The wire payload and scratch buffer remain at most 16 KiB. Fast uploads skip readback.
    pub fn set_readback_request_bytes(&mut self, bytes: usize) -> io::Result<()> {
        if !matches!(bytes, 16_384 | 32_768 | 65_536) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected 16, 32 or 64 KiB",
            ));
        }
        self.readback_request_bytes = bytes;
        Ok(())
    }

    /// Sample names and slots tracked by this plan, including completed batch appends.
    pub fn entries(&self) -> &[SampleListEntry] {
        &self.entries
    }

    /// Maximum number of mono PCM frames allowed by the plan's capacity check.
    pub fn max_frames(&self) -> u32 {
        self.max_frames
    }
}

/// Completed upload and firmware-side PCM SCSI timings (not USB timings).
#[derive(Debug, PartialEq, Eq)]
pub struct SplitAppendResult {
    /// Verified destination slot and decoded header for the uploaded sample.
    pub sample: AppendResult,
    /// Host elapsed time for the SCP1WRITE request and ready reply.
    pub write_setup: Duration,
    /// Host elapsed time sending PCM blocks and receiving their replies.
    pub write_blocks: Duration,
    /// Firmware-reported SCSI time spent uploading the PCM.
    pub upload_pcm: Duration,
    /// Zero when the fast API skips PCM readback.
    pub readback_pcm: Duration,
}

#[derive(Clone, Copy)]
enum PcmReadback {
    Verify,
    Skip,
}

impl<P: Read + Write + ?Sized> AkaiTextClient<'_, P> {
    /// Check the timed split protocol and sampler capacity with no writes to RAM.
    /// Requires Hybrid firmware and SCSI target ID 6. Set finite timeouts for
    /// preparation and the PCM commands before calling (allow up to 35 s each).
    pub fn prepare_split_append(&mut self) -> io::Result<PreparedSplitAppend> {
        self.prepare_split(false)
    }

    /// Prepare one mono append, allowing existing native stereo samples.
    /// Their headers are rechecked before and after writing. For a Zones-only
    /// upload, take a fresh plan for each channel and do not write native links.
    pub fn prepare_split_mono_append(&mut self) -> io::Result<PreparedSplitAppend> {
        self.prepare_split(true)
    }

    fn prepare_split(&mut self, standalone_mono: bool) -> io::Result<PreparedSplitAppend> {
        self.check_split_connection()?;
        let result = (|| {
            let reply = self.command(crate::Capability::Scp1Write.probe())?;
            if reply != crate::Capability::Scp1Write.reply() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "SCP1WRITECAPS: compatible Hybrid split upload firmware required, got {}",
                        super::describe(&reply)
                    ),
                ));
            }
            probe_timed_pcm(self.port)?;
            self.split_snapshot(standalone_mono)
        })();
        self.failed = result.is_err();
        result
    }

    /// Recheck the snapshot and append signed PCM16LE, then verify the returned
    /// header and every PCM byte. Keep exclusive access to the sampler. `Break`
    /// is honored only at `BeforeWrite`: there is no safe in-band abort once
    /// SCP1WRITE has been sent. After any transfer error drop the port; do not
    /// attempt another command or automatically retry.
    pub fn append_split_prepared(
        &mut self,
        plan: &PreparedSplitAppend,
        name: &str,
        rate: u16,
        pcm: &[u8],
        progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
    ) -> Result<SplitAppendResult, AppendError> {
        self.append_split(
            plan,
            name,
            rate,
            pcm,
            false,
            PcmReadback::Verify,
            false,
            progress,
        )
    }

    /// Like [`Self::append_split_prepared`], but skip the full PCM readback.
    /// Write completion, LIST and header checks are unchanged. This does not
    /// detect corruption visible only in the stored PCM. The progress callback
    /// still receives `Verifying` for the post-write metadata checks.
    pub fn append_split_prepared_fast(
        &mut self,
        plan: &PreparedSplitAppend,
        name: &str,
        rate: u16,
        pcm: &[u8],
        progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
    ) -> Result<SplitAppendResult, AppendError> {
        self.append_split(
            plan,
            name,
            rate,
            pcm,
            false,
            PcmReadback::Skip,
            false,
            progress,
        )
    }

    /// Append one independent mono channel in an exclusive batch. Start with
    /// `prepare_split_mono_append`, reuse the same plan on the same sampler,
    /// and call `verify_split_batch` (metadata) or `finish_split_batch_scp1`
    /// (metadata and PCM) before using the imported channels. Each
    /// append checks the live list, vacant slot, capacity and new header; the
    /// resident stereo header checks are deferred to the end of the batch.
    /// A later upload can shift a previously returned slot. After verification,
    /// use `plan.entries()` for the final slots. Do not continue or retry after an error.
    pub fn append_split_batch_fast(
        &mut self,
        plan: &mut PreparedSplitAppend,
        name: &str,
        rate: u16,
        pcm: &[u8],
        progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
    ) -> Result<SplitAppendResult, AppendError> {
        let result = self.append_split(
            plan,
            name,
            rate,
            pcm,
            false,
            PcmReadback::Skip,
            true,
            progress,
        )?;
        let slot = usize::from(result.sample.slot);
        plan.names
            .insert(slot, encode_name(name).expect("verified sample name"));
        plan.entries.insert(
            slot,
            SampleListEntry {
                slot: result.sample.slot,
                name: name.to_owned(),
            },
        );
        for entry in &mut plan.entries[slot + 1..] {
            entry.slot += 1;
        }
        for (index, _) in &mut plan.native_headers {
            *index += usize::from(slot <= *index);
        }
        for (index, _) in &mut plan.batch_uploads {
            *index += usize::from(slot <= *index);
        }
        plan.batch_uploads.push((slot, pcm.len()));
        Ok(result)
    }

    /// Finish one or more `append_split_batch_fast` uploads with full PCM comparison.
    /// Supply every (name, PCM16LE) pair in append order, not final slot order.
    /// This consumes the text client: drop DTR and close after success or error.
    /// A failure does not undo any writes. Never retry an upload automatically.
    pub fn finish_split_batch_scp1(
        self,
        plan: &PreparedSplitAppend,
        sources: &[(&str, &[u8])],
        window: crate::PcmReadWindow,
    ) -> io::Result<()> {
        let config = crate::Scp1Config {
            pcm_read_window: window,
            ..crate::Scp1Config::default()
        };
        self.finish_split_batch_scp1_with_config(plan, sources, config)
    }

    /// Like [`Self::finish_split_batch_scp1`], with the SCP1 probe order,
    /// request window and read pipeline selected before the switch. Use
    /// [`crate::Scp1Config::compatibility`] for the previous behavior.
    pub fn finish_split_batch_scp1_with_config(
        mut self,
        plan: &PreparedSplitAppend,
        sources: &[(&str, &[u8])],
        config: crate::Scp1Config,
    ) -> io::Result<()> {
        self.check_split_connection()?;
        if sources.is_empty()
            || sources.len() != plan.batch_uploads.len()
            || plan
                .batch_uploads
                .iter()
                .zip(sources)
                .any(|(&(slot, len), &(name, pcm))| {
                    plan.entries[slot].name != name || pcm.len() != len
                })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected the complete batch in append order with matching names and PCM lengths",
            ));
        }
        self.verify_split_batch(plan)?;
        let mut scp1 = crate::Scp1Client::connect_hybrid_with_config(self.port, 6, config)?;
        for (&(slot, _), &(name, pcm)) in plan.batch_uploads.iter().zip(sources) {
            scp1.verify_pcm(slot as u8, 0, pcm).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("verify {name} at slot {slot}: {error}"),
                )
            })?;
        }
        Ok(())
    }

    /// Verify the final inventory and the pre-existing native stereo headers.
    pub fn verify_split_batch(&mut self, plan: &PreparedSplitAppend) -> io::Result<()> {
        self.check_split_connection()?;
        let result = (|| {
            if self.split_names()? != plan.names {
                return Err(invalid("sample list changed during batch upload"));
            }
            self.verify_native_headers(plan, None)
        })();
        self.failed |= result.is_err();
        result
    }

    /// Append R using a fresh mono plan. Some samplers set stereo fields
    /// when R is created. The caller must check both headers and resolve
    /// the reciprocal pointers against the pair's actual Zone addresses.
    pub fn append_split_right_channel(
        &mut self,
        plan: &PreparedSplitAppend,
        name: &str,
        rate: u16,
        pcm: &[u8],
        progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
    ) -> Result<SplitAppendResult, AppendError> {
        self.append_split(
            plan,
            name,
            rate,
            pcm,
            true,
            PcmReadback::Verify,
            false,
            progress,
        )
    }

    /// Like [`Self::append_split_right_channel`], but skip full PCM readback.
    /// The caller must still verify the stereo headers and reciprocal links.
    pub fn append_split_right_channel_fast(
        &mut self,
        plan: &PreparedSplitAppend,
        name: &str,
        rate: u16,
        pcm: &[u8],
        progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
    ) -> Result<SplitAppendResult, AppendError> {
        self.append_split(
            plan,
            name,
            rate,
            pcm,
            true,
            PcmReadback::Skip,
            false,
            progress,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn append_split(
        &mut self,
        plan: &PreparedSplitAppend,
        name: &str,
        rate: u16,
        pcm: &[u8],
        right_channel: bool,
        readback: PcmReadback,
        batch: bool,
        mut progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
    ) -> Result<SplitAppendResult, AppendError> {
        let mut changed = false;
        let mut cancelled = false;
        let result = (|| {
            self.check_split_connection()?;
            let encoded = encode_name(name)?;
            if right_channel
                && (!plan.standalone_mono
                    || !name.strip_suffix("-R").is_some_and(|base| {
                        let left = format!("{base}-L");
                        plan.entries
                            .iter()
                            .filter(|entry| entry.name == left)
                            .count()
                            == 1
                    }))
            {
                return Err(invalid(
                    "right-channel append requires a mono plan with a unique matching left channel",
                ));
            }
            let frames = pcm.len() / 2;
            if frames == 0
                || frames > plan.max_frames as usize
                || pcm.len() % 2 != 0
                || !matches!(rate, 11025 | 22050 | 44100)
                || plan.names.contains(&encoded)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid split upload PCM, rate, size or duplicate sample name",
                ));
            }
            let valid = if batch {
                plan.standalone_mono
                    && plan.names.len() < 255
                    // Capacity checks already compare the live LIST after
                    // checking the vacant slot and STAT, before SCP1WRITE.
                    && self.checked_append_capacity(&plan.names)? as usize >= frames
            } else {
                let current = self.split_snapshot(plan.standalone_mono)?;
                current.names == plan.names
                    && current.native_headers == plan.native_headers
                    && frames <= current.max_frames as usize
            };
            if !valid {
                return Err(invalid(
                    "sample list or available capacity changed; nothing written",
                ));
            }
            let frames = frames as u32;
            if progress(AppendProgress::BeforeWrite {
                total_frames: frames,
            })
            .is_break()
            {
                cancelled = true;
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "split upload cancelled before writing",
                ));
            }
            let slot = plan.names.len() as u8;
            let mut command = "SCP1WRITE ".to_owned();
            for byte in [slot]
                .iter()
                .chain(&frames.to_le_bytes()[..3])
                .chain(&rate.to_le_bytes())
                .chain(&encoded)
            {
                write!(command, "{byte:02x}").unwrap();
            }
            // Even a lost preparation reply can leave a header on the sampler.
            changed = true;
            let setup_started = Instant::now();
            let ready = self.command(&command)?;
            let blocks_started = Instant::now();
            let write_setup = blocks_started.duration_since(setup_started);
            if ready.strip_prefix(b"OK ") != Some(crate::Capability::Scp1Write.reply()) {
                return Err(invalid(format!(
                    "SCP1WRITE preparation failed: {}",
                    super::describe(&ready)
                )));
            }
            let total_blocks = pcm.len().div_ceil(PREPARED_BLOCK_BYTES);
            let mut frames_written = 0;
            for (index, block) in pcm.chunks(PREPARED_BLOCK_BYTES).enumerate() {
                write_prepared_block(self.port, index, block)?;
                frames_written += (block.len() / 2) as u32;
                let _ = progress(AppendProgress::Writing {
                    frames_written,
                    total_frames: frames,
                    blocks_written: index + 1,
                    total_blocks,
                });
            }
            let write_blocks = blocks_started.elapsed();
            let _ = progress(AppendProgress::Verifying {
                total_frames: frames,
            });
            let names = self.split_names()?;
            let mut matches = names
                .iter()
                .enumerate()
                .filter(|(_, entry)| **entry == encoded);
            let (actual_slot, _) = matches
                .next()
                .ok_or_else(|| invalid("written sample not found in LIST"))?;
            if matches.next().is_some()
                || !names
                    .iter()
                    .filter(|entry| **entry != encoded)
                    .eq(plan.names.iter())
            {
                return Err(invalid(
                    "sample list changed unexpectedly after split upload",
                ));
            }
            let slot = actual_slot as u8;
            let info = self
                .sample_info(slot)?
                .ok_or_else(|| invalid("uploaded sample header missing"))?;
            if info.name != name || info.frames != frames || info.sample_rate != Some(rate) {
                return Err(invalid("uploaded sample header does not match"));
            }
            let header = info.into_header();
            sample::verify_upload_playback(&header, frames)?;
            if plan.standalone_mono
                && !right_channel
                && (header[0] != 3 || header[136..138] != [0xff; 2])
            {
                return Err(invalid("uploaded mono header has unexpected stereo fields"));
            }
            let mut readback_pcm = Duration::ZERO;
            if matches!(readback, PcmReadback::Verify) {
                readback_pcm = verify_timed_pcm(self.port, slot, pcm, plan.readback_request_bytes)?;
            }
            if !batch && !plan.native_headers.is_empty() {
                if self.split_names()? != names {
                    return Err(invalid("sample list changed during mono verification"));
                }
                self.verify_native_headers(plan, Some(actual_slot))?;
            }
            let upload_pcm = pcm_time(&self.command("SCP1PCMTIME")?, b"PCM_US ")?;
            Ok(SplitAppendResult {
                sample: AppendResult { slot, header },
                write_setup,
                write_blocks,
                upload_pcm,
                readback_pcm,
            })
        })();
        self.failed |= result.is_err() && !cancelled;
        result.map_err(|error| AppendError {
            error,
            ram_may_have_changed: changed,
            cancelled,
        })
    }

    fn verify_native_headers(
        &mut self,
        plan: &PreparedSplitAppend,
        inserted_at: Option<usize>,
    ) -> io::Result<()> {
        for (previous, expected) in &plan.native_headers {
            let index = *previous + usize::from(inserted_at.is_some_and(|slot| slot <= *previous));
            if self
                .sample_info(index as u8)?
                .map(SampleInfo::into_header)
                .as_ref()
                != Some(expected)
            {
                return Err(invalid(format!(
                    "resident stereo header changed at slot {index}"
                )));
            }
        }
        Ok(())
    }

    fn check_split_connection(&self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "AKAI text session failed; reconnect",
            ));
        }
        Ok(())
    }

    fn split_names(&mut self) -> io::Result<Vec<[u8; 12]>> {
        self.metadata("LIST", |reply| {
            let names = sample::names(reply)?;
            if names.len() > 256 {
                return Err(invalid("sample list exceeds the 256-slot API limit"));
            }
            Ok(names)
        })
    }

    fn split_snapshot(&mut self, standalone_mono: bool) -> io::Result<PreparedSplitAppend> {
        let names = self.split_names()?;
        let entries = sample::list_entries(names.clone())?;
        if names.len() >= 255
            || entries
                .iter()
                .any(|entry| entry.name.is_empty() || entry.name.contains('?'))
        {
            return Err(invalid(
                "no safe append slot or invalid name in LIST; nothing written",
            ));
        }
        // The conservative plan rejects native stereo. A mono plan instead
        // records native headers and checks that they survive the append.
        let mut native_headers = Vec::new();
        for entry in &entries {
            let info = self
                .sample_info(entry.slot)?
                .filter(|info| info.name == entry.name)
                .ok_or_else(|| invalid("SDAT does not match LIST; nothing written"))?;
            let header = info.into_header();
            if header[0] == 0x83
                || (header.len() == 192
                    && header[15] == 0x80
                    && !matches!([header[136], header[137]], [0, 0] | [0xff, 0xff]))
            {
                if !standalone_mono {
                    return Err(invalid(format!(
                        "resident native stereo sample {:?} (slot {}) prevents safe stereo append; nothing written",
                        entry.name, entry.slot
                    )));
                }
                native_headers.push((usize::from(entry.slot), header));
            }
        }
        let max_frames = self.checked_append_capacity(&names)?;
        Ok(PreparedSplitAppend {
            batch_uploads: Vec::new(),
            readback_request_bytes: 2 * TIMED_PCM_WINDOW_FRAMES,
            names,
            entries,
            max_frames,
            standalone_mono,
            native_headers,
        })
    }

    fn checked_append_capacity(&mut self, names: &[[u8; 12]]) -> io::Result<u32> {
        if self.sample_info(names.len() as u8)?.is_some() {
            return Err(invalid("append candidate is not vacant; nothing written"));
        }
        let memory = self.sample_memory()?;
        let max_frames = (memory.free_bytes / 2)
            .saturating_sub(crate::RAM_RESERVE as u32)
            .min(MAX_SAMPLE_FRAMES);
        if memory.free_blocks == 0 || max_frames == 0 || self.split_names()? != names {
            return Err(invalid(
                "insufficient sampler capacity or LIST changed; nothing written",
            ));
        }
        Ok(max_frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn bad_batch_sources_cannot_trigger_a_protocol_switch() {
        let plan = PreparedSplitAppend {
            names: vec![encode_name("A").unwrap()],
            entries: vec![SampleListEntry {
                slot: 0,
                name: "A".into(),
            }],
            max_frames: 1,
            readback_request_bytes: 16_384,
            standalone_mono: true,
            native_headers: vec![],
            batch_uploads: vec![(0, 2)],
        };
        let cases: &[&[(&str, &[u8])]] = &[&[], &[("B", &[0, 0])], &[("A", &[0])]];
        for sources in cases {
            let mut port = Cursor::new(Vec::new());
            let text = AkaiTextClient {
                port: &mut port,
                failed: false,
            };
            let error = text
                .finish_split_batch_scp1(&plan, sources, crate::PcmReadWindow::KiB512)
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(port.into_inner().is_empty());
        }
    }
}
