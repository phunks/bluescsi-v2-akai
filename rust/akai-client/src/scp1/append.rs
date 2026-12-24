use super::{
    cdb, encode_name, invalid, reply_header, request_header, septets, SampleInfo, SampleListEntry,
    SampleMemory, Scp1Client, ENTER_BULK, LEAVE_BULK,
};
use crate::panel::{self, PlaybackMode};
use crate::sample::{self, slot_septets, GroupedSampleEntry, ALPHABET, NO_HEADER};
use crate::{PanelMode, PanelPage, PanelState};
use std::io::{self, Read, Write};
use std::thread;
use std::time::{Duration, Instant};

use crate::scsi_midi::ENABLE as ENTER_MIDI;
const LARGE_OUT: usize = 65536;
const MAX_SYSEX: usize = 4096;
const RAM_RESERVE: u32 = crate::RAM_RESERVE as u32;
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
    /// Candidate destination slot found during preflight. The sampler may
    /// assign a different slot, reported by [`AppendResult::slot`].
    pub fn slot(&self) -> u8 {
        self.slot
    }

    /// Maximum number of mono PCM frames allowed by the preflight capacity check.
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
    /// Preflight is complete and the first write has not been sent.
    BeforeWrite {
        /// Total mono PCM frames to upload.
        total_frames: u32,
    },
    /// A PCM block was acknowledged.
    Writing {
        /// PCM frames in the acknowledged blocks so far.
        frames_written: u32,
        /// Total mono PCM frames to upload.
        total_frames: u32,
        /// Number of acknowledged PCM blocks so far.
        blocks_written: usize,
        /// Total number of PCM blocks planned for the upload.
        total_blocks: usize,
    },
    /// Writes have completed and post-write verification is about to begin.
    Verifying {
        /// Total mono PCM frames uploaded.
        total_frames: u32,
    },
}

/// Successfully written and verified sample. `header` is decoded, not SysEx.
#[derive(Debug, PartialEq, Eq)]
pub struct AppendResult {
    /// Zero-based slot found when verifying the sample after upload.
    pub slot: u8,
    /// Verified decoded sample header, without SysEx framing or nibble encoding.
    pub header: Vec<u8>,
}

/// Failure of a prepared append. No failed append is retried or rolled back.
#[derive(Debug)]
pub struct AppendError {
    /// Underlying I/O, protocol, validation, or cancellation error.
    pub error: io::Error,
    /// Whether this operation may have modified sampler RAM before failing.
    pub ram_may_have_changed: bool,
    /// Whether the operation stopped in response to an honored cancellation request.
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

    /// Read XL hardware detection without changing the sampler. Only use on
    /// compatible XL models; STAT alone does not identify a sampler model.
    pub fn xl_hardware_status(&mut self) -> io::Result<crate::HardwareStatus> {
        self.ensure_connected()?;
        let result = crate::hardware::read(|opcode, body| self.metadata(opcode, body));
        self.failed = result.is_err();
        result
    }

    /// Read the current front-panel mode over SCP1 without changing it.
    pub fn panel_mode(&mut self) -> io::Result<PanelMode> {
        self.ensure_connected()?;
        let result = self
            .metadata(panel::REQUEST_OPCODE, &panel::REGISTER)
            .and_then(|reply| panel::parse(&reply));
        self.failed = result.is_err();
        result
    }

    /// Read the panel mode and the page word for Single/Multi, including Edit.
    pub fn panel_state(&mut self) -> io::Result<crate::PanelState> {
        let mode = self.panel_mode()?;
        let page_word = if panel::has_scp1_page(mode) {
            let result = self
                .metadata(panel::REQUEST_OPCODE, &panel::PAGE_REGISTER)
                .and_then(|reply| panel::parse_page(mode, &reply));
            self.failed = result.is_err();
            Some(result?)
        } else {
            None
        };
        Ok(crate::PanelState { mode, page_word })
    }

    /// Read the raw XL diagnostic `dword[51]`; not a switch safety check.
    pub fn panel_flags(&mut self) -> io::Result<Option<u32>> {
        self.ensure_connected()?;
        let result = self
            .metadata(panel::REQUEST_OPCODE, &panel::FLAGS_REGISTER)
            .and_then(|reply| panel::parse_flags(&reply));
        self.failed = result.is_err();
        result
    }

    /// Read a consistent XL FX snapshot. Effect records and effect names can
    /// change the edit index, so their reads are restricted by OS and panel mode.
    pub fn xl_effects_snapshot(
        &mut self,
        mode: PanelMode,
        include_names: bool,
    ) -> io::Result<XlEffectsSnapshot> {
        let hardware = self.xl_hardware_status()?;
        let mut names = [Vec::new(), Vec::new()];
        if include_names && matches!(hardware.stat_version_raw, [50, 16] | [52, 16] | [0, 17]) {
            for (kind, list) in names.iter_mut().enumerate() {
                if kind == 0 && matches!(mode, PanelMode::Effects | PanelMode::EffectsEdit) {
                    continue;
                }
                for number in 1..=50 {
                    if kind == 0 && mode == PanelMode::Single && self.panel_mode()? != mode {
                        return Err(invalid("Akai left SINGLE during effect name read"));
                    }
                    list.push(self.xl_fx_preset_name(kind == 1, number)?);
                }
            }
        }
        let single = if hardware.supports_single_effects() {
            self.xl_single_effects()?
        } else {
            None
        };
        let records = if include_names && mode == PanelMode::Single && single.is_some() {
            let records = self.xl_effect_record_map()?;
            if self.xl_single_effects()? != single || self.panel_mode()? != PanelMode::Single {
                return Err(invalid(
                    "SINGLE assignments or page changed during the FX record scan",
                ));
            }
            records
        } else {
            Vec::new()
        };
        Ok(XlEffectsSnapshot {
            hardware,
            names,
            single,
            records,
        })
    }

    /// Capture the FX snapshot before entering EFFECTS; selector 2 can move
    /// the edit index. Do not press EFFECTS again when already on that page,
    /// or when EB16 is known to be absent.
    pub fn open_xl_effects(&mut self) -> io::Result<(crate::PanelState, XlEffectsSnapshot)> {
        let before = self.panel_state()?;
        let snapshot = self.xl_effects_snapshot(before.mode, true)?;
        let panel = if snapshot.hardware.eb16 == crate::Presence::Absent
            || before.mode == PanelMode::Effects
        {
            before
        } else {
            crate::PanelState {
                mode: self.set_panel_mode(PanelMode::Effects)?,
                page_word: None,
            }
        };
        Ok((panel, snapshot))
    }

    /// Refresh the SINGLE FX records and return to EFFECTS, verifying that
    /// reopening the page did not change the original program assignments.
    pub fn refresh_xl_single_effects(&mut self) -> io::Result<XlEffectsSnapshot> {
        if !self.xl_hardware_status()?.supports_single_effects() {
            return Err(input_error(
                "SINGLE FX refresh requires XL OS 1.50 with EB16.",
            ));
        }
        let start = self.panel_state()?;
        if !(start.mode == PanelMode::Effects
            || (start.mode == PanelMode::Single && start.is_mode_switch_base()))
        {
            return Err(input_error(
                "Open normal EFFECTS or SINGLE / SLCT before refreshing FX records.",
            ));
        }
        let Some((program, _)) = self.xl_single_effects()? else {
            return Err(input_error(
                "SINGLE playback is required; no panel keys were sent.",
            ));
        };
        if start.mode == PanelMode::Effects {
            self.set_panel_mode(PanelMode::Single)?;
        }
        let snapshot = self.xl_effects_snapshot(PanelMode::Single, true)?;
        let Some((active, rows)) = snapshot.single else {
            return Err(invalid("Could not read the SINGLE FX assignments."));
        };
        if active != program || snapshot.records.is_empty() {
            return Err(invalid("SINGLE context changed during the FX refresh."));
        }
        let panel = self.panel_state()?;
        if panel.mode != PanelMode::Single || !panel.is_mode_switch_base() {
            return Err(invalid(
                "Could not verify SINGLE / SLCT before reopening EFFECTS.",
            ));
        }
        self.set_panel_mode(PanelMode::Effects)?;
        let assignments = |r: [[Option<u8>; 3]; 4]| [r[0][0], r[1][0], r[2][1], r[3][1]];
        if !self
            .xl_single_effects()?
            .is_some_and(|(p, r)| p == program && assignments(r) == assignments(rows))
        {
            return Err(invalid(
                "SINGLE assignments changed while reopening EFFECTS.",
            ));
        }
        Ok(snapshot)
    }

    /// Read one of the first 50 XL effect or reverb preset names.
    /// Effect-name reads update the firmware's edit index; avoid them on EFFECTS pages.
    pub fn xl_fx_preset_name(&mut self, reverb: bool, number: u8) -> io::Result<Option<String>> {
        let index = number
            .checked_sub(1)
            .filter(|&n| n < 50)
            .ok_or_else(|| input_error("FX preset number must be 1–50"))?;
        self.ensure_connected()?;
        let request = [index, 0, if reverb { 4 } else { 2 }, 0, 0, 12, 0];
        let result = self.metadata(0x2d, &request).and_then(|reply| {
            if reply == b"\xf0\x47\x00\x16\x48\x01\xf7" {
                return Ok(None);
            }
            let body = sample::payload(&reply, 0x2e)?;
            if body.len() != 31 || !body.starts_with(&request) || body[7..].iter().any(|&n| n > 15)
            {
                return Err(invalid("invalid XL preset name reply"));
            }
            let name: Option<String> = body[7..]
                .chunks_exact(2)
                .map(|pair| {
                    ALPHABET
                        .get(usize::from(pair[0] | pair[1] << 4))
                        .copied()
                        .map(char::from)
                })
                .collect();
            Ok(name
                .map(|n| n.trim_end().to_owned())
                .filter(|n| !n.is_empty()))
        });
        self.failed = result.is_err();
        result
    }

    /// Read SINGLE EFFECTS assignments on XL OS 1.50. Call only on a confirmed
    /// compatible XL. Returns `None` outside SINGLE playback or the normal
    /// SINGLE/EFFECTS pages. No settings are written. Effect record reads update
    /// the firmware's edit index, so they are performed only on the SINGLE page.
    /// Returns zero-based preset indices and raw route choices; unavailable
    /// values are `None`. Rows are FX1, FX2, RV3, RV4; columns are effect,
    /// reverb, and route (only RV3/RV4).
    pub fn xl_single_effects(&mut self) -> io::Result<Option<(u8, [[Option<u8>; 3]; 4])>> {
        let mode = self.panel_mode()?;
        if !matches!(mode, crate::PanelMode::Single | crate::PanelMode::Effects)
            || self.playback_mode()? != PlaybackMode::Single
        {
            return Ok(None);
        }
        let program = self.single_program_number()?;
        let mut raw = [None; 4];
        for (column, value) in raw.iter_mut().enumerate() {
            *value = self
                .xl_fx_assignment_bytes([program, 0, 1, 0, column as u8, 1, 0])?
                .and_then(|bytes| bytes[0].filter(|&index| index < 50));
        }
        let mut rows = [[None; 3]; 4];
        rows[0][0] = raw[0];
        rows[1][0] = raw[1];
        rows[2][1] = raw[2];
        rows[3][1] = raw[3];
        if mode == crate::PanelMode::Single {
            for row in 0..2 {
                if let Some(index) = raw[row] {
                    if self.panel_mode()? != mode {
                        return Ok(None);
                    }
                    if let Some([route, reverb]) =
                        self.xl_fx_assignment_bytes([index, 0, 2, 0x5e, 0, 2, 0])?
                    {
                        rows[row][1] = reverb.filter(|&index| index < 50);
                        rows[row + 2][2] = route.filter(|&index| index < 5);
                    }
                }
            }
        }
        if self.panel_mode()? != mode
            || self.playback_mode()? != PlaybackMode::Single
            || self.single_program_number()? != program
        {
            return Ok(None);
        }
        Ok(Some((program, rows)))
    }

    /// Read the first 50 XL effect records' route and reverb references on the
    /// normal SINGLE page. Selector 2 changes an edit scratch byte; do not use
    /// this with concurrent front-panel operation. Call on a verified XL 1.50.
    pub fn xl_effect_record_map(&mut self) -> io::Result<Vec<[Option<u8>; 2]>> {
        let mut records = Vec::with_capacity(50);
        for index in 0..50 {
            if self.panel_mode()? != crate::PanelMode::Single {
                return Err(invalid(
                    "effect record scan requires the normal SINGLE page",
                ));
            }
            let [route, reverb] = self
                .xl_fx_assignment_bytes([index, 0, 2, 0x5e, 0, 2, 0])?
                .unwrap_or_default();
            records.push([
                route.filter(|&value| value < 5),
                reverb.filter(|&value| value < 50),
            ]);
        }
        Ok(records)
    }

    /// Write one XL OS 1.50 SINGLE assignment in RAM on the normal EFFECTS page.
    /// Columns are FX1, FX2, RV3 reverb, RV4 reverb; indices are zero-based.
    /// Requires an unchanged baseline. Does not save to disk or retry a write.
    pub fn set_xl_single_effect_assignment(
        &mut self,
        program: u8,
        expected: [u8; 4],
        column: u8,
        index: u8,
    ) -> io::Result<[[Option<u8>; 3]; 4]> {
        if program > 127 || column > 3 || index >= 50 || expected.iter().any(|&n| n >= 50) {
            return Err(input_error("invalid SINGLE FX assignment"));
        }
        let status = self.xl_hardware_status()?;
        if !status.supports_single_effects() {
            return Err(input_error("SINGLE FX writes require XL OS 1.50 and EB16"));
        }
        let context = |client: &mut Self| -> io::Result<bool> {
            Ok(client.panel_mode()? == crate::PanelMode::Effects
                && client.playback_mode()? == PlaybackMode::Single
                && client.single_program_number()? == program)
        };
        let assignments =
            |rows: &[[Option<u8>; 3]; 4]| [rows[0][0], rows[1][0], rows[2][1], rows[3][1]];
        if !context(self)? {
            return Err(input_error(
                "select the original SINGLE Program and open EFFECTS",
            ));
        }
        let Some((active, before)) = self.xl_single_effects()? else {
            return Err(invalid(
                "could not read SINGLE assignments; nothing written",
            ));
        };
        if active != program || assignments(&before) != expected.map(Some) || !context(self)? {
            return Err(invalid("SINGLE assignments changed; nothing written"));
        }
        let mut desired = expected;
        desired[usize::from(column)] = index;
        if desired == expected {
            return Ok(before);
        }
        let result = (|| {
            let request = [program, 0, 1, 0, column, 1, 0, index & 15, index >> 4];
            let ack = self.metadata(0x2e, &request)?;
            if ack != b"\xf0\x47\x00\x16\x48\x00\xf7" {
                return Err(invalid("FXDATA success ACK not received"));
            }
            if !context(self)? {
                return Err(invalid("SINGLE Program or page changed during write"));
            }
            match self.xl_single_effects()? {
                Some((active, rows))
                    if active == program && assignments(&rows) == desired.map(Some) =>
                {
                    Ok(rows)
                }
                _ => Err(invalid(
                    "SINGLE FX readback did not match all four assignments",
                )),
            }
        })();
        self.failed = result.is_err();
        result.map_err(|error| io::Error::new(error.kind(), format!("FX write not verified: {error}. Check the Akai and Refresh Akai before retrying.")))
    }

    fn xl_fx_assignment_bytes(&mut self, request: [u8; 7]) -> io::Result<Option<[Option<u8>; 2]>> {
        self.ensure_connected()?;
        let result = self.metadata(0x2d, &request).and_then(|reply| {
            if reply == b"\xf0\x47\x00\x16\x48\x01\xf7" {
                return Ok(None);
            }
            let body = sample::payload(&reply, 0x2e)?;
            if body.len() != 7 + 2 * usize::from(request[5])
                || !body.starts_with(&request)
                || body[7..].iter().any(|&n| n > 15)
            {
                return Err(invalid("invalid XL FX assignment reply"));
            }
            let mut bytes = [None; 2];
            for (byte, pair) in bytes.iter_mut().zip(body[7..].chunks_exact(2)) {
                *byte = Some(pair[0] | pair[1] << 4);
            }
            Ok(Some(bytes))
        });
        self.failed = result.is_err();
        result
    }

    /// Press and release the front-panel Single, Multi, Sample or Effects key via XL SysEx.
    /// Use only on an idle compatible XL sampler, without concurrent panel input.
    /// Sends the mode key even if the source page is unknown or already matches.
    /// Verifies the destination; Single/Multi also verify base page and playback.
    /// Sample confirms the displayed mode only and leaves playback unchanged.
    /// There is no SysEx ACK.
    /// If sending fails, the key may not have been released. Check the sampler and
    /// reconnect before retrying; do not assume the state is unchanged.
    ///
    /// ```no_run
    /// use bluescsi_akai_client::{PanelMode, Scp1Client};
    /// use std::io::{self, Read, Write};
    ///
    /// fn switch_to_multi(port: &mut (impl Read + Write)) -> io::Result<()> {
    ///     let mut sampler = Scp1Client::connect_hybrid_metadata(port, 6)?;
    ///     sampler.set_panel_mode(PanelMode::Multi)?;
    ///     Ok(())
    /// }
    /// ```
    pub fn set_panel_mode(&mut self, mode: PanelMode) -> io::Result<PanelMode> {
        self.set_panel_mode_with_spacing(mode, Duration::from_millis(200))
    }

    /// Opt-in fast path for auditioning: press and release Single or Multi
    /// using fixed 50 ms spacing between key edges instead of the normal 200 ms.
    /// This is hardware tuning for best-effort auditioning only. There is no
    /// retry and no fallback if the sampler misses a key edge; readbacks and
    /// failure handling match [`Self::set_panel_mode`], so callers must verify
    /// success before sending Note On and treat failure as no audition.
    pub fn set_audition_playback_mode(&mut self, mode: PanelMode) -> io::Result<PanelMode> {
        if !matches!(mode, PanelMode::Single | PanelMode::Multi) {
            return Err(input_error("audition playback mode requires Single or Multi"));
        }
        self.set_panel_mode_with_spacing(mode, Duration::from_millis(50))
    }

    fn set_panel_mode_with_spacing(
        &mut self,
        mode: PanelMode,
        edge_spacing: Duration,
    ) -> io::Result<PanelMode> {
        let (key, playback) = match mode {
            PanelMode::Single => (0, Some(PlaybackMode::Single)),
            PanelMode::Multi => (4, Some(PlaybackMode::Multi)),
            // Matrix key 8; the destination is confirmed by readback below.
            PanelMode::Sample => (8, None),
            PanelMode::Effects => (12, None),
            _ => return Err(input_error("panel key requires Single, Multi, Sample or Effects")),
        };
        self.ensure_connected()?;
        let result = (|| {
            self.tap_xl_panel_key_with_spacing(key, edge_spacing)?;
            let state = if mode == PanelMode::Sample {
                crate::PanelState {
                    mode: self.panel_mode()?,
                    page_word: None,
                }
            } else {
                self.panel_state()?
            };
            if state.mode != mode || (playback.is_some() && !state.is_mode_switch_base()) {
                return Err(invalid(format!(
                    "panel key {mode:?}: unexpected readback {state:?}"
                )));
            }
            if let Some(expected) = playback {
                if self.playback_mode()? != expected {
                    return Err(invalid(format!(
                        "panel key {mode:?}: playback readback mismatch"
                    )));
                }
            }
            Ok(mode)
        })();
        self.failed = result.is_err();
        result
    }

    /// Navigate within plain Single or Multi on an idle XL confirmed to run OS 1.52.
    /// Uses only page-navigation Fn keys, verifies every landing, and does not
    /// change modes or fall back to register writes. Do not operate the panel concurrently.
    pub fn select_panel_page(&mut self, target: PanelPage) -> io::Result<PanelState> {
        let (mode, playback) = match target.plain_mode() {
            Some(PanelMode::Single) => (PanelMode::Single, PlaybackMode::Single),
            Some(PanelMode::Multi) => (PanelMode::Multi, PlaybackMode::Multi),
            _ => return Err(input_error("page selection requires Single or Multi")),
        };
        let mut state = self.panel_state()?;
        let mut page = state
            .page()
            .filter(|page| page.plain_mode() == Some(mode))
            .ok_or_else(|| {
                input_error("select the matching Single or Multi mode on a known page first")
            })?;
        if page == target {
            return Ok(state);
        }
        if self.playback_mode()? != playback {
            return Err(input_error(
                "playback does not match the panel; select its mode tab first",
            ));
        }
        let result = (|| {
            for _ in 0..2 {
                let (index, landing) = page.navigation_step(target);
                let operation = format!("F{} from {page:?}", index + 1);
                // ROM F000:AFA0 maps matrix key 1 + 4*n to Fn event 0x40 + n.
                self.tap_xl_panel_key(1 + 4 * index)
                    .map_err(|err| io::Error::new(err.kind(), format!("{operation}: {err}")))?;
                state = self.panel_state()?;
                let actual = state.page().filter(|actual| {
                    actual.plain_mode() == Some(mode)
                        && landing.map_or(!actual.is_rnum(), |expected| *actual == expected)
                });
                page = actual.ok_or_else(|| {
                    invalid(format!("{operation}: unexpected page readback {state:?}"))
                })?;
                if self.playback_mode()? != playback {
                    return Err(invalid(format!("{operation}: playback readback mismatch")));
                }
                if page == target {
                    return Ok(state);
                }
            }
            Err(invalid(
                "panel navigation did not reach the target in two steps",
            ))
        })();
        self.failed = result.is_err();
        result
    }

    /// Exit SINGLE / RNUM with F7 and return the actual landing page.
    /// Use on a compatible XL with no concurrent front-panel operation.
    pub fn exit_single_rnum(&mut self) -> io::Result<PanelState> {
        let before = self.panel_state()?;
        if before.mode != PanelMode::Single || before.page_name() != Some("RNUM") {
            return Err(input_error("RNUM EXIT requires the SINGLE / RNUM page"));
        }
        if self.playback_mode()? != PlaybackMode::Single {
            return Err(input_error("RNUM EXIT: SINGLE playback not confirmed"));
        }
        let result = (|| {
            self.tap_xl_panel_key(25)?;
            let after = self.panel_state()?;
            if after.mode != PanelMode::Single || matches!(after.page_name(), None | Some("RNUM")) {
                return Err(invalid(format!(
                    "RNUM EXIT: unexpected page readback {after:?}"
                )));
            }
            if self.playback_mode()? != PlaybackMode::Single {
                return Err(invalid("RNUM EXIT: SINGLE playback not confirmed"));
            }
            Ok(after)
        })();
        self.failed = result.is_err();
        result
    }

    fn tap_xl_panel_key(&mut self, key: u8) -> io::Result<()> {
        self.tap_xl_panel_key_with_spacing(key, Duration::from_millis(200))
    }

    fn tap_xl_panel_key_with_spacing(&mut self, key: u8, edge_spacing: Duration) -> io::Result<()> {
        self.enter_mode(ENTER_MIDI)?;
        let mut frame = [0xf0, 0x47, 0, 0x20, 0x48, key, 0, 0xf7];
        self.send_sysex(&frame)
            .map_err(|err| panel_key_error("press", err))?;
        // Leave time for the panel loop to observe each edge separately.
        thread::sleep(edge_spacing);
        frame[6] = 1;
        self.send_sysex(&frame)
            .map_err(|err| panel_key_error("release", err))?;
        thread::sleep(edge_spacing);
        self.control(LEAVE_BULK, &[], &mut [])
    }

    /// Read XL Misc byte 75, independently of the visible panel mode.
    fn playback_mode(&mut self) -> io::Result<PlaybackMode> {
        self.ensure_connected()?;
        let result = self
            .read_panel_register(&panel::PLAYBACK_REGISTER)
            .and_then(PlaybackMode::parse);
        self.failed = result.is_err();
        result
    }

    /// Return the SINGLE or MULTI panel mode corresponding to XL playback,
    /// without sending a panel key or changing the visible page.
    pub fn playback_panel_mode(&mut self) -> io::Result<PanelMode> {
        self.playback_mode().map(|mode| match mode {
            PlaybackMode::Single => PanelMode::Single,
            PlaybackMode::Multi => PanelMode::Multi,
        })
    }

    /// Read the retained Single MIDI Program number (0–127), not a PLIST index.
    pub fn single_program_number(&mut self) -> io::Result<u8> {
        self.ensure_connected()?;
        let result = self
            .read_panel_register(&panel::SINGLE_NUMBER)
            .and_then(|number| {
                if number > 127 {
                    return Err(invalid("invalid Single MIDI Program number"));
                }
                Ok(number)
            });
        self.failed = result.is_err();
        result
    }

    /// Select a zero-based MIDI Program number in Single or Single + Edit and verify readback.
    /// Requires Single playback before and after selection, even if the number is unchanged.
    /// The panel shows 1–128. All resident Programs sharing the number become active;
    /// this does not change any header or assign a Multi Part. An empty number is allowed.
    /// After a transfer or verification error, reconnect and read the selection before retrying.
    pub fn set_single_program_number(&mut self, number: u8) -> io::Result<u8> {
        if number > 127 {
            return Err(input_error("Single MIDI Program number must be 0–127"));
        }
        if !matches!(
            self.panel_mode()?,
            PanelMode::Single | PanelMode::SingleEdit
        ) {
            return Err(input_error("Single or Single + Edit panel mode required"));
        }
        if self.playback_mode()? != PlaybackMode::Single {
            return Err(input_error(
                "Single playback required; select the Single mode tab first",
            ));
        }
        let result = (|| {
            self.write_single_number(number)?;
            if self.playback_mode()? != PlaybackMode::Single {
                return Err(invalid(
                    "Single Program selection: playback readback mismatch",
                ));
            }
            Ok(number)
        })();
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
            self.write_and_verify(
                slot,
                &mono,
                flags,
                HeaderCheck::Mono,
                &mut state,
                &mut progress,
                &names,
            )
        })();
        self.failed = result.is_err();
        result.map_err(|error| state.error(error))
    }

    /// Append mono signed 16-bit little-endian PCM and return its actual LIST index.
    ///
    /// `name` must be a unique AKAI name (1–12 characters, uppercase), and
    /// `sample_rate` must be 11025, 22050 or 44100 Hz. The sampler must be
    /// exclusively controlled by the caller for the duration of the operation.
    /// Success requires a matching sample header, complete PCM readback, and a stable LIST.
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
                &names,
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
                )));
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
            self.write_and_verify(slot, &mono, flags, check, &mut state, &mut progress, &names)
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
        before: &[[u8; 12]],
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
        let (inventory, slot) = self.resolve_written_sample(before, name, slot)?;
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
        sample::verify_upload_playback(&header, frames)?;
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
        if self.names()? != inventory {
            return Err(invalid("sample list changed after PCM readback"));
        }
        Ok(AppendResult { slot, header })
    }

    fn resolve_written_sample(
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
            "sample list does not preserve existing entries after write using selector {slot}: expected {} entries, got {} entries and new sample at slots {locations:?}",
            before.len() + 1,
            actual.len(),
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
        match self.read_sysex_reply(timeout, accept_wait) {
            Err(err) if !self.failed => self.leave_with_error(err),
            result => result,
        }
    }

    fn read_sysex_reply(&mut self, timeout: Duration, accept_wait: bool) -> io::Result<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        let mut message = Vec::new();
        while Instant::now() < deadline {
            let size = self.pending(false)?;
            if size != 0 {
                if size > MAX_SYSEX - message.len() {
                    return Err(invalid("oversized sampler SysEx reply"));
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
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "incomplete sampler SysEx reply",
        ))
    }

    /// Run related SysEx requests in one MIDI mode session. A transport error
    /// prevents all further sends, including mode cleanup. Raw MIDI note SEND
    /// failures leave note cleanup available inside the closure.
    pub fn midi_session<T>(
        &mut self,
        run: impl FnOnce(&mut MidiSession<'_, '_, P>) -> io::Result<T>,
    ) -> io::Result<T> {
        self.ensure_connected()?;
        self.enter_mode(ENTER_MIDI)?;
        let mut session = MidiSession {
            client: self,
            interrupted: false,
        };
        let result = run(&mut session);
        let interrupted = session.interrupted;
        if self.failed {
            return result.and_then(|_| {
                Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "SCP1 session failed; reconnect",
                ))
            });
        }
        match result {
            Ok(_) if interrupted => {
                self.leave_with_error(invalid("sampler SysEx exchange was interrupted"))
            }
            Ok(value) => {
                self.control(LEAVE_BULK, &[], &mut [])?;
                Ok(value)
            }
            Err(err) => self.leave_with_error(err),
        }
    }

    /// Exchange one AKAI SysEx request outside an existing MIDI session.
    pub fn read_sysex(&mut self, opcode: u8, body: &[u8]) -> io::Result<Vec<u8>> {
        self.ensure_connected()?;
        if body.len() > MAX_SYSEX - 6 {
            return Err(input_error("oversized sampler SysEx request"));
        }
        let result = self.metadata(opcode, body);
        self.failed |= result.is_err();
        result
    }

    /// Read metadata for callers still consuming the raw SysEx reply.
    pub fn read_metadata_frame(&mut self, request: MetadataRequest) -> io::Result<Vec<u8>> {
        request.exchange(|opcode, body| self.read_sysex(opcode, body))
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

    fn read_panel_register(&mut self, register: &[u8; 7]) -> io::Result<u8> {
        let reply = self.metadata(panel::REQUEST_OPCODE, register)?;
        panel::register_value(&reply, register)
    }

    fn write_single_number(&mut self, number: u8) -> io::Result<()> {
        let register = &panel::SINGLE_NUMBER;
        let before = self.read_panel_register(register)?;
        if before > 127 {
            return Err(invalid("invalid Single MIDI Program number"));
        }
        if before == number {
            return Ok(());
        }
        let mut body = [0; 9];
        body[..7].copy_from_slice(register);
        body[7] = number & 15;
        body[8] = number >> 4;
        // Program selection is separate from mode/page navigation (SysEx 0x20).
        let ack = self.metadata(panel::MISCDATA_OPCODE, &body)?;
        let ack = sample::payload(&ack, 0x16)?;
        // The sampler can apply a register write despite a nonzero ACK; readback decides.
        if ack.len() != 1 {
            return Err(invalid("AKAI panel register write was not acknowledged"));
        }
        if self.read_panel_register(register)? != number {
            return Err(invalid("AKAI panel register readback mismatch"));
        }
        Ok(())
    }

    fn names(&mut self) -> io::Result<Vec<[u8; 12]>> {
        let reply = self.metadata(4, &[])?;
        sample::names(&reply)
    }

    /// Verify the expected resident sample, enable SCP1 PCM, and read one frame
    /// to select it for PLAY. The read is two bytes (one mono signed PCM16LE
    /// frame): SCP1 supports `download_pcm(slot, offset, 1)`, and even with CP64
    /// negotiated a two-byte PCM read uses an ordinary length CDB rather than
    /// the special 64 KiB CP64 CDB.
    ///
    /// The text-CDC `BPSRT` one-frame probe is not retained because SCP1 cannot
    /// read one frame or because of a size limit. `SCP1BEGIN` on a Hybrid port
    /// is one-way: returning to AKAI text requires dropping DTR, closing and
    /// reopening the port. Callers that still need text CDC afterward, such as
    /// a Snapshot import preflight reuse check, must therefore stay in text
    /// mode and use the `BPSRT` probe; see the application docs for the actual
    /// call sites.
    pub fn select_sample_for_play(
        &mut self,
        slot: u8,
        name: &str,
        expected: &[u8],
    ) -> io::Result<crate::AuditionFrame> {
        crate::select_sample_for_play(
            self,
            slot,
            name,
            expected,
            Self::list_samples,
            Self::sample_header,
            |client, slot, offset| {
                client.enable_pcm()?;
                client.download_pcm(slot, offset, 1)
            },
        )
    }

    /// Guard and verify a single XL header edit in a scoped MIDI session.
    /// Use [`MidiSession::edit_sample`] when batching several metadata operations.
    pub fn edit_sample(
        &mut self,
        slot: u8,
        before: &[u8],
        proposed: &[u8],
        edit: crate::HeaderEdit,
        bulk: bool,
    ) -> io::Result<Vec<u8>> {
        self.midi_session(|session| session.edit_sample(slot, before, proposed, edit, bulk))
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

/// Access to the sampler MIDI queue while a [`Scp1Client`] owns MIDI mode.
pub struct MidiSession<'a, 'port, P: Read + Write + ?Sized> {
    client: &'a mut Scp1Client<'port, P>,
    interrupted: bool,
}

/// XL hardware and effects data captured by [`Scp1Client::xl_effects_snapshot`].
#[derive(Debug)]
pub struct XlEffectsSnapshot {
    /// Hardware detection and memory status read at the start of the snapshot.
    pub hardware: crate::HardwareStatus,
    /// Effect names at index 0 and reverb names at index 1, in preset order.
    /// An empty list means the scan was skipped; `None` means no usable name.
    pub names: [Vec<Option<String>>; 2],
    /// Selected zero-based MIDI Program number and its Single effects assignments,
    /// when available. Rows are FX1, FX2, RV3, RV4; columns are effect preset
    /// index, reverb preset index, and raw route. Preset indices are zero-based.
    pub single: Option<(u8, [[Option<u8>; 3]; 4])>,
    /// For each scanned effect preset, its raw route and zero-based reverb index.
    /// The vector is empty if records were not scanned.
    pub records: Vec<[Option<u8>; 2]>,
}

/// Metadata operations whose replies may still be needed as raw SysEx frames.
#[derive(Clone, Copy, Debug)]
pub enum MetadataRequest {
    /// Sampler status (`RSTAT`).
    Status,
    /// Resident Program names in list order.
    Programs,
    /// Resident sample names in list order.
    Samples,
    /// Whole Global settings block (`RMDATA`).
    Global,
    /// Program header at a zero-based Program list index.
    Program(u8),
    /// Keygroup header for the given Program and Keygroup indices.
    Keygroup {
        /// Zero-based Program list index.
        program: u8,
        /// Zero-based Keygroup index within the Program (`0..=127` on the wire).
        group: u8,
    },
    /// Sample header at a zero-based sample list slot.
    Sample(u8),
}

impl MetadataRequest {
    fn exchange(self, send: impl FnOnce(u8, &[u8]) -> io::Result<Vec<u8>>) -> io::Result<Vec<u8>> {
        match self {
            Self::Status => send(0, &[]),
            Self::Programs => send(2, &[]),
            Self::Samples => send(4, &[]),
            Self::Global => send(0x10, &[]),
            Self::Program(program) => send(6, &slot_septets(program)),
            Self::Keygroup { program, group } => {
                if group > 127 {
                    return Err(input_error("Invalid SCP1 keygroup index"));
                }
                let [lo, hi] = slot_septets(program);
                send(8, &[lo, hi, group])
            }
            Self::Sample(slot) => send(0x0a, &slot_septets(slot)),
        }
    }
}

impl<P: Read + Write + ?Sized> MidiSession<'_, '_, P> {
    fn send_note(&mut self, message: [u8; 3], require_connected: bool) -> io::Result<()> {
        if self.interrupted {
            return Err(invalid("sampler SysEx exchange was interrupted"));
        }
        if require_connected {
            self.client.ensure_connected()?;
        }
        // Raw non-bulk SEND has no queued SysEx reply. Keep an uncertain SEND
        // failure from poisoning the session so Note Off cleanup can still be
        // attempted inside the same scoped MIDI closure.
        self.client
            .control_request(cdb(0x0c, message.len(), false), &message, &mut [])
    }

    /// Send a raw MIDI Note On message. `channel` is 1-based; `note` and
    /// `velocity` are 7-bit values, and velocity must be nonzero.
    pub fn note_on(&mut self, channel: u8, note: u8, velocity: u8) -> io::Result<()> {
        if !(1..=16).contains(&channel) || note > 127 || velocity == 0 || velocity > 127 {
            return Err(input_error("invalid MIDI Note On message"));
        }
        self.send_note([0x90 | (channel - 1), note, velocity], true)
    }

    /// Send a raw MIDI Note Off message. `channel` is 1-based; `note` and
    /// `velocity` are 7-bit values, including zero.
    pub fn note_off(&mut self, channel: u8, note: u8, velocity: u8) -> io::Result<()> {
        if !(1..=16).contains(&channel) || note > 127 || velocity > 127 {
            return Err(input_error("invalid MIDI Note Off message"));
        }
        self.send_note([0x80 | (channel - 1), note, velocity], false)
    }

    /// Send a read-only metadata request and return the raw SysEx reply frame
    /// for the caller to decode.
    pub fn read_metadata_frame(&mut self, request: MetadataRequest) -> io::Result<Vec<u8>> {
        request.exchange(|opcode, body| self.exchange(opcode, body, false))
    }

    /// Re-read the live XL header and send SHDR only if protected fields agree.
    /// The caller must verify the returned ACK and read back the edited header;
    /// prefer [`Self::edit_sample`] for verified writes.
    pub fn write_guarded_header(
        &mut self,
        body: &[u8],
        edit: crate::HeaderEdit,
    ) -> io::Result<Vec<u8>> {
        let [lo, hi, nibbles @ ..] = body else {
            return Err(input_error("invalid SCP1 sample edit payload"));
        };
        if *lo >= 128 || *hi > 1 || nibbles.len() != 384 {
            return Err(input_error("invalid SCP1 sample edit selectors or header"));
        }
        let slot = lo | (hi << 7);
        let proposed = sample::decode_nibbles(nibbles, 192)?;
        let live = sample::header(&self.exchange(0x0a, &[*lo, *hi], false)?, slot)?;
        crate::SampleHeader::new(&live).validate_edit(crate::SampleHeader::new(&proposed), edit)?;
        self.exchange(0x0b, body, true)
    }

    /// Apply a single XL header edit and return the verified readback. The
    /// caller supplies the expected preflight header and handles pair-level policy.
    pub fn edit_sample(
        &mut self,
        slot: u8,
        before: &[u8],
        proposed: &[u8],
        edit: crate::HeaderEdit,
        bulk: bool,
    ) -> io::Result<Vec<u8>> {
        let body = edit.encode(slot, before, proposed)?;
        let live = sample::header(
            &self.read_metadata_frame(MetadataRequest::Sample(slot))?,
            slot,
        )?;
        if live != before {
            return Err(invalid("Akai header changed since preflight; nothing sent"));
        }
        if live == proposed {
            return Ok(live);
        }
        edit.verify_ack(&self.exchange(0x0b, &body, true)?)?;
        let actual = sample::header(
            &self.read_metadata_frame(MetadataRequest::Sample(slot))?,
            slot,
        )?;
        edit.verify_readback(before, proposed, &actual, bulk)
            .map_err(|e| {
                invalid(format!(
                    "Akai edit readback did not match the requested header ({e})"
                ))
            })?;
        Ok(actual)
    }

    /// Exchange an AKAI SysEx message. Write replies may be preceded by WAIT.
    pub fn exchange(&mut self, opcode: u8, body: &[u8], write: bool) -> io::Result<Vec<u8>> {
        if self.interrupted {
            return Err(invalid("sampler SysEx exchange was interrupted"));
        }
        if body.len() > MAX_SYSEX - 6 {
            return Err(input_error("oversized sampler SysEx request"));
        }
        if self.client.pending(false)? != 0 {
            self.interrupted = true;
            return Err(invalid("sampler MIDI queue is not empty"));
        }
        let mut request = vec![0xf0, 0x47, 0, opcode, 0x48];
        request.extend_from_slice(body);
        request.push(0xf7);
        self.client.send_sysex(&request)?;
        let result = self
            .client
            .read_sysex_reply(Duration::from_secs(if write { 5 } else { 2 }), write);
        self.interrupted = result.is_err();
        result
    }
}

fn input_error(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn panel_key_error(edge: &str, err: io::Error) -> io::Error {
    io::Error::new(
        err.kind(),
        format!("panel key {edge} failed; key release is unconfirmed: {err}"),
    )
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
