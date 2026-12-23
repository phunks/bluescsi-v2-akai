#![cfg(all(feature = "macos-transport", target_os = "macos"))]

//! Hardware test for appending beside an already-linked native stereo pair.
//!
//! Run only after the independent L/R test succeeded and the test Program's
//! Zone assignments and SPTR reciprocal links were set up separately:
//! ```text
//! AKAI_HARDWARE_NATIVE_APPEND_PORT=/dev/cu.usbmodemXXXX \
//! AKAI_HARDWARE_NATIVE_APPEND_ALLOW_WRITE=1 \
//! AKAI_HARDWARE_NATIVE_APPEND_PAIR_BASE='LIFE ST' \
//! cargo test --all-features hardware_native_append -- --ignored --nocapture
//! ```
//!
//! The port must be named explicitly; no device discovery is performed.
//! The test only appends Samples. It never deletes, edits Program/Keygroup/Zone
//! data, writes SPTR, or retries after an error.

use bluescsi_akai_client::{
    macos_transport::RawPort,
    program::{KeygroupHeader, ProgramHeader, Zone},
    probe_timed_pcm, read_timed_pcm_window,
    sysex::{self, encode_name},
    AkaiTextClient, AppendProgress, GroupedSampleEntry, MetadataRequest, SampleHeader,
    SampleListEntry, SplitSamplePcm, SplitSampleResult, TIMED_PCM_WINDOW_FRAMES,
};
use std::{
    fmt::Write as _,
    io::{self, Read, Write},
    ops::ControlFlow,
    os::fd::AsRawFd,
    path::Path,
    time::{Duration, Instant},
};

const STANDARD_FOUR: [&str; 4] = ["SINE", "SQUARE", "SAWTOOTH", "PULSE"];
const EXPECTED_PROGRAMS: [&str; 2] = ["TEST PROGRAM", "LIFE PAIR"];
const MONO_NAME: &str = "NAT MONO";
const STEREO_BASE: &str = "NAT ST";
const STEREO_RATE: u16 = 44_100;
const MONO_RATE: u16 = 22_050;
const MONO_FRAMES: usize = 32;
const STEREO_FRAMES: usize = 16;
const IO_TIMEOUT: Duration = Duration::from_secs(35);

struct HardwarePort {
    raw: RawPort,
    timeout: Duration,
}

impl HardwarePort {
    fn open(path: &Path) -> io::Result<Self> {
        let mut raw = RawPort::open(path)?;
        raw.set_drop_dtr(true);
        Ok(Self {
            raw,
            timeout: IO_TIMEOUT,
        })
    }
}

impl Read for HardwarePort {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        let fd = self.raw.file().as_raw_fd();
        loop {
            wait_fd(fd, libc::POLLIN, self.timeout)?;
            // SAFETY: fd is owned by RawPort and dst is valid for dst.len() bytes.
            let count = unsafe { libc::read(fd, dst.as_mut_ptr().cast(), dst.len()) };
            if count < 0 {
                let error = io::Error::last_os_error();
                let raw = error.raw_os_error();
                if error.kind() == io::ErrorKind::Interrupted
                    || raw == Some(libc::EAGAIN)
                    || raw == Some(libc::EWOULDBLOCK)
                {
                    continue;
                }
                return Err(error);
            }
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "BlueSCSI serial port closed",
                ));
            }
            return Ok(count as usize);
        }
    }
}

impl Write for HardwarePort {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        if src.is_empty() {
            return Ok(0);
        }
        let fd = self.raw.file().as_raw_fd();
        loop {
            wait_fd(fd, libc::POLLOUT, self.timeout)?;
            // SAFETY: fd is owned by RawPort and src is valid for src.len() bytes.
            let count = unsafe { libc::write(fd, src.as_ptr().cast(), src.len()) };
            if count < 0 {
                let error = io::Error::last_os_error();
                let raw = error.raw_os_error();
                if error.kind() == io::ErrorKind::Interrupted
                    || raw == Some(libc::EAGAIN)
                    || raw == Some(libc::EWOULDBLOCK)
                {
                    continue;
                }
                return Err(error);
            }
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "BlueSCSI serial write returned zero",
                ));
            }
            return Ok(count as usize);
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn wait_fd(fd: i32, events: i16, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "BlueSCSI serial I/O timed out",
            ));
        }
        let millis = remaining.as_millis().min(i32::MAX as u128) as i32;
        let mut pollfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: pollfd points to one initialized descriptor for this call.
        let result = unsafe { libc::poll(&mut pollfd, 1, millis.max(1)) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if result == 0 {
            continue;
        }
        if pollfd.revents & events != 0 {
            return Ok(());
        }
        if pollfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "BlueSCSI serial port reported an error or hangup",
            ));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProgramRecord {
    name: String,
    header: Vec<u8>,
    keygroups: Vec<Vec<u8>>,
}

#[derive(Debug)]
struct Snapshot {
    raw_list: Vec<u8>,
    entries: Vec<SampleListEntry>,
    headers: Vec<Vec<u8>>,
    frames: Vec<u32>,
    rates: Vec<Option<u16>>,
    pcm: Vec<Vec<u8>>,
    plist_raw: Vec<u8>,
    programs: Vec<ProgramRecord>,
    grouped: Vec<GroupedSampleEntry>,
}

struct NativeContext {
    pair_base: String,
    left_slot: u8,
    right_slot: u8,
    left_addr: u16,
    right_addr: u16,
    program_name: String,
    program_index: usize,
}

#[derive(Clone, Copy)]
struct Added<'a> {
    name: &'a str,
    slot: u8,
    rate: u16,
    pcm: &'a [u8],
    header: &'a [u8],
}

struct AppendDone {
    slot: u8,
    header: Vec<u8>,
}

fn required_env(name: &str) -> Result<String, String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("{name} must explicitly specify its value; no discovery is used"))
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn deterministic_pcm(seed: u64, frames: usize) -> Vec<u8> {
    assert!(seed != 0, "xorshift seed must be nonzero");
    let mut state = seed;
    let mut pcm = Vec::with_capacity(frames * 2);
    for _ in 0..frames {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let sample = ((state as u32) ^ ((state >> 32) as u32) ^ 0x8000_0000) as i16;
        pcm.extend_from_slice(&sample.to_le_bytes());
    }
    pcm
}

fn read_full_pcm(port: &mut HardwarePort, slot: u8, frames: u32) -> io::Result<Vec<u8>> {
    let bytes = usize::try_from(frames)
        .ok()
        .and_then(|frames| frames.checked_mul(2))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "sample size overflow"))?;
    let mut pcm = vec![0u8; bytes];
    let mut offset = 0u32;
    while offset < frames {
        let count = (frames - offset).min(TIMED_PCM_WINDOW_FRAMES as u32);
        let start = offset as usize * 2;
        let end = start + count as usize * 2;
        read_timed_pcm_window(port, slot, offset, &mut pcm[start..end])?;
        offset += count;
    }
    Ok(pcm)
}

fn capture(port: &mut HardwarePort) -> Result<Snapshot, String> {
    let (raw_list, entries, headers, frames, rates, plist_raw, programs, grouped) = {
        let mut text = AkaiTextClient::connect(port)
            .map_err(|error| format!("INFOCAPS/connect: {error}"))?;
        let raw_list = text
            .read_metadata_frame(MetadataRequest::Samples)
            .map_err(|error| format!("raw LIST: {error}"))?;
        let entries = sysex::decode_sample_list(&raw_list)
            .map_err(|error| format!("decode raw LIST: {error}"))?;
        let mut headers = Vec::with_capacity(entries.len());
        let mut frames = Vec::with_capacity(entries.len());
        let mut rates = Vec::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            if usize::from(entry.slot) != index {
                return Err(format!(
                    "LIST slot {} is not contiguous index {index}",
                    entry.slot
                ));
            }
            let frame = text
                .read_metadata_frame(MetadataRequest::Sample(entry.slot))
                .map_err(|error| format!("raw SDAT slot {}: {error}", entry.slot))?;
            let info = sysex::sample_info(&frame, entry.slot)
                .map_err(|error| format!("decode SDAT slot {}: {error}", entry.slot))?
                .ok_or_else(|| format!("LIST slot {} has no sample header", entry.slot))?;
            if info.name != entry.name {
                return Err(format!(
                    "SDAT slot {} name {:?} != LIST name {:?}",
                    entry.slot, info.name, entry.name
                ));
            }
            frames.push(info.frames);
            rates.push(info.sample_rate);
            headers.push(info.into_header());
        }

        let plist_raw = text
            .read_metadata_frame(MetadataRequest::Programs)
            .map_err(|error| format!("raw PLIST: {error}"))?;
        let program_names = sysex::decode_names(&plist_raw, 0x03, "PROGRAM")
            .map_err(|error| format!("decode PLIST: {error}"))?;
        let mut programs = Vec::with_capacity(program_names.len());
        for (index, name) in program_names.iter().enumerate() {
            let program_index = u8::try_from(index).map_err(|error| error.to_string())?;
            let frame = text
                .read_metadata_frame(MetadataRequest::Program(program_index))
                .map_err(|error| format!("raw PDAT {index}: {error}"))?;
            let selector = [program_index & 15, program_index >> 4];
            let header = sysex::decode_header(&frame, 0x07, &selector, 192)
                .map_err(|error| format!("decode PDAT {index}: {error}"))?;
            if ProgramHeader::new(&header).is_none() {
                return Err(format!("invalid Program header at index {index}"));
            }
            if sysex::decode_name(&header[3..15]).map_err(|error| error.to_string())? != *name {
                return Err(format!("Program header name mismatch at index {index}"));
            }
            let mut keygroups = Vec::with_capacity(usize::from(header[42]));
            for group in 0..header[42] {
                let frame = text
                    .read_metadata_frame(MetadataRequest::Keygroup {
                        program: program_index,
                        group,
                    })
                    .map_err(|error| format!("raw KDAT {index}:{group}: {error}"))?;
                let kg = sysex::decode_header(
                    &frame,
                    0x09,
                    &[program_index & 15, program_index >> 4, group],
                    192,
                )
                .map_err(|error| format!("decode KDAT {index}:{group}: {error}"))?;
                if KeygroupHeader::new(&kg).is_none() {
                    return Err(format!("invalid Keygroup header at {index}:{group}"));
                }
                keygroups.push(kg);
            }
            programs.push(ProgramRecord {
                name: name.clone(),
                header,
                keygroups,
            });
        }
        let grouped = text
            .list_samples_grouped()
            .map_err(|error| format!("list_samples_grouped: {error}"))?;
        (
            raw_list,
            entries,
            headers,
            frames,
            rates,
            plist_raw,
            programs,
            grouped,
        )
    };

    probe_timed_pcm(port).map_err(|error| format!("BPSRTCAPS: {error}"))?;
    let mut pcm = Vec::with_capacity(entries.len());
    for (index, &frame_count) in frames.iter().enumerate() {
        let slot = entries[index].slot;
        let data = read_full_pcm(port, slot, frame_count)
            .map_err(|error| format!("PCM read slot {slot} {:?}: {error}", entries[index].name))?;
        if data.len() != frame_count as usize * 2 {
            return Err(format!(
                "PCM read slot {slot} returned {} bytes for {frame_count} frames",
                data.len()
            ));
        }
        pcm.push(data);
    }
    Ok(Snapshot {
        raw_list,
        entries,
        headers,
        frames,
        rates,
        pcm,
        plist_raw,
        programs,
        grouped,
    })
}

fn unique_slot(snapshot: &Snapshot, name: &str) -> Result<u8, String> {
    let mut matches = snapshot
        .entries
        .iter()
        .filter(|entry| entry.name == name);
    let first = matches
        .next()
        .ok_or_else(|| format!("missing resident sample {name:?}"))?;
    if matches.next().is_some() {
        return Err(format!("duplicate resident sample {name:?}"));
    }
    Ok(first.slot)
}

fn validate_unlinked_header(name: &str, header: &[u8]) -> Result<(), String> {
    if header.len() != 192 {
        return Err(format!(
            "sample {name:?} has {}-byte header, expected 192",
            header.len()
        ));
    }
    let parsed = SampleHeader::new(header);
    if header[0] != 3 || !parsed.is_xl() || !parsed.is_standalone_mono() {
        return Err(format!(
            "sample {name:?} is not a standalone mono XL header (tag 0x{:02x})",
            header[0]
        ));
    }
    if parsed.is_stereo_tagged() || parsed.sspair().is_some() {
        return Err(format!("sample {name:?} is unexpectedly linked"));
    }
    if !matches!(header[136..138], [0, 0] | [255, 255]) {
        return Err(format!(
            "sample {name:?} has unexpected SSPAIR bytes {:02x}{:02x}",
            header[136], header[137]
        ));
    }
    Ok(())
}

fn validate_linked_header(name: &str, header: &[u8]) -> Result<(), String> {
    if header.len() != 192 {
        return Err(format!(
            "native stereo sample {name:?} has {}-byte header, expected 192",
            header.len()
        ));
    }
    let parsed = SampleHeader::new(header);
    if header[0] != 0x83 || !parsed.is_xl() || !parsed.is_stereo_tagged() {
        return Err(format!(
            "native stereo sample {name:?} is not 0x83-tagged XL (tag 0x{:02x})",
            header[0]
        ));
    }
    if parsed.sspair().is_none() {
        return Err(format!(
            "native stereo sample {name:?} has no SSPAIR partner address"
        ));
    }
    Ok(())
}

fn validate_uploaded_header(
    name: &str,
    rate: u16,
    frames: u32,
    header: &[u8],
) -> Result<(), String> {
    validate_unlinked_header(name, header)?;
    let parsed = SampleHeader::new(header);
    if sysex::decode_name(&header[3..15]).map_err(|error| error.to_string())? != name {
        return Err(format!("uploaded header name mismatch for {name:?}"));
    }
    if parsed.frames() != Some(frames) {
        return Err(format!(
            "uploaded {name:?} frames {:?} != {frames}",
            parsed.frames()
        ));
    }
    if parsed.playback_range() != Some(0..frames) {
        return Err(format!(
            "uploaded {name:?} playback range {:?} != 0..{frames}",
            parsed.playback_range()
        ));
    }
    if header[138..140] != rate.to_le_bytes() {
        return Err(format!(
            "uploaded {name:?} header rate {:02x}{:02x} != {rate}",
            header[138], header[139]
        ));
    }
    Ok(())
}

fn zone_address_for(zones: &[Zone<'_>], header: &[u8]) -> Result<Option<u16>, String> {
    let wanted = &header[3..15];
    let mut address = None;
    for zone in zones {
        if zone.name() != wanted {
            continue;
        }
        let candidate = u16::from_le_bytes(zone.address());
        if candidate == 0 || candidate == u16::MAX {
            return Err(format!(
                "Zone for {:?} has unresolved SBADD 0x{candidate:04x}",
                sysex::decode_name(wanted).map_err(|error| error.to_string())?
            ));
        }
        if address.is_some_and(|old| old != candidate) {
            return Err(format!(
                "multiple Zone SBADD addresses for {:?}",
                sysex::decode_name(wanted).map_err(|error| error.to_string())?
            ));
        }
        address = Some(candidate);
    }
    let Some(address) = address else {
        return Ok(None);
    };
    for zone in zones {
        if zone.name() != wanted && u16::from_le_bytes(zone.address()) == address {
            return Err(format!(
                "Zone SBADD 0x{address:04x} is shared with a different Sample"
            ));
        }
    }
    Ok(Some(address))
}

fn validate_native_state(snapshot: &Snapshot, pair_base: &str) -> Result<NativeContext, String> {
    let left_name = format!("{pair_base}-L");
    let right_name = format!("{pair_base}-R");
    let left_slot = unique_slot(snapshot, &left_name)?;
    let right_slot = unique_slot(snapshot, &right_name)?;
    if left_slot == right_slot {
        return Err("left and right pair slots are identical".into());
    }
    let left_header = &snapshot.headers[usize::from(left_slot)];
    let right_header = &snapshot.headers[usize::from(right_slot)];
    validate_linked_header(&left_name, left_header)?;
    validate_linked_header(&right_name, right_header)?;
    if snapshot.frames[usize::from(left_slot)] == 0
        || snapshot.frames[usize::from(left_slot)]
            != snapshot.frames[usize::from(right_slot)]
    {
        return Err("native pair frame counts are zero or unequal".into());
    }
    if snapshot.rates[usize::from(left_slot)] == Some(0)
        || snapshot.rates[usize::from(left_slot)] != snapshot.rates[usize::from(right_slot)]
    {
        return Err("native pair sample rates are zero or unequal".into());
    }

    for (index, entry) in snapshot.entries.iter().enumerate() {
        if entry.slot == left_slot || entry.slot == right_slot {
            continue;
        }
        validate_unlinked_header(&entry.name, &snapshot.headers[index])?;
    }

    let program_names: Vec<&str> = snapshot
        .programs
        .iter()
        .map(|program| program.name.as_str())
        .collect();
    if program_names != EXPECTED_PROGRAMS {
        return Err(format!(
            "resident Program list {program_names:?} != {EXPECTED_PROGRAMS:?}"
        ));
    }

    let mut candidates = Vec::new();
    for (index, program) in snapshot.programs.iter().enumerate() {
        if program.keygroups.is_empty() {
            continue;
        }
        let kg = KeygroupHeader::new(&program.keygroups[0])
            .ok_or_else(|| format!("invalid KG0 in Program {:?}", program.name))?;
        let zones = kg.zones();
        let left_addr = zone_address_for(&zones, left_header)
            .map_err(|error| format!("Program {:?} KG0 left: {error}", program.name))?;
        let right_addr = zone_address_for(&zones, right_header)
            .map_err(|error| format!("Program {:?} KG0 right: {error}", program.name))?;
        match (left_addr, right_addr) {
            (None, None) => {}
            (Some(left_addr), Some(right_addr)) => {
                candidates.push((index, left_addr, right_addr));
            }
            _ => {
                return Err(format!(
                    "Program {:?} KG0 has only one of the native pair Zones",
                    program.name
                ));
            }
        }
    }
    let (program_index, left_addr, right_addr) = match candidates.as_slice() {
        [(index, left_addr, right_addr)] => (*index, *left_addr, *right_addr),
        _ => {
            return Err(format!(
                "expected exactly one Program KG0 with both pair Zones; candidates={candidates:?}"
            ));
        }
    };
    if left_addr == right_addr {
        return Err(format!(
            "pair Zones share SBADD 0x{left_addr:04x} in Program {:?}",
            snapshot.programs[program_index].name
        ));
    }
    let left_sspair = SampleHeader::new(left_header).sspair();
    let right_sspair = SampleHeader::new(right_header).sspair();
    if left_sspair != Some(right_addr) || right_sspair != Some(left_addr) {
        return Err(format!(
            "reciprocal SSPAIR mismatch: left 0x{:04x} right SBADD 0x{right_addr:04x}, right 0x{:04x} left SBADD 0x{left_addr:04x}",
            left_sspair.unwrap_or(0),
            right_sspair.unwrap_or(0)
        ));
    }
    Ok(NativeContext {
        pair_base: pair_base.to_owned(),
        left_slot,
        right_slot,
        left_addr,
        right_addr,
        program_name: snapshot.programs[program_index].name.clone(),
        program_index,
    })
}

fn verify_grouped(
    snapshot: &Snapshot,
    pair_base: &str,
    context: &NativeContext,
) -> Result<(), String> {
    let mut stereo_rows = Vec::new();
    let mut singles = Vec::new();
    for row in &snapshot.grouped {
        match row {
            GroupedSampleEntry::Stereo {
                name,
                left_slot,
                right_slot,
            } => stereo_rows.push((name, *left_slot, *right_slot)),
            GroupedSampleEntry::Single(entry) => singles.push(entry.clone()),
        }
    }
    if stereo_rows.len() != 1 {
        return Err(format!(
            "grouped LIST has {} Stereo rows, expected exactly 1",
            stereo_rows.len()
        ));
    }
    let (name, left_slot, right_slot) = stereo_rows[0];
    if name != pair_base
        || left_slot != context.left_slot
        || right_slot != context.right_slot
    {
        return Err(format!(
            "grouped Stereo row ({name:?}, left_slot={left_slot}, right_slot={right_slot}) != ({pair_base:?}, left_slot={}, right_slot={})",
            context.left_slot, context.right_slot
        ));
    }
    let expected_singles: Vec<SampleListEntry> = snapshot
        .entries
        .iter()
        .filter(|entry| entry.slot != context.left_slot && entry.slot != context.right_slot)
        .cloned()
        .collect();
    if singles != expected_singles {
        return Err(format!(
            "grouped Single rows {singles:?} != non-pair LIST entries {expected_singles:?}"
        ));
    }
    Ok(())
}

fn print_snapshot(phase: &str, snapshot: &Snapshot, context: &NativeContext) {
    println!("=== {phase} ===");
    println!("{phase} raw_LIST={}", hex_bytes(&snapshot.raw_list));
    let program_names: Vec<&str> = snapshot
        .programs
        .iter()
        .map(|program| program.name.as_str())
        .collect();
    println!(
        "{phase} raw_PLIST={} programs={program_names:?}",
        hex_bytes(&snapshot.plist_raw)
    );
    for (index, entry) in snapshot.entries.iter().enumerate() {
        println!(
            "{phase} sample slot={} name={:?} frames={} rate={:?} header={} pcm_bytes={} pcm_fnv1a64={:016x}",
            entry.slot,
            entry.name,
            snapshot.frames[index],
            snapshot.rates[index],
            hex_bytes(&snapshot.headers[index]),
            snapshot.pcm[index].len(),
            fnv1a64(&snapshot.pcm[index])
        );
    }
    let left_header = &snapshot.headers[usize::from(context.left_slot)];
    let right_header = &snapshot.headers[usize::from(context.right_slot)];
    println!(
        "{phase} native_pair base={:?} program={:?} program_index={} KG0 left_slot={} left_SBADD=0x{:04x} left_SSPAIR=0x{:04x} right_slot={} right_SBADD=0x{:04x} right_SSPAIR=0x{:04x} reciprocal=true",
        context.pair_base,
        context.program_name,
        context.program_index,
        context.left_slot,
        context.left_addr,
        SampleHeader::new(left_header).sspair().unwrap_or(0),
        context.right_slot,
        context.right_addr,
        SampleHeader::new(right_header).sspair().unwrap_or(0)
    );
    for program in &snapshot.programs {
        println!(
            "{phase} program name={:?} groups={} header_fnv1a64={:016x}",
            program.name,
            program.keygroups.len(),
            fnv1a64(&program.header)
        );
    }
    for row in &snapshot.grouped {
        match row {
            GroupedSampleEntry::Stereo {
                name,
                left_slot,
                right_slot,
            } => println!(
                "{phase} grouped Stereo name={name:?} left_slot={left_slot} right_slot={right_slot}"
            ),
            GroupedSampleEntry::Single(entry) => println!(
                "{phase} grouped Single slot={} name={:?}",
                entry.slot, entry.name
            ),
        }
    }
}

fn verify_transition(
    before: &Snapshot,
    after: &Snapshot,
    additions: &[Added<'_>],
) -> Result<(), String> {
    let final_len = before.entries.len() + additions.len();
    if after.entries.len() != final_len {
        return Err(format!(
            "LIST length {} != expected {final_len}",
            after.entries.len()
        ));
    }
    let mut sorted: Vec<usize> = (0..additions.len()).collect();
    sorted.sort_by_key(|&index| additions[index].slot);
    for (position, &index) in sorted.iter().enumerate() {
        let slot = usize::from(additions[index].slot);
        if slot >= final_len {
            return Err(format!(
                "reported append slot {slot} is outside LIST of length {final_len}"
            ));
        }
        if position > 0 && additions[sorted[position - 1]].slot == additions[index].slot {
            return Err(format!("duplicate reported append slot {slot}"));
        }
        if before.entries.iter().any(|entry| entry.name == additions[index].name) {
            return Err(format!(
                "added name {:?} already existed before append",
                additions[index].name
            ));
        }
    }

    #[derive(Clone, Copy)]
    enum Origin {
        Old(usize),
        New(usize),
    }
    let mut mapping: Vec<Origin> = before
        .entries
        .iter()
        .enumerate()
        .map(|(index, _)| Origin::Old(index))
        .collect();
    for &index in &sorted {
        mapping.insert(usize::from(additions[index].slot), Origin::New(index));
    }
    let expected_entries: Vec<SampleListEntry> = mapping
        .iter()
        .enumerate()
        .map(|(slot, origin)| SampleListEntry {
            slot: slot as u8,
            name: match origin {
                Origin::Old(index) => before.entries[*index].name.clone(),
                Origin::New(index) => additions[*index].name.to_owned(),
            },
        })
        .collect();
    if after.entries != expected_entries {
        return Err(format!(
            "fresh LIST {:?} != expected preserved order plus additions {:?}",
            after.entries, expected_entries
        ));
    }
    if sysex::decode_sample_list(&after.raw_list)
        .map_err(|error| format!("decode fresh raw LIST: {error}"))?
        != after.entries
    {
        return Err("fresh raw LIST decode mismatch".into());
    }

    for (slot, origin) in mapping.iter().enumerate() {
        match origin {
            Origin::Old(old_index) => {
                let name = &before.entries[*old_index].name;
                if after.headers[slot] != before.headers[*old_index] {
                    return Err(format!(
                        "existing header changed for {name:?} at old slot {} new slot {slot}",
                        before.entries[*old_index].slot
                    ));
                }
                if after.pcm[slot] != before.pcm[*old_index] {
                    return Err(format!(
                        "existing PCM changed for {name:?} at old slot {} new slot {slot}",
                        before.entries[*old_index].slot
                    ));
                }
                if after.frames[slot] != before.frames[*old_index]
                    || after.rates[slot] != before.rates[*old_index]
                {
                    return Err(format!(
                        "existing metadata changed for {name:?} at new slot {slot}"
                    ));
                }
            }
            Origin::New(add_index) => {
                let addition = additions[*add_index];
                let frames = (addition.pcm.len() / 2) as u32;
                validate_uploaded_header(
                    addition.name,
                    addition.rate,
                    frames,
                    addition.header,
                )?;
                if addition.header.len() != 192 {
                    return Err(format!(
                        "append result header for {:?} has {} bytes",
                        addition.name,
                        addition.header.len()
                    ));
                }
                if after.headers[slot] != addition.header {
                    return Err(format!(
                        "fresh header for {:?} at actual slot {slot} != append result header",
                        addition.name
                    ));
                }
                if after.pcm[slot] != addition.pcm {
                    return Err(format!(
                        "fresh PCM for {:?} at actual slot {slot} != uploaded PCM",
                        addition.name
                    ));
                }
                if after.entries[slot].slot != addition.slot
                    || after.entries[slot].name != addition.name
                {
                    return Err(format!(
                        "actual slot mismatch for {:?}: reported {} fresh {}",
                        addition.name, addition.slot, after.entries[slot].slot
                    ));
                }
            }
        }
    }
    if after.plist_raw != before.plist_raw || after.programs != before.programs {
        return Err("Program tree changed during append".into());
    }
    Ok(())
}

fn log_progress(label: &str, event: AppendProgress) {
    match event {
        AppendProgress::BeforeWrite { total_frames } => {
            println!("{label} progress before_write total_frames={total_frames}");
        }
        AppendProgress::Writing {
            frames_written,
            total_frames,
            blocks_written,
            total_blocks,
        } => {
            println!(
                "{label} progress writing frames_written={frames_written}/{total_frames} blocks={blocks_written}/{total_blocks}"
            );
        }
        AppendProgress::Verifying { total_frames } => {
            println!("{label} progress verifying total_frames={total_frames}");
        }
    }
}

fn append_mono(port: &mut HardwarePort, pcm: &[u8]) -> Result<AppendDone, String> {
    println!(
        "append_split_sample mono begin name={MONO_NAME:?} rate={MONO_RATE} frames={} bytes={}",
        pcm.len() / 2,
        pcm.len()
    );
    let mut text =
        AkaiTextClient::connect(port).map_err(|error| format!("mono connect: {error}"))?;
    let result = text.append_split_sample(
        MONO_NAME,
        MONO_RATE,
        SplitSamplePcm::Mono(pcm),
        |event| {
            log_progress("mono", event);
            ControlFlow::Continue(())
        },
    );
    drop(text);
    let done = match result {
        Ok(SplitSampleResult::Mono(done)) => done,
        Ok(SplitSampleResult::Stereo { .. }) => {
            return Err("mono append returned Stereo result".into());
        }
        Err(error) => {
            return Err(format!(
                "mono append failed: {error}; ram_may_have_changed={}; cancelled={}; no retry performed",
                error.ram_may_have_changed, error.cancelled
            ));
        }
    };
    validate_uploaded_header(
        MONO_NAME,
        MONO_RATE,
        (pcm.len() / 2) as u32,
        &done.sample.header,
    )?;
    println!(
        "append_split_sample mono ok name={MONO_NAME:?} actual_slot={} write_setup_us={} write_blocks_us={} upload_pcm_us={} readback_pcm_us={}",
        done.sample.slot,
        done.write_setup.as_micros(),
        done.write_blocks.as_micros(),
        done.upload_pcm.as_micros(),
        done.readback_pcm.as_micros()
    );
    Ok(AppendDone {
        slot: done.sample.slot,
        header: done.sample.header,
    })
}

fn append_stereo(
    port: &mut HardwarePort,
    left_pcm: &[u8],
    right_pcm: &[u8],
) -> Result<(AppendDone, AppendDone), String> {
    let left_name = format!("{STEREO_BASE}-L");
    let right_name = format!("{STEREO_BASE}-R");
    println!(
        "append_split_sample independent stereo begin base={STEREO_BASE:?} left={left_name:?} right={right_name:?} rate={STEREO_RATE} frames={} bytes_per_channel={}",
        left_pcm.len() / 2,
        left_pcm.len()
    );
    let mut text =
        AkaiTextClient::connect(port).map_err(|error| format!("stereo connect: {error}"))?;
    let result = text.append_split_sample(
        STEREO_BASE,
        STEREO_RATE,
        SplitSamplePcm::Stereo {
            left: left_pcm,
            right: right_pcm,
        },
        |event| {
            log_progress("stereo", event);
            ControlFlow::Continue(())
        },
    );
    drop(text);
    let (left, right) = match result {
        Ok(SplitSampleResult::Stereo { left, right }) => (left, right),
        Ok(SplitSampleResult::Mono(_)) => {
            return Err("independent stereo append returned Mono result".into());
        }
        Err(error) => {
            return Err(format!(
                "independent stereo append failed: {error}; ram_may_have_changed={}; cancelled={}; no retry performed",
                error.ram_may_have_changed, error.cancelled
            ));
        }
    };
    let frames = (left_pcm.len() / 2) as u32;
    validate_uploaded_header(&left_name, STEREO_RATE, frames, &left.sample.header)?;
    validate_uploaded_header(&right_name, STEREO_RATE, frames, &right.sample.header)?;
    if !SampleHeader::new(&left.sample.header)
        .matches_independent_channel(SampleHeader::new(&right.sample.header))
    {
        return Err("independent stereo append headers do not match as separate mono channels".into());
    }
    println!(
        "append_split_sample independent stereo ok base={STEREO_BASE:?} left={left_name:?} actual_left_slot={} right={right_name:?} actual_right_slot={} tags=none links=none no_SPTR=true no_Zone_edit=true no_Program_edit=true",
        left.sample.slot, right.sample.slot
    );
    Ok((
        AppendDone {
            slot: left.sample.slot,
            header: left.sample.header,
        },
        AppendDone {
            slot: right.sample.slot,
            header: right.sample.header,
        },
    ))
}

fn run() -> Result<(), String> {
    let port_path = required_env("AKAI_HARDWARE_NATIVE_APPEND_PORT")?;
    if !Path::new(&port_path).is_absolute() {
        return Err(format!(
            "AKAI_HARDWARE_NATIVE_APPEND_PORT must be an explicit absolute path, got {port_path:?}"
        ));
    }
    if !std::env::var("AKAI_HARDWARE_NATIVE_APPEND_ALLOW_WRITE")
        .map(|value| value == "1")
        .unwrap_or(false)
    {
        return Err(
            "AKAI_HARDWARE_NATIVE_APPEND_ALLOW_WRITE=1 is required for hardware writes".into(),
        );
    }
    let pair_base = required_env("AKAI_HARDWARE_NATIVE_APPEND_PAIR_BASE")?;
    if pair_base.len() > 10 || pair_base != pair_base.trim() {
        return Err(format!(
            "AKAI_HARDWARE_NATIVE_APPEND_PAIR_BASE must be 1..=10 trimmed characters, got {pair_base:?}"
        ));
    }
    let pair_left = format!("{pair_base}-L");
    let pair_right = format!("{pair_base}-R");
    encode_name(&pair_left).map_err(|error| format!("invalid pair left name: {error}"))?;
    encode_name(&pair_right).map_err(|error| format!("invalid pair right name: {error}"))?;
    encode_name(MONO_NAME).map_err(|error| format!("invalid mono test name: {error}"))?;
    encode_name(&format!("{STEREO_BASE}-L"))
        .map_err(|error| format!("invalid stereo left name: {error}"))?;
    encode_name(&format!("{STEREO_BASE}-R"))
        .map_err(|error| format!("invalid stereo right name: {error}"))?;

    let mut port =
        HardwarePort::open(Path::new(&port_path)).map_err(|error| format!("open port: {error}"))?;
    println!(
        "explicit port={port_path} pair_base={pair_base:?} no_port_discovery=true allow_write=1"
    );

    let initial = capture(&mut port)?;
    let observed_names: Vec<&str> = initial
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    let expected_names = [
        STANDARD_FOUR[0],
        STANDARD_FOUR[1],
        STANDARD_FOUR[2],
        STANDARD_FOUR[3],
        "LIFE LARGE",
        pair_left.as_str(),
        pair_right.as_str(),
        "LIFE SMALL",
    ];
    if observed_names != expected_names {
        return Err(format!(
            "initial LIST {observed_names:?} != expected {expected_names:?}"
        ));
    }
    let stereo_left_name = format!("{STEREO_BASE}-L");
    let stereo_right_name = format!("{STEREO_BASE}-R");
    for name in [MONO_NAME, stereo_left_name.as_str(), stereo_right_name.as_str()] {
        if initial.entries.iter().any(|entry| entry.name == name) {
            return Err(format!(
                "test sample name {name:?} already exists before any write"
            ));
        }
    }
    let initial_context = validate_native_state(&initial, &pair_base)?;
    verify_grouped(&initial, &pair_base, &initial_context)?;
    print_snapshot("initial", &initial, &initial_context);

    let mono_pcm = deterministic_pcm(0x1111_2222_3333_4445, MONO_FRAMES);
    let mono = append_mono(&mut port, &mono_pcm)?;
    let after_mono = capture(&mut port)?;
    verify_transition(
        &initial,
        &after_mono,
        &[Added {
            name: MONO_NAME,
            slot: mono.slot,
            rate: MONO_RATE,
            pcm: &mono_pcm,
            header: &mono.header,
        }],
    )?;
    let mono_context = validate_native_state(&after_mono, &pair_base)?;
    verify_grouped(&after_mono, &pair_base, &mono_context)?;
    print_snapshot("after_mono", &after_mono, &mono_context);

    let stereo_left_pcm = deterministic_pcm(0x2222_3333_4444_5551, STEREO_FRAMES);
    let stereo_right_pcm = deterministic_pcm(0x3333_4444_5555_6661, STEREO_FRAMES);
    let (left, right) = append_stereo(&mut port, &stereo_left_pcm, &stereo_right_pcm)?;
    let after_stereo = capture(&mut port)?;
    verify_transition(
        &after_mono,
        &after_stereo,
        &[
            Added {
                name: &stereo_left_name,
                slot: left.slot,
                rate: STEREO_RATE,
                pcm: &stereo_left_pcm,
                header: &left.header,
            },
            Added {
                name: &stereo_right_name,
                slot: right.slot,
                rate: STEREO_RATE,
                pcm: &stereo_right_pcm,
                header: &right.header,
            },
        ],
    )?;
    let final_context = validate_native_state(&after_stereo, &pair_base)?;
    verify_grouped(&after_stereo, &pair_base, &final_context)?;
    print_snapshot("after_stereo", &after_stereo, &final_context);

    println!(
        "PASS hardware_native_append mono_slot={} stereo_left_slot={} stereo_right_slot={} pair_slots=({},{}) pair_SBADD=0x{:04x}/0x{:04x} pair_SSPAIR_reciprocal=true program={:?} KG0 all_headers_pcm_program_tree_preserved=true grouped_checked=true no_delete=true no_program_zone_write=true no_retry=true",
        mono.slot,
        left.slot,
        right.slot,
        final_context.left_slot,
        final_context.right_slot,
        final_context.left_addr,
        final_context.right_addr,
        final_context.program_name
    );
    Ok(())
}

#[test]
#[ignore = "requires explicit AKAI_HARDWARE_NATIVE_APPEND_PORT, AKAI_HARDWARE_NATIVE_APPEND_ALLOW_WRITE=1 and AKAI_HARDWARE_NATIVE_APPEND_PAIR_BASE; hardware write test"]
fn hardware_native_append_preserves_linked_pair() {
    if let Err(error) = run() {
        panic!(
            "hardware native append failed: {error}; no delete, Program/Zone write, rollback, or retry was attempted; inspect sampler RAM manually"
        );
    }
}
