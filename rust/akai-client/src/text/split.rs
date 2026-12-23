use super::timed_pcm::{pcm_time, probe_timed_pcm, verify_timed_pcm, TIMED_PCM_WINDOW_FRAMES};
use super::AkaiTextClient;
use crate::{
    invalid,
    sample::{self, SampleInfo, SampleListEntry, SampleMemory},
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

/// Signed 16-bit little-endian PCM input for [`AkaiTextClient::append_split_sample`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitSamplePcm<'a> {
    /// One mono channel to append under the supplied sample name.
    Mono(&'a [u8]),
    /// Left and right mono channels to append as `<name>-L` and `<name>-R`.
    /// Both channels use the same sample rate and frame count.
    Stereo {
        /// Left-channel signed PCM16LE bytes.
        left: &'a [u8],
        /// Right-channel signed PCM16LE bytes.
        right: &'a [u8],
    },
}

/// Verified result of [`AkaiTextClient::append_split_sample`].
#[derive(Debug, PartialEq, Eq)]
pub enum SplitSampleResult {
    /// One verified mono sample.
    Mono(SplitAppendResult),
    /// Two verified mono channels using the Zones-only `-L` / `-R` naming policy.
    Stereo {
        /// Left-channel upload result. Its slot is corrected to the final LIST
        /// position if the right-channel insertion shifted it.
        left: SplitAppendResult,
        /// Right-channel upload result.
        right: SplitAppendResult,
    },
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

    /// Prepare one mono append. Existing native stereo samples are rejected
    /// before any write. For a Zones-only upload, take a fresh plan for each
    /// channel and do not write native links.
    pub fn prepare_split_mono_append(&mut self) -> io::Result<PreparedSplitAppend> {
        self.prepare_split(true)
    }

    fn prepare_split(&mut self, standalone_mono: bool) -> io::Result<PreparedSplitAppend> {
        self.prepare_split_with_memory(standalone_mono)
            .map(|(plan, _)| plan)
    }

    fn prepare_split_with_memory(
        &mut self,
        standalone_mono: bool,
    ) -> io::Result<(PreparedSplitAppend, SampleMemory)> {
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
            self.split_snapshot_with_memory(standalone_mono)
        })();
        self.failed = result.is_err();
        result
    }

    /// Append signed PCM16LE at the next current LIST slot without accepting a
    /// physical slot number. Call this only with exclusive control of the sampler.
    ///
    /// For [`SplitSamplePcm::Mono`], this prepares a fresh mono plan, verifies
    /// protocol capability, availability, capacity and duplicate names, then
    /// uses [`Self::append_split_prepared`] for full header and PCM verification.
    /// Existing native stereo headers are rejected before any write.
    ///
    /// For [`SplitSamplePcm::Stereo`], the base `name` creates `<name>-L` and
    /// `<name>-R` as two independent mono samples using the existing Zones-only
    /// policy. It does not send `SPTR`, edit Programs/Keygroups/Zones, or set
    /// stereo tags, reciprocal links or Program assignments; those remain
    /// separate operations. Before the first write, both names, duplicates,
    /// lengths, rate, the two-slot 255-sample limit, the second append slot's
    /// exact no-header SDAT reply, free RAM for both channels and at least two
    /// free header blocks are checked. Both channels use the same rate and
    /// frame count and are verified with [`Self::append_split_prepared`] and
    /// [`Self::append_split_right_channel`]. Existing native stereo headers
    /// (both sides) are rejected before each write. After L, a fresh scan
    /// verifies the original LIST plus only L at its actual position. After R,
    /// the final LIST and L header are
    /// verified and the returned left slot is corrected for any R insertion
    /// shift. Slot numbers come from the current raw LIST, including after
    /// deletions; earlier results are not reused as physical addresses.
    ///
    /// `Break` is honored only at the first `BeforeWrite` before any channel
    /// has been written. Once a write has started there is no rollback,
    /// automatic retry, deletion or tag/Program change; progress returns for
    /// the second channel are ignored. Any error after L may have changed
    /// sampler RAM and reports `ram_may_have_changed = true`; reconnect and
    /// inspect the sampler before trying again.
    pub fn append_split_sample(
        &mut self,
        name: &str,
        rate: u16,
        pcm: SplitSamplePcm<'_>,
        progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
    ) -> Result<SplitSampleResult, AppendError> {
        self.append_split_sample_with_readback(
            name,
            rate,
            pcm,
            progress,
            PcmReadback::Verify,
        )
    }

    fn append_split_sample_with_readback(
        &mut self,
        name: &str,
        rate: u16,
        pcm: SplitSamplePcm<'_>,
        progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
        readback: PcmReadback,
    ) -> Result<SplitSampleResult, AppendError> {
        let result = match pcm {
            SplitSamplePcm::Mono(pcm) => {
                self.append_split_sample_mono(name, rate, pcm, progress, readback)
            }
            SplitSamplePcm::Stereo { left, right } => {
                self.append_split_sample_stereo(name, rate, left, right, progress, readback)
            }
        };
        if let Err(error) = &result {
            if !error.cancelled || error.ram_may_have_changed {
                self.failed = true;
            }
        }
        result
    }

    /// Append signed PCM16LE using XL sample naming and stereo-pair handling.
    /// Stereo names use a trimmed 1-10 character base padded to 10 characters
    /// before the `-L`/`-R` suffix. Existing XL stereo pairs are verified and
    /// preserved; a new stereo upload must verify as a reciprocal pair.
    /// Any resident sample header carrying the exact `0x83` leading tag requires
    /// a lazy `INQUIRY` mixed-tag check before the first write, even when the
    /// sample is unrelated; a query error, unsupported command or negative result
    /// rejects the append. CD3000XL mixed 0x03/0x83 tag support is ROM-based and
    /// has not been hardware tested. Header tags are never rewritten.
    ///
    /// Full PCM readback verification is performed after upload.
    pub fn append_xl_sample(
        &mut self,
        name: &str,
        rate: u16,
        pcm: SplitSamplePcm<'_>,
        progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
    ) -> Result<SplitSampleResult, AppendError> {
        self.append_xl_sample_with_readback(name, rate, pcm, progress, PcmReadback::Verify)
    }

    /// Like [`Self::append_xl_sample`], but skip the full PCM readback
    /// comparison. All preparation, capability, metadata, header, slot,
    /// stereo `SSPAIR` and resident mixed-tag checks are unchanged; this does
    /// not detect corruption visible only in the stored PCM. CD3000XL mixed
    /// 0x03/0x83 tag support is ROM-based and has not been hardware tested.
    pub fn append_xl_sample_fast(
        &mut self,
        name: &str,
        rate: u16,
        pcm: SplitSamplePcm<'_>,
        progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
    ) -> Result<SplitSampleResult, AppendError> {
        self.append_xl_sample_with_readback(name, rate, pcm, progress, PcmReadback::Skip)
    }

    fn append_xl_sample_with_readback(
        &mut self,
        name: &str,
        rate: u16,
        pcm: SplitSamplePcm<'_>,
        progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
        readback: PcmReadback,
    ) -> Result<SplitSampleResult, AppendError> {
        self.xl_mode = true;
        let result = match pcm {
            SplitSamplePcm::Mono(pcm) => {
                if name.len() == 12 && (name.ends_with("-L") || name.ends_with("-R")) {
                    Err(split_append_error(
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "mono XL sample name cannot be a 12-character -L/-R pair name",
                        ),
                        false,
                    ))
                } else {
                    self.append_split_sample_with_readback(
                        name,
                        rate,
                        SplitSamplePcm::Mono(pcm),
                        progress,
                        readback,
                    )
                }
            }
            SplitSamplePcm::Stereo { left, right } => {
                let trimmed = name.trim();
                if trimmed.is_empty() || trimmed.len() > 10 {
                    Err(split_append_error(
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "stereo base sample name must be 1-10 characters",
                        ),
                        false,
                    ))
                } else {
                    self.append_split_sample_with_readback(
                        trimmed,
                        rate,
                        SplitSamplePcm::Stereo { left, right },
                        progress,
                        readback,
                    )
                }
            }
        };
        self.xl_mode = false;
        result
    }

    fn append_split_sample_mono(
        &mut self,
        name: &str,
        rate: u16,
        pcm: &[u8],
        progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
        readback: PcmReadback,
    ) -> Result<SplitSampleResult, AppendError> {
        self.check_split_connection()
            .map_err(|error| split_append_error(error, false))?;
        validate_split_pcm(name, rate, pcm)
            .map_err(|error| split_append_error(error, false))?;
        let plan = self
            .prepare_split_mono_append()
            .map_err(|error| split_append_error(error, false))?;
        if self.xl_mode {
            let trimmed = name.trim_end();
            let collides = plan.entries.iter().any(|entry| {
                entry.name.as_str() == trimmed
                    || entry
                        .name
                        .strip_suffix("-L")
                        .or_else(|| entry.name.strip_suffix("-R"))
                        .is_some_and(|base| base.len() == 10 && base.trim_end() == trimmed)
            });
            if collides {
                return Err(split_append_error(
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "XL sample name collides with an existing sample name",
                    ),
                    false,
                ));
            }
        }
        let result = self.append_split(
            &plan,
            name,
            rate,
            pcm,
            false,
            readback,
            false,
            progress,
        )?;
        Ok(SplitSampleResult::Mono(result))
    }

    fn append_split_sample_stereo(
        &mut self,
        name: &str,
        rate: u16,
        left: &[u8],
        right: &[u8],
        mut progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
        readback: PcmReadback,
    ) -> Result<SplitSampleResult, AppendError> {
        self.check_split_connection()
            .map_err(|error| split_append_error(error, false))?;
        if name.is_empty() || name.len() > 10 || (!self.xl_mode && name != name.trim()) {
            return Err(split_append_error(
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "stereo base sample name must be 1-10 characters without outer spaces",
                ),
                false,
            ));
        }
        let padded = self.xl_mode.then(|| format!("{name:<10}"));
        let name = padded.as_deref().unwrap_or(name);
        let left_name = format!("{name}-L");
        let right_name = format!("{name}-R");
        let (left_encoded, left_frames) = validate_split_pcm(&left_name, rate, left)
            .map_err(|error| split_append_error(error, false))?;
        let (right_encoded, right_frames) = validate_split_pcm(&right_name, rate, right)
            .map_err(|error| split_append_error(error, false))?;
        if left_frames != right_frames {
            return Err(split_append_error(
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "stereo left and right PCM must have equal frame counts",
                ),
                false,
            ));
        }
        let (plan, memory) = self
            .prepare_split_with_memory(true)
            .map_err(|error| split_append_error(error, false))?;
        if self.xl_mode {
            let trimmed = name.trim_end();
            let collides = plan.entries.iter().any(|entry| {
                entry.name.as_str() == trimmed
                    || entry
                        .name
                        .strip_suffix("-L")
                        .or_else(|| entry.name.strip_suffix("-R"))
                        .is_some_and(|base| base.len() == 10 && base.trim_end() == trimmed)
            });
            if collides {
                return Err(split_append_error(
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "XL sample name collides with an existing sample name",
                    ),
                    false,
                ));
            }
        }
        let names_len = plan.names.len();
        if names_len + 2 > 255 {
            return Err(split_append_error(
                invalid("two append slots exceed the 255-sample append limit; nothing written"),
                false,
            ));
        }
        if plan.names.contains(&left_encoded) || plan.names.contains(&right_encoded) {
            return Err(split_append_error(
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid split upload PCM, rate, size or duplicate sample name",
                ),
                false,
            ));
        }
        // The second slot is N + 1 where N is the raw LIST count from the
        // initial prepare. It must be strictly vacant before L is written.
        let second_slot = names_len + 1;
        match self
            .sample_info(second_slot as u8)
            .map_err(|error| split_append_error(error, false))?
        {
            None => {}
            Some(_) => {
                return Err(split_append_error(
                    invalid(format!(
                        "second stereo append slot {second_slot} is not vacant; nothing written"
                    )),
                    false,
                ));
            }
        }
        if memory.free_blocks < 2 {
            return Err(split_append_error(
                invalid("insufficient free header blocks for stereo append; nothing written"),
                false,
            ));
        }
        let needed_words = u64::from(left_frames)
            + u64::from(right_frames)
            + 2 * crate::RAM_RESERVE as u64;
        if u64::from(memory.free_bytes) / 2 < needed_words {
            return Err(split_append_error(
                invalid("insufficient sampler RAM for stereo append; nothing written"),
                false,
            ));
        }
        let mut left_result = self.append_split(
            &plan,
            &left_name,
            rate,
            left,
            false,
            readback,
            false,
            &mut progress,
        )?;
        let left_slot = usize::from(left_result.sample.slot);
        if left_slot > plan.names.len() {
            return Err(split_append_error(
                invalid("left channel slot is outside the updated LIST"),
                true,
            ));
        }
        let mut expected_after_left = plan.names.clone();
        expected_after_left.insert(left_slot, left_encoded);
        let right_plan = self
            .prepare_split_mono_append()
            .map_err(|error| split_append_error(error, true))?;
        if right_plan.names != expected_after_left {
            return Err(split_append_error(
                invalid("sample list changed after split left upload"),
                true,
            ));
        }
        let expected_native_headers: Vec<(usize, Vec<u8>)> = plan
            .native_headers
            .iter()
            .map(|(index, header)| {
                (
                    *index + usize::from(left_slot <= *index),
                    header.clone(),
                )
            })
            .collect();
        if right_plan.native_headers != expected_native_headers {
            return Err(split_append_error(
                invalid("resident stereo header changed after split left upload"),
                true,
            ));
        }
        let mut right_progress = |event: AppendProgress| match event {
            AppendProgress::BeforeWrite { total_frames } => {
                let _ = progress(AppendProgress::BeforeWrite { total_frames });
                ControlFlow::Continue(())
            }
            event => progress(event),
        };
        let right_result = self
            .append_split(
                &right_plan,
                &right_name,
                rate,
                right,
                true,
                readback,
                false,
                &mut right_progress,
            )
            .map_err(|mut error| {
                error.ram_may_have_changed = true;
                error
            })?;
        let right_slot = usize::from(right_result.sample.slot);
        if right_slot > expected_after_left.len() {
            return Err(split_append_error(
                invalid("right channel slot is outside the updated LIST"),
                true,
            ));
        }
        let mut expected_final = expected_after_left.clone();
        expected_final.insert(right_slot, right_encoded);
        let final_names = self
            .split_names()
            .map_err(|error| split_append_error(error, true))?;
        if final_names != expected_final {
            return Err(split_append_error(
                invalid("sample list changed after split right upload"),
                true,
            ));
        }
        let left_final_slot = left_slot + usize::from(right_slot <= left_slot);
        if expected_final.get(left_final_slot) != Some(&left_encoded) {
            return Err(split_append_error(
                invalid("left channel moved unexpectedly after split right upload"),
                true,
            ));
        }
        let left_info = self
            .sample_info(left_final_slot as u8)
            .map_err(|error| split_append_error(error, true))?
            .ok_or_else(|| {
                split_append_error(
                    invalid("left channel header missing after stereo upload"),
                    true,
                )
            })?;
        if left_info.name != left_name
            || left_info.frames != left_frames
            || left_info.sample_rate != Some(rate)
        {
            return Err(split_append_error(
                invalid("left channel header changed after stereo upload"),
                true,
            ));
        }
        let left_header = left_info.into_header();
        let xl_header_change_allowed = self.xl_mode
            && left_header[..136] == left_result.sample.header[..136]
            && left_header[138..] == left_result.sample.header[138..];
        if left_header != left_result.sample.header && !xl_header_change_allowed {
            return Err(split_append_error(
                invalid("left channel header changed after stereo upload"),
                true,
            ));
        }
        if self.xl_mode {
            left_result.sample.header = left_header;
            let headers = (0..final_names.len())
                .map(|index| -> io::Result<_> {
                    let info = self
                        .sample_info(index as u8)?
                        .ok_or_else(|| {
                            invalid("sample header missing after stereo upload")
                        })?;
                    Ok(info.into_header())
                })
                .collect::<io::Result<Vec<_>>>()
                .map_err(|error| split_append_error(error, true))?;
            if headers.get(left_final_slot) != Some(&left_result.sample.header)
                || headers.get(right_slot) != Some(&right_result.sample.header)
            {
                return Err(split_append_error(
                    invalid("stereo headers changed after XL stereo upload"),
                    true,
                ));
            }
            let pairs = sample::xl_catalog_pairs(&final_names, &headers)
                .map_err(|error| split_append_error(error, true))?;
            if !pairs.contains(&(left_final_slot, right_slot)) {
                return Err(split_append_error(
                    invalid("XL stereo pair missing after stereo upload"),
                    true,
                ));
            }
        }
        // The right append may have shifted L; report its final LIST slot.
        left_result.sample.slot = left_final_slot as u8;
        Ok(SplitSampleResult::Stereo {
            left: left_result,
            right: right_result,
        })
    }

    /// Recheck the snapshot (rejecting resident native stereo) and append
    /// signed PCM16LE, then verify the returned header and every PCM byte.
    /// Keep exclusive access to the sampler. `Break`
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
    /// (metadata and PCM) before using the imported channels. Each append
    /// rescans the live list and headers, rejecting resident native stereo
    /// before SCP1WRITE, and checks the vacant slot, capacity and new header.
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

    /// Verify the final inventory. Resident native stereo is rejected before every write.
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
                    && {
                        // Re-scan before every batch write, including headers,
                        // so newly native-tagged samples are rejected before SCP1WRITE.
                        let current = self.split_snapshot(plan.standalone_mono)?;
                        current.names == plan.names
                            && current.native_headers == plan.native_headers
                            && frames <= current.max_frames as usize
                    }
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
            let Some((actual_slot, _)) = matches.next() else {
                let report = describe_list_mismatch(&plan.names, &names, encoded);
                return Err(invalid(format!(
                    "written sample not found in LIST ({report})"
                )));
            };
            let duplicate_target = matches.next().is_some();
            if duplicate_target
                || !names
                    .iter()
                    .filter(|entry| **entry != encoded)
                    .eq(plan.names.iter())
            {
                let report = describe_list_mismatch(&plan.names, &names, encoded);
                return Err(invalid(format!(
                    "sample list changed unexpectedly after split upload ({report})"
                )));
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
        self.split_snapshot_with_memory(standalone_mono)
            .map(|(plan, _)| plan)
    }

    fn split_snapshot_with_memory(
        &mut self,
        standalone_mono: bool,
    ) -> io::Result<(PreparedSplitAppend, SampleMemory)> {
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
        // Outside XL mode, any resident native stereo sample (0x83 tag or valid
        // SSPAIR) makes split writes unsafe, including mono appends. XL mode
        // checks resident 0x83 headers through the guarded INQUIRY path below.
        let mut headers = Vec::new();
        for entry in &entries {
            let info = self
                .sample_info(entry.slot)?
                .filter(|info| info.name == entry.name)
                .ok_or_else(|| invalid("SDAT does not match LIST; nothing written"))?;
            let header = info.into_header();
            if self.xl_mode {
                headers.push(header);
            } else if is_native_split_header(&header) {
                return Err(invalid(format!(
                    "resident native stereo sample {:?} (slot {}) prevents safe append; nothing written",
                    entry.name, entry.slot
                )));
            }
        }
        if self.xl_mode {
            sample::reject_resident_xl_83(
                entries.iter().map(|entry| entry.name.as_str()),
                &headers,
                "nothing written",
                || {
                    self.metadata("INQUIRY", |raw| {
                        Ok(crate::inquiry::permits_mixed(raw))
                    })
                    .map_err(|error| error.to_string())
                },
            )?;
        }
        let native_headers = if self.xl_mode {
            let mut indices = sample::xl_catalog_pairs(&names, &headers)?
                .into_iter()
                .flat_map(|(l, r)| [l, r])
                .collect::<Vec<_>>();
            indices.extend(
                headers
                    .iter()
                    .enumerate()
                    .filter_map(|(index, header)| {
                        (header.first() == Some(&0x83)).then_some(index)
                    }),
            );
            indices.sort_unstable();
            indices.dedup();
            indices
                .into_iter()
                .map(|index| (index, headers[index].clone()))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let (max_frames, memory) = self.checked_append_capacity_with_memory(&names)?;
        Ok((
            PreparedSplitAppend {
                batch_uploads: Vec::new(),
                readback_request_bytes: 2 * TIMED_PCM_WINDOW_FRAMES,
                names,
                entries,
                max_frames,
                standalone_mono,
                native_headers,
            },
            memory,
        ))
    }

    fn checked_append_capacity_with_memory(
        &mut self,
        names: &[[u8; 12]],
    ) -> io::Result<(u32, SampleMemory)> {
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
        Ok((max_frames, memory))
    }
}

fn is_native_split_header(header: &[u8]) -> bool {
    header.first() == Some(&0x83)
        || (header.len() == 192
            && header[15] == 0x80
            && !matches!([header[136], header[137]], [0, 0] | [0xff, 0xff]))
}

fn split_append_error(error: io::Error, ram_may_have_changed: bool) -> AppendError {
    AppendError {
        error,
        ram_may_have_changed,
        cancelled: false,
    }
}

fn validate_split_pcm(name: &str, rate: u16, pcm: &[u8]) -> io::Result<([u8; 12], u32)> {
    let encoded = encode_name(name)?;
    let frames = pcm.len() / 2;
    if frames == 0
        || frames > MAX_SAMPLE_FRAMES as usize
        || pcm.len() % 2 != 0
        || !matches!(rate, 11025 | 22050 | 44100)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid split upload PCM, rate, size or duplicate sample name",
        ));
    }
    Ok((encoded, frames as u32))
}

const MAX_LIST_REPORT_ITEMS: usize = 6;

fn format_report_entries(entries: &[(usize, [u8; 12])]) -> String {
    let mut out = String::new();
    for (index, (slot, name)) in entries.iter().take(MAX_LIST_REPORT_ITEMS).enumerate() {
        if index != 0 {
            out.push_str(", ");
        }
        write!(out, "slot {slot} {:?}", sample::display_name(name)).unwrap();
    }
    if entries.len() > MAX_LIST_REPORT_ITEMS {
        write!(out, ", +{} more", entries.len() - MAX_LIST_REPORT_ITEMS).unwrap();
    }
    out
}

fn format_report_slots(slots: &[usize]) -> String {
    let mut out = String::new();
    for (index, slot) in slots.iter().take(MAX_LIST_REPORT_ITEMS).enumerate() {
        if index != 0 {
            out.push_str(", ");
        }
        write!(out, "{slot}").unwrap();
    }
    if slots.len() > MAX_LIST_REPORT_ITEMS {
        write!(out, ", +{} more", slots.len() - MAX_LIST_REPORT_ITEMS).unwrap();
    }
    out
}

fn describe_list_mismatch(
    expected: &[[u8; 12]],
    actual: &[[u8; 12]],
    target: [u8; 12],
) -> String {
    let target_name = sample::display_name(&target);
    let target_slots: Vec<usize> = actual
        .iter()
        .enumerate()
        .filter_map(|(slot, entry)| (*entry == target).then_some(slot))
        .collect();
    let mut report = format!(
        "expected {} slots, actual {} slots; ",
        expected.len(),
        actual.len()
    );
    match target_slots.as_slice() {
        [] => write!(report, "target {target_name:?} missing").unwrap(),
        [slot] => write!(report, "target {target_name:?} at slot {slot}").unwrap(),
        slots => write!(
            report,
            "duplicate target {target_name:?} {} times at slots [{}]",
            slots.len(),
            format_report_slots(slots)
        )
        .unwrap(),
    }
    let actual_other: Vec<(usize, [u8; 12])> = actual
        .iter()
        .enumerate()
        .filter_map(|(slot, entry)| (*entry != target).then_some((slot, *entry)))
        .collect();
    let mut matched = vec![false; actual_other.len()];
    let mut missing = Vec::new();
    for (slot, name) in expected.iter().enumerate() {
        let mut found = None;
        for (index, (_, actual_name)) in actual_other.iter().enumerate() {
            if !matched[index] && actual_name == name {
                found = Some(index);
                break;
            }
        }
        if let Some(index) = found {
            matched[index] = true;
        } else {
            missing.push((slot, *name));
        }
    }
    let mut extra = Vec::new();
    for (index, entry) in actual_other.iter().enumerate() {
        if !matched[index] {
            extra.push(*entry);
        }
    }
    if !missing.is_empty() || !extra.is_empty() {
        if !missing.is_empty() {
            write!(
                report,
                "; missing {} [{}]",
                missing.len(),
                format_report_entries(&missing)
            )
            .unwrap();
        }
        if !extra.is_empty() {
            write!(
                report,
                "; extra {} [{}]",
                extra.len(),
                format_report_entries(&extra)
            )
            .unwrap();
        }
        return report;
    }
    let mut mismatch = None;
    let mut mismatches = 0;
    for (position, (expected_name, actual_entry)) in
        expected.iter().zip(actual_other.iter()).enumerate()
    {
        let (actual_slot, actual_name) = *actual_entry;
        if *expected_name != actual_name {
            mismatches += 1;
            if mismatch.is_none() {
                mismatch = Some((position, *expected_name, actual_slot, actual_name));
            }
        }
    }
    if let Some((position, expected_name, actual_slot, actual_name)) = mismatch {
        write!(
            report,
            "; reordered ({mismatches} positions differ; first mismatch at position {position}: expected slot {position} {:?}, actual slot {actual_slot} {:?})",
            sample::display_name(&expected_name),
            sample::display_name(&actual_name)
        )
        .unwrap();
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn encoded_names(items: &[&str]) -> Vec<[u8; 12]> {
        items
            .iter()
            .map(|name| encode_name(name).unwrap())
            .collect()
    }

    #[test]
    fn split_list_report_identifies_duplicate_target_and_missing_or_extra_entries() {
        let target = encode_name("T").unwrap();
        let report = describe_list_mismatch(
            &encoded_names(&["A", "B"]),
            &encoded_names(&["A", "T", "B", "T"]),
            target,
        );
        assert!(report.contains("expected 2 slots, actual 4 slots"), "{report}");
        assert!(
            report.contains("duplicate target \"T\" 2 times at slots [1, 3]"),
            "{report}"
        );

        let report = describe_list_mismatch(
            &encoded_names(&["A", "FX6-L", "FX6-R"]),
            &encoded_names(&["A", "T", "NEW"]),
            target,
        );
        assert!(report.contains("target \"T\" at slot 1"), "{report}");
        assert!(
            report.contains("missing 2 [slot 1 \"FX6-L\", slot 2 \"FX6-R\"]"),
            "{report}"
        );
        assert!(report.contains("extra 1 [slot 2 \"NEW\"]"), "{report}");
    }

    #[test]
    fn split_list_report_identifies_first_reordered_mismatch_and_bounds_entries() {
        let target = encode_name("T").unwrap();
        let report = describe_list_mismatch(
            &encoded_names(&["A", "B", "C"]),
            &encoded_names(&["A", "T", "C", "B"]),
            target,
        );
        assert!(report.contains("target \"T\" at slot 1"), "{report}");
        assert!(
            report.contains(
                "reordered (2 positions differ; first mismatch at position 1: expected slot 1 \"B\", actual slot 2 \"C\")"
            ),
            "{report}"
        );

        let expected: Vec<_> = (0..12).map(|i| format!("S{i:02}")).collect();
        let expected: Vec<_> = expected.iter().map(String::as_str).collect();
        let report = describe_list_mismatch(&encoded_names(&expected), &encoded_names(&["T"]), target);
        assert!(report.contains("missing 12 ["), "{report}");
        assert!(report.contains("+6 more"), "{report}");
        assert!(report.len() < 320, "report was not bounded: {report}");
    }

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
                xl_mode: false,
            };
            let error = text
                .finish_split_batch_scp1(&plan, sources, crate::PcmReadWindow::KiB512)
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(port.into_inner().is_empty());
        }
    }
}
