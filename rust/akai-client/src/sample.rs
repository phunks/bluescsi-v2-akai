use std::{collections::HashMap, io};

use crate::invalid;

pub(crate) fn xl_catalog_pairs(
    names: &[[u8; 12]],
    headers: &[Vec<u8>],
) -> io::Result<Vec<(usize, usize)>> {
    if names.len() != headers.len() {
        return Err(invalid(
            "AKAI sample catalogue names and headers differ in length",
        ));
    }
    let mut by_name = HashMap::with_capacity(names.len());
    for (index, name) in names.iter().enumerate() {
        if by_name.insert(*name, index).is_some() {
            return Err(invalid("AKAI sample catalogue contains duplicate names"));
        }
    }
    let mut segments = Vec::with_capacity(headers.len());
    let mut used_segments = HashMap::with_capacity(headers.len());
    for (index, (name, header)) in names.iter().zip(headers).enumerate() {
        if header.len() < 138 || header[15] != 0x80 || &header[3..15] != name {
            return Err(invalid(format!(
                "AKAI sample #{index} header is inconsistent with the XL catalogue name"
            )));
        }
        let value = u16::from_le_bytes([header[136], header[137]]);
        let segment = match value {
            0xffff => None,
            0xfffe => {
                return Err(invalid(format!(
                    "AKAI sample #{index} has unresolved SSPAIR 0xfffe"
                )));
            }
            value => {
                let delta = value.checked_sub(0x9000).ok_or_else(|| {
                    invalid(format!(
                        "AKAI sample #{index} has invalid SSPAIR segment {value:#06x}"
                    ))
                })?;
                if delta % 12 != 0 || delta / 12 >= 1006 {
                    return Err(invalid(format!(
                        "AKAI sample #{index} has invalid SSPAIR segment {value:#06x}"
                    )));
                }
                if used_segments.insert(value, index).is_some() {
                    return Err(invalid(format!(
                        "AKAI sample catalogue contains duplicate SSPAIR segment {value:#06x}"
                    )));
                }
                Some(value)
            }
        };
        segments.push(segment);
    }
    let fixed_side = |name: &[u8; 12]| match [name[10], name[11]] {
        [0x27, 0x16] => Some(false),
        [0x27, 0x1c] => Some(true),
        _ => None,
    };
    let mut pairs = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let Some(is_right) = fixed_side(name) else {
            if segments[index].is_some() {
                return Err(invalid(format!(
                    "AKAI sample #{index} has a stereo SSPAIR segment without a fixed -L/-R name"
                )));
            }
            continue;
        };
        let mut partner_name = *name;
        partner_name[11] = if is_right { 0x16 } else { 0x1c };
        let Some(&partner_index) = by_name.get(&partner_name) else {
            if segments[index].is_none() {
                continue;
            }
            return Err(invalid(format!(
                "AKAI fixed stereo channel sample #{index} has no matching partner"
            )));
        };
        let (left, right) = if is_right {
            (partner_index, index)
        } else {
            (index, partner_index)
        };
        let (Some(left_segment), Some(right_segment)) = (segments[left], segments[right]) else {
            return Err(invalid(format!(
                "AKAI fixed stereo pair samples #{left} and #{right} lacks a valid SSPAIR segment (0xffff is standalone)"
            )));
        };
        if left_segment == right_segment {
            return Err(invalid(format!(
                "AKAI fixed stereo pair samples #{left} and #{right} share SSPAIR segment {left_segment:#06x}"
            )));
        }
        let left_own_segment = right_segment;
        let right_own_segment = left_segment;
        if (left < right) != (left_own_segment < right_own_segment) {
            return Err(invalid(format!(
                "AKAI fixed stereo pair samples #{left} and #{right} SSPAIR segments do not match LIST order"
            )));
        }
        if !is_right {
            pairs.push((left, right));
        }
    }
    Ok(pairs)
}

pub(crate) fn reject_resident_xl_83<'a>(
    names: impl IntoIterator<Item = &'a str>,
    headers: &[Vec<u8>],
    denial: &str,
    inquiry: impl FnOnce() -> Result<bool, String>,
) -> io::Result<()> {
    let Some((slot, (name, _))) = names
        .into_iter()
        .zip(headers)
        .enumerate()
        .find(|(_, (_, header))| header.first() == Some(&0x83))
    else {
        return Ok(());
    };
    match inquiry() {
        Ok(true) => Ok(()),
        Ok(false) => Err(invalid(format!(
            "resident 0x83-tagged XL sample {name:?} at slot {slot} prevents safe XL writes; this firmware does not confirm mixed 0x03/0x83 tag support (CD3000XL mixed tag support is ROM-based and not hardware tested); {denial}"
        ))),
        Err(error) => Err(invalid(format!(
            "resident 0x83-tagged XL sample {name:?} at slot {slot} prevents safe XL writes; INQUIRY mixed 0x03/0x83 tag check failed: {error}; {denial}"
        ))),
    }
}

/// Complete SysEx reply indicating that a sample header is unavailable.
pub const NO_HEADER: &[u8] = b"\xf0\x47\x00\x16\x48\x01\xf7";
/// AKAI name character table, indexed by the encoded byte value.
pub const ALPHABET: &[u8] = b"0123456789 ABCDEFGHIJKLMNOPQRSTUVWXYZ#+-.";

/// An entry in the sampler's current sample list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleListEntry {
    /// Zero-based slot as used by [`crate::Scp1Client::download_pcm`].
    pub slot: u8,
    /// Display name with trailing padding removed. Unknown characters are `?`.
    pub name: String,
}

/// A display row in the grouped sample list. Slots retain their LIST indices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupedSampleEntry {
    /// Not grouped; this does not imply that the sample is mono.
    Single(SampleListEntry),
    /// Unique fixed 12-byte `-L`/`-R` names with XL headers and valid,
    /// distinct reciprocal `SSPAIR` segment links in reverse LIST/segment order.
    /// The `0x03`/`0x83` leading tag bit is not used for grouping.
    Stereo {
        /// Common display base name without the fixed `-L`/`-R` suffixes
        /// or trailing spaces.
        name: String,
        /// Zero-based LIST slot of the `-L` sample.
        left_slot: u8,
        /// Zero-based LIST slot of the `-R` sample.
        right_slot: u8,
    },
}

/// Metadata read from a single resident sample header; no PCM is fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleInfo {
    /// Zero-based LIST slot used to request this header.
    pub slot: u8,
    /// Decoded header name with trailing padding removed.
    pub name: String,
    /// Total number of PCM frames stored, before applying playback bounds.
    pub frames: u32,
    /// Sample rate in Hz, when present in the header layout.
    pub sample_rate: Option<u16>,
    /// MIDI root note used as the sample's original pitch.
    pub root_note: u8,
    header: Vec<u8>,
}

impl SampleInfo {
    /// Borrow a parsed view of the decoded header without copying it.
    pub fn header(&self) -> crate::SampleHeader<'_> {
        crate::SampleHeader::new(&self.header)
    }
    /// Decoded header bytes for applications that still inspect model-specific fields.
    /// This does not include SysEx framing, slot selectors or nibble encoding.
    pub fn into_header(self) -> Vec<u8> {
        self.header
    }
}

/// Available sample memory and header slots reported by the sampler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleMemory {
    /// Free sample RAM in bytes, converted from the STAT word count.
    pub free_bytes: u32,
    /// Free header blocks as reported by STAT; shared with other Akai objects.
    pub free_blocks: u32,
}

/// Read-only sample catalog operations shared by CDC text and SCP1.
pub trait AkaiCatalog {
    /// List resident samples in sampler slot order.
    fn list_samples(&mut self) -> io::Result<Vec<SampleListEntry>>;
    /// Read metadata for a zero-based slot. `Ok(None)` means no header was reported.
    fn sample_info(&mut self, slot: u8) -> io::Result<Option<SampleInfo>>;
    /// Read free sample RAM and shared header blocks from STAT.
    fn sample_memory(&mut self) -> io::Result<SampleMemory>;
}

macro_rules! impl_catalog {
    ($client:ident) => {
        impl<P: io::Read + io::Write + ?Sized> AkaiCatalog for crate::$client<'_, P> {
            fn list_samples(&mut self) -> io::Result<Vec<SampleListEntry>> {
                Self::list_samples(self)
            }
            fn sample_info(&mut self, slot: u8) -> io::Result<Option<SampleInfo>> {
                Self::sample_info(self, slot)
            }
            fn sample_memory(&mut self) -> io::Result<SampleMemory> {
                Self::sample_memory(self)
            }
        }
    };
}

impl_catalog!(AkaiTextClient);
impl_catalog!(Scp1Client);

/// The frame requested to select a sample and the returned signed PCM word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuditionFrame {
    /// Zero-based frame offset within the sample's stored PCM.
    pub offset: u32,
    /// Signed 16-bit PCM value at that offset.
    pub pcm: i16,
}

pub(crate) fn identity_matches(entries: &[SampleListEntry], slot: u8, name: &str) -> bool {
    let mut matches = entries.iter().filter(|entry| entry.name == name);
    matches.next().is_some_and(|entry| entry.slot == slot) && matches.next().is_none()
}

pub(crate) fn check_selected_header(
    slot: u8,
    name: &str,
    expected: crate::SampleHeader<'_>,
    live: crate::SampleHeader<'_>,
) -> io::Result<()> {
    if !expected.equivalent_after_select(live) {
        return Err(invalid(format!(
            "Akai sample #{slot} {name} header changed ({}); refresh before selecting it",
            expected.diff(live)
        )));
    }
    Ok(())
}

/// Verify the expected sample identity and read one frame to select it for PLAY.
/// The callbacks allow legacy transports to select and negotiate their own PCM mode.
pub fn select_sample_for_play<P>(
    transport: &mut P,
    slot: u8,
    name: &str,
    expected: &[u8],
    list: impl FnOnce(&mut P) -> io::Result<Vec<SampleListEntry>>,
    header: impl FnOnce(&mut P, u8) -> io::Result<Vec<u8>>,
    pcm: impl FnOnce(&mut P, u8, u32) -> io::Result<Vec<u8>>,
) -> io::Result<AuditionFrame> {
    let entries = list(transport)?;
    if !identity_matches(&entries, slot, name) {
        return Err(invalid(format!("Akai sample #{slot} {name} is missing, moved, or ambiguous; refresh before selecting it")));
    }
    let live = header(transport, slot)?;
    let (expected, live) = (
        crate::SampleHeader::new(expected),
        crate::SampleHeader::new(&live),
    );
    check_selected_header(slot, name, expected, live)?;
    let offset = expected.audition_frame();
    let bytes = pcm(transport, slot, offset)?;
    let pcm = i16::from_le_bytes(
        bytes
            .as_slice()
            .try_into()
            .map_err(|_| invalid("Expected exactly one PCM frame"))?,
    );
    Ok(AuditionFrame { offset, pcm })
}

/// Sample headers, grouped list rows and free memory from an inventory scan.
#[derive(Debug)]
pub struct SampleInventory {
    /// Headers in LIST order, retaining the original sampler slots.
    pub samples: Vec<SampleInfo>,
    /// Display rows with matching stereo channels grouped together.
    pub grouped: Vec<GroupedSampleEntry>,
    /// Available memory and header blocks reported during the scan.
    pub memory: SampleMemory,
    /// The next LIST slot, if representable and confirmed to have no header.
    pub append_candidate: Option<u8>,
}

/// Check LIST again after scanning. This detects changes to names or slot order;
/// it does not detect same-name replacements or changes to header fields alone.
pub fn scan_inventory(client: &mut (impl AkaiCatalog + ?Sized)) -> io::Result<SampleInventory> {
    let entries = client.list_samples()?;
    let memory = client.sample_memory()?;
    let mut samples = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        if index != usize::from(entry.slot) {
            return Err(invalid(
                "AKAI sample list does not contain contiguous slots",
            ));
        }
        let slot = entry.slot;
        let info = client
            .sample_info(slot)?
            .ok_or_else(|| invalid(format!("AKAI sample #{slot} no longer has a header")))?;
        if info.slot != slot || info.name != entry.name {
            return Err(invalid(format!(
                "AKAI sample #{slot} does not match the list"
            )));
        }
        samples.push(info);
    }
    let append_candidate = match u8::try_from(entries.len()) {
        Ok(slot) if client.sample_info(slot)?.is_none() => Some(slot),
        _ => None,
    };
    if client.list_samples()? != entries {
        return Err(invalid(
            "AKAI sample list changed during sync; refresh to try again",
        ));
    }
    let grouped = group_entries_by_tag(entries, |entry| {
        Ok(samples[usize::from(entry.slot)].header.clone())
    })?;
    Ok(SampleInventory {
        samples,
        grouped,
        memory,
        append_candidate,
    })
}

pub(crate) fn slot_septets(slot: u8) -> [u8; 2] {
    [slot & 127, slot >> 7]
}

pub(crate) fn septet_value(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .enumerate()
        .map(|(i, &byte)| u32::from(byte) << (7 * i))
        .sum()
}

/// Validate the AKAI SysEx framing, expected opcode and 7-bit data bytes,
/// then borrow the payload without the framing bytes.
pub fn payload(reply: &[u8], opcode: u8) -> io::Result<&[u8]> {
    if reply.len() < 6
        || !reply.starts_with(&[0xf0, 0x47, 0, opcode, 0x48])
        || reply.last() != Some(&0xf7)
        || reply[5..reply.len() - 1].iter().any(|&byte| byte > 127)
    {
        return Err(invalid(format!(
            "Unexpected Akai response (expected opcode {opcode:#04x})"
        )));
    }
    Ok(&reply[5..reply.len() - 1])
}

pub(crate) fn names(reply: &[u8]) -> io::Result<Vec<[u8; 12]>> {
    let data = payload(reply, 5)?;
    if data.len() < 2 || data.len() - 2 != septet_value(&data[..2]) as usize * 12 {
        return Err(invalid("invalid AKAI sample list length"));
    }
    Ok(data[2..]
        .chunks_exact(12)
        .map(|name| name.try_into().unwrap())
        .collect())
}

/// Strict name decoder for callers that need the original identity.
pub fn decode_name(data: &[u8]) -> io::Result<String> {
    let name = display_name(data);
    if name.contains('?') {
        return Err(invalid("Unsupported Akai name encoding"));
    }
    Ok(name)
}

/// Strictly decode up to 256 names from a counted SysEx list of 12-byte names.
/// The `kind` label is used in error messages.
pub fn decode_names(reply: &[u8], opcode: u8, kind: &str) -> io::Result<Vec<String>> {
    let data = payload(reply, opcode)?;
    let [lo, hi, names @ ..] = data else {
        return Err(invalid(format!("Short Akai {kind} list")));
    };
    let count = usize::from(*lo) | (usize::from(*hi) << 7);
    if count > 256 || names.len() != count * 12 {
        return Err(invalid(format!(
            "Invalid or unsupported Akai {kind} count (maximum 256)"
        )));
    }
    names.chunks_exact(12).map(decode_name).collect()
}

/// Decode pairs of 4-bit values, low nibble first, requiring at least
/// `min_bytes` decoded bytes. Odd lengths and values above 15 are invalid.
pub fn decode_nibbles(nibbles: &[u8], min_bytes: usize) -> io::Result<Vec<u8>> {
    if nibbles.len() / 2 < min_bytes || nibbles.len() & 1 != 0 || nibbles.iter().any(|&n| n > 15) {
        return Err(invalid("Invalid Akai header encoding"));
    }
    Ok(nibbles.chunks_exact(2).map(|n| n[0] | n[1] << 4).collect())
}

/// Yield two 4-bit values per input byte, low nibble first.
pub fn encode_nibbles(bytes: &[u8]) -> impl Iterator<Item = u8> + '_ {
    bytes.iter().flat_map(|byte| [byte & 15, byte >> 4])
}

/// Decode the nibble-encoded header following a fixed selector in a SysEx reply.
pub fn decode_header(
    reply: &[u8],
    opcode: u8,
    selector: &[u8],
    min_bytes: usize,
) -> io::Result<Vec<u8>> {
    let nibbles = payload(reply, opcode)?
        .strip_prefix(selector)
        .ok_or_else(|| invalid("Unexpected Akai header index"))?;
    decode_nibbles(nibbles, min_bytes)
}

/// Decode a LIST reply strictly, retaining the wire order as slot numbers.
pub fn decode_sample_list(reply: &[u8]) -> io::Result<Vec<SampleListEntry>> {
    Ok(decode_names(reply, 0x05, "sample")?
        .into_iter()
        .enumerate()
        .map(|(slot, name)| SampleListEntry {
            slot: slot as u8,
            name,
        })
        .collect())
}

pub(crate) fn list_entries(names: Vec<[u8; 12]>) -> io::Result<Vec<SampleListEntry>> {
    if names.len() > usize::from(u8::MAX) + 1 {
        return Err(invalid("AKAI sample list exceeds the 256-slot API limit"));
    }
    Ok(names
        .into_iter()
        .enumerate()
        .map(|(slot, encoded)| SampleListEntry {
            slot: slot as u8,
            name: display_name(&encoded),
        })
        .collect())
}

pub(crate) fn group_entries(
    entries: Vec<SampleListEntry>,
    mut read_info: impl FnMut(u8) -> io::Result<Option<SampleInfo>>,
) -> io::Result<Vec<GroupedSampleEntry>> {
    group_entries_by_tag(entries, |entry| match read_info(entry.slot)? {
        Some(info) if info.name == entry.name => Ok(info.header),
        _ => Err(invalid(format!(
            "sample header at slot {} no longer matches LIST name {:?}",
            entry.slot, entry.name
        ))),
    })
}

fn group_entries_by_tag(
    entries: Vec<SampleListEntry>,
    mut read_header: impl FnMut(&SampleListEntry) -> io::Result<Vec<u8>>,
) -> io::Result<Vec<GroupedSampleEntry>> {
    fn channel(name: &str) -> Option<(&str, usize)> {
        let bytes = name.as_bytes();
        if bytes.len() != 12 || bytes[10] != b'-' {
            return None;
        }
        let side = match bytes[11] {
            b'L' => 0,
            b'R' => 1,
            _ => return None,
        };
        let base = name[..10].trim_end();
        if base.is_empty() || base.contains('?') {
            return None;
        }
        Some((base, side))
    }

    let mut candidates: HashMap<&str, [Vec<usize>; 2]> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some((base, side)) = channel(&entry.name) {
            candidates.entry(base).or_default()[side].push(index);
        }
    }

    let mut grouped = Vec::with_capacity(entries.len());
    let mut skip = vec![false; entries.len()];
    for (index, entry) in entries.iter().enumerate() {
        if skip[index] {
            continue;
        }
        if let Some((base, _)) = channel(&entry.name) {
            let [left, right] = &candidates[base];
            if let ([left], [right]) = (left.as_slice(), right.as_slice()) {
                let (left, right) = (*left, *right);
                if index == left.min(right) {
                    let mut pair = [
                        (entries[left].slot, left, read_header(&entries[left])?),
                        (entries[right].slot, right, read_header(&entries[right])?),
                    ];
                    pair.sort_by_key(|item| item.0);
                    let names = [
                        encode_name(&entries[pair[0].1].name)?,
                        encode_name(&entries[pair[1].1].name)?,
                    ];
                    let headers = [pair[0].2.clone(), pair[1].2.clone()];
                    let pairs = xl_catalog_pairs(&names, &headers);
                    if let Ok([(pair_left, pair_right)]) = pairs.as_deref() {
                        grouped.push(GroupedSampleEntry::Stereo {
                            name: base.to_owned(),
                            left_slot: entries[pair[*pair_left].1].slot,
                            right_slot: entries[pair[*pair_right].1].slot,
                        });
                        skip[left.max(right)] = true;
                        continue;
                    }
                }
            }
        }
        grouped.push(GroupedSampleEntry::Single(entry.clone()));
    }
    Ok(grouped)
}

/// Decode a name for display, replacing unknown characters with `?` and
/// removing trailing spaces.
pub fn display_name(encoded: &[u8]) -> String {
    let name: String = encoded
        .iter()
        .map(|&byte| char::from(ALPHABET.get(usize::from(byte)).copied().unwrap_or(b'?')))
        .collect();
    name.trim_end_matches(' ').to_owned()
}

/// Encode a nonblank, unpadded AKAI name and pad the result to twelve bytes.
pub fn encode_name(name: &str) -> io::Result<[u8; 12]> {
    let input_error = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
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

/// Decode a sample header reply for the expected zero-based slot. Accepts
/// nibble or 7-bit slot selectors and returns the header bytes without either.
pub fn header(reply: &[u8], slot: u8) -> io::Result<Vec<u8>> {
    let header = raw_header(reply, slot)?;
    if header[16] > 4
        || !(header[0] == 3 || (header.len() == 192 && header[0] == 0x83 && header[15] == 0x80))
    {
        return Err(invalid("invalid sample header"));
    }
    Ok(header)
}

pub(crate) fn raw_header(reply: &[u8], slot: u8) -> io::Result<Vec<u8>> {
    let data = payload(reply, 0x0b)?;
    if !data.starts_with(&[slot & 15, slot >> 4]) && !data.starts_with(&slot_septets(slot)) {
        return Err(invalid("unexpected sample header index"));
    }
    decode_nibbles(&data[2..], 86)
}

pub(crate) fn verify_upload_playback(header: &[u8], frames: u32) -> io::Result<()> {
    // Uploads are nonempty, and the header stores an inclusive end frame.
    if header[19] != 3 || header[30..34] != [0; 4] || header[34..38] != (frames - 1).to_le_bytes() {
        return Err(invalid(
            "uploaded sample playback settings do not match (expected full range without looping)",
        ));
    }
    Ok(())
}

/// Decode sample metadata for the expected slot, returning `Ok(None)` for
/// the exact [`NO_HEADER`] reply.
pub fn info(reply: &[u8], slot: u8) -> io::Result<Option<SampleInfo>> {
    if reply == NO_HEADER {
        return Ok(None);
    }
    let header = header(reply, slot)?;
    let name = display_name(&header[3..15]);
    if name.contains('?') {
        return Err(invalid("unsupported AKAI sample header name encoding"));
    }
    Ok(Some(SampleInfo {
        slot,
        name,
        frames: u32::from_le_bytes(header[26..30].try_into().unwrap()),
        sample_rate: (header.len() >= 140 && header[15] == 0x80)
            .then(|| u16::from_le_bytes([header[138], header[139]])),
        root_note: header[2],
        header,
    }))
}

/// Decode free sample RAM and header blocks from a 15-byte STAT payload
/// inside a SysEx reply. Rejects unsupported layouts and inconsistent counters.
pub fn memory(reply: &[u8]) -> io::Result<SampleMemory> {
    stat(reply).map(|(memory, _, _)| memory)
}

pub(crate) fn stat(reply: &[u8]) -> io::Result<(SampleMemory, u32, [u8; 2])> {
    let data = payload(reply, 1)?;
    if data.len() != 15 {
        return Err(invalid("unknown AKAI STAT layout"));
    }
    let (total_blocks, free_blocks) = (septet_value(&data[2..4]), septet_value(&data[4..6]));
    let (total_words, free_words) = (septet_value(&data[6..10]), septet_value(&data[10..14]));
    if total_words == 0
        || free_words > total_words
        || total_blocks == 0
        || free_blocks > total_blocks
    {
        return Err(invalid("inconsistent AKAI STAT counters"));
    }
    let memory = SampleMemory {
        free_bytes: 2 * free_words,
        free_blocks,
    };
    Ok((memory, total_words * 2, [data[0], data[1]]))
}
