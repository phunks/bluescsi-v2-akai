#![cfg(all(feature = "macos-transport", target_os = "macos"))]

//! Destructive hardware regression test for `AkaiTextClient::append_split_sample`
//! and verified Sample deletion through `operations::Change::DeleteSamples`.
//!
//! Run only with explicit, exclusive hardware control:
//! ```text
//! AKAI_HARDWARE_PORT=/dev/cu.usbmodemXXXX \
//! AKAI_HARDWARE_ALLOW_DESTRUCTIVE=1 \
//! cargo test --all-features hardware_sample_lifecycle -- --ignored --nocapture
//! ```
//!
//! Safety gates:
//! * The port path is required in `AKAI_HARDWARE_PORT`; no device discovery is used.
//! * `AKAI_HARDWARE_ALLOW_DESTRUCTIVE=1` is mandatory.
//! * The initial sample LIST must be empty, unless
//!   `AKAI_HARDWARE_ALLOW_STANDARD_FOUR=1` explicitly permits exactly
//!   `SINE`, `SQUARE`, `SAWTOOTH`, `PULSE` in that order. No other resident
//!   sample is accepted. The fifth sample is deliberately not permitted.
//! * There must be exactly one resident Program named `TEST PROGRAM`; its raw
//!   header, Program list and all Keygroup headers are saved before writes and
//!   compared byte-for-byte after every operation. No Program/Keygroup/Zone is
//!   ever written.
//! * Existing samples are never deleted or overwritten. Their headers and full
//!   PCM are saved before any write and compared byte-for-byte after every
//!   operation. Tagged (`0x83`) or sample-linked (`SSPAIR`) resident headers,
//!   unknown names, and unresolved Program Zone references abort before writes.
//! * No stereo tags, SSPAIR links, Zones, or Programs are edited by this test.
//!   The `append_split_sample` stereo input is explicitly only the independent
//!   two-channel stage (`NAME-L` and `NAME-R` as separate mono Samples).
//! * Any failure stops immediately. There is no automatic retry, recovery,
//!   rollback, or cleanup. Created test samples are intentionally left in RAM.
//!   Inspect the sampler manually after any error.
//! * `AKAI_HARDWARE_LOG` may name the new log file; otherwise a unique log is
//!   created in the system temporary directory and its path is printed.

use bluescsi_akai_client::{
    decode_hex,
    macos_transport::RawPort,
    metadata::{self, Exchange},
    operations::{self, Change, ProgramTree},
    probe_timed_pcm, read_timed_pcm_window,
    sysex::{self, decode_header, decode_name, decode_names, decode_sample_list, encode_name},
    AkaiTextClient, AppendProgress, Capability, SampleHeader, SampleListEntry, SampleMemory,
    SplitSamplePcm, SplitSampleResult, TIMED_PCM_WINDOW_FRAMES,
};
use std::{
    cell::RefCell,
    fmt::Write as _,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    ops::ControlFlow,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const STANDARD_FOUR: [&str; 4] = ["SINE", "SQUARE", "SAWTOOTH", "PULSE"];
const EXPECTED_PROGRAM: &str = "TEST PROGRAM";

const MONO_NAME: &str = "LIFE MONO";
const LARGE_NAME: &str = "LIFE LARGE";
const SMALL_NAME: &str = "LIFE SMALL";
const STEREO_BASE: &str = "LIFE ST";
const STEREO_LEFT: &str = "LIFE ST-L";
const STEREO_RIGHT: &str = "LIFE ST-R";
const ALL_TEST_NAMES: [&str; 5] = [
    MONO_NAME,
    LARGE_NAME,
    SMALL_NAME,
    STEREO_LEFT,
    STEREO_RIGHT,
];

const MONO_RATE: u16 = 22_050;
const STEREO_RATE: u16 = 44_100;
const LARGE_RATE: u16 = 22_050;
const SMALL_RATE: u16 = 11_025;
const MONO_FRAMES: usize = 257;
const STEREO_FRAMES: usize = 389;
const LARGE_FRAMES: usize = 10_001;
const SMALL_FRAMES: usize = 37;
const READD_STEREO_FRAMES: usize = 333;

const MAX_CDC_LINE: usize = 3 + 2 * 4096;
const IO_TIMEOUT: Duration = Duration::from_secs(35);

#[derive(Clone)]
struct Logger {
    file: Rc<RefCell<File>>,
}

impl Logger {
    fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        Ok(Self {
            file: Rc::new(RefCell::new(file)),
        })
    }

    fn line(&self, message: impl AsRef<str>) {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let mut file = self.file.borrow_mut();
        let _ = writeln!(file, "[{millis}] {}", message.as_ref());
        let _ = file.flush();
    }

    fn event(&self, message: impl AsRef<str>) {
        self.line(format!("EVENT {}", message.as_ref()));
    }

    fn wire(&self, direction: &str, bytes: &[u8]) {
        if bytes.len() <= 1 {
            return;
        }
        let preview_len = bytes.len().min(48);
        let mut preview = String::with_capacity(preview_len * 2 + 3);
        for byte in &bytes[..preview_len] {
            let _ = write!(&mut preview, "{byte:02x}");
        }
        if bytes.len() > preview_len {
            preview.push_str("...");
        }
        self.line(format!(
            "WIRE {direction} len={} preview={preview}",
            bytes.len()
        ));
    }
}

struct HardwarePort {
    raw: RawPort,
    logger: Logger,
    read_timeout: Duration,
    write_timeout: Duration,
}

impl HardwarePort {
    fn open(path: &Path, logger: Logger) -> io::Result<Self> {
        Ok(Self {
            raw: RawPort::open(path)?,
            logger,
            read_timeout: IO_TIMEOUT,
            write_timeout: IO_TIMEOUT,
        })
    }

    fn exchange_line(&mut self, command: &str) -> io::Result<Vec<u8>> {
        self.logger.event(format!("cdc request: {command}"));
        let mut line = Vec::with_capacity(command.len() + 1);
        line.extend_from_slice(command.as_bytes());
        line.push(b'\n');
        self.write_all(&line)?;
        self.flush()?;
        let reply = read_cdc_line(self)?;
        let preview_len = reply.len().min(96);
        let mut preview = String::new();
        for byte in &reply[..preview_len] {
            let _ = write!(&mut preview, "{byte:02x}");
        }
        if reply.len() > preview_len {
            preview.push_str("...");
        }
        self.logger.event(format!(
            "cdc reply: cmd={command} len={} hex={preview}",
            reply.len()
        ));
        Ok(reply)
    }

    fn exchange_decoded(&mut self, command: &str) -> io::Result<Vec<u8>> {
        let line = self.exchange_line(command)?;
        decode_hex(&line)
            .map_err(|error| io::Error::new(error.kind(), format!("{command}: {error}")))
    }

    fn require_capability(&mut self, capability: Capability) -> io::Result<()> {
        self.logger
            .event(format!("capability probe: {}", capability.probe()));
        let reply = self.exchange_line(capability.probe())?;
        if reply != capability.reply() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "{} requires {}; got {}",
                    capability.probe(),
                    capability.name(),
                    String::from_utf8_lossy(&reply)
                ),
            ));
        }
        self.logger
            .event(format!("capability ok: {}", capability.name()));
        Ok(())
    }
}

impl Read for HardwarePort {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        let fd = self.raw.file().as_raw_fd();
        loop {
            wait_fd(fd, libc::POLLIN, self.read_timeout)?;
            // SAFETY: fd is a live descriptor owned by RawPort and dst is valid for len bytes.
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
            let count = count as usize;
            self.logger.wire("RX", &dst[..count]);
            return Ok(count);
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
            wait_fd(fd, libc::POLLOUT, self.write_timeout)?;
            // SAFETY: fd is a live descriptor owned by RawPort and src is valid for len bytes.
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
            let count = count as usize;
            self.logger.wire("TX", &src[..count]);
            return Ok(count);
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
        // SAFETY: pollfd points to one initialized descriptor for the duration of the call.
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

fn read_cdc_line(port: &mut HardwarePort) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    for _ in 0..=MAX_CDC_LINE {
        let mut byte = [0u8; 1];
        port.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            return Ok(line);
        }
        line.push(byte[0]);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "AKAI CDC reply line too long",
    ))
}

fn fail<T>(logger: &Logger, message: impl Into<String>) -> Result<T, String> {
    let message = message.into();
    logger.event(format!("ABORT {message}"));
    Err(message)
}

fn io_step<T>(logger: &Logger, context: &str, result: io::Result<T>) -> Result<T, String> {
    result.map_err(|error| {
        let message = format!("{context}: {error}");
        logger.event(format!("ERROR {message}"));
        message
    })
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

fn expected_list_frame(names: &[String]) -> io::Result<Vec<u8>> {
    if names.len() > 256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sample list exceeds 256 entries",
        ));
    }
    let count = names.len() as u16;
    let mut frame = vec![0xf0, 0x47, 0x00, 0x05, 0x48];
    frame.push((count & 0x7f) as u8);
    frame.push((count >> 7) as u8);
    for name in names {
        frame.extend_from_slice(&encode_name(name)?);
    }
    frame.push(0xf7);
    Ok(frame)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FixtureKind {
    Seed,
    TestMono,
    StereoLeft,
    StereoRight,
}

#[derive(Clone, Debug)]
struct Fixture {
    name: String,
    rate: u16,
    header: Vec<u8>,
    pcm: Vec<u8>,
    kind: FixtureKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProgramSnapshot {
    list_raw: Vec<u8>,
    names: Vec<String>,
    tree: ProgramTree,
}

#[derive(Debug)]
struct DeleteOutcome {
    indices: Vec<usize>,
    removed_bytes: usize,
    pre_memory: SampleMemory,
}

fn validate_seed_header(name: &str, header: &[u8]) -> Result<(), String> {
    if header.len() != 192 {
        return Err(format!(
            "resident sample {name:?} has {}-byte header, expected 192-byte XL header",
            header.len()
        ));
    }
    let parsed = SampleHeader::new(header);
    let decoded = decode_name(&header[3..15]).map_err(|error| error.to_string())?;
    if decoded != name {
        return Err(format!(
            "resident sample header name {decoded:?} does not match LIST name {name:?}"
        ));
    }
    if header[0] == 0x83 || parsed.is_stereo_tagged() {
        return Err(format!(
            "resident sample {name:?} is stereo-tagged (0x{:02x}); refusing to write",
            header[0]
        ));
    }
    if header[0] != 3 || !parsed.is_xl() || !parsed.is_standalone_mono() {
        return Err(format!(
            "resident sample {name:?} is not a recognized standalone mono XL header"
        ));
    }
    if parsed.sspair().is_some() || !matches!(header[136..138], [0, 0] | [255, 255]) {
        return Err(format!(
            "resident sample {name:?} has a set/unresolved-style SSPAIR field {:02x}{:02x}; refusing to write",
            header[136], header[137]
        ));
    }
    Ok(())
}

fn validate_independent_header(name: &str, header: &[u8]) -> Result<(), String> {
    if header.len() != 192 {
        return Err(format!(
            "test sample {name:?} has {}-byte header, expected 192-byte XL header",
            header.len()
        ));
    }
    let parsed = SampleHeader::new(header);
    let decoded = decode_name(&header[3..15]).map_err(|error| error.to_string())?;
    if decoded != name {
        return Err(format!(
            "test sample header name {decoded:?} does not match expected name {name:?}"
        ));
    }
    if header[0] == 0x83 || parsed.is_stereo_tagged() {
        return Err(format!(
            "test sample {name:?} unexpectedly became stereo-tagged (0x{:02x})",
            header[0]
        ));
    }
    if header[0] != 3 || !parsed.is_xl() || !parsed.is_standalone_mono() {
        return Err(format!(
            "test sample {name:?} is not an independent standalone mono XL header"
        ));
    }
    if parsed.sspair().is_some() || !matches!(header[136..138], [0, 0] | [255, 255]) {
        return Err(format!(
            "test sample {name:?} unexpectedly has SSPAIR {:02x}{:02x}; stopping at independent 2-channel stage",
            header[136], header[137]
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
    validate_independent_header(name, header)?;
    let parsed = SampleHeader::new(header);
    if parsed.frames() != Some(frames) {
        return Err(format!(
            "test sample {name:?} frame count {:?} != {frames}",
            parsed.frames()
        ));
    }
    if parsed.playback_range() != Some(0..frames) {
        return Err(format!(
            "test sample {name:?} playback range {:?} != 0..{frames}",
            parsed.playback_range()
        ));
    }
    if header[138..140] != rate.to_le_bytes() {
        return Err(format!(
            "test sample {name:?} header rate bytes {:02x}{:02x} != {rate}",
            header[138], header[139]
        ));
    }
    Ok(())
}

fn read_memory(port: &mut HardwarePort) -> io::Result<SampleMemory> {
    let reply = port.exchange_decoded("STAT")?;
    sysex::sample_memory(&reply)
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

fn read_program_snapshot(port: &mut HardwarePort) -> io::Result<ProgramSnapshot> {
    let list_raw = port.exchange_decoded("PLIST")?;
    let names = decode_names(&list_raw, 0x03, "program")?;
    if names.iter().any(String::is_empty) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "blank Program name in PLIST",
        ));
    }
    let mut tree = Vec::with_capacity(names.len());
    for (index, name) in names.iter().enumerate() {
        let program_reply = port.exchange_decoded(&format!("PDAT {index:02x}"))?;
        let selector = [(index & 15) as u8, (index >> 4) as u8];
        let program = decode_header(&program_reply, 0x07, &selector, 192)?;
        if program.len() != 192 || program[0] != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected Program header at index {index}"),
            ));
        }
        if decode_name(&program[3..15])? != *name {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Program header name mismatch at index {index}"),
            ));
        }
        let count = usize::from(program[42]);
        if count > 128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Program {index} reports {count} Keygroups"),
            ));
        }
        let mut groups = Vec::with_capacity(count);
        for group in 0..count {
            let group_reply = port.exchange_decoded(&format!("KDAT {index:02x}{group:02x}"))?;
            let selector = [(index & 15) as u8, (index >> 4) as u8, group as u8];
            let raw = decode_header(&group_reply, 0x09, &selector, 192)?;
            if raw.len() != 192 || raw[0] != 2 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected Keygroup header at {index}/{group}"),
                ));
            }
            groups.push(raw);
        }
        tree.push((program, groups));
    }
    Ok(ProgramSnapshot {
        list_raw,
        names,
        tree,
    })
}

fn find_zone_references(
    snapshot: &ProgramSnapshot,
    wanted: &str,
) -> Result<Vec<(usize, usize, usize, String)>, String> {
    let wanted_encoded = encode_name(wanted).map_err(|error| error.to_string())?;
    let mut found = Vec::new();
    for (program_index, (_, groups)) in snapshot.tree.iter().enumerate() {
        for (group_index, group) in groups.iter().enumerate() {
            if group.len() != 192 {
                return Err(format!(
                    "Keygroup {program_index}/{group_index} is not 192 bytes"
                ));
            }
            for (zone_index, at) in (34..130).step_by(24).enumerate() {
                if group.get(at..at + 12) == Some(&wanted_encoded[..]) {
                    found.push((program_index, group_index, zone_index, wanted.to_owned()));
                }
            }
        }
    }
    Ok(found)
}

fn all_zone_reference_names(
    snapshot: &ProgramSnapshot,
) -> Result<Vec<(usize, usize, usize, String)>, String> {
    let mut names = Vec::new();
    for (program_index, (_, groups)) in snapshot.tree.iter().enumerate() {
        for (group_index, group) in groups.iter().enumerate() {
            if group.len() != 192 {
                return Err(format!(
                    "Keygroup {program_index}/{group_index} is not 192 bytes"
                ));
            }
            for (zone_index, at) in (34..130).step_by(24).enumerate() {
                let name = decode_name(&group[at..at + 12]).map_err(|error| {
                    format!(
                        "unreadable Zone name at Program {program_index}, Keygroup {group_index}, Zone {}: {error}",
                        zone_index + 1
                    )
                })?;
                if !name.is_empty() {
                    names.push((program_index, group_index, zone_index, name));
                }
            }
        }
    }
    Ok(names)
}

fn check_program_references(
    logger: &Logger,
    snapshot: &ProgramSnapshot,
    present_names: &[String],
    operation: &str,
) -> Result<(), String> {
    let references = all_zone_reference_names(snapshot)
        .map_err(|message| format!("{operation}: {message}"))?;
    for (program, group, zone, name) in &references {
        if ALL_TEST_NAMES.contains(&name.as_str()) {
            return fail(
                logger,
                format!(
                    "{operation}: test Sample {name:?} is referenced by Program {program} Keygroup {group} Zone {}; refusing to continue",
                    zone + 1
                ),
            );
        }
        if !present_names.iter().any(|present| present == name) {
            return fail(
                logger,
                format!(
                    "{operation}: unresolved Program reference {name:?} at Program {program} Keygroup {group} Zone {}",
                    zone + 1
                ),
            );
        }
    }
    logger.event(format!(
        "{operation}: Program Zone references resolved ({}) and contain no test names",
        references.len()
    ));
    Ok(())
}

fn read_initial_samples(
    port: &mut HardwarePort,
    logger: &Logger,
    allow_standard_four: bool,
) -> Result<Vec<Fixture>, String> {
    let raw_list = io_step(logger, "initial LIST", port.exchange_decoded("LIST"))?;
    let entries: Vec<SampleListEntry> = io_step(
        logger,
        "initial LIST decode",
        decode_sample_list(&raw_list),
    )?;
    let names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
    let expected_raw = io_step(
        logger,
        "initial LIST canonical frame",
        expected_list_frame(&names),
    )?;
    if raw_list != expected_raw {
        return fail(
            logger,
            format!(
                "initial LIST raw frame was not canonical: got {}",
                hex_bytes(&raw_list)
            ),
        );
    }
    logger.event(format!(
        "initial raw LIST: {}",
        hex_bytes(&raw_list)
    ));
    logger.event(format!("initial LIST names={names:?}"));

    let mode = if names.is_empty() {
        "empty"
    } else if allow_standard_four && names == STANDARD_FOUR {
        "standard-four-opt-in"
    } else if names == STANDARD_FOUR {
        return fail(
            logger,
            "initial LIST has standard waveforms but AKAI_HARDWARE_ALLOW_STANDARD_FOUR=1 was not set; aborting before any write",
        );
    } else {
        return fail(
            logger,
            format!(
                "unsafe initial sample LIST {names:?}; only an empty LIST or, with AKAI_HARDWARE_ALLOW_STANDARD_FOUR=1, exactly {STANDARD_FOUR:?} is permitted"
            ),
        );
    };
    logger.event(format!("initial sample safety mode={mode}"));

    for (index, entry) in entries.iter().enumerate() {
        if entry.slot != index as u8 {
            return fail(
                logger,
                format!("LIST slot {} does not match index {index}", entry.slot),
            );
        }
        if entry.name.contains('?') {
            return fail(
                logger,
                format!("unsupported '?' character in initial sample name at slot {index}"),
            );
        }
        if entries[..index]
            .iter()
            .any(|earlier| earlier.name == entry.name)
        {
            return fail(
                logger,
                format!("duplicate initial sample name {:?}", entry.name),
            );
        }
        if ALL_TEST_NAMES.contains(&entry.name.as_str()) {
            return fail(
                logger,
                format!(
                    "test fixture name {:?} already exists before the test; refusing to touch it",
                    entry.name
                ),
            );
        }
    }

    let mut fixtures = Vec::with_capacity(entries.len());
    for entry in &entries {
        let slot = entry.slot;
        let reply = io_step(
            logger,
            &format!("initial SDAT {slot}"),
            port.exchange_decoded(&format!("SDAT {slot:04x}")),
        )?;
        let info = io_step(logger, "initial SDAT decode", sysex::sample_info(&reply, slot))?
            .ok_or_else(|| {
                let message = format!("initial LIST slot {slot} has no header");
                logger.event(format!("ABORT {message}"));
                message
            })?;
        if info.name != entry.name {
            return fail(
                logger,
                format!(
                    "initial SDAT slot {slot} name {:?} != LIST name {:?}",
                    info.name, entry.name
                ),
            );
        }
        let rate = info.sample_rate.ok_or_else(|| {
            let message = format!("initial sample {:?} has no XL sample rate", entry.name);
            logger.event(format!("ABORT {message}"));
            message
        })?;
        if rate == 0 {
            return fail(
                logger,
                format!("initial sample {:?} reports rate 0", entry.name),
            );
        }
        let frames = info.frames;
        let header = info.into_header();
        validate_seed_header(&entry.name, &header).map_err(|message| {
            logger.event(format!("ABORT {message}"));
            message
        })?;
        logger.event(format!(
            "protect existing sample slot={slot} name={:?} rate={rate} frames={frames} header={} tag=0x{:02x} sspair=none",
            entry.name,
            hex_bytes(&header),
            header[0]
        ));
        let pcm = io_step(
            logger,
            &format!("initial PCM {:?} slot {slot}", entry.name),
            read_full_pcm(port, slot, frames),
        )?;
        if pcm.len() != frames as usize * 2 {
            return fail(
                logger,
                format!(
                    "initial PCM {:?} length {} != frames {frames}",
                    entry.name,
                    pcm.len()
                ),
            );
        }
        logger.event(format!(
            "protect existing PCM slot={slot} name={:?} bytes={} fnv1a64={:016x}",
            entry.name,
            pcm.len(),
            fnv1a64(&pcm)
        ));
        fixtures.push(Fixture {
            name: entry.name.clone(),
            rate,
            header,
            pcm,
            kind: FixtureKind::Seed,
        });
    }
    Ok(fixtures)
}

fn verify_state(
    port: &mut HardwarePort,
    logger: &Logger,
    operation: &str,
    expected: &[Fixture],
    baseline_programs: &ProgramSnapshot,
) -> Result<SampleMemory, String> {
    logger.event(format!("verify begin operation={operation}"));
    io_step(logger, "probe_timed_pcm", probe_timed_pcm(port))?;
    logger.event(format!(
        "capability ok: {} (probe_timed_pcm)",
        Capability::TimedStream.name()
    ));

    let raw_list = io_step(
        logger,
        &format!("{operation}: LIST"),
        port.exchange_decoded("LIST"),
    )?;
    let expected_names: Vec<String> = expected.iter().map(|item| item.name.clone()).collect();
    let expected_frame = io_step(
        logger,
        &format!("{operation}: canonical LIST"),
        expected_list_frame(&expected_names),
    )?;
    if raw_list != expected_frame {
        return fail(
            logger,
            format!(
                "{operation}: raw LIST mismatch: expected {} got {}",
                hex_bytes(&expected_frame),
                hex_bytes(&raw_list)
            ),
        );
    }
    let entries = io_step(
        logger,
        &format!("{operation}: LIST decode"),
        decode_sample_list(&raw_list),
    )?;
    if entries.len() != expected.len() {
        return fail(
            logger,
            format!(
                "{operation}: LIST entry count {} != expected {}",
                entries.len(),
                expected.len()
            ),
        );
    }
    for (index, (entry, item)) in entries.iter().zip(expected).enumerate() {
        if entry.slot != index as u8 || entry.name != item.name {
            return fail(
                logger,
                format!(
                    "{operation}: LIST slot {index} expected {:?} got slot {} {:?}",
                    item.name, entry.slot, entry.name
                ),
            );
        }
    }
    logger.event(format!(
        "raw LIST operation={operation} hex={} slots={:?}",
        hex_bytes(&raw_list),
        entries
            .iter()
            .map(|entry| format!("{}:{}", entry.slot, entry.name))
            .collect::<Vec<_>>()
    ));

    for (index, item) in expected.iter().enumerate() {
        let slot = index as u8;
        let reply = io_step(
            logger,
            &format!("{operation}: SDAT {slot}"),
            port.exchange_decoded(&format!("SDAT {slot:04x}")),
        )?;
        let info = io_step(
            logger,
            &format!("{operation}: SDAT decode {slot}"),
            sysex::sample_info(&reply, slot),
        )?
        .ok_or_else(|| {
            let message = format!("{operation}: sample slot {slot} header is missing");
            logger.event(format!("ABORT {message}"));
            message
        })?;
        if info.name != item.name {
            return fail(
                logger,
                format!(
                    "{operation}: header slot {slot} name {:?} != {:?}",
                    info.name, item.name
                ),
            );
        }
        if info.frames != (item.pcm.len() / 2) as u32 {
            return fail(
                logger,
                format!(
                    "{operation}: header slot {slot} frames {} != PCM frames {}",
                    info.frames,
                    item.pcm.len() / 2
                ),
            );
        }
        if info.sample_rate != Some(item.rate) {
            return fail(
                logger,
                format!(
                    "{operation}: header slot {slot} rate {:?} != {}",
                    info.sample_rate, item.rate
                ),
            );
        }
        let header = info.into_header();
        if header != item.header {
            return fail(
                logger,
                format!(
                    "{operation}: header mismatch at slot {slot} {:?}: expected {} got {}",
                    item.name,
                    hex_bytes(&item.header),
                    hex_bytes(&header)
                ),
            );
        }
        match item.kind {
            FixtureKind::Seed => validate_seed_header(&item.name, &header),
            FixtureKind::TestMono | FixtureKind::StereoLeft | FixtureKind::StereoRight => {
                validate_independent_header(&item.name, &header)
            }
        }
        .map_err(|message| {
            let message = format!("{operation}: {message}");
            logger.event(format!("ABORT {message}"));
            message
        })?;
        logger.event(format!(
            "header operation={operation} slot={slot} name={:?} kind={:?} rate={} frames={} hex={}",
            item.name,
            item.kind,
            item.rate,
            item.pcm.len() / 2,
            hex_bytes(&header)
        ));
    }

    if expected.len() <= 256 {
        let vacant = u8::try_from(expected.len()).map_err(|error| error.to_string())?;
        let reply = io_step(
            logger,
            &format!("{operation}: vacant SDAT {vacant}"),
            port.exchange_decoded(&format!("SDAT {vacant:04x}")),
        )?;
        if reply != sysex::NO_HEADER {
            return fail(
                logger,
                format!(
                    "{operation}: expected exact no-header at vacant slot {vacant}, got {}",
                    hex_bytes(&reply)
                ),
            );
        }
        logger.event(format!(
            "vacant operation={operation} slot={vacant} no_header=true"
        ));
    }

    let stereo_left = expected
        .iter()
        .find(|item| item.kind == FixtureKind::StereoLeft);
    let stereo_right = expected
        .iter()
        .find(|item| item.kind == FixtureKind::StereoRight);
    match (stereo_left, stereo_right) {
        (None, None) => {}
        (Some(left), Some(right)) => {
            if !SampleHeader::new(&left.header)
                .matches_independent_channel(SampleHeader::new(&right.header))
            {
                return fail(
                    logger,
                    format!(
                        "{operation}: independent stereo-stage headers {:?} and {:?} do not match as separate mono channels",
                        left.name, right.name
                    ),
                );
            }
            logger.event(format!(
                "stage=independent-2ch operation={operation} left={:?} slot={} right={:?} slot={} tags=none links=none zones_unchanged=true (no SPTR/tag/Zone operations performed)",
                left.name,
                expected.iter().position(|item| item.name == left.name).unwrap_or(0),
                right.name,
                expected.iter().position(|item| item.name == right.name).unwrap_or(0),
            ));
        }
        _ => {
            return fail(
                logger,
                format!(
                    "{operation}: stereo-stage independent pair is incomplete; both {STEREO_LEFT:?} and {STEREO_RIGHT:?} must exist together"
                ),
            );
        }
    }

    for (index, item) in expected.iter().enumerate() {
        let slot = index as u8;
        let frames = (item.pcm.len() / 2) as u32;
        let pcm = io_step(
            logger,
            &format!("{operation}: PCM read slot {slot} {:?}", item.name),
            read_full_pcm(port, slot, frames),
        )?;
        if pcm != item.pcm {
            let first = pcm
                .iter()
                .zip(&item.pcm)
                .position(|(actual, wanted)| actual != wanted)
                .unwrap_or(pcm.len().min(item.pcm.len()));
            return fail(
                logger,
                format!(
                    "{operation}: PCM mismatch at slot {slot} {:?}, first differing byte {} (got len {}, expected len {})",
                    item.name,
                    first,
                    pcm.len(),
                    item.pcm.len()
                ),
            );
        }
        logger.event(format!(
            "pcm operation={operation} slot={slot} name={:?} bytes={} fnv1a64={:016x} match=true",
            item.name,
            pcm.len(),
            fnv1a64(&pcm)
        ));
    }

    let programs = io_step(
        logger,
        &format!("{operation}: Program snapshot"),
        read_program_snapshot(port),
    )?;
    if programs != *baseline_programs {
        return fail(
            logger,
            format!(
                "{operation}: resident Program/PLIST/Keygroup data changed; expected names {:?}, got {:?}",
                baseline_programs.names, programs.names
            ),
        );
    }
    logger.event(format!(
        "programs operation={operation} names={:?} count={} plist_hex={} unchanged=true",
        programs.names,
        programs.names.len(),
        hex_bytes(&programs.list_raw)
    ));
    check_program_references(logger, &programs, &expected_names, operation)?;

    let memory = io_step(logger, &format!("{operation}: STAT"), read_memory(port))?;
    logger.event(format!(
        "memory operation={operation} free_bytes={} free_blocks={}",
        memory.free_bytes, memory.free_blocks
    ));
    logger.event(format!("verify pass operation={operation}"));
    Ok(memory)
}

fn check_append_memory(
    logger: &Logger,
    operation: &str,
    before: SampleMemory,
    after: SampleMemory,
    minimum_bytes: usize,
) -> Result<u32, String> {
    let minimum_bytes = u32::try_from(minimum_bytes)
        .map_err(|_| "PCM byte count exceeds u32 range".to_owned())?;
    if before.free_bytes <= after.free_bytes {
        return fail(
            logger,
            format!(
                "{operation}: sample RAM free bytes did not decrease: before={} after={}",
                before.free_bytes, after.free_bytes
            ),
        );
    }
    let released = before.free_bytes - after.free_bytes;
    if released < minimum_bytes {
        return fail(
            logger,
            format!(
                "{operation}: sample RAM free decrease {released} is below PCM size {minimum_bytes}"
            ),
        );
    }
    if after.free_blocks > before.free_blocks {
        return fail(
            logger,
            format!(
                "{operation}: free header blocks increased on append: before={} after={}",
                before.free_blocks, after.free_blocks
            ),
        );
    }
    logger.event(format!(
        "ram check operation={operation} kind=append before_free_bytes={} after_free_bytes={} decrease={released} minimum_pcm_bytes={minimum_bytes} blocks={}->{}",
        before.free_bytes, after.free_bytes, before.free_blocks, after.free_blocks
    ));
    Ok(released)
}

fn check_delete_memory(
    logger: &Logger,
    operation: &str,
    before: SampleMemory,
    after: SampleMemory,
    minimum_bytes: usize,
) -> Result<(), String> {
    let minimum_bytes = u32::try_from(minimum_bytes)
        .map_err(|_| "PCM byte count exceeds u32 range".to_owned())?;
    if after.free_bytes <= before.free_bytes {
        return fail(
            logger,
            format!(
                "{operation}: sample RAM free bytes did not increase: before={} after={}",
                before.free_bytes, after.free_bytes
            ),
        );
    }
    let freed = after.free_bytes - before.free_bytes;
    if freed < minimum_bytes {
        return fail(
            logger,
            format!(
                "{operation}: sample RAM free increase {freed} is below deleted PCM size {minimum_bytes}"
            ),
        );
    }
    if after.free_blocks < before.free_blocks {
        return fail(
            logger,
            format!(
                "{operation}: free header blocks decreased on delete: before={} after={}",
                before.free_blocks, after.free_blocks
            ),
        );
    }
    logger.event(format!(
        "ram check operation={operation} kind=delete before_free_bytes={} after_free_bytes={} increase={freed} minimum_pcm_bytes={minimum_bytes} blocks={}->{}",
        before.free_bytes, after.free_bytes, before.free_blocks, after.free_blocks
    ));
    Ok(())
}

fn insert_fixture(
    expected: &mut Vec<Fixture>,
    slot: usize,
    fixture: Fixture,
) -> Result<(), String> {
    if slot > expected.len() {
        return Err(format!(
            "reported append slot {slot} is outside LIST of length {}",
            expected.len()
        ));
    }
    if expected.iter().any(|item| item.name == fixture.name) {
        return Err(format!("duplicate fixture name {:?}", fixture.name));
    }
    expected.insert(slot, fixture);
    Ok(())
}

fn insert_stereo_pair(
    expected: &mut Vec<Fixture>,
    left_slot: usize,
    left: Fixture,
    right_slot: usize,
    right: Fixture,
) -> Result<(), String> {
    let final_len = expected.len() + 2;
    if left_slot >= final_len || right_slot >= final_len || left_slot == right_slot {
        return Err(format!(
            "invalid reported stereo slots {left_slot} and {right_slot} for LIST of length {final_len}"
        ));
    }
    if expected
        .iter()
        .any(|item| item.name == left.name || item.name == right.name)
    {
        return Err(format!(
            "duplicate stereo-stage fixture names {:?}/{:?}",
            left.name, right.name
        ));
    }
    let old = std::mem::take(expected);
    let mut old_iter = old.into_iter();
    let mut result: Vec<Option<Fixture>> = (0..final_len).map(|_| None).collect();
    result[left_slot] = Some(left);
    result[right_slot] = Some(right);
    for slot in &mut result {
        if slot.is_none() {
            *slot = Some(old_iter.next().ok_or_else(|| {
                "stereo insertion lost or invented an existing sample".to_owned()
            })?);
        }
    }
    if old_iter.next().is_some() {
        return Err("stereo insertion did not consume all previous samples".to_owned());
    }
    *expected = result.into_iter().map(Option::unwrap).collect();
    Ok(())
}

fn append_mono(
    port: &mut HardwarePort,
    logger: &Logger,
    name: &str,
    rate: u16,
    pcm: &[u8],
    expected: &mut Vec<Fixture>,
    kind: FixtureKind,
) -> Result<(), String> {
    logger.event(format!(
        "append_split_sample mono begin name={name:?} rate={rate} frames={} bytes={}",
        pcm.len() / 2,
        pcm.len()
    ));
    let progress_logger = logger.clone();
    let mut text = io_step(
        logger,
        "AkaiTextClient::connect for mono append",
        AkaiTextClient::connect(port),
    )?;
    let result = text.append_split_sample(
        name,
        rate,
        SplitSamplePcm::Mono(pcm),
        |event| {
            log_progress(&progress_logger, name, event);
            ControlFlow::Continue(())
        },
    );
    drop(text);
    let done = match result {
        Ok(SplitSampleResult::Mono(done)) => done,
        Ok(SplitSampleResult::Stereo { .. }) => {
            return fail(
                logger,
                format!("append_split_sample mono {name:?} returned stereo result"),
            );
        }
        Err(error) => {
            let message = format!(
                "append_split_sample mono {name:?} failed: {error}; ram_may_have_changed={}; cancelled={}; no automatic retry, recovery, rollback, or cleanup attempted",
                error.ram_may_have_changed, error.cancelled
            );
            return fail(logger, message);
        }
    };
    let frames = (pcm.len() / 2) as u32;
    validate_uploaded_header(name, rate, frames, &done.sample.header).map_err(|message| {
        let message = format!("append_split_sample mono {name:?} header check failed: {message}");
        logger.event(format!("ABORT {message}"));
        message
    })?;
    logger.event(format!(
        "append_split_sample mono ok name={name:?} actual_slot={} rate={rate} frames={frames} write_setup_us={} write_blocks_us={} upload_pcm_us={} readback_pcm_us={} header={}",
        done.sample.slot,
        done.write_setup.as_micros(),
        done.write_blocks.as_micros(),
        done.upload_pcm.as_micros(),
        done.readback_pcm.as_micros(),
        hex_bytes(&done.sample.header)
    ));
    let fixture = Fixture {
        name: name.to_owned(),
        rate,
        header: done.sample.header,
        pcm: pcm.to_vec(),
        kind,
    };
    insert_fixture(expected, usize::from(done.sample.slot), fixture).map_err(|message| {
        logger.event(format!("ABORT {message}"));
        message
    })?;
    Ok(())
}

fn append_stereo(
    port: &mut HardwarePort,
    logger: &Logger,
    base: &str,
    rate: u16,
    left_pcm: &[u8],
    right_pcm: &[u8],
    expected: &mut Vec<Fixture>,
) -> Result<(), String> {
    let left_name = format!("{base}-L");
    let right_name = format!("{base}-R");
    if base.len() > 10 || left_pcm.len() != right_pcm.len() {
        return fail(
            logger,
            format!(
                "invalid stereo-stage source base={base:?} left_bytes={} right_bytes={}",
                left_pcm.len(),
                right_pcm.len()
            ),
        );
    }
    logger.event(format!(
        "append_split_sample independent-2ch stage begin base={base:?} left={left_name:?} right={right_name:?} rate={rate} frames={} bytes_per_channel={}",
        left_pcm.len() / 2,
        left_pcm.len()
    ));
    let progress_logger = logger.clone();
    let mut text = io_step(
        logger,
        "AkaiTextClient::connect for stereo-stage append",
        AkaiTextClient::connect(port),
    )?;
    let result = text.append_split_sample(
        base,
        rate,
        SplitSamplePcm::Stereo {
            left: left_pcm,
            right: right_pcm,
        },
        |event| {
            log_progress(&progress_logger, base, event);
            ControlFlow::Continue(())
        },
    );
    drop(text);
    let (left_result, right_result) = match result {
        Ok(SplitSampleResult::Stereo { left, right }) => (left, right),
        Ok(SplitSampleResult::Mono(_)) => {
            return fail(
                logger,
                format!("append_split_sample stereo-stage {base:?} returned mono result"),
            );
        }
        Err(error) => {
            let message = format!(
                "append_split_sample independent-2ch {base:?} failed: {error}; ram_may_have_changed={}; cancelled={}; no automatic retry, recovery, rollback, or cleanup attempted",
                error.ram_may_have_changed, error.cancelled
            );
            return fail(logger, message);
        }
    };
    let frames = (left_pcm.len() / 2) as u32;
    validate_uploaded_header(&left_name, rate, frames, &left_result.sample.header).map_err(
        |message| {
            let message = format!(
                "append_split_sample independent-2ch {base:?} left header check failed: {message}"
            );
            logger.event(format!("ABORT {message}"));
            message
        },
    )?;
    validate_uploaded_header(&right_name, rate, frames, &right_result.sample.header).map_err(
        |message| {
            let message = format!(
                "append_split_sample independent-2ch {base:?} right header check failed: {message}"
            );
            logger.event(format!("ABORT {message}"));
            message
        },
    )?;
    if !SampleHeader::new(&left_result.sample.header)
        .matches_independent_channel(SampleHeader::new(&right_result.sample.header))
    {
        return fail(
            logger,
            format!(
                "independent-2ch {base:?} headers do not match as separate mono channels (left slot {}, right slot {})",
                left_result.sample.slot, right_result.sample.slot
            ),
        );
    }
    logger.event(format!(
        "append_split_sample independent-2ch stage ok base={base:?} left_name={left_name:?} left_slot={} right_name={right_name:?} right_slot={} rate={rate} frames={frames} left_write_setup_us={} left_write_blocks_us={} left_upload_pcm_us={} left_readback_pcm_us={} right_write_setup_us={} right_write_blocks_us={} right_upload_pcm_us={} right_readback_pcm_us={} header_left={} header_right={} stage=independent-2ch tags=none links=none no_SPTR=true no_Zone_edit=true no_Program_edit=true",
        left_result.sample.slot,
        right_result.sample.slot,
        left_result.write_setup.as_micros(),
        left_result.write_blocks.as_micros(),
        left_result.upload_pcm.as_micros(),
        left_result.readback_pcm.as_micros(),
        right_result.write_setup.as_micros(),
        right_result.write_blocks.as_micros(),
        right_result.upload_pcm.as_micros(),
        right_result.readback_pcm.as_micros(),
        hex_bytes(&left_result.sample.header),
        hex_bytes(&right_result.sample.header),
    ));

    let left_fixture = Fixture {
        name: left_name,
        rate,
        header: left_result.sample.header,
        pcm: left_pcm.to_vec(),
        kind: FixtureKind::StereoLeft,
    };
    let right_fixture = Fixture {
        name: right_name,
        rate,
        header: right_result.sample.header,
        pcm: right_pcm.to_vec(),
        kind: FixtureKind::StereoRight,
    };
    insert_stereo_pair(
        expected,
        usize::from(left_result.sample.slot),
        left_fixture,
        usize::from(right_result.sample.slot),
        right_fixture,
    )
    .map_err(|message| {
        logger.event(format!("ABORT {message}"));
        message
    })?;
    Ok(())
}

fn log_progress(logger: &Logger, name: &str, event: AppendProgress) {
    match event {
        AppendProgress::BeforeWrite { total_frames } => {
            logger.event(format!(
                "progress name={name:?} phase=before_write total_frames={total_frames}"
            ));
        }
        AppendProgress::Writing {
            frames_written,
            total_frames,
            blocks_written,
            total_blocks,
        } => {
            logger.event(format!(
                "progress name={name:?} phase=writing frames={frames_written}/{total_frames} blocks={blocks_written}/{total_blocks}"
            ));
        }
        AppendProgress::Verifying { total_frames } => {
            logger.event(format!(
                "progress name={name:?} phase=verifying total_frames={total_frames}"
            ));
        }
    }
}

fn delete_via_change(
    port: &mut HardwarePort,
    logger: &Logger,
    target_names: &[String],
    expected: &mut Vec<Fixture>,
    baseline_programs: &ProgramSnapshot,
) -> Result<DeleteOutcome, String> {
    logger.event(format!(
        "delete begin targets={target_names:?} method=operations::Change::DeleteSamples"
    ));

    let mut removed_bytes = 0usize;
    for target in target_names {
        let matches: Vec<&Fixture> = expected
            .iter()
            .filter(|item| item.name == *target)
            .collect();
        if matches.len() != 1 {
            return fail(
                logger,
                format!(
                    "deletion target {target:?} appears {} times in expected LIST; refusing",
                    matches.len()
                ),
            );
        }
        let fixture = matches[0];
        if fixture.kind == FixtureKind::Seed {
            return fail(
                logger,
                format!("refusing to delete protected existing sample {target:?}"),
            );
        }
        if !ALL_TEST_NAMES.contains(&target.as_str()) {
            return fail(
                logger,
                format!("refusing to delete non-test name {target:?}"),
            );
        }
        validate_independent_header(&fixture.name, &fixture.header).map_err(|message| {
            let message = format!("pre-delete {target:?} header check failed: {message}");
            logger.event(format!("ABORT {message}"));
            message
        })?;
        let references =
            find_zone_references(baseline_programs, target).map_err(|message| {
                let message = format!("pre-delete reference scan {target:?}: {message}");
                logger.event(format!("ABORT {message}"));
                message
            })?;
        if !references.is_empty() {
            return fail(
                logger,
                format!(
                    "pre-delete {target:?} has Program Zone references {references:?}; refusing deletion"
                ),
            );
        }
        removed_bytes = removed_bytes
            .checked_add(fixture.pcm.len())
            .ok_or_else(|| "removed PCM byte count overflow".to_owned())?;
        logger.event(format!(
            "pre-delete check target={target:?} test_name=true references=none tag=0x{:02x} sspair=none non_linked=true",
            fixture.header[0]
        ));
    }

    let pre_memory = verify_state(
        port,
        logger,
        &format!("pre_delete[{}]", target_names.join(",")),
        expected,
        baseline_programs,
    )?;

    io_step(
        logger,
        "capability check before deletion",
        port.require_capability(Capability::SampleDelete),
    )?;

    let indices = {
        let mut exchange_impl = |command: &str| {
            port.exchange_decoded(command).map_err(|error| error.to_string())
        };
        let exchange: &mut Exchange<'_> = &mut exchange_impl;

        let names = operations::sample_list(exchange).map_err(|error| {
            let message = format!("delete preflight LIST: {error}");
            logger.event(format!("ABORT {message}"));
            message
        })?;
        let headers = operations::sample_headers(exchange, &names).map_err(|error| {
            let message = format!("delete preflight headers: {error}");
            logger.event(format!("ABORT {message}"));
            message
        })?;
        let programs = metadata::program_names(exchange).map_err(|error| {
            let message = format!("delete preflight PLIST: {error}");
            logger.event(format!("ABORT {message}"));
            message
        })?;
        let tree = operations::program_tree(exchange, &programs).map_err(|error| {
            let message = format!("delete preflight Program tree: {error}");
            logger.event(format!("ABORT {message}"));
            message
        })?;
        let stat_reply = exchange("STAT").map_err(|error| {
            let message = format!("delete preflight STAT: {error}");
            logger.event(format!("ABORT {message}"));
            message
        })?;
        let memory = sysex::sample_memory(&stat_reply).map_err(|error| {
            let message = format!("delete preflight STAT decode: {error}");
            logger.event(format!("ABORT {message}"));
            message
        })?;

        let expected_names: Vec<String> =
            expected.iter().map(|item| item.name.clone()).collect();
        let expected_headers: Vec<Vec<u8>> =
            expected.iter().map(|item| item.header.clone()).collect();
        if names != expected_names {
            return fail(
                logger,
                format!(
                    "delete preflight LIST changed: expected {expected_names:?}, got {names:?}"
                ),
            );
        }
        if headers != expected_headers {
            return fail(
                logger,
                "delete preflight headers differ from the last verified snapshot",
            );
        }
        if programs != baseline_programs.names || tree != baseline_programs.tree {
            return fail(
                logger,
                "delete preflight Program list/tree changed from the protected baseline",
            );
        }
        if memory != pre_memory {
            return fail(
                logger,
                format!(
                    "delete preflight STAT memory changed: verified={:?}, fresh={:?}",
                    pre_memory, memory
                ),
            );
        }

        let mut indices = Vec::with_capacity(target_names.len());
        for target in target_names {
            let positions: Vec<usize> = names
                .iter()
                .enumerate()
                .filter_map(|(index, name)| (name == target).then_some(index))
                .collect();
            match positions.as_slice() {
                [index] => indices.push(*index),
                _ => {
                    return fail(
                        logger,
                        format!(
                            "delete preflight target {target:?} has LIST positions {positions:?}"
                        ),
                    );
                }
            }
        }
        indices.sort_unstable_by(|left, right| right.cmp(left));
        if indices.windows(2).any(|window| window[0] <= window[1]) {
            return fail(
                logger,
                format!("delete indices are not strictly descending: {indices:?}"),
            );
        }
        logger.event(format!(
            "Change::DeleteSamples preflight free_bytes={} indices_descending={:?} order={:?}",
            memory.free_bytes,
            indices,
            indices
                .iter()
                .map(|&index| format!("{}:{}", index, names[index]))
                .collect::<Vec<_>>()
        ));
        logger.event(format!(
            "pre-delete capability verified: {}={}",
            Capability::SampleDelete.probe(),
            Capability::SampleDelete.name()
        ));

        let change = Change::DeleteSamples {
            names,
            headers,
            programs,
            tree,
            free: memory.free_bytes,
            indices: indices.clone(),
        };
        match change.execute(exchange) {
            Ok(()) => logger.event(format!(
                "Change::DeleteSamples ok indices_descending={indices:?}"
            )),
            Err(error) => {
                let message = format!(
                    "Change::DeleteSamples failed for {target_names:?} indices {indices:?}: {error}; no automatic retry, recovery, rollback, or cleanup attempted"
                );
                return fail(logger, message);
            }
        }
        indices
    };

    for &index in &indices {
        expected.remove(index);
    }
    Ok(DeleteOutcome {
        indices,
        removed_bytes,
        pre_memory,
    })
}

fn initial_capabilities(port: &mut HardwarePort, logger: &Logger) -> Result<(), String> {
    for capability in [
        Capability::List,
        Capability::Info,
        Capability::Program,
        Capability::Scp1Write,
        Capability::SampleDelete,
    ] {
        io_step(
            logger,
            &format!("capability {}", capability.probe()),
            port.require_capability(capability),
        )?;
    }
    io_step(logger, "probe_timed_pcm", probe_timed_pcm(port))?;
    logger.event(format!(
        "capability ok: {} (probe_timed_pcm)",
        Capability::TimedStream.name()
    ));
    Ok(())
}

fn run_inner(
    port_path: &Path,
    allow_standard_four: bool,
    logger: &Logger,
) -> Result<(), String> {
    let mut port = io_step(
        logger,
        &format!("open explicit port {}", port_path.display()),
        HardwarePort::open(port_path, logger.clone()),
    )?;
    logger.event(format!(
        "port opened path={} explicitly via AKAI_HARDWARE_PORT; no port discovery performed",
        port_path.display()
    ));

    initial_capabilities(&mut port, logger)?;

    let mut expected = read_initial_samples(&mut port, logger, allow_standard_four)?;
    let baseline_programs = io_step(
        logger,
        "initial Program snapshot",
        read_program_snapshot(&mut port),
    )?;
    if baseline_programs.names != [EXPECTED_PROGRAM.to_owned()] {
        return fail(
            logger,
            format!(
                "expected exactly one Program named {EXPECTED_PROGRAM:?}; got {:?}; refusing to write",
                baseline_programs.names
            ),
        );
    }
    logger.event(format!(
        "protected Program baseline names={:?} plist_hex={}",
        baseline_programs.names,
        hex_bytes(&baseline_programs.list_raw)
    ));
    let present_names: Vec<String> = expected.iter().map(|item| item.name.clone()).collect();
    check_program_references(logger, &baseline_programs, &present_names, "initial")?;

    let mut last_memory = verify_state(
        &mut port,
        logger,
        "initial",
        &expected,
        &baseline_programs,
    )?;

    let mono_pcm = deterministic_pcm(0x1111_2222_3333_4445, MONO_FRAMES);
    let stereo_left_1 = deterministic_pcm(0x2222_3333_4444_5551, STEREO_FRAMES);
    let stereo_right_1 = deterministic_pcm(0x3333_4444_5555_6661, STEREO_FRAMES);
    let large_pcm = deterministic_pcm(0x4444_5555_6666_7771, LARGE_FRAMES);
    let small_pcm = deterministic_pcm(0x5555_6666_7777_8881, SMALL_FRAMES);
    let stereo_left_2 = deterministic_pcm(0x6666_7777_8888_9991, READD_STEREO_FRAMES);
    let stereo_right_2 = deterministic_pcm(0x7777_8888_9999_aaa1, READD_STEREO_FRAMES);

    logger.event(format!(
        "fixtures mono={:?} rate={} frames={} fnv={:016x}; stereo={:?} rate={} frames={} left_fnv={:016x} right_fnv={:016x}; large={:?} rate={} frames={} fnv={:016x}; small={:?} rate={} frames={} fnv={:016x}; readd_stereo rate={} frames={} left_fnv={:016x} right_fnv={:016x}",
        MONO_NAME,
        MONO_RATE,
        MONO_FRAMES,
        fnv1a64(&mono_pcm),
        STEREO_BASE,
        STEREO_RATE,
        STEREO_FRAMES,
        fnv1a64(&stereo_left_1),
        fnv1a64(&stereo_right_1),
        LARGE_NAME,
        LARGE_RATE,
        LARGE_FRAMES,
        fnv1a64(&large_pcm),
        SMALL_NAME,
        SMALL_RATE,
        SMALL_FRAMES,
        fnv1a64(&small_pcm),
        STEREO_RATE,
        READD_STEREO_FRAMES,
        fnv1a64(&stereo_left_2),
        fnv1a64(&stereo_right_2)
    ));

    // 1. Mixed initial append: one deterministic mono and one independent stereo-stage pair.
    let before = last_memory;
    append_mono(
        &mut port,
        logger,
        MONO_NAME,
        MONO_RATE,
        &mono_pcm,
        &mut expected,
        FixtureKind::TestMono,
    )?;
    let after = verify_state(
        &mut port,
        logger,
        "after_append_mono",
        &expected,
        &baseline_programs,
    )?;
    check_append_memory(
        logger,
        "append initial mono",
        before,
        after,
        mono_pcm.len(),
    )?;
    last_memory = after;

    let before = last_memory;
    append_stereo(
        &mut port,
        logger,
        STEREO_BASE,
        STEREO_RATE,
        &stereo_left_1,
        &stereo_right_1,
        &mut expected,
    )?;
    let after = verify_state(
        &mut port,
        logger,
        "after_append_independent_stereo_stage",
        &expected,
        &baseline_programs,
    )?;
    check_append_memory(
        logger,
        "append independent stereo-stage pair",
        before,
        after,
        stereo_left_1.len() + stereo_right_1.len(),
    )?;
    last_memory = after;

    // 2. Delete the mono fixture in the middle of the scenario, then re-add a
    // large and a small mono fixture with deterministic PCM.
    let before = last_memory;
    let mono_outcome = delete_via_change(
        &mut port,
        logger,
        &[MONO_NAME.to_owned()],
        &mut expected,
        &baseline_programs,
    )?;
    if mono_outcome.pre_memory != before {
        return fail(
            logger,
            format!(
                "mono deletion fresh preflight memory {:?} != previous verified memory {:?}",
                mono_outcome.pre_memory, before
            ),
        );
    }
    let after = verify_state(
        &mut port,
        logger,
        "after_delete_mono",
        &expected,
        &baseline_programs,
    )?;
    check_delete_memory(
        logger,
        "delete mono",
        before,
        after,
        mono_outcome.removed_bytes,
    )?;
    last_memory = after;

    let before = last_memory;
    append_mono(
        &mut port,
        logger,
        LARGE_NAME,
        LARGE_RATE,
        &large_pcm,
        &mut expected,
        FixtureKind::TestMono,
    )?;
    let after = verify_state(
        &mut port,
        logger,
        "after_readd_large_mono",
        &expected,
        &baseline_programs,
    )?;
    let large_ram_decrease = check_append_memory(
        logger,
        "re-add large mono",
        before,
        after,
        large_pcm.len(),
    )?;
    last_memory = after;

    let before = last_memory;
    append_mono(
        &mut port,
        logger,
        SMALL_NAME,
        SMALL_RATE,
        &small_pcm,
        &mut expected,
        FixtureKind::TestMono,
    )?;
    let after = verify_state(
        &mut port,
        logger,
        "after_readd_small_mono",
        &expected,
        &baseline_programs,
    )?;
    let small_ram_decrease = check_append_memory(
        logger,
        "re-add small mono",
        before,
        after,
        small_pcm.len(),
    )?;
    if large_ram_decrease <= small_ram_decrease {
        return fail(
            logger,
            format!(
                "large mono RAM decrease {large_ram_decrease} was not larger than small mono decrease {small_ram_decrease}"
            ),
        );
    }
    logger.event(format!(
        "size check large_mono_ram_decrease={large_ram_decrease} small_mono_ram_decrease={small_ram_decrease} large_frames={LARGE_FRAMES} small_frames={SMALL_FRAMES}"
    ));
    last_memory = after;

    // 3. Delete the independent left/right pair in strictly descending actual
    // slot order, then re-add the independent stereo-stage pair.
    let before = last_memory;
    let stereo_outcome = delete_via_change(
        &mut port,
        logger,
        &[STEREO_LEFT.to_owned(), STEREO_RIGHT.to_owned()],
        &mut expected,
        &baseline_programs,
    )?;
    if stereo_outcome.pre_memory != before {
        return fail(
            logger,
            format!(
                "independent stereo deletion fresh preflight memory {:?} != previous verified memory {:?}",
                stereo_outcome.pre_memory, before
            ),
        );
    }
    if stereo_outcome.indices.len() != 2
        || stereo_outcome
            .indices
            .windows(2)
            .any(|window| window[0] <= window[1])
    {
        return fail(
            logger,
            format!(
                "independent stereo-stage deletion was not strictly descending: {:?}",
                stereo_outcome.indices
            ),
        );
    }
    let after = verify_state(
        &mut port,
        logger,
        "after_delete_independent_stereo_stage_descending",
        &expected,
        &baseline_programs,
    )?;
    check_delete_memory(
        logger,
        "delete independent left/right descending",
        before,
        after,
        stereo_outcome.removed_bytes,
    )?;
    logger.event(format!(
        "verified deleted independent-2ch names absent: left={STEREO_LEFT:?} right={STEREO_RIGHT:?} actual_deletion_indices_descending={:?}",
        stereo_outcome.indices
    ));
    last_memory = after;

    let before = last_memory;
    append_stereo(
        &mut port,
        logger,
        STEREO_BASE,
        STEREO_RATE,
        &stereo_left_2,
        &stereo_right_2,
        &mut expected,
    )?;
    let after = verify_state(
        &mut port,
        logger,
        "after_readd_independent_stereo_stage",
        &expected,
        &baseline_programs,
    )?;
    check_append_memory(
        logger,
        "re-add independent stereo-stage pair",
        before,
        after,
        stereo_left_2.len() + stereo_right_2.len(),
    )?;
    last_memory = after;

    logger.event(format!(
        "final stage=independent-2ch names={STEREO_LEFT:?}/{STEREO_RIGHT:?} tags=none sspair=none no_SPTR=true no_Zone_edit=true no_Program_edit=true; all test samples intentionally retained in RAM free_bytes={} free_blocks={}; no cleanup performed",
        last_memory.free_bytes, last_memory.free_blocks
    ));
    Ok(())
}

fn run() -> Result<(), String> {
    let port = std::env::var("AKAI_HARDWARE_PORT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            panic!(
                "AKAI_HARDWARE_PORT must explicitly name the serial device; no port discovery is performed"
            )
        });
    let allow_destructive = std::env::var("AKAI_HARDWARE_ALLOW_DESTRUCTIVE")
        .map(|value| value == "1")
        .unwrap_or(false);
    if !allow_destructive {
        panic!("AKAI_HARDWARE_ALLOW_DESTRUCTIVE=1 is required for this destructive hardware test");
    }
    let allow_standard_four = std::env::var("AKAI_HARDWARE_ALLOW_STANDARD_FOUR")
        .map(|value| value == "1")
        .unwrap_or(false);

    let log_path = match std::env::var("AKAI_HARDWARE_LOG") {
        Ok(value) if !value.trim().is_empty() => PathBuf::from(value),
        _ => {
            let millis = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or(0);
            std::env::temp_dir().join(format!(
                "bluescsi-akai-hardware-sample-lifecycle-{}-{millis}.log",
                std::process::id()
            ))
        }
    };
    let logger = Logger::open(&log_path).unwrap_or_else(|error| {
        panic!(
            "cannot create hardware test log {}: {error}",
            log_path.display()
        )
    });
    eprintln!(
        "hardware sample lifecycle log: {}",
        log_path.display()
    );
    logger.event(format!(
        "start port={port} allow_destructive=true allow_standard_four={allow_standard_four} log={}",
        log_path.display()
    ));
    let result = run_inner(Path::new(&port), allow_standard_four, &logger);
    match result {
        Ok(()) => {
            logger.event(
                "PASS hardware sample lifecycle; no automatic retry/recovery/cleanup was needed or performed",
            );
            Ok(())
        }
        Err(error) => {
            logger.event(format!(
                "FAIL {error}; no automatic retry, recovery, rollback, or cleanup was attempted; inspect sampler RAM and LIST manually"
            ));
            Err(error)
        }
    }
}

#[test]
#[ignore = "requires explicit AKAI_HARDWARE_PORT and AKAI_HARDWARE_ALLOW_DESTRUCTIVE=1; destructive hardware test"]
fn hardware_sample_lifecycle_append_delete_readd() {
    if let Err(error) = run() {
        panic!("hardware sample lifecycle failed: {error}");
    }
}

const XL_RATE: u16 = 44_100;
const XL_FRAMES: usize = 389;
const XL_A_BASE: &str = "XL A";
const XL_B_BASE: &str = "XL B";
const XL_C_BASE: &str = "XL C";
const XL_D_BASE: &str = "XL D";
const XL_E_BASE: &str = "XL E";

fn xl_padded_base(base: &str) -> Result<String, String> {
    if base.is_empty() || base.len() > 10 || !base.is_ascii() || base != base.trim() {
        return Err(format!(
            "XL base name {base:?} must be 1-10 ASCII characters without outer spaces"
        ));
    }
    Ok(format!("{base:<10}"))
}

fn xl_channel_names(base: &str) -> Result<(String, String), String> {
    let padded = xl_padded_base(base)?;
    Ok((format!("{padded}-L"), format!("{padded}-R")))
}

fn validate_xl_common_header(
    name: &str,
    rate: u16,
    frames: u32,
    header: &[u8],
) -> Result<(), String> {
    if header.len() != 192 {
        return Err(format!(
            "XL sample {name:?} has {}-byte header, expected 192-byte XL header",
            header.len()
        ));
    }
    let parsed = SampleHeader::new(header);
    let decoded = decode_name(&header[3..15]).map_err(|error| error.to_string())?;
    if decoded != name {
        return Err(format!(
            "XL sample header name {decoded:?} does not match expected name {name:?}"
        ));
    }
    if !parsed.is_xl() {
        return Err(format!(
            "XL sample {name:?} is not a recognized XL header (tag=0x{:02x}, marker=0x{:02x})",
            header[0], header[15]
        ));
    }
    if parsed.frames() != Some(frames) {
        return Err(format!(
            "XL sample {name:?} frame count {:?} != {frames}",
            parsed.frames()
        ));
    }
    if parsed.playback_range() != Some(0..frames) {
        return Err(format!(
            "XL sample {name:?} playback range {:?} != 0..{frames}",
            parsed.playback_range()
        ));
    }
    if header[138..140] != rate.to_le_bytes() {
        return Err(format!(
            "XL sample {name:?} header rate bytes {:02x}{:02x} != {rate}",
            header[138], header[139]
        ));
    }
    Ok(())
}

fn validate_xl_mono_header(
    name: &str,
    rate: u16,
    frames: u32,
    header: &[u8],
) -> Result<(), String> {
    validate_xl_common_header(name, rate, frames, header)?;
    let parsed = SampleHeader::new(header);
    if parsed.sspair().is_some() {
        return Err(format!(
            "XL mono sample {name:?} unexpectedly has SSPAIR 0x{:02x}{:02x}",
            header[136], header[137]
        ));
    }
    Ok(())
}

fn validate_xl_stereo_header(
    name: &str,
    rate: u16,
    frames: u32,
    header: &[u8],
) -> Result<(), String> {
    validate_xl_common_header(name, rate, frames, header)?;
    let parsed = SampleHeader::new(header);
    let raw = u16::from_le_bytes([header[136], header[137]]);
    if raw == 0xfffe || parsed.sspair().is_none() {
        return Err(format!(
            "XL stereo channel {name:?} has missing or unresolved SSPAIR 0x{raw:04x}"
        ));
    }
    Ok(())
}

fn append_xl_mono(
    port: &mut HardwarePort,
    logger: &Logger,
    base: &str,
    rate: u16,
    pcm: &[u8],
    expected: &mut Vec<Fixture>,
) -> Result<(), String> {
    let _ = xl_padded_base(base)?;
    let expected_name = base.to_owned();
    logger.event(format!(
        "append_xl_sample mono begin base={base:?} name={expected_name:?} rate={rate} frames={} bytes={}",
        pcm.len() / 2,
        pcm.len()
    ));
    let progress_logger = logger.clone();
    let mut text = io_step(
        logger,
        "AkaiTextClient::connect for XL mono append",
        AkaiTextClient::connect(port),
    )?;
    let result = text.append_xl_sample(
        base,
        rate,
        SplitSamplePcm::Mono(pcm),
        |event| {
            log_progress(&progress_logger, base, event);
            ControlFlow::Continue(())
        },
    );
    drop(text);
    let done = match result {
        Ok(SplitSampleResult::Mono(done)) => done,
        Ok(SplitSampleResult::Stereo { .. }) => {
            return fail(
                logger,
                format!("append_xl_sample mono {base:?} returned stereo result"),
            );
        }
        Err(error) => {
            let message = format!(
                "append_xl_sample mono {base:?} failed: {error}; ram_may_have_changed={}; cancelled={}; no automatic retry, recovery, rollback, or cleanup attempted",
                error.ram_may_have_changed, error.cancelled
            );
            return fail(logger, message);
        }
    };
    let frames = (pcm.len() / 2) as u32;
    validate_xl_mono_header(&expected_name, rate, frames, &done.sample.header).map_err(
        |message| {
            let message = format!("append_xl_sample mono {base:?} header check failed: {message}");
            logger.event(format!("ABORT {message}"));
            message
        },
    )?;
    let slot = usize::from(done.sample.slot);
    let sspair_raw = u16::from_le_bytes([done.sample.header[136], done.sample.header[137]]);
    logger.event(format!(
        "append_xl_sample mono ok base={base:?} name={expected_name:?} actual_slot={slot} rate={rate} frames={frames} tag=0x{:02x} sspair_raw=0x{sspair_raw:04x} write_setup_us={} write_blocks_us={} upload_pcm_us={} readback_pcm_us={} header={}",
        done.sample.header[0],
        done.write_setup.as_micros(),
        done.write_blocks.as_micros(),
        done.upload_pcm.as_micros(),
        done.readback_pcm.as_micros(),
        hex_bytes(&done.sample.header)
    ));
    let previous_len = expected.len();
    let fixture = Fixture {
        name: expected_name,
        rate,
        header: done.sample.header,
        pcm: pcm.to_vec(),
        kind: FixtureKind::TestMono,
    };
    insert_fixture(expected, slot, fixture).map_err(|message| {
        logger.event(format!("ABORT {message}"));
        message
    })?;
    logger.event(format!(
        "append_xl_sample mono inserted base={base:?} actual_slot={slot} previous_len={previous_len} at_tail={}",
        slot == previous_len
    ));
    Ok(())
}

fn append_xl_stereo(
    port: &mut HardwarePort,
    logger: &Logger,
    base: &str,
    rate: u16,
    left_pcm: &[u8],
    right_pcm: &[u8],
    expected: &mut Vec<Fixture>,
) -> Result<(), String> {
    let (left_name, right_name) = xl_channel_names(base)?;
    if left_pcm.len() != right_pcm.len() {
        return fail(
            logger,
            format!(
                "invalid XL stereo source base={base:?} left_bytes={} right_bytes={}",
                left_pcm.len(),
                right_pcm.len()
            ),
        );
    }
    logger.event(format!(
        "append_xl_sample stereo begin base={base:?} left={left_name:?} right={right_name:?} rate={rate} frames={} bytes_per_channel={}",
        left_pcm.len() / 2,
        left_pcm.len()
    ));
    let progress_logger = logger.clone();
    let mut text = io_step(
        logger,
        "AkaiTextClient::connect for XL stereo append",
        AkaiTextClient::connect(port),
    )?;
    let result = text.append_xl_sample(
        base,
        rate,
        SplitSamplePcm::Stereo {
            left: left_pcm,
            right: right_pcm,
        },
        |event| {
            log_progress(&progress_logger, base, event);
            ControlFlow::Continue(())
        },
    );
    drop(text);
    let (left_result, right_result) = match result {
        Ok(SplitSampleResult::Stereo { left, right }) => (left, right),
        Ok(SplitSampleResult::Mono(_)) => {
            return fail(
                logger,
                format!("append_xl_sample stereo {base:?} returned mono result"),
            );
        }
        Err(error) => {
            let message = format!(
                "append_xl_sample stereo {base:?} failed: {error}; ram_may_have_changed={}; cancelled={}; no automatic retry, recovery, rollback, or cleanup attempted",
                error.ram_may_have_changed, error.cancelled
            );
            return fail(logger, message);
        }
    };
    let frames = (left_pcm.len() / 2) as u32;
    validate_xl_stereo_header(&left_name, rate, frames, &left_result.sample.header).map_err(
        |message| {
            let message =
                format!("append_xl_sample stereo {base:?} left header check failed: {message}");
            logger.event(format!("ABORT {message}"));
            message
        },
    )?;
    validate_xl_stereo_header(&right_name, rate, frames, &right_result.sample.header).map_err(
        |message| {
            let message =
                format!("append_xl_sample stereo {base:?} right header check failed: {message}");
            logger.event(format!("ABORT {message}"));
            message
        },
    )?;
    let left_sspair = u16::from_le_bytes([
        left_result.sample.header[136],
        left_result.sample.header[137],
    ]);
    let right_sspair = u16::from_le_bytes([
        right_result.sample.header[136],
        right_result.sample.header[137],
    ]);
    logger.event(format!(
        "append_xl_sample stereo ok base={base:?} left_name={left_name:?} left_slot={} right_name={right_name:?} right_slot={} rate={rate} frames={frames} left_tag=0x{:02x} left_sspair_raw=0x{left_sspair:04x} right_tag=0x{:02x} right_sspair_raw=0x{right_sspair:04x} left_write_setup_us={} left_write_blocks_us={} left_upload_pcm_us={} left_readback_pcm_us={} right_write_setup_us={} right_write_blocks_us={} right_upload_pcm_us={} right_readback_pcm_us={} header_left={} header_right={}",
        left_result.sample.slot,
        right_result.sample.slot,
        left_result.sample.header[0],
        right_result.sample.header[0],
        left_result.write_setup.as_micros(),
        left_result.write_blocks.as_micros(),
        left_result.upload_pcm.as_micros(),
        left_result.readback_pcm.as_micros(),
        right_result.write_setup.as_micros(),
        right_result.write_blocks.as_micros(),
        right_result.upload_pcm.as_micros(),
        right_result.readback_pcm.as_micros(),
        hex_bytes(&left_result.sample.header),
        hex_bytes(&right_result.sample.header),
    ));
    let previous_len = expected.len();
    let left_slot = usize::from(left_result.sample.slot);
    let right_slot = usize::from(right_result.sample.slot);
    let left_fixture = Fixture {
        name: left_name,
        rate,
        header: left_result.sample.header,
        pcm: left_pcm.to_vec(),
        kind: FixtureKind::StereoLeft,
    };
    let right_fixture = Fixture {
        name: right_name,
        rate,
        header: right_result.sample.header,
        pcm: right_pcm.to_vec(),
        kind: FixtureKind::StereoRight,
    };
    insert_stereo_pair(
        expected,
        left_slot,
        left_fixture,
        right_slot,
        right_fixture,
    )
    .map_err(|message| {
        logger.event(format!("ABORT {message}"));
        message
    })?;
    logger.event(format!(
        "append_xl_sample stereo inserted base={base:?} left_slot={left_slot} right_slot={right_slot} previous_len={previous_len} at_tail={}",
        left_slot == previous_len && right_slot == previous_len + 1
    ));
    Ok(())
}

fn delete_xl_fixture(
    port: &mut HardwarePort,
    logger: &Logger,
    base: &str,
    expected: &mut Vec<Fixture>,
    baseline_programs: &ProgramSnapshot,
) -> Result<(), String> {
    let (left_name, right_name) = xl_channel_names(base)?;
    let mono_matches = expected.iter().filter(|item| item.name == base).count();
    let left_matches = expected
        .iter()
        .filter(|item| item.name == left_name)
        .count();
    let right_matches = expected
        .iter()
        .filter(|item| item.name == right_name)
        .count();
    let targets: Vec<String> = if mono_matches == 1 && left_matches == 0 && right_matches == 0 {
        vec![base.to_owned()]
    } else if mono_matches == 0 && left_matches == 1 && right_matches == 1 {
        vec![left_name, right_name]
    } else {
        return fail(
            logger,
            format!(
                "XL delete base {base:?} is ambiguous or incomplete: mono={mono_matches} left={left_matches} right={right_matches}"
            ),
        );
    };
    for target in &targets {
        let fixture = expected
            .iter()
            .find(|item| item.name == *target)
            .ok_or_else(|| format!("XL delete target {target:?} missing"))?;
        if fixture.kind == FixtureKind::Seed {
            return fail(
                logger,
                format!("refusing to delete protected existing sample {target:?}"),
            );
        }
        let references = find_zone_references(baseline_programs, target).map_err(|message| {
            let message = format!("XL pre-delete reference scan {target:?}: {message}");
            logger.event(format!("ABORT {message}"));
            message
        })?;
        if !references.is_empty() {
            return fail(
                logger,
                format!(
                    "XL pre-delete {target:?} has Program Zone references {references:?}; refusing deletion"
                ),
            );
        }
        let frames = (fixture.pcm.len() / 2) as u32;
        match fixture.kind {
            FixtureKind::TestMono => {
                validate_xl_mono_header(&fixture.name, fixture.rate, frames, &fixture.header)
            }
            FixtureKind::StereoLeft | FixtureKind::StereoRight => validate_xl_stereo_header(
                &fixture.name,
                fixture.rate,
                frames,
                &fixture.header,
            ),
            FixtureKind::Seed => Err("refusing to delete seed".to_owned()),
        }
        .map_err(|message| {
            let message = format!("XL pre-delete {target:?} header check failed: {message}");
            logger.event(format!("ABORT {message}"));
            message
        })?;
        logger.event(format!(
            "pre-delete XL check target={target:?} base={base:?} references=none tag=0x{:02x} sspair_raw=0x{:04x}",
            fixture.header[0],
            u16::from_le_bytes([fixture.header[136], fixture.header[137]])
        ));
    }
    logger.event(format!(
        "delete_xl_sample begin base={base:?} targets={targets:?}"
    ));
    let mut text = io_step(
        logger,
        "AkaiTextClient::connect for XL delete",
        AkaiTextClient::connect(port),
    )?;
    let result = text.delete_xl_sample(base);
    drop(text);
    if let Err(error) = result {
        let message = format!(
            "delete_xl_sample {base:?} failed: {error}; no automatic retry, recovery, rollback, or cleanup attempted"
        );
        return fail(logger, message);
    }
    let previous_len = expected.len();
    for target in &targets {
        let before = expected.len();
        expected.retain(|item| item.name != *target);
        if expected.len() + 1 != before {
            return fail(
                logger,
                format!(
                    "delete_xl_sample {base:?} expected one remaining target {target:?}, removed {}",
                    before - expected.len()
                ),
            );
        }
    }
    logger.event(format!(
        "delete_xl_sample ok base={base:?} targets={targets:?} previous_len={previous_len} remaining_len={}",
        expected.len()
    ));
    Ok(())
}

fn verify_xl_state(
    port: &mut HardwarePort,
    logger: &Logger,
    operation: &str,
    expected: &[Fixture],
    baseline_programs: &ProgramSnapshot,
) -> Result<(), String> {
    logger.event(format!("XL verify begin operation={operation}"));
    io_step(logger, "probe_timed_pcm", probe_timed_pcm(port))?;
    logger.event(format!(
        "capability ok: {} (probe_timed_pcm)",
        Capability::TimedStream.name()
    ));

    let raw_list = io_step(
        logger,
        &format!("{operation}: LIST"),
        port.exchange_decoded("LIST"),
    )?;
    let expected_names: Vec<String> = expected.iter().map(|item| item.name.clone()).collect();
    let expected_frame = io_step(
        logger,
        &format!("{operation}: canonical LIST"),
        expected_list_frame(&expected_names),
    )?;
    if raw_list != expected_frame {
        return fail(
            logger,
            format!(
                "{operation}: raw LIST mismatch: expected {} got {}",
                hex_bytes(&expected_frame),
                hex_bytes(&raw_list)
            ),
        );
    }
    let entries = io_step(
        logger,
        &format!("{operation}: LIST decode"),
        decode_sample_list(&raw_list),
    )?;
    if entries.len() != expected.len() {
        return fail(
            logger,
            format!(
                "{operation}: LIST entry count {} != expected {}",
                entries.len(),
                expected.len()
            ),
        );
    }
    for (index, (entry, item)) in entries.iter().zip(expected).enumerate() {
        if entry.slot != index as u8 || entry.name != item.name {
            return fail(
                logger,
                format!(
                    "{operation}: LIST slot {index} expected {:?} got slot {} {:?}",
                    item.name, entry.slot, entry.name
                ),
            );
        }
    }
    logger.event(format!(
        "xl raw LIST operation={operation} hex={} slots={:?}",
        hex_bytes(&raw_list),
        entries
            .iter()
            .map(|entry| format!("{}:{}", entry.slot, entry.name))
            .collect::<Vec<_>>()
    ));

    let mut total_bytes = 0usize;
    for (index, item) in expected.iter().enumerate() {
        let slot = index as u8;
        let reply = io_step(
            logger,
            &format!("{operation}: SDAT {slot}"),
            port.exchange_decoded(&format!("SDAT {slot:04x}")),
        )?;
        let info = io_step(
            logger,
            &format!("{operation}: SDAT decode {slot}"),
            sysex::sample_info(&reply, slot),
        )?
        .ok_or_else(|| {
            let message = format!("{operation}: sample slot {slot} header is missing");
            logger.event(format!("ABORT {message}"));
            message
        })?;
        if info.name != item.name {
            return fail(
                logger,
                format!(
                    "{operation}: header slot {slot} name {:?} != {:?}",
                    info.name, item.name
                ),
            );
        }
        if info.frames != (item.pcm.len() / 2) as u32 {
            return fail(
                logger,
                format!(
                    "{operation}: header slot {slot} frames {} != PCM frames {}",
                    info.frames,
                    item.pcm.len() / 2
                ),
            );
        }
        if info.sample_rate != Some(item.rate) {
            return fail(
                logger,
                format!(
                    "{operation}: header slot {slot} rate {:?} != {}",
                    info.sample_rate, item.rate
                ),
            );
        }
        let header = info.into_header();
        if header != item.header {
            return fail(
                logger,
                format!(
                    "{operation}: header mismatch at slot {slot} {:?}: expected {} got {}",
                    item.name,
                    hex_bytes(&item.header),
                    hex_bytes(&header)
                ),
            );
        }
        if header.len() != 192 {
            return fail(
                logger,
                format!(
                    "{operation}: slot {slot} {:?} header length {} != 192",
                    item.name,
                    header.len()
                ),
            );
        }
        let frames = (item.pcm.len() / 2) as u32;
        match item.kind {
            FixtureKind::Seed => validate_seed_header(&item.name, &header),
            FixtureKind::TestMono => {
                validate_xl_mono_header(&item.name, item.rate, frames, &header)
            }
            FixtureKind::StereoLeft | FixtureKind::StereoRight => {
                validate_xl_stereo_header(&item.name, item.rate, frames, &header)
            }
        }
        .map_err(|message| {
            let message = format!("{operation}: {message}");
            logger.event(format!("ABORT {message}"));
            message
        })?;
        let sspair_raw = u16::from_le_bytes([header[136], header[137]]);
        logger.event(format!(
            "xl slot operation={operation} slot={slot} name={:?} kind={:?} tag=0x{:02x} sspair_raw=0x{sspair_raw:04x} env15=0x{:02x} rate={} frames={} header={}",
            item.name,
            item.kind,
            header[0],
            header[15],
            item.rate,
            frames,
            hex_bytes(&header)
        ));
        total_bytes = total_bytes
            .checked_add(item.pcm.len())
            .ok_or_else(|| format!("{operation}: PCM byte count overflow"))?;
    }

    for (index, item) in expected.iter().enumerate() {
        if item.kind != FixtureKind::StereoLeft {
            continue;
        }
        let base = item.name.strip_suffix("-L").ok_or_else(|| {
            format!(
                "{operation}: stereo left name {:?} lacks -L suffix",
                item.name
            )
        })?;
        let right_name = format!("{base}-R");
        let right_index = expected
            .iter()
            .position(|candidate| candidate.name == right_name)
            .ok_or_else(|| {
                logger.event(format!(
                    "ABORT {operation}: missing XL stereo right partner {right_name:?} for left {index}"
                ));
                format!("{operation}: missing XL stereo right partner {right_name:?} for left slot {index}")
            })?;
        let right = &expected[right_index];
        if right.kind != FixtureKind::StereoRight {
            return fail(
                logger,
                format!(
                    "{operation}: XL stereo right partner {right_name:?} at slot {right_index} has kind {:?}",
                    right.kind
                ),
            );
        }
        let left_sspair = SampleHeader::new(&item.header)
            .sspair()
            .ok_or_else(|| {
                logger.event(format!(
                    "ABORT {operation}: XL stereo left {:?} lacks SSPAIR",
                    item.name
                ));
                format!("{operation}: XL stereo left {:?} lacks SSPAIR", item.name)
            })?;
        let right_sspair = SampleHeader::new(&right.header)
            .sspair()
            .ok_or_else(|| {
                logger.event(format!(
                    "ABORT {operation}: XL stereo right {:?} lacks SSPAIR",
                    right.name
                ));
                format!("{operation}: XL stereo right {:?} lacks SSPAIR", right.name)
            })?;
        if item.header[2] != right.header[2]
            || item.header[26..30] != right.header[26..30]
            || item.header[138..140] != right.header[138..140]
        {
            return fail(
                logger,
                format!(
                    "{operation}: XL stereo pair {base:?} root/frames/rate fields differ between slots {index} and {right_index}"
                ),
            );
        }
        logger.event(format!(
            "xl pair operation={operation} base={base:?} left_slot={index} left_name={:?} left_sspair=0x{left_sspair:04x} right_slot={right_index} right_name={:?} right_sspair=0x{right_sspair:04x} both_sspair_present=true",
            item.name, right.name
        ));
    }
    for (index, item) in expected.iter().enumerate() {
        if item.kind != FixtureKind::StereoRight {
            continue;
        }
        let base = item.name.strip_suffix("-R").ok_or_else(|| {
            format!(
                "{operation}: stereo right name {:?} lacks -R suffix",
                item.name
            )
        })?;
        let left_name = format!("{base}-L");
        let left_index = expected
            .iter()
            .position(|candidate| {
                candidate.name == left_name && candidate.kind == FixtureKind::StereoLeft
            })
            .ok_or_else(|| {
                logger.event(format!(
                    "ABORT {operation}: missing XL stereo left partner {left_name:?} for right slot {index}"
                ));
                format!("{operation}: missing XL stereo left partner {left_name:?} for right slot {index}")
            })?;
        logger.event(format!(
            "xl pair right-check operation={operation} base={base:?} right_slot={index} right_name={:?} left_slot={left_index} left_name={left_name:?}",
            item.name
        ));
    }

    if expected.len() <= 256 {
        let vacant = u8::try_from(expected.len()).map_err(|error| error.to_string())?;
        let reply = io_step(
            logger,
            &format!("{operation}: vacant SDAT {vacant}"),
            port.exchange_decoded(&format!("SDAT {vacant:04x}")),
        )?;
        if reply != sysex::NO_HEADER {
            return fail(
                logger,
                format!(
                    "{operation}: expected exact no-header at vacant slot {vacant}, got {}",
                    hex_bytes(&reply)
                ),
            );
        }
        logger.event(format!(
            "vacant operation={operation} slot={vacant} no_header=true"
        ));
    }

    for (index, item) in expected.iter().enumerate() {
        let slot = index as u8;
        let frames = (item.pcm.len() / 2) as u32;
        let pcm = io_step(
            logger,
            &format!("{operation}: PCM read slot {slot} {:?}", item.name),
            read_full_pcm(port, slot, frames),
        )?;
        if pcm != item.pcm {
            let first = pcm
                .iter()
                .zip(&item.pcm)
                .position(|(actual, wanted)| actual != wanted)
                .unwrap_or(pcm.len().min(item.pcm.len()));
            return fail(
                logger,
                format!(
                    "{operation}: PCM mismatch at slot {slot} {:?}, first differing byte {} (got len {}, expected len {})",
                    item.name,
                    first,
                    pcm.len(),
                    item.pcm.len()
                ),
            );
        }
        logger.event(format!(
            "xl pcm operation={operation} slot={slot} name={:?} bytes={} fnv1a64={:016x} match=true",
            item.name,
            pcm.len(),
            fnv1a64(&pcm)
        ));
    }
    logger.event(format!(
        "xl pcm summary operation={operation} total_bytes={total_bytes} slots={} all_match=true",
        expected.len()
    ));

    let programs = io_step(
        logger,
        &format!("{operation}: Program snapshot"),
        read_program_snapshot(port),
    )?;
    if programs != *baseline_programs {
        return fail(
            logger,
            format!(
                "{operation}: resident Program/PLIST/Keygroup data changed; expected names {:?}, got {:?}",
                baseline_programs.names, programs.names
            ),
        );
    }
    logger.event(format!(
        "xl programs operation={operation} names={:?} count={} plist_hex={} unchanged=true",
        programs.names,
        programs.names.len(),
        hex_bytes(&programs.list_raw)
    ));
    let references = all_zone_reference_names(&programs).map_err(|message| {
        let message = format!("{operation}: {message}");
        logger.event(format!("ABORT {message}"));
        message
    })?;
    for (program, group, zone, name) in &references {
        if expected
            .iter()
            .any(|item| item.kind != FixtureKind::Seed && item.name == *name)
        {
            return fail(
                logger,
                format!(
                    "{operation}: test Sample {name:?} is referenced by Program {program} Keygroup {group} Zone {}",
                    zone + 1
                ),
            );
        }
        if !expected_names.iter().any(|present| present == name) {
            return fail(
                logger,
                format!(
                    "{operation}: unresolved Program reference {name:?} at Program {program} Keygroup {group} Zone {}",
                    zone + 1
                ),
            );
        }
    }
    logger.event(format!(
        "xl references operation={operation} resolved={} test_references=none",
        references.len()
    ));

    let memory = io_step(logger, &format!("{operation}: STAT"), read_memory(port))?;
    logger.event(format!(
        "xl memory operation={operation} free_bytes={} free_blocks={}",
        memory.free_bytes, memory.free_blocks
    ));
    logger.event(format!("XL verify pass operation={operation}"));
    Ok(())
}

fn run_xl_inner(port_path: &Path, logger: &Logger) -> Result<(), String> {
    let mut port = io_step(
        logger,
        &format!("open explicit port {}", port_path.display()),
        HardwarePort::open(port_path, logger.clone()),
    )?;
    logger.event(format!(
        "XL port opened path={} explicitly via AKAI_HARDWARE_PORT; no port discovery performed",
        port_path.display()
    ));

    initial_capabilities(&mut port, logger)?;

    let mut expected = read_initial_samples(&mut port, logger, true)?;
    let initial_names: Vec<String> = expected.iter().map(|item| item.name.clone()).collect();
    if initial_names != STANDARD_FOUR {
        return fail(
            logger,
            format!(
                "hardware_xl_cycle requires exactly {STANDARD_FOUR:?} initially; got {initial_names:?}"
            ),
        );
    }
    logger.event(format!(
        "XL initial strict standard-four names={initial_names:?}"
    ));

    let baseline_programs = io_step(
        logger,
        "initial Program snapshot",
        read_program_snapshot(&mut port),
    )?;
    if baseline_programs.names != [EXPECTED_PROGRAM.to_owned()] {
        return fail(
            logger,
            format!(
                "hardware_xl_cycle requires exactly one Program named {EXPECTED_PROGRAM:?}; got {:?}",
                baseline_programs.names
            ),
        );
    }
    logger.event(format!(
        "XL protected Program baseline names={:?} plist_hex={}",
        baseline_programs.names,
        hex_bytes(&baseline_programs.list_raw)
    ));

    verify_xl_state(&mut port, logger, "initial", &expected, &baseline_programs)?;

    let a_pcm = deterministic_pcm(0x8888_9999_aaaa_bbb1, XL_FRAMES);
    let b_left_pcm = deterministic_pcm(0x9999_aaaa_bbbb_ccc1, XL_FRAMES);
    let b_right_pcm = deterministic_pcm(0xaaaa_bbbb_cccc_ddd1, XL_FRAMES);
    let c_pcm = deterministic_pcm(0xbbbb_cccc_dddd_eee1, XL_FRAMES);
    let d_left_pcm = deterministic_pcm(0xcccc_dddd_eeee_fff1, XL_FRAMES);
    let d_right_pcm = deterministic_pcm(0xdddd_eeee_ffff_1231, XL_FRAMES);
    let e_left_pcm = deterministic_pcm(0xeeee_ffff_1111_2341, XL_FRAMES);
    let e_right_pcm = deterministic_pcm(0xffff_1111_2222_3451, XL_FRAMES);

    logger.event(format!(
        "XL fixtures rate={XL_RATE} frames={XL_FRAMES}; A_mono_fnv={:016x}; B_left_fnv={:016x} B_right_fnv={:016x}; C_mono_fnv={:016x}; D_left_fnv={:016x} D_right_fnv={:016x}; E_left_fnv={:016x} E_right_fnv={:016x}",
        fnv1a64(&a_pcm),
        fnv1a64(&b_left_pcm),
        fnv1a64(&b_right_pcm),
        fnv1a64(&c_pcm),
        fnv1a64(&d_left_pcm),
        fnv1a64(&d_right_pcm),
        fnv1a64(&e_left_pcm),
        fnv1a64(&e_right_pcm)
    ));

    append_xl_mono(
        &mut port,
        logger,
        XL_A_BASE,
        XL_RATE,
        &a_pcm,
        &mut expected,
    )?;
    verify_xl_state(
        &mut port,
        logger,
        "after_append_xl_a_mono",
        &expected,
        &baseline_programs,
    )?;

    append_xl_stereo(
        &mut port,
        logger,
        XL_B_BASE,
        XL_RATE,
        &b_left_pcm,
        &b_right_pcm,
        &mut expected,
    )?;
    verify_xl_state(
        &mut port,
        logger,
        "after_append_xl_b_stereo",
        &expected,
        &baseline_programs,
    )?;

    append_xl_mono(
        &mut port,
        logger,
        XL_C_BASE,
        XL_RATE,
        &c_pcm,
        &mut expected,
    )?;
    verify_xl_state(
        &mut port,
        logger,
        "after_append_xl_c_mono",
        &expected,
        &baseline_programs,
    )?;

    append_xl_stereo(
        &mut port,
        logger,
        XL_D_BASE,
        XL_RATE,
        &d_left_pcm,
        &d_right_pcm,
        &mut expected,
    )?;
    verify_xl_state(
        &mut port,
        logger,
        "after_append_xl_d_stereo",
        &expected,
        &baseline_programs,
    )?;

    delete_xl_fixture(
        &mut port,
        logger,
        XL_A_BASE,
        &mut expected,
        &baseline_programs,
    )?;
    verify_xl_state(
        &mut port,
        logger,
        "after_delete_xl_a",
        &expected,
        &baseline_programs,
    )?;

    delete_xl_fixture(
        &mut port,
        logger,
        XL_B_BASE,
        &mut expected,
        &baseline_programs,
    )?;
    verify_xl_state(
        &mut port,
        logger,
        "after_delete_xl_b",
        &expected,
        &baseline_programs,
    )?;

    append_xl_stereo(
        &mut port,
        logger,
        XL_E_BASE,
        XL_RATE,
        &e_left_pcm,
        &e_right_pcm,
        &mut expected,
    )?;
    verify_xl_state(
        &mut port,
        logger,
        "after_append_xl_e_stereo",
        &expected,
        &baseline_programs,
    )?;

    delete_xl_fixture(
        &mut port,
        logger,
        XL_E_BASE,
        &mut expected,
        &baseline_programs,
    )?;
    verify_xl_state(
        &mut port,
        logger,
        "after_delete_xl_e",
        &expected,
        &baseline_programs,
    )?;

    delete_xl_fixture(
        &mut port,
        logger,
        XL_D_BASE,
        &mut expected,
        &baseline_programs,
    )?;
    verify_xl_state(
        &mut port,
        logger,
        "after_delete_xl_d",
        &expected,
        &baseline_programs,
    )?;

    delete_xl_fixture(
        &mut port,
        logger,
        XL_C_BASE,
        &mut expected,
        &baseline_programs,
    )?;
    verify_xl_state(
        &mut port,
        logger,
        "after_delete_xl_c",
        &expected,
        &baseline_programs,
    )?;

    let final_names: Vec<String> = expected.iter().map(|item| item.name.clone()).collect();
    if final_names != STANDARD_FOUR {
        return fail(
            logger,
            format!(
                "hardware_xl_cycle final LIST is not exactly {STANDARD_FOUR:?}; got {final_names:?}"
            ),
        );
    }
    logger.event(format!(
        "XL final names={final_names:?} existing_headers_unchanged=true program_unchanged=true"
    ));
    Ok(())
}

fn run_xl() -> Result<(), String> {
    let port = std::env::var("AKAI_HARDWARE_PORT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            panic!(
                "AKAI_HARDWARE_PORT must explicitly name the serial device; no port discovery is performed"
            )
        });
    let allow_destructive = std::env::var("AKAI_HARDWARE_ALLOW_DESTRUCTIVE")
        .map(|value| value == "1")
        .unwrap_or(false);
    if !allow_destructive {
        panic!(
            "AKAI_HARDWARE_ALLOW_DESTRUCTIVE=1 is required for this destructive XL hardware test"
        );
    }
    let allow_standard_four = std::env::var("AKAI_HARDWARE_ALLOW_STANDARD_FOUR")
        .map(|value| value == "1")
        .unwrap_or(false);
    if !allow_standard_four {
        panic!(
            "AKAI_HARDWARE_ALLOW_STANDARD_FOUR=1 is required for this destructive XL hardware test"
        );
    }
    let log_path = std::env::var("AKAI_HARDWARE_LOG")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            panic!(
                "AKAI_HARDWARE_LOG must explicitly name the log file for the XL hardware test"
            )
        });
    let logger = Logger::open(&log_path).unwrap_or_else(|error| {
        panic!(
            "cannot create XL hardware test log {}: {error}",
            log_path.display()
        )
    });
    eprintln!("hardware XL sample cycle log: {}", log_path.display());
    logger.event(format!(
        "XL start port={port} allow_destructive=true allow_standard_four=true log={}",
        log_path.display()
    ));
    let result = run_xl_inner(Path::new(&port), &logger);
    match result {
        Ok(()) => {
            logger.event(
                "PASS hardware XL sample cycle; no automatic retry/recovery/cleanup was needed or performed",
            );
            Ok(())
        }
        Err(error) => {
            logger.event(format!(
                "FAIL {error}; no automatic retry, recovery, rollback, or cleanup was attempted; inspect sampler RAM and LIST manually"
            ));
            Err(error)
        }
    }
}

#[test]
#[ignore = "requires explicit AKAI_HARDWARE_PORT, AKAI_HARDWARE_ALLOW_DESTRUCTIVE=1, AKAI_HARDWARE_ALLOW_STANDARD_FOUR=1 and AKAI_HARDWARE_LOG; destructive XL hardware test"]
fn hardware_xl_cycle() {
    if let Err(error) = run_xl() {
        panic!("hardware XL sample cycle failed: {error}");
    }
}
