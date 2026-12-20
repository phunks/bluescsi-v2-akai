use crate::{invalid, MAX_SAMPLE_FRAMES};
use std::{
    io::{self, Read, Write},
    time::Duration,
};

/// Signed PCM16LE frames per `OK` payload, even for larger BPSRT requests.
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
///
/// This text-mode path remains for callers that need further AKAI text
/// commands afterward: `SCP1BEGIN` on a Hybrid port is one-way, and returning
/// to text requires dropping DTR, closing and reopening the port. A one-frame
/// selection probe is two bytes (one mono signed PCM16LE frame) and can also
/// use SCP1 `download_pcm(..., 1)` with an ordinary CDB even when CP64 is
/// negotiated, so keeping BPSRT is not a read-size limit.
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
    start_request(port, slot, offset, frames)?;
    read_payload(port, pcm)?;
    finish_request(port)
}

fn start_request(
    port: &mut (impl Write + ?Sized),
    slot: u8,
    offset: u32,
    frames: usize,
) -> io::Result<()> {
    writeln!(port, "BPSRT {slot:02x}{offset:08x}{frames:04x}")?;
    port.flush()
}

fn read_payload(port: &mut (impl Read + ?Sized), pcm: &mut [u8]) -> io::Result<()> {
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
    port.read_exact(pcm)
}

fn finish_request(port: &mut (impl Read + ?Sized)) -> io::Result<Duration> {
    pcm_time(&super::read_line(port, 64)?, b"DONE PCM_US ")
}

// The split caller has validated the sample length and request size. Each
// request has one DONE, not one per payload. Never retry a broken stream.
pub(super) fn verify_timed_pcm(
    port: &mut (impl Read + Write + ?Sized),
    slot: u8,
    pcm: &[u8],
    request_bytes: usize,
) -> io::Result<Duration> {
    let mut scratch = vec![0; pcm.len().min(2 * TIMED_PCM_WINDOW_FRAMES)];
    let mut elapsed = Duration::ZERO;
    let mut offset = 0;
    for request in pcm.chunks(request_bytes) {
        start_request(port, slot, offset, request.len() / 2)?;
        for expected in request.chunks(2 * TIMED_PCM_WINDOW_FRAMES) {
            let actual = &mut scratch[..expected.len()];
            read_payload(port, actual)?;
            if actual != expected {
                return Err(invalid(format!(
                    "uploaded PCM differs on readback from frame {offset}"
                )));
            }
            offset += (expected.len() / 2) as u32;
        }
        elapsed += finish_request(port)?;
    }
    Ok(elapsed)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn second_payload_and_terminal_reply_are_required() {
        let pcm = vec![0; 16_386];
        for (tail, problem) in [
            (&b"ERR bulk-read-data\n"[..], "bulk-read-data"),
            (b"DONE PCM_US 1\n", "unexpected binary reply"),
            (b"OK\n\0\x01DONE PCM_US 1\n", "frame 8192"),
            (b"OK\n\0\0DONE\n", "invalid firmware PCM timing"),
        ] {
            // Cursor overwrites the initial command-sized placeholder before reading.
            let mut wire = vec![0; b"BPSRT 00000000002001\n".len()];
            wire.extend(b"OK\n");
            wire.extend(&pcm[..16_384]);
            wire.extend(tail);
            let error = verify_timed_pcm(&mut Cursor::new(wire), 0, &pcm, 65_536).unwrap_err();
            assert!(error.to_string().contains(problem), "{error}");
        }
    }
}
