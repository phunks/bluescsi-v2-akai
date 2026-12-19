use crate::{invalid, MAX_SAMPLE_FRAMES};
use std::{
    io::{self, Read, Write},
    time::Duration,
};

/// Maximum number of signed PCM16LE frames per BPSRT window (16 KiB).
pub const TIMED_PCM_WINDOW_FRAMES: usize = 8192;

/// Require BPSRT support on an idle AKAI text CDC port before reading PCM.
/// Keep the port exclusively owned and set finite I/O timeouts.
pub fn probe_timed_pcm(port: &mut (impl Read + Write + ?Sized)) -> io::Result<()> {
    writeln!(port, "{}", crate::Capability::TimedStream.probe())?;
    port.flush()?;
    let reply = super::read_line(port, 384)?;
    if reply != crate::Capability::TimedStream.reply() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "BPSRTCAPS: timed PCM read unavailable: {}",
                super::describe(&reply)
            ),
        ));
    }
    Ok(())
}

/// Fill one BPSRT window on an already probed AKAI text CDC port. The
/// returned duration measures the firmware's PCM SCSI commands, not USB.
/// Use the PCM only on success. After an I/O or protocol error, close the
/// port rather than retrying or issuing another command on it.
pub fn read_timed_pcm_window(
    port: &mut (impl Read + Write + ?Sized),
    slot: u8,
    offset: u32,
    pcm: &mut [u8],
) -> io::Result<Duration> {
    let frames = pcm.len() / 2;
    if !(1..=TIMED_PCM_WINDOW_FRAMES).contains(&frames)
        || pcm.len() % 2 != 0
        || offset > MAX_SAMPLE_FRAMES - frames as u32
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid BPSRT frame range",
        ));
    }
    writeln!(port, "BPSRT {slot:02x}{offset:08x}{frames:04x}")?;
    port.flush()?;
    let mut prefix = [0; 3];
    port.read_exact(&mut prefix)?;
    if &prefix == b"ERR" {
        let tail = super::read_line(port, 381)?;
        return Err(invalid(format!("BPSRT: ERR{}", super::describe(&tail))));
    }
    if &prefix != b"OK\n" {
        return Err(invalid(format!(
            "BPSRT: unexpected binary reply prefix {prefix:02x?}"
        )));
    }
    port.read_exact(pcm)?;
    pcm_time(&super::read_line(port, 64)?, b"DONE PCM_US ")
}

pub(super) fn pcm_time(line: &[u8], prefix: &[u8]) -> io::Result<Duration> {
    let value = line.strip_prefix(prefix).filter(|digits| {
        !digits.is_empty() && digits.len() <= 10 && digits.iter().all(u8::is_ascii_digit)
    });
    let us = value
        .and_then(|digits| std::str::from_utf8(digits).ok()?.parse::<u32>().ok())
        .ok_or_else(|| {
            invalid(format!(
                "invalid firmware PCM timing: {}",
                super::describe(line)
            ))
        })?;
    Ok(Duration::from_micros(u64::from(us)))
}
