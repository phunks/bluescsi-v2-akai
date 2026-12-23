//! Guarded trim and loop transactions over native SCP1 or CDC.
use crate::{
    metadata::{self, MetadataSource},
    Capability, HeaderEdit, MetadataRequest, SampleHeader, TRIM_LOOP_CONFLICT,
};
#[derive(Clone, Debug)]
pub struct EditSample {
    pub index: usize,
    pub name: String,
    pub header: Vec<u8>,
    pub bulk: bool,
}
impl EditSample {
    fn is_stereo_tagged(&self) -> bool {
        SampleHeader::new(&self.header).is_stereo_tagged()
    }
    fn stereo_partner_address(&self) -> Result<Option<u16>, String> {
        sspair_partner(&self.header)
    }
}
fn sspair_partner(header: &[u8]) -> Result<Option<u16>, String> {
    if header.get(136..138) == Some([0xfe, 0xff].as_slice()) {
        return Err("SSPAIR 0xfffe is unresolved and cannot be treated as a stereo partner; nothing written".into());
    }
    let parsed = SampleHeader::new(header);
    if let Some(address) = parsed.sspair() {
        return Ok(Some(address));
    }
    if parsed.is_stereo_tagged() {
        return Err("Tag 0x83 without a valid SSPAIR partner is not a verified stereo pair; nothing written".into());
    }
    Ok(None)
}
#[derive(Clone, Copy)]
pub enum SampleEdit {
    Loop {
        start: usize,
        end: usize,
    },
    ClearLoop,
    Trim {
        start: usize,
        end: usize,
        allow_clear: bool,
    },
}
pub trait HeaderTransport: MetadataSource {
    fn supports(&mut self, cap: Capability) -> Result<bool, String>;
    fn edit_header(
        &mut self,
        edit: HeaderEdit,
        slot: u8,
        before: &[u8],
        target: &[u8],
        bulk: bool,
    ) -> Result<Vec<u8>, String>;
}
pub struct CdcEditor<'a>(pub &'a mut metadata::Exchange<'a>);
impl MetadataSource for CdcEditor<'_> {
    fn frame(&mut self, r: MetadataRequest) -> Result<Vec<u8>, String> {
        self.0.frame(r)
    }
}
impl HeaderTransport for CdcEditor<'_> {
    fn supports(&mut self, cap: Capability) -> Result<bool, String> {
        Ok((self.0)(cap.probe())? == cap.reply())
    }
    fn edit_header(
        &mut self,
        edit: HeaderEdit,
        slot: u8,
        before: &[u8],
        target: &[u8],
        bulk: bool,
    ) -> Result<Vec<u8>, String> {
        crate::edit_cdc_sample(
            |cmd| (self.0)(cmd).map_err(std::io::Error::other),
            slot,
            before,
            target,
            edit,
            bulk,
        )
        .map_err(|e| e.to_string())
    }
}
fn list(x: &mut impl MetadataSource) -> Result<Vec<String>, String> {
    crate::sysex::decode_names(&x.frame(MetadataRequest::Samples)?, 5, "sample")
        .map_err(|e| e.to_string())
}
fn read(x: &mut (impl MetadataSource + ?Sized), index: usize) -> Result<Vec<u8>, String> {
    let slot = u8::try_from(index).map_err(|_| "Invalid Sample index")?;
    crate::sysex::sample_header(&x.frame(MetadataRequest::Sample(slot))?, slot)
        .map_err(|e| e.to_string())
}
pub fn edit(
    sample: EditSample,
    operation: SampleEdit,
    transport: &mut impl HeaderTransport,
) -> Result<(EditSample, Option<EditSample>), String> {
    apply_sample_header(sample, operation, None, transport)
}
fn apply_sample_header(
    mut sample: EditSample,
    operation: SampleEdit,
    expected_partner: Option<&EditSample>,
    transport: &mut impl HeaderTransport,
) -> Result<(EditSample, Option<EditSample>), String> {
    let build = |header: &[u8]| {
        let h = SampleHeader::new(header);
        match operation {
            SampleEdit::Loop { start, end } => h.with_loop(start, end),
            SampleEdit::ClearLoop => h.without_first_loop(),
            SampleEdit::Trim { start, end, .. } => h.with_trim(start, end),
        }
        .map_err(|e| e.to_string())
    };
    let (edit, kind) = match operation {
        SampleEdit::Trim { .. } => ("trim", HeaderEdit::Trim),
        SampleEdit::Loop { .. } => ("loop", HeaderEdit::Loop),
        SampleEdit::ClearLoop => ("loop clear", HeaderEdit::ClearLoop),
    };
    let stereo_paired = sample.stereo_partner_address()?.is_some();
    let pair_caps = Capability::LoopPair;
    if sample.is_stereo_tagged() && !transport.supports(pair_caps)? {
        return Err(format!(
            "Tag 0x83 edits require {pair_caps} firmware and InitiatorAkaiLoopWrite=true; nothing written"
        ));
    }
    let caps = kind.capability();
    if !transport.supports(caps)? {
        return Err(format!(
            "Akai {edit} writes require {caps} firmware and InitiatorAkaiLoopWrite=true"
        ));
    }

    let names = list(transport)?;
    if names.get(sample.index) != Some(&sample.name)
        || names.iter().filter(|n| **n == sample.name).count() != 1
    {
        return Err(format!(
            "Akai sample #{} {} is missing, moved, or ambiguous; no {edit} write attempted. Refresh and reselect it.",
            sample.index, sample.name,
        ));
    }
    let live = read(transport, sample.index)?;
    if live != sample.header
        && (stereo_paired
            || !SampleHeader::new(&sample.header).mono_flag_changed(SampleHeader::new(&live)))
    {
        return Err(format!(
            "Akai sample #{} {} header changed ({}); no {edit} write attempted. Refresh and reselect it.",
            sample.index,
            sample.name,
            SampleHeader::new(&sample.header).diff(SampleHeader::new(&live)),
        ));
    }
    sample.header = live;
    let mut partner = if sample.stereo_partner_address()?.is_some() {
        Some(locate_partner(&sample, &names, transport)?)
    } else {
        None
    };
    if expected_partner.is_some_and(|expected| {
        partner
            .as_ref()
            .is_none_or(|actual| actual.index != expected.index || actual.header != expected.header)
    }) {
        return Err("Stereo partner changed during the edit; no further write attempted".into());
    }
    let target = build(&sample.header);
    let partner_target = partner.as_ref().map(|p| build(&p.header)).transpose();
    let errors = [target.as_ref().err(), partner_target.as_ref().err()];
    if let Some(error) = errors
        .into_iter()
        .flatten()
        .find(|e| e.as_str() != TRIM_LOOP_CONFLICT)
    {
        return Err(error.clone());
    }
    if let SampleEdit::Trim {
        start,
        end,
        allow_clear,
    } = operation
    {
        if errors
            .into_iter()
            .flatten()
            .any(|e| e == TRIM_LOOP_CONFLICT)
        {
            if !allow_clear {
                return Err(TRIM_LOOP_CONFLICT.into());
            }
            // Validate both channels before clearing either one; neither a bad
            // playback range nor an unsupported additional loop may cause writes.
            for entry in std::iter::once(&sample).chain(partner.as_ref()) {
                build(&clear_loop_header(&entry.header)?)?;
            }
            let (cleared, cleared_partner) =
                apply_sample_header(sample, SampleEdit::ClearLoop, partner.as_ref(), transport)
                    .map_err(|error| format!("{error} Trim was not attempted."))?;
            return apply_sample_header(
                cleared,
                SampleEdit::Trim {
                    start,
                    end,
                    allow_clear: false,
                },
                cleared_partner.as_ref(),
                transport,
            )
            .map_err(|error| {
                format!(
                    "Write not verified: Loop Off was verified, but Trim did not complete: {error}"
                )
            });
        }
    }
    let target = target?;
    let partner_target = partner_target?;
    if let Some(other) = &partner {
        if list(transport)? != names
            || read(transport, sample.index)? != sample.header
            || read(transport, other.index)? != other.header
        {
            return Err("Stereo pair changed during preflight; nothing written".into());
        }
    }
    if target == sample.header
        && partner
            .as_ref()
            .zip(partner_target.as_ref())
            .is_none_or(|(p, t)| p.header == *t)
    {
        return Ok((sample, partner));
    }
    let verify = |entry: &EditSample, expected: &[u8], actual: &[u8]| {
        kind.verify_readback(&entry.header, expected, actual, entry.bulk)
            .map_err(|error| {
                format!(
                    "Akai {edit} readback for {} did not match the requested header ({error})",
                    entry.name
                )
            })
    };
    let result = (|| {
        let mut actual = if target != sample.header {
            apply_channel_edit(transport, kind, &sample, &sample.header, &target)?
        } else {
            let actual = read(transport, sample.index)?;
            verify(&sample, &target, &actual)?;
            actual
        };
        if list(transport)? != names {
            return Err(format!(
                "Akai sample list changed during {edit} write verification"
            ));
        }
        if let Some((partner, expected)) = partner.as_mut().zip(partner_target.as_ref()) {
            let mut other = read(transport, partner.index)?;
            if !sample_edit_readback_matches(expected, &other, true) {
                // LCD edits can propagate while SCSI header writes may not. A
                // second write is only safe if the partner still matches its
                // preflight snapshot (except for known sampler normalization).
                if !sample_edit_readback_matches(&partner.header, &other, true)
                    || list(transport)? != names
                    || read(transport, sample.index)? != actual
                    || read(transport, partner.index)? != other
                {
                    return Err(format!(
                        "Stereo pair changed unexpectedly; did not write {}",
                        partner.name
                    ));
                }
                let mut proposed = expected.clone();
                // Preserve an unused loop AT normalized by the sampler since preflight.
                kind.preserve_unused_loop_at(&partner.header, &other, &mut proposed);
                other = apply_channel_edit(transport, kind, partner, &other, &proposed)?;
                verify(partner, expected, &other)?;
                actual = read(transport, sample.index)?;
                verify(&sample, &target, &actual)?;
                if list(transport)? != names {
                    return Err("Sample list changed during stereo edit verification".into());
                }
            }
            partner.header = other;
        }
        Ok(actual)
    })();
    sample.header = result.map_err(|err: String| {
        if partner.is_some() {
            format!(
                "Write not verified: {err}. Inspect both samples; no automatic retry or rollback sent."
            )
        } else if matches!(operation, SampleEdit::Trim { .. } | SampleEdit::ClearLoop) {
            format!("Write not verified: {err}. Inspect Akai before retrying; {edit} write status is uncertain. No automatic retry sent.")
        } else {
            format!("{err}. Inspect Akai before retrying; {edit} write status is uncertain.")
        }
    })?;
    Ok((sample, partner))
}

fn apply_channel_edit(
    transport: &mut impl HeaderTransport,
    kind: HeaderEdit,
    entry: &EditSample,
    before: &[u8],
    expected: &[u8],
) -> Result<Vec<u8>, String> {
    let slot =
        u8::try_from(entry.index).map_err(|_| format!("Unsupported Akai slot #{}", entry.index))?;
    transport.edit_header(kind, slot, before, expected, entry.bulk)
}

fn locate_partner(
    sample: &EditSample,
    names: &[String],
    x: &mut impl MetadataSource,
) -> Result<EditSample, String> {
    // SSPAIR stores internal block addresses, not LIST indices. Resolve both
    // directions through Sample block addresses in the sampler's Zone records.
    let address = |h: &[u8]| -> Result<[u8; 2], String> {
        sspair_partner(h)?
            .map(u16::to_le_bytes)
            .ok_or_else(|| "Missing stereo partner address; nothing written".into())
    };
    let partner_address = address(&sample.header)?;
    let programs = metadata::program_names(x)?;
    let mut found = None;
    for (index, program_name) in programs.iter().enumerate() {
        let program = metadata::program(x, index, program_name)?;
        for g in 0..program[42] {
            let group = metadata::group(x, index, g)?;
            let zones = crate::program::KeygroupHeader::new(&group)
                .ok_or("Invalid Keygroup")?
                .zones()
                .into_iter();
            let own: Vec<_> = zones
                .clone()
                .filter(|z| z.name() == &sample.header[3..15])
                .map(|z| z.address())
                .collect();
            if own.is_empty() {
                continue;
            }
            for zone in zones.filter(|zone| zone.address() == partner_address && !zone.is_empty()) {
                let other = crate::sysex::decode_name(zone.name()).map_err(|e| e.to_string())?;
                let i = crate::operations::unique(names, &other)?;
                if i == sample.index {
                    continue;
                }
                let header = read(x, i)?;
                if header.len() != 192
                    || header[0] != sample.header[0]
                    || &header[3..15] != zone.name()
                    || !own.contains(&address(&header)?)
                {
                    continue;
                }
                if found.as_ref().is_some_and(|p: &EditSample| p.index != i) {
                    return Err("Ambiguous stereo partner; nothing written".into());
                }
                found = Some(EditSample {
                    index: i,
                    name: other,
                    header,
                    bulk: sample.bulk,
                });
            }
        }
    }
    found.ok_or("Cannot verify the reciprocal stereo pair. Assign L/R to two Zones of the same Keygroup; nothing written.".into())
}

pub fn sample_edit_readback_matches(
    expected: &[u8],
    actual: &[u8],
    allow_unused_loop_at: bool,
) -> bool {
    SampleHeader::new(expected)
        .matches_edit_readback(SampleHeader::new(actual), allow_unused_loop_at)
}

fn clear_loop_header(header: &[u8]) -> Result<Vec<u8>, String> {
    SampleHeader::new(header)
        .without_first_loop()
        .map_err(|e| e.to_string())
}

/// Compare the live slot and header before XSET and verify a fresh SDAT afterward.
pub fn fine_loop(
    x: &mut metadata::Exchange<'_>,
    index: usize,
    wanted: &str,
    header: &[u8],
    end: usize,
    length: u64,
) -> Result<Vec<u8>, String> {
    let slot = u8::try_from(index).map_err(|_| "Invalid sample index")?;
    let names = crate::operations::sample_list(x)?;
    if names.get(index).map(String::as_str) != Some(wanted)
        || names.iter().filter(|name| **name == wanted).count() != 1
        || read(x, index)? != header
    {
        return Err(
            "Akai sample changed; refresh and reselect it before fine tuning. Nothing written."
                .into(),
        );
    }
    if x(Capability::SampleEdit.probe())? != Capability::SampleEdit.reply() {
        return Err(format!(
            "Fine loop tuning requires {} firmware and InitiatorAkaiSampleEdit=true",
            Capability::SampleEdit
        ));
    }
    let target = SampleHeader::new(header)
        .with_fine_loop(u32::try_from(end).map_err(|_| "Invalid loop end")?, length)
        .map_err(|e| e.to_string())?;
    let mut request = vec![slot];
    request.extend_from_slice(header);
    request.extend_from_slice(&target);
    // XSET guards against stale headers and returns the verified sampler readback.
    let actual = (|| {
        let actual = crate::sysex::sample_header(&x(&metadata::hex("XSET", &request))?, slot)
            .map_err(|e| e.to_string())?;
        if actual.len() != target.len() {
            return Err("Unexpected sample header length".to_string());
        }
        if !SampleHeader::new(&target).matches_fine_loop_readback(SampleHeader::new(&actual))
            || read(x, index)? != actual
        {
            return Err("Fine loop readback did not match the requested length or header".into());
        }
        Ok(actual)
    })()
    .map_err(|error| format!("Write not verified: {error}. Inspect Akai before retrying."))?;
    Ok(actual)
}
