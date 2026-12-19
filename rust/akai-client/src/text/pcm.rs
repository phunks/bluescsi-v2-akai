use std::io;

use crate::{sample, AuditionFrame, Capability};

/// PCM transports available while the port is still in CDC text mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CdcPcmMode {
    /// Bulk PCM window reads using `BPCM`.
    Bulk,
    /// Sample Dump Standard window reads using `PCM`.
    Sds,
    /// Timed bulk PCM window reads using `BPSRT`.
    Timed,
}

impl CdcPcmMode {
    /// Probe `BULKREADCAPS` for bulk or timed reads, falling back to `PCMCAPS`
    /// for SDS only when the first command is unrecognized or bulk is disabled.
    /// The exchange returns reply bytes without a line terminator.
    pub fn probe(
        exchange: &mut (impl FnMut(&str) -> io::Result<Vec<u8>> + ?Sized),
    ) -> io::Result<Self> {
        let reply = exchange(Capability::BulkRead.probe())?;
        match Capability::parse(&reply) {
            Some(Capability::BulkRead) => Ok(Self::Bulk),
            Some(Capability::TimedStream) => Ok(Self::Timed),
            _ if matches!(
                reply.as_slice(),
                b"ERR invalid-command" | b"ERR bulk-read-disabled"
            ) =>
            {
                if exchange(Capability::Pcm.probe())? == Capability::Pcm.reply() {
                    Ok(Self::Sds)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!(
                            "Waveform sync requires {} or {}",
                            Capability::BulkRead,
                            Capability::Pcm
                        ),
                    ))
                }
            }
            _ => Err(crate::invalid(format!(
                "{}: {}",
                Capability::BulkRead.probe(),
                super::describe(&reply)
            ))),
        }
    }

    /// Maximum number of mono PCM frames to request in one window for this mode.
    pub const fn window_frames(self) -> usize {
        match self {
            Self::Bulk => 2048,
            Self::Sds => 800,
            Self::Timed => super::timed_pcm::TIMED_PCM_WINDOW_FRAMES,
        }
    }

    /// CDC command verb for a PCM request, without its arguments.
    pub const fn verb(self) -> &'static str {
        match self {
            Self::Bulk => "BPCM",
            Self::Sds => "PCM",
            Self::Timed => "BPSRT",
        }
    }

    /// Build the request for an already negotiated transport. The exchange must
    /// decode the transport's reply into raw signed little-endian PCM bytes.
    pub fn request(self, slot: u8, offset: u32, frames: usize) -> String {
        format!("{} {slot:02x}{offset:08x}{frames:04x}", self.verb())
    }
}

/// Select the expected sample using CDC. The caller owns line framing and
/// timeouts: return raw SysEx for LIST/SDAT, plain replies for capability probes,
/// and decoded PCM bytes for the read command. A Hybrid adapter can probe BPSRT
/// when asked for BULKREADCAPS and return the negotiated TimedStream token.
pub fn select_cdc_sample_for_play(
    exchange: &mut impl FnMut(&str) -> io::Result<Vec<u8>>,
    slot: u8,
    name: &str,
    expected: &[u8],
) -> io::Result<AuditionFrame> {
    crate::select_sample_for_play(
        exchange,
        slot,
        name,
        expected,
        |x| sample::decode_sample_list(&x("LIST")?),
        |x, slot| sample::header(&x(&format!("SDAT {slot:04x}"))?, slot),
        |x, slot, offset| {
            let mode = CdcPcmMode::probe(x)?;
            x(&mode.request(slot, offset, 1))
        },
    )
}
