//! Verified CDC writes. Prepare snapshots and check capabilities immediately before
//! execution. A failed operation can leave partial changes: do not retry automatically.
use crate::{
    metadata::{
        group, hex, multi_decode, multi_read, program, program_names, sample, send, Exchange,
    },
    sysex::{decode_name, decode_names, encode_nibbles as nibbles, sample_memory},
    Capability,
};
type Result<T> = std::result::Result<T, String>;
fn require(condition: bool, error: impl Into<String>) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(error.into())
    }
}
fn name(raw: &[u8]) -> Result<String> {
    decode_name(raw).map_err(|e| e.to_string())
}
fn memory(reply: &[u8]) -> Result<(u32, u32)> {
    sample_memory(reply)
        .map(|m| (m.free_blocks, m.free_bytes))
        .map_err(|e| e.to_string())
}
pub fn cap(x: &mut Exchange<'_>, expected: Capability) -> Result<()> {
    let command = expected.probe();
    let reply = x(command)?;
    require(
        reply == expected.reply(),
        format!(
            "{command} requires {expected} (check the firmware, initiator ID and INI flags); got {}",
            String::from_utf8_lossy(&reply[..reply.len().min(120)])
        ),
    )
}

pub fn unique(names: &[String], wanted: &str) -> Result<usize> {
    let mut matches = names
        .iter()
        .enumerate()
        .filter(|(_, n)| n.eq_ignore_ascii_case(wanted));
    let (index, _) = matches
        .next()
        .ok_or_else(|| format!("No resident item named {wanted:?}"))?;
    require(
        matches.next().is_none(),
        format!("Ambiguous resident name {wanted:?}"),
    )?;
    Ok(index)
}

pub fn sample_list(x: &mut Exchange<'_>) -> Result<Vec<String>> {
    decode_names(&x("LIST")?, 5, "sample").map_err(|e| e.to_string())
}

pub fn names_match(mut actual: Vec<String>, mut expected: Vec<String>) -> Result<()> {
    actual.sort_unstable();
    expected.sort_unstable();
    require(
        actual == expected,
        "Resident list differs from the expected result",
    )
}

pub type ProgramTree = Vec<(Vec<u8>, Vec<Vec<u8>>)>;
pub fn groups(x: &mut Exchange<'_>, index: usize, count: u8) -> Result<Vec<Vec<u8>>> {
    (0..count).map(|g| group(x, index, g)).collect()
}

pub fn program_tree(x: &mut Exchange<'_>, names: &[String]) -> Result<ProgramTree> {
    names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let p = program(x, i, n)?;
            let g = groups(x, i, p[42])?;
            Ok((p, g))
        })
        .collect()
}

pub fn verify_new_program(program: &[u8], group: &[u8], midi: u8) -> Result<()> {
    require(
        program.len() == 192 && group.len() == 192,
        "Invalid record size",
    )?;
    let occupied: Vec<_> = (34..130)
        .step_by(24)
        .enumerate()
        .filter_map(|(slot, at)| (group[at..at + 12] != [10; 12]).then_some(slot + 1))
        .collect();
    if program[42] == 1
        && program[15] == midi
        && program[19..21] == [0, 127]
        && group[3..5] == [0, 127]
        && occupied.is_empty()
    {
        return Ok(());
    }
    let occupied = if occupied.is_empty() {
        "none".into()
    } else {
        format!("{occupied:?}")
    };
    Err(format!(
        "New Program verification after KNEW: Keygroups {} (expected 1), raw MIDI number {} (expected {midi}), Program keys {}–{} (expected 0–127), Keygroup 1 keys {}–{} (expected 0–127), occupied Zones {occupied} (expected none)",
        program[42], program[15], program[19], program[20], group[3], group[4],
    ))
}

pub fn sample_headers(x: &mut Exchange<'_>, names: &[String]) -> Result<Vec<Vec<u8>>> {
    names
        .iter()
        .enumerate()
        .map(|(i, n)| sample(x, i, n))
        .collect()
}

fn fixed_partner_name(header: &[u8]) -> bool {
    header.get(3..15).is_some_and(|name| {
        name[10] == 0x27 && matches!(name[11], 0x16 | 0x1c)
    })
}

fn legacy_delete_block_reason(header: &[u8]) -> Option<&'static str> {
    if header.first().is_some_and(|tag| tag & 0x80 != 0) {
        return Some("XL tag bit7/0x83");
    }
    if header.len() == 192
        && header[15] == 0x80
        && !matches!([header[136], header[137]], [0, 0] | [0xff, 0xff])
    {
        return Some("SSPAIR/0xfffe");
    }
    fixed_partner_name(header).then_some("fixed partner name")
}

fn guard_legacy_delete(names: &[String], headers: &[Vec<u8>]) -> Result<()> {
    for (name, header) in names.iter().zip(headers) {
        if let Some(reason) = legacy_delete_block_reason(header) {
            return Err(format!(
                "Default sample deletion refused for {name:?}: resident catalog has {reason}; use Change::DeleteXlSample only where safe; no SDEL sent"
            ));
        }
    }
    Ok(())
}

fn verify_delete_readback(
    x: &mut Exchange<'_>,
    names: &[String],
    headers: &[Vec<u8>],
    programs: &[String],
    tree: &ProgramTree,
) -> Result<()> {
    require(
        sample_list(x)? == names
            && sample_headers(x, names)? == headers
            && program_names(x)? == programs
            && program_tree(x, programs)? == tree.as_slice(),
        "Sample deletion readback mismatch",
    )
}

fn verify_delete_memory(x: &mut Exchange<'_>, free: &mut u32) -> Result<()> {
    let after = memory(&x("STAT")?)?.1;
    require(after > *free, "Sample RAM did not increase")?;
    *free = after;
    Ok(())
}

fn sample_referenced(tree: &ProgramTree, raw_name: &[u8; 12]) -> Result<bool> {
    for (_, groups) in tree {
        for group in groups {
            require(group.len() == 192, "Invalid Program tree")?;
            for at in crate::program::ZONE_OFFSETS {
                if &group[at..at + 12] == raw_name {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn split_channel_base(name: &str) -> Option<(&str, u8)> {
    let (base, side) = name.rsplit_once('-')?;
    match side {
        "L" => Some((base.trim_end(), 0)),
        "R" => Some((base.trim_end(), 1)),
        _ => None,
    }
}

fn stereo_pair_base(left: &str, right: &str) -> Option<String> {
    let (left_base, left_side) = split_channel_base(left)?;
    let (right_base, right_side) = split_channel_base(right)?;
    (left_side != right_side && left_base.eq_ignore_ascii_case(right_base))
        .then(|| left_base.to_owned())
}

/// Each variant carries the preflight images needed to verify a single change.
pub enum Change {
    Multi {
        target: u8,
        offset: usize,
        before: Vec<u8>,
        bytes: Vec<u8>,
        after: Vec<u8>,
    },
    Assign {
        args: Vec<u8>,
        expected: Vec<Vec<u8>>,
    },
    DeleteSamples {
        names: Vec<String>,
        headers: Vec<Vec<u8>>,
        programs: Vec<String>,
        tree: ProgramTree,
        free: u32,
        indices: Vec<usize>,
    },
    /// Delete an XL mono sample or stereo pair by base name when no Program
    /// references it. Rejects Program-referenced targets first, then requires a
    /// lazy `INQUIRY` mixed-tag check if any resident header has the exact `0x83`
    /// leading tag; a query error, unsupported command or negative result refuses
    /// the deletion and sends no SDEL then. CD3000XL mixed 0x03/0x83 tag support
    /// is ROM-based and has not been hardware tested.
    DeleteXlSample {
        names: Vec<String>,
        headers: Vec<Vec<u8>>,
        programs: Vec<String>,
        tree: ProgramTree,
        free: u32,
        name: String,
    },
    RenameSample {
        index: usize,
        before: Vec<u8>,
        new: [u8; 12],
        names: Vec<String>,
        new_name: String,
    },
    Sample {
        index: usize,
        names: Vec<String>,
        before: Vec<u8>,
        after: Vec<u8>,
    },
    Stereo(StereoChange),
    CreateProgram {
        names: Vec<String>,
        canonical: String,
        p: Vec<u8>,
        g: Vec<u8>,
    },
    RenameProgram {
        i: usize,
        name_bytes: [u8; 12],
        new: [u8; 12],
        names: Vec<String>,
        new_name: String,
        old: Vec<u8>,
    },
    DeleteProgram {
        i: usize,
        name_bytes: [u8; 12],
        names: Vec<String>,
        all: ProgramTree,
        samples: Vec<String>,
    },
    Keygroup {
        add: bool,
        data: Vec<u8>,
        names: Vec<String>,
        samples: Vec<String>,
        i: usize,
        kg: u8,
        old: Vec<u8>,
        original: Vec<Vec<u8>>,
        links: Vec<[u8; 2]>,
    },
    Settings {
        index: usize,
        kg: Option<u8>,
        after: Vec<u8>,
        names: Vec<String>,
        p: Vec<u8>,
        stereo_assignment: bool,
        allow_addresses: Vec<usize>,
    },
}
impl Change {
    pub fn execute(self, x: &mut Exchange<'_>) -> Result<()> {
        match self {
            Self::Multi {
                target,
                offset,
                before,
                bytes,
                after,
            } => {
                require(
                    (target < 16 || target == 255)
                        && after.len() == if target == 255 { 32 } else { 192 }
                        && before.len() == after.len()
                        && offset
                            .checked_add(bytes.len())
                            .is_some_and(|end| end <= after.len()),
                    "Invalid Multi edit",
                )?;
                let matches = |mut raw: Vec<u8>| {
                    if target != 255 {
                        raw[0x6d] = after[0x6d];
                    }
                    raw == after
                };
                let reply = x(&hex(
                    "MSET",
                    &[vec![target, offset as u8], before, bytes].concat(),
                ))?;
                require(
                    matches(multi_decode(&reply, target)?) && matches(multi_read(x, target)?),
                    "Multi readback mismatch",
                )
            }
            Self::Assign { args, expected } => {
                require(
                    expected.len() == 16 && args.len() == 27,
                    "Invalid assignment",
                )?;
                require(x(&hex("MASG", &args))? == b"OK", "MASG did not return OK")?;
                for (i, name) in expected.iter().enumerate() {
                    require(
                        multi_read(x, i as u8)?[3..15] == *name,
                        format!("Part {} assignment differs from the expected result", i + 1),
                    )?;
                }
                Ok(())
            }
            Self::DeleteSamples {
                mut names,
                mut headers,
                programs,
                tree,
                mut free,
                indices,
            } => {
                require(
                    names.len() == headers.len()
                        && indices.windows(2).all(|w| w[0] > w[1])
                        && indices.iter().all(|&i| i < names.len() && i <= 255),
                    "Invalid Sample deletion",
                )?;
                require(
                    sample_list(x)? == names && sample_headers(x, &names)? == headers,
                    "Sample list or headers changed before deletion; no deletion sent",
                )?;
                guard_legacy_delete(&names, &headers)?;
                let mut verified = Vec::new();
                for i in indices {
                    let target = names.remove(i);
                    headers.remove(i);
                    let result = (|| -> Result<()> {
                        send(x, "SDEL", &[i as u8])?;
                        verify_delete_readback(x, &names, &headers, &programs, &tree)?;
                        verify_delete_memory(x, &mut free)?;
                        Ok(())
                    })();
                    result.map_err(|error| format!("Deleting {target}: {error}; verified deletions: {}. No further deletions sent", if verified.is_empty() { "none".into() } else { verified.join(", ") }))?;
                    verified.push(target);
                }
                Ok(())
            }
            Self::DeleteXlSample {
                mut names,
                mut headers,
                programs,
                tree,
                mut free,
                name,
            } => {
                require(
                    !name.is_empty() && names.len() == headers.len() && names.len() <= 256,
                    "Invalid XL Sample deletion",
                )?;
                require(
                    sample_list(x)? == names && sample_headers(x, &names)? == headers,
                    "Sample list or headers changed before deletion; no deletion sent",
                )?;
                let encoded: Vec<[u8; 12]> = names
                    .iter()
                    .map(|n| crate::sysex::encode_name(n).map_err(|e| e.to_string()))
                    .collect::<Result<_>>()?;
                let pairs = crate::sample::xl_catalog_pairs(&encoded, &headers)
                    .map_err(|e| e.to_string())?;
                require(
                    pairs
                        .iter()
                        .all(|&(a, b)| a < names.len() && b < names.len() && a != b),
                    "Invalid XL stereo pair catalog",
                )?;
                let mut paired = vec![false; names.len()];
                for &(a, b) in &pairs {
                    require(
                        !paired[a] && !paired[b],
                        "Invalid overlapping XL stereo pair catalog",
                    )?;
                    paired[a] = true;
                    paired[b] = true;
                }
                let mut pair_target = None;
                let mut paired_side_name = false;
                for &(a, b) in &pairs {
                    let base = stereo_pair_base(names[a].as_str(), names[b].as_str()).ok_or_else(|| {
                        format!(
                            "Unsupported XL stereo pair names {:?}/{:?}",
                            names[a], names[b]
                        )
                    })?;
                    if base.eq_ignore_ascii_case(&name) {
                        require(
                            pair_target.is_none(),
                            format!("Ambiguous XL stereo base name {name:?}; no deletion sent"),
                        )?;
                        pair_target = Some((a, b));
                    }
                    if names[a].eq_ignore_ascii_case(&name)
                        || names[b].eq_ignore_ascii_case(&name)
                    {
                        paired_side_name = true;
                    }
                }
                require(
                    !paired_side_name,
                    format!(
                        "Specify the XL stereo base name {name:?}, not one channel; no deletion sent"
                    ),
                )?;
                let mono: Vec<usize> = names
                    .iter()
                    .enumerate()
                    .filter_map(|(i, n)| {
                        (!paired[i] && n.eq_ignore_ascii_case(&name)).then_some(i)
                    })
                    .collect();
                require(
                    pair_target.is_none() || mono.is_empty(),
                    format!(
                        "Ambiguous resident name {name:?}: both a mono Sample and a stereo base exist; no deletion sent"
                    ),
                )?;
                require(
                    mono.len() <= 1,
                    format!("Ambiguous resident name {name:?}; no deletion sent"),
                )?;
                let target_indices = match (pair_target, mono.first()) {
                    (Some((a, b)), None) => vec![a, b],
                    (None, Some(&i)) => vec![i],
                    _ => {
                        let one_sided = names.iter().enumerate().any(|(i, n)| {
                            !paired[i]
                                && split_channel_base(n)
                                    .is_some_and(|(base, _)| base.eq_ignore_ascii_case(&name))
                        });
                        return Err(if one_sided {
                            format!(
                                "Incomplete or one-sided XL stereo channel {name:?}; no deletion sent"
                            )
                        } else {
                            format!("No resident item named {name:?}")
                        });
                    }
                };
                let target_raw: Vec<([u8; 12], String)> = target_indices
                    .iter()
                    .map(|&i| {
                        let raw = headers[i]
                            .get(3..15)
                            .ok_or("Invalid XL Sample header")?
                            .try_into()
                            .map_err(|_| "Invalid XL Sample header".to_string())?;
                        Ok((raw, names[i].clone()))
                    })
                    .collect::<Result<_>>()?;
                for (raw, display) in &target_raw {
                    require(
                        !sample_referenced(&tree, raw)?,
                        format!(
                            "Sample {display:?} is referenced by a Program Zone; no deletion sent"
                        ),
                    )?;
                }
                crate::sample::reject_resident_xl_83(
                    names.iter().map(String::as_str),
                    &headers,
                    "no deletion sent",
                    || x("INQUIRY").map(|raw| crate::inquiry::permits_mixed(&raw)),
                )
                .map_err(|e| e.to_string())?;
                let mut target_order = target_indices;
                target_order.sort_unstable_by(|a, b| b.cmp(a));
                let target_names: Vec<String> =
                    target_order.iter().map(|&i| names[i].clone()).collect();
                let mut verified = Vec::new();
                for (step, target) in target_names.iter().enumerate() {
                    let slot = names
                        .iter()
                        .position(|n| n == target)
                        .ok_or_else(|| format!("Sample {target:?} is missing before deletion"))?;
                    let slot_u8 = u8::try_from(slot).map_err(|_| "Unsupported Akai slot")?;
                    let display = names[slot].clone();
                    let result = (|| -> Result<()> {
                        require(
                            program_names(x)? == programs
                                && program_tree(x, &programs)? == tree,
                            format!(
                                "Program state changed before deleting {target:?}; no deletion sent"
                            ),
                        )?;
                        send(x, "SDEL", &[slot_u8])?;
                        let mut next_names = names.clone();
                        let mut next_headers = headers.clone();
                        next_names.remove(slot);
                        next_headers.remove(slot);
                        if step == 0 && target_names.len() == 2 {
                            let partner = target_names.get(1).ok_or("Missing stereo partner")?;
                            let at = next_names
                                .iter()
                                .position(|n| n == partner)
                                .ok_or("Stereo partner missing after deletion")?;
                            let header =
                                next_headers.get_mut(at).ok_or("Missing stereo partner header")?;
                            require(header.len() == 192, "Invalid stereo partner header")?;
                            header[136..138].copy_from_slice(&[0xff, 0xff]);
                        }
                        let live_names = sample_list(x)?;
                        require(
                            live_names == next_names,
                            "Sample deletion readback mismatch",
                        )?;
                        let live_headers = sample_headers(x, &live_names)?;
                        require(
                            live_headers == next_headers,
                            "Sample deletion readback mismatch",
                        )?;
                        if step == 0 && target_names.len() == 2 {
                            let partner = target_names.get(1).ok_or("Missing stereo partner")?;
                            let matches: Vec<usize> = live_names
                                .iter()
                                .enumerate()
                                .filter_map(|(i, n)| (n == partner).then_some(i))
                                .collect();
                            require(
                                matches.len() == 1,
                                "Stereo partner missing or ambiguous after deletion",
                            )?;
                            require(
                                live_headers[matches[0]].get(136..138) == Some(&[0xff, 0xff]),
                                "Stereo partner SSPAIR did not become 0xffff",
                            )?;
                        }
                        require(
                            program_names(x)? == programs
                                && program_tree(x, &programs)? == tree,
                            "Sample deletion readback mismatch",
                        )?;
                        verify_delete_memory(x, &mut free)?;
                        names = live_names;
                        headers = live_headers;
                        Ok(())
                    })();
                    result.map_err(|error| format!("Deleting {display}: {error}; verified deletions: {}. No further deletions sent", if verified.is_empty() { "none".into() } else { verified.join(", ") }))?;
                    verified.push(display);
                }
                Ok(())
            }
            Self::RenameSample {
                index,
                before,
                new,
                names,
                new_name,
            } => {
                require(
                    index < names.len() && index <= 255 && before.len() == 192,
                    "Invalid Sample rename",
                )?;
                send(
                    x,
                    "SREN",
                    &[vec![index as u8], before.clone(), new.to_vec()].concat(),
                )?;
                let after = sample_list(x)?;
                let new_index = unique(&after, &new_name)?;
                let mut expected = names;
                expected[index] = new_name.clone();
                names_match(after, expected)?;
                let mut target = before;
                target[3..15].copy_from_slice(&new);
                require(
                    sample(x, new_index, &new_name)? == target,
                    "Sample rename changed unexpected header bytes",
                )
            }
            Self::Sample {
                index,
                names,
                before,
                after,
            } => {
                require(
                    index < names.len()
                        && index <= 255
                        && before.len() == 192
                        && after.len() == 192,
                    "Invalid Sample edit",
                )?;
                let reply = x(&hex(
                    "XSET",
                    &[vec![index as u8], before.clone(), after.clone()].concat(),
                ))?;
                let actual = sample(x, index, &names[index])?;
                let echo =
                    crate::sample::raw_header(&reply, index as u8).map_err(|e| e.to_string())?;
                require(
                    actual.len() == 192 && echo == actual && sample_list(x)? == names,
                    "XSET reply does not match fresh SDAT",
                )?;
                let mut expected = after;
                if before[19] != expected[19] || before[38..86] != expected[38..86] {
                    expected[16..19].copy_from_slice(&actual[16..19]);
                    for slot in (86..134).step_by(12) {
                        if expected[slot + 10..slot + 12] == [0; 2]
                            && actual[slot + 10..slot + 12] == [0; 2]
                        {
                            expected[slot..slot + 4].copy_from_slice(&actual[slot..slot + 4]);
                        }
                    }
                }
                require(actual == expected, "Sample settings readback mismatch")
            }
            Self::Stereo(StereoChange {
                args,
                names,
                programs,
                p,
                kg,
                g,
                samples,
                indices,
            }) => {
                require(indices.iter().all(|&i| i < names.len()), "Invalid pair")?;
                require(
                    matches!(
                        Capability::parse(&x(Capability::StereoPointers2.probe())?),
                        Some(Capability::StereoPointers1)
                    ),
                    format!(
                        "Stereo pointer write requires {} and rejects {}; no SPTR sent",
                        Capability::StereoPointers1,
                        Capability::StereoPointers2
                    ),
                )?;
                send(x, "SPTR", &args)?;
                require(
                    sample_list(x)? == names
                        && program_names(x)? == programs
                        && group(x, p, kg)? == g,
                    "Sample list or Keygroup changed during stereo pointer write",
                )?;
                for (i, h) in samples.iter().enumerate() {
                    require(
                        sample(x, indices[i], &names[indices[i]])? == *h,
                        "Unexpected stereo pointer readback",
                    )?;
                }
                Ok(())
            }
            Self::CreateProgram {
                names,
                canonical,
                p,
                g,
            } => {
                require(p.len() == 192 && g.len() == 192, "Invalid Program records")?;
                let mut expected = names;
                expected.push(canonical.clone());
                send(x, "PNEW", &nibbles(&p).collect::<Vec<_>>())?;
                let actual = program_names(x)?;
                let i = unique(&actual, &canonical)?;
                names_match(actual, expected.clone())?;
                require(
                    program(x, i, &canonical)?[42] <= 1,
                    "Unexpected count after PNEW; KNEW not sent",
                )?;
                send(x, "KNEW", &nibbles(&g).collect::<Vec<_>>())?;
                let actual = program_names(x)?;
                let i = unique(&actual, &canonical)?;
                names_match(actual, expected)?;
                let actual = program(x, i, &canonical)?;
                let group = group(x, i, 0)?;
                verify_new_program(&actual, &group, p[15])
            }
            Self::RenameProgram {
                i,
                name_bytes,
                new,
                names,
                new_name,
                old,
            } => {
                require(
                    i < names.len() && i <= 253 && old.len() == 192,
                    "Invalid Program rename",
                )?;
                send(
                    x,
                    "PREN",
                    &[&[i as u8], name_bytes.as_slice(), new.as_slice()].concat(),
                )?;
                let actual = program_names(x)?;
                let new_index = unique(&actual, &new_name)?;
                let mut expected = names;
                expected[i] = new_name.clone();
                names_match(actual, expected)?;
                let mut target = old;
                target[3..15].copy_from_slice(&new);
                require(
                    program(x, new_index, &new_name)? == target,
                    "Program rename changed unexpected fields",
                )
            }
            Self::DeleteProgram {
                i,
                name_bytes,
                names,
                all,
                samples,
            } => {
                require(
                    i < names.len() && i <= 253 && all.len() == names.len() && names.len() > 1,
                    "Invalid Program deletion",
                )?;
                send(x, "PDEL", &[&[i as u8], name_bytes.as_slice()].concat())?;
                let actual = program_names(x)?;
                let mut expected = names;
                expected.remove(i);
                names_match(actual.clone(), expected)?;
                let mut remaining = all;
                remaining.remove(i);
                for (n, (p, g)) in actual.iter().zip(program_tree(x, &actual)?) {
                    let idx = remaining
                        .iter()
                        .position(|(raw, _)| {
                            raw.get(3..15)
                                .ok_or("Invalid record".into())
                                .and_then(name)
                                .is_ok_and(|s| &s == n)
                        })
                        .ok_or("Unexpected surviving Program")?;
                    require(
                        remaining.remove(idx) == (p, g),
                        "A surviving Program or Keygroup changed",
                    )?;
                }
                require(
                    sample_list(x)? == samples,
                    "Sample list changed during Program deletion",
                )
            }
            Self::Keygroup {
                add,
                data,
                names,
                samples,
                i,
                kg,
                old,
                original,
                links,
            } => {
                let op = if add { "KADD" } else { "KDEL" };
                require(
                    i < names.len()
                        && old.len() == 192
                        && usize::from(old[42]) == original.len()
                        && links.len() == original.len() + 1
                        && original.iter().all(|g| g.len() == 192)
                        && if add {
                            (1..99).contains(&old[42]) && kg == old[42]
                        } else {
                            (2..=99).contains(&old[42]) && kg < old[42]
                        },
                    "Invalid Keygroup edit",
                )?;
                send(x, op, &data)?;
                require(
                    program_names(x)? == names && sample_list(x)? == samples,
                    "Resident lists changed during Keygroup edit",
                )?;
                let actual = program(x, i, &names[i])?;
                let at = usize::from(kg);
                let (mut p, mut expected) = (old, original);
                // GROUPS and the sampler-managed adjacent count/duplication byte.
                p[43] = actual[43];
                if add {
                    p[42] += 1;
                    let actual_groups = groups(x, i, p[42])?;
                    let tail = at - 1;
                    require(
                        !links.iter().any(|link| actual_groups[tail][1..3] == *link),
                        "New Keygroup block was not linked",
                    )?;
                    expected[tail][1..3].copy_from_slice(&actual_groups[tail][1..3]);
                    require(
                        actual_groups[..at] == expected
                            && actual_groups[at][1..3] == links[at]
                            && (34..130)
                                .step_by(24)
                                .all(|z| actual_groups[at][z..z + 12] == [10; 12]),
                        "Appended Keygroup is not an empty tail",
                    )?;
                } else {
                    p[42] -= 1;
                    expected.remove(at);
                    let successor = links[at + 1];
                    if at == 0 {
                        p[1..3].copy_from_slice(&successor);
                    } else {
                        expected[at - 1][1..3].copy_from_slice(&successor);
                    }
                    require(
                        groups(x, i, p[42])? == expected,
                        "Surviving Keygroups changed or are out of order",
                    )?;
                }
                require(actual == p, "Program readback mismatch after Keygroup edit")
            }
            Self::Settings {
                index,
                kg,
                after,
                names,
                p,
                stereo_assignment,
                allow_addresses,
            } => {
                let op = if kg.is_some() { "KSET" } else { "PSET" };
                require(
                    index < names.len()
                        && index <= 255
                        && after.len() == 192
                        && (!stereo_assignment || allow_addresses.len() == 2)
                        && allow_addresses
                            .iter()
                            .all(|at| matches!(at, 56 | 80 | 104 | 128)),
                    "Invalid settings edit",
                )?;
                let mut args = vec![(index & 127) as u8, (index >> 7) as u8];
                args.extend(kg);
                args.extend(nibbles(&after));
                send(x, op, &args)?;
                require(
                    program_names(x)? == names,
                    "Program list changed during the edit",
                )?;
                let actual_program = program(x, index, &names[index])?;
                let actual = if let Some(kg) = kg {
                    require(
                        actual_program == p,
                        "Program header changed during Keygroup edit",
                    )?;
                    group(x, index, kg)?
                } else {
                    actual_program
                };
                let mut expected = after;
                // Akai resolves SBADD from the assigned names. Require two distinct,
                // resolved addresses for stereo, then compare the rest of the header exactly.
                if stereo_assignment {
                    let addresses: Vec<_> = allow_addresses
                        .iter()
                        .map(|&at| &actual[at..at + 2])
                        .collect();
                    require(
                        addresses[0] != addresses[1]
                            && addresses.iter().all(|&a| a != [0, 0] && a != [255, 255]),
                        "Stereo Zone sample addresses did not resolve",
                    )?;
                }
                for at in allow_addresses {
                    expected[at..at + 2].copy_from_slice(&actual[at..at + 2]);
                }
                require(actual == expected, "Settings readback mismatch")
            }
        }
    }
}

/// A validated SPTR request and its expected readback.
pub struct StereoChange {
    args: Vec<u8>,
    names: Vec<String>,
    programs: Vec<String>,
    p: usize,
    kg: u8,
    g: Vec<u8>,
    samples: [Vec<u8>; 2],
    indices: [usize; 2],
}
pub fn mono_xl(raw: &[u8]) -> Result<()> {
    require(
        raw.len() == 192 && raw[0] == 3 && raw[15] == 0x80,
        "Requires a 192-byte mono XL Sample header",
    )
}

/// Resolve both Zone addresses and verify the existing links before preparing SPTR.
/// Returns the pending write, tag support, and canonical Program name.
pub fn prepare_stereo(
    x: &mut Exchange<'_>,
    program_name: &str,
    kg: u8,
    left: &str,
    right: &str,
    clear: bool,
) -> Result<(Change, bool, String)> {
    use crate::program::ZONE_OFFSETS;
    let programs = program_names(x)?;
    let p = unique(&programs, program_name)?;
    require(
        kg < program(x, p, &programs[p])?[42],
        "Keygroup is out of range",
    )?;
    let g = group(x, p, kg)?;
    let names = sample_list(x)?;
    let indices = [unique(&names, left)?, unique(&names, right)?];
    require(indices[0] != indices[1], "Choose two different Samples")?;
    let mut samples = [
        sample(x, indices[0], &names[indices[0]])?,
        sample(x, indices[1], &names[indices[1]])?,
    ];
    let tagged = match Capability::parse(&x(Capability::StereoPointers2.probe())?) {
        Some(Capability::StereoPointers2) => {
            return Err(format!(
                "Stereo pairing requires {} and rejects {}; no SPTR sent",
                Capability::StereoPointers1,
                Capability::StereoPointers2
            ));
        }
        Some(Capability::StereoPointers1) => false,
        _ => {
            return Err(format!(
                "Stereo pairing requires {} and InitiatorAkaiStereoPointers=true",
                Capability::StereoPointers1,
            ));
        }
    };
    for h in &samples {
        if !(tagged && clear && h.len() == 192 && h[0] == 0x83 && h[15] == 0x80) {
            mono_xl(h)?;
        }
    }
    require(
        samples[0][0] == samples[1][0],
        "Stereo pair has mismatched tags",
    )?;
    if !clear {
        for (at, width) in [(26, 4), (138, 2)] {
            let val = &samples[0][at..at + width];
            require(
                val.iter().any(|&b| b != 0) && val == &samples[1][at..at + width],
                "Samples must have equal, nonzero lengths and rates",
            )?;
        }
    }
    let mut addresses = [0; 2];
    for (i, h) in samples.iter().enumerate() {
        for at in ZONE_OFFSETS
            .into_iter()
            .filter(|&at| g[at..at + 12] == h[3..15])
        {
            let addr = u16::from_le_bytes([g[at + 22], g[at + 23]]);
            require(
                !matches!(addr, 0 | 65535) && (addresses[i] == 0 || addresses[i] == addr),
                "Unresolved or ambiguous Zone SBADD",
            )?;
            addresses[i] = addr;
        }
        require(
            addresses[i] != 0
                && ZONE_OFFSETS.into_iter().all(|at| {
                    g[at + 22..at + 24] != addresses[i].to_le_bytes() || g[at..at + 12] == h[3..15]
                }),
            "Assign both Samples to separate Zones first",
        )?;
    }
    let args = [
        &[
            p as u8,
            kg | if clear { 128 } else { 0 },
            indices[0] as u8,
            indices[1] as u8,
        ],
        samples[0].as_slice(),
        samples[1].as_slice(),
    ]
    .concat();
    let reciprocal =
        (0..2).all(|i| crate::SampleHeader::new(&samples[i]).sspair() == Some(addresses[1 - i]));
    for (i, h) in samples.iter_mut().enumerate() {
        let old = crate::SampleHeader::new(h).sspair();
        require(
            if clear {
                old == Some(addresses[1 - i])
            } else {
                (tagged && reciprocal) || old.is_none()
            },
            "Existing stereo pointer does not match the requested operation",
        )?;
        h[136..138].copy_from_slice(&(if clear { 65535 } else { addresses[1 - i] }).to_le_bytes());
        if tagged {
            h[0] = if clear { 3 } else { 0x83 };
        }
    }
    let canonical = programs[p].clone();
    Ok((
        Change::Stereo(StereoChange {
            args,
            names,
            programs,
            p,
            kg,
            g,
            samples,
            indices,
        }),
        tagged,
        canonical,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list_reply(names: &[&str]) -> Vec<u8> {
        let mut reply = vec![0xf0, 0x47, 0, 5, 0x48, names.len() as u8, 0];
        for name in names {
            reply.extend(crate::sysex::encode_name(name).unwrap());
        }
        reply.push(0xf7);
        reply
    }

    fn sample_raw(name: &str) -> Vec<u8> {
        let mut raw = vec![0; 192];
        raw[0] = 3;
        raw[3..15].copy_from_slice(&crate::sysex::encode_name(name).unwrap());
        raw
    }

    #[test]
    fn stale_sample_list_sends_no_sdel() {
        let change = Change::DeleteSamples {
            names: vec!["A".into(), "B".into()],
            headers: vec![sample_raw("A"), sample_raw("B")],
            programs: Vec::new(),
            tree: Vec::new(),
            free: 0,
            indices: vec![1, 0],
        };
        let mut commands = Vec::new();
        let result = change.execute(&mut |command| {
            commands.push(command.to_owned());
            match command {
                "LIST" => Ok(list_reply(&["B"])),
                _ => Err(format!("Unexpected command: {command}")),
            }
        });
        assert!(result.is_err());
        assert_eq!(commands, ["LIST"]);
    }
}
