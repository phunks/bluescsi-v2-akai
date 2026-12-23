use std::{io, ops::Range};

use crate::{invalid, sample, Capability};

/// A borrowed view of a decoded AKAI sample header, including older short layouts.
#[derive(Clone, Copy, Debug)]
pub struct SampleHeader<'a>(&'a [u8]);

/// One decoded entry in a sample header's loop table.
#[derive(Clone, Copy, Debug)]
pub struct LoopSlot {
    /// Loop end frame (`AT`), as a zero-based sample offset.
    pub at: u32,
    /// Loop length in frames with 16 fractional bits (one frame is `1 << 16`).
    pub length_q16: u64,
    /// Raw dwell value: `0` for unused, `9999` for HOLD, otherwise milliseconds.
    pub dwell: u16,
}

/// The fields permitted to change in a guarded XL header edit.
#[derive(Clone, Copy, Debug)]
pub enum HeaderEdit {
    /// Change the playback start and end frames.
    Trim,
    /// Set loop 1, including the loop count and playback mode fields.
    Loop,
    /// Clear loop 1 and update the loop count and playback mode fields.
    ClearLoop,
}

impl HeaderEdit {
    /// CDC capability to check before sending this edit.
    pub const fn capability(self) -> Capability {
        match self {
            Self::Trim => Capability::Trim,
            Self::Loop => Capability::Loop,
            Self::ClearLoop => Capability::ClearLoop,
        }
    }

    /// CDC command verb for this edit, without its arguments.
    pub const fn command(self) -> &'static str {
        match self {
            Self::Trim => "TSET",
            Self::Loop => "SSET",
            Self::ClearLoop => "CSET",
        }
    }

    /// Build the guarded write body from an already verified preflight header.
    pub fn encode(self, slot: u8, before: &[u8], proposed: &[u8]) -> io::Result<Vec<u8>> {
        SampleHeader::new(before).validate_edit(SampleHeader::new(proposed), self)?;
        let mut body = vec![slot & 127, slot >> 7];
        body.extend(sample::encode_nibbles(proposed));
        Ok(body)
    }

    /// Require a successful AKAI SysEx acknowledgement (`0x16`, status zero).
    pub fn verify_ack(self, reply: &[u8]) -> io::Result<()> {
        if sample::payload(reply, 0x16)? != [0] {
            return Err(invalid("Akai did not acknowledge the sample header"));
        }
        Ok(())
    }

    /// Preserve a known normalization when editing a stereo partner that was
    /// already checked against its preflight header.
    pub fn preserve_unused_loop_at(self, before: &[u8], current: &[u8], proposed: &mut [u8]) {
        if SampleHeader::new(before).matches_edit_readback(SampleHeader::new(current), true)
            && before != current
            && proposed.len() == 192
        {
            proposed[86..90].copy_from_slice(&current[86..90]);
        }
    }

    /// Verify readback against the requested edit, allowing the XL's known normalizations.
    pub fn verify_readback(
        self,
        before: &[u8],
        expected: &[u8],
        actual: &[u8],
        bulk: bool,
    ) -> io::Result<()> {
        let (old, target, live) = (
            SampleHeader::new(before),
            SampleHeader::new(expected),
            SampleHeader::new(actual),
        );
        let standalone = old.is_standalone_mono();
        let mono_normalized = matches!(self, Self::Trim | Self::ClearLoop)
            && standalone
            && expected != before
            && expected.get(134) == Some(&1)
            && target.mono_flag_changed(live);
        if target.matches_edit_readback(live, !matches!(self, Self::Trim) || bulk || !standalone)
            || mono_normalized
        {
            Ok(())
        } else {
            Err(invalid(target.diff(live)))
        }
    }
}

/// Error message returned by [`SampleHeader::with_trim`] when the requested
/// playback bounds would exclude part of an active loop.
pub const TRIM_LOOP_CONFLICT: &str = "Trim would exclude an active loop; nothing written.";

/// Write an XL header via TSET/SSET/CSET, then verify its SDAT readback.
/// The caller must supply a fresh preflight header for the intended slot and
/// an exchange that returns decoded SysEx frames. CDC has no compare-and-swap
/// against a complete before image for these commands. `bulk` indicates a
/// bulk-uploaded sample, whose Trim readback can normalize an unused loop AT.
pub fn edit_cdc_sample(
    mut exchange: impl FnMut(&str) -> io::Result<Vec<u8>>,
    slot: u8,
    before: &[u8],
    proposed: &[u8],
    edit: HeaderEdit,
    bulk: bool,
) -> io::Result<Vec<u8>> {
    use std::fmt::Write as _;
    let body = edit.encode(slot, before, proposed)?;
    let mut write = format!("{} ", edit.command());
    for byte in body {
        write!(write, "{byte:02x}").expect("writing into a String cannot fail");
    }
    edit.verify_ack(&exchange(&write)?)?;
    let actual = sample::header(&exchange(&format!("SDAT {slot:04x}"))?, slot)?;
    edit.verify_readback(before, proposed, &actual, bulk)
        .map_err(|e| {
            invalid(format!(
                "Akai edit readback did not match the requested header ({e})"
            ))
        })?;
    Ok(actual)
}

impl<'a> SampleHeader<'a> {
    /// Borrow decoded header bytes without validating their length or layout.
    pub fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    fn word(self, offset: usize) -> Option<u32> {
        Some(u32::from_le_bytes(
            self.0.get(offset..offset + 4)?.try_into().ok()?,
        ))
    }

    /// Read the total stored frame count, or `None` if the field is missing.
    pub fn frames(self) -> Option<u32> {
        self.word(26)
    }

    /// Playback bounds as a half-open frame range. The wire end is inclusive.
    pub fn playback_range(self) -> Option<Range<u32>> {
        let (start, end) = (self.word(30)?, self.word(34)?.checked_add(1)?);
        (start < end && end <= self.frames()?).then_some(start..end)
    }

    /// Return the playback start frame, or zero when the bounds are unavailable or invalid.
    pub fn audition_frame(self) -> u32 {
        self.playback_range().map_or(0, |range| range.start)
    }

    /// Iterate over complete loop entries in header order, including unused entries.
    pub fn loops(self) -> impl Iterator<Item = LoopSlot> + 'a {
        self.0
            .get(38..self.0.len().min(134))
            .unwrap_or_default()
            .chunks_exact(12)
            .map(|slot| {
                let mut length = [0; 8];
                length[..6].copy_from_slice(&slot[4..10]);
                LoopSlot {
                    at: u32::from_le_bytes(slot[..4].try_into().unwrap()),
                    length_q16: u64::from_le_bytes(length),
                    dwell: u16::from_le_bytes(slot[10..12].try_into().unwrap()),
                }
            })
    }

    /// Return loop slot 1 if looping is enabled and that slot has nonzero dwell.
    pub fn first_active_loop(self) -> Option<LoopSlot> {
        if *self.0.get(16)? == 0 || *self.0.get(19)? >= 2 {
            return None;
        }
        self.loops().next().filter(|slot| slot.dwell != 0)
    }

    /// Minimum half-open frame range containing every active loop.
    pub fn active_loop_range(self) -> io::Result<Option<Range<u32>>> {
        if self.0.len() < 134 {
            return Err(invalid("incomplete AKAI loop table"));
        }
        if self.0[19] >= 2 {
            return Ok(None);
        }
        let mut required: Option<Range<u32>> = None;
        for slot in self.loops().filter(|slot| slot.dwell != 0) {
            let start = u32::try_from((slot.length_q16 + 65535) >> 16)
                .ok()
                .and_then(|length| slot.at.checked_sub(length));
            let end = slot.at.checked_add(1);
            let (start, end) = start
                .zip(end)
                .ok_or_else(|| invalid("invalid AKAI loop bounds"))?;
            required = Some(required.map_or(start..end, |r| r.start.min(start)..r.end.max(end)));
        }
        Ok(required)
    }

    /// Whether the leading header tag byte has bit 7 set (for example `0x83`).
    /// This bit is not a stereo-pair flag; it does not imply that the sample is
    /// paired or that its `SSPAIR` field is set.
    pub fn tag_bit7(self) -> bool {
        self.0.first().is_some_and(|tag| tag & 0x80 != 0)
    }

    /// Legacy check for the exact `0x83` leading byte, retained for compatibility.
    /// Despite the name, this tag is not a stereo-pair flag and does not prove
    /// that the sample is paired; pairing is tracked separately through fixed
    /// `-L`/`-R` names and valid reciprocal `SSPAIR` links. Prefer [`Self::tag_bit7`].
    pub fn is_stereo_tagged(self) -> bool {
        self.0.first() == Some(&0x83)
    }

    /// Read the raw `SSPAIR` partner address. Missing fields, `0x0000` and
    /// `0xffff` return `None`.
    pub fn sspair(self) -> Option<u16> {
        let bytes = self.0.get(136..138)?;
        (!matches!(bytes, [0, 0] | [255, 255]))
            .then(|| u16::from_le_bytes(bytes.try_into().unwrap()))
    }

    /// Check for the mono tag and no partner address, or a short mono layout.
    pub fn is_standalone_mono(self) -> bool {
        self.0.first() == Some(&3) && (self.0.len() < 140 || self.sspair().is_none())
    }

    /// Check for the 192-byte XL layout with a recognized `0x03`/`0x83` leading tag.
    pub fn is_xl(self) -> bool {
        self.0.len() == 192 && matches!(self.0[0], 3 | 0x83) && self.0[15] == 0x80
    }

    /// Check whether both headers describe standalone XL mono channels with
    /// matching root notes, nonzero frame counts and nonzero sample rates.
    pub fn matches_independent_channel(self, other: Self) -> bool {
        let (l, r) = (self.0, other.0);
        self.is_xl()
            && other.is_xl()
            && self.is_standalone_mono()
            && other.is_standalone_mono()
            && l[2] == r[2]
            && l[26..30] == r[26..30]
            && l[26..30] != [0; 4]
            && l[138..140] == r[138..140]
            && l[138..140] != [0; 2]
    }

    /// CD3000XL may toggle byte 134 on a standalone mono sample after selection or edit.
    pub fn mono_flag_changed(self, other: Self) -> bool {
        let (l, r) = (self.0, other.0);
        l.len() == 192
            && r.len() == 192
            && self.is_standalone_mono()
            && matches!((l[134], r[134]), (0, 1) | (1, 0))
            && l[..134] == r[..134]
            && l[135..] == r[135..]
    }

    /// Compare headers allowing only the known mono flag change after selection.
    pub fn equivalent_after_select(self, other: Self) -> bool {
        self.0 == other.0 || self.mono_flag_changed(other)
    }

    /// Report both header lengths and list the first eight differing shared-byte offsets.
    pub fn diff(self, actual: Self) -> String {
        let changes = self
            .0
            .iter()
            .zip(actual.0)
            .enumerate()
            .filter(|(_, (a, b))| a != b);
        let count = changes.clone().count();
        let offsets: Vec<_> = changes
            .take(8)
            .map(|(i, (a, b))| format!("{i}:{a:02x}->{b:02x}"))
            .collect();
        format!("{} expected / {} read bytes; {count} differing shared bytes; offsets expected->read (hex values): {}",
            self.0.len(), actual.0.len(), if offsets.is_empty() { "none".into() } else { offsets.join(", ") })
    }

    /// Require an XL source header, unchanged length, and changes confined to
    /// the fields allowed by `edit`. This checks byte differences, not bounds.
    pub fn validate_edit(self, proposed: Self, edit: HeaderEdit) -> io::Result<()> {
        let editable = |i| match edit {
            HeaderEdit::Trim => (30..38).contains(&i),
            HeaderEdit::Loop | HeaderEdit::ClearLoop => i == 16 || i == 19 || (38..50).contains(&i),
        };
        if !self.is_xl()
            || proposed.0.len() != self.0.len()
            || self
                .0
                .iter()
                .zip(proposed.0)
                .enumerate()
                .any(|(i, (a, b))| a != b && !editable(i))
        {
            return Err(invalid(
                "Akai header changed or edit affects protected fields; nothing sent",
            ));
        }
        Ok(())
    }

    /// Build an XL trim edit using half-open frame bounds.
    pub fn with_trim(self, start: usize, end: usize) -> io::Result<Vec<u8>> {
        if !self.is_xl() || self.0[19] > 3 {
            return Err(invalid(
                "Unsupported CD3000XL sample header for trim editing",
            ));
        }
        if start >= end || end > self.frames().unwrap() as usize {
            return Err(invalid(
                "Trim must keep at least one frame within the uploaded PCM",
            ));
        }
        if self.playback_range() == Some(start as u32..end as u32) {
            return Ok(self.0.to_vec());
        }
        if self
            .active_loop_range()
            .map_err(|_| invalid("Cannot verify active loop bounds; nothing written"))?
            .is_some_and(|range| start as u32 > range.start || (end as u32) < range.end)
        {
            return Err(invalid(TRIM_LOOP_CONFLICT));
        }
        let mut target = self.0.to_vec();
        target[30..34].copy_from_slice(&(start as u32).to_le_bytes());
        target[34..38].copy_from_slice(&((end - 1) as u32).to_le_bytes());
        Ok(target)
    }

    /// Build an integer-length XL loop with AT at `end` and length `end - start`.
    pub fn with_loop(self, start: usize, end: usize) -> io::Result<Vec<u8>> {
        if !self.is_xl() || self.0[16] > 1 {
            return Err(invalid(
                "Unsupported CD3000XL sample header for loop editing",
            ));
        }
        if start < self.word(30).unwrap() as usize
            || end > self.word(34).unwrap() as usize
            || end >= self.frames().unwrap() as usize
            || end < 16
            || end.saturating_sub(start) < 2
        {
            return Err(invalid(
                "AT / LNG are outside the Akai loop range (AT ≥ 16, within playback bounds)",
            ));
        }
        let mut target = self.0.to_vec();
        target[16] = 1;
        target[19] = 1; // Loop until release.
        target[38..42].copy_from_slice(&(end as u32).to_le_bytes());
        target[42..44].fill(0);
        target[44..48].copy_from_slice(&((end - start) as u32).to_le_bytes());
        target[48..50].copy_from_slice(&9999_u16.to_le_bytes()); // HOLD
        Ok(target)
    }

    /// Build an XL header with loop 1 cleared and looping disabled. Returns an
    /// error if other loop slots are in use.
    pub fn without_first_loop(self) -> io::Result<Vec<u8>> {
        if !self.is_xl() || self.0[19] > 3 {
            return Err(invalid(
                "Unsupported CD3000XL sample header for clearing loop 1",
            ));
        }
        if self.0[16] > 1 || self.loops().skip(1).any(|slot| slot.dwell != 0) {
            return Err(invalid(
                "This sample has other loop slots in use; no loop was cleared.",
            ));
        }
        let mut target = self.0.to_vec();
        target[16] = 0;
        target[19] = target[19].max(2);
        target[38..50].fill(0);
        target[44] = 1;
        Ok(target)
    }

    /// Encode a Q16 edit for an active loop on an unlinked XL mono sample.
    pub fn with_fine_loop(self, at: u32, length_q16: u64) -> io::Result<Vec<u8>> {
        let range = self
            .playback_range()
            .ok_or_else(|| invalid("Invalid XL playback bounds"))?;
        if !self.is_xl()
            || !self.is_standalone_mono()
            || self.first_active_loop().is_none()
            || !range.contains(&at)
            || length_q16 == 0
            || length_q16 > (u64::from(at - range.start) << 16)
        {
            return Err(invalid("Loop is outside the applied Trim bounds"));
        }
        let mut target = self.0.to_vec();
        target[38..42].copy_from_slice(&at.to_le_bytes());
        target[42..48].copy_from_slice(&length_q16.to_le_bytes()[..6]);
        Ok(target)
    }

    /// The fine-loop XSET readback can normalize loop count and disabled loop ATs.
    pub fn matches_fine_loop_readback(self, actual: Self) -> bool {
        if !self.is_xl() || !actual.is_xl() {
            return false;
        }
        let mut expected = self.0.to_vec();
        expected[16..19].copy_from_slice(&actual.0[16..19]);
        for slot in (86..134).step_by(12) {
            if expected[slot + 10..slot + 12] == [0, 0] && actual.0[slot + 10..slot + 12] == [0, 0]
            {
                expected[slot..slot + 4].copy_from_slice(&actual.0[slot..slot + 4]);
            }
        }
        expected == actual.0
    }

    /// The XL may change the AT of a disabled fifth loop after writing loop 1.
    pub fn matches_edit_readback(self, actual: Self, allow_unused_loop_at: bool) -> bool {
        let (expected, actual) = (self.0, actual.0);
        expected == actual
            || (allow_unused_loop_at
                && expected.len() == 192
                && actual.len() == 192
                && expected[96..98] == [0, 0]
                && actual[..86] == expected[..86]
                && actual[90..] == expected[90..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdc_trim_rejects_protected_fields_before_writing() {
        let mut before = [0; 192];
        before[0] = 3;
        before[15] = 0x80;
        before[19] = 3;
        before[26] = 32;
        before[34] = 31;
        let mut trim = SampleHeader::new(&before).with_trim(4, 24).unwrap();
        trim[2] = 60;

        let error = edit_cdc_sample(
            |_| panic!("protected field changes must not reach the transport"),
            0,
            &before,
            &trim,
            HeaderEdit::Trim,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("protected fields"));
    }
}
