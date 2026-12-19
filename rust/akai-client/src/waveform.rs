//! Read resident PCM with sample identity checks before and after transfer.

use crate::{sample, SampleHeader, SampleListEntry, MAX_SAMPLE_FRAMES};
use std::time::{Duration, Instant};

/// Transport operations needed by an identity-checked waveform read.
pub trait WaveformSource {
    /// Transport identifier, returned with a successful mono read.
    type Transport;

    /// List the current samples and their slots.
    fn list(&mut self) -> Result<Vec<SampleListEntry>, String>;
    /// Fetch a decoded sample header for this slot.
    fn header(&mut self, slot: u8) -> Result<Vec<u8>, String>;
    /// Select a PCM mode and return its maximum window size in frames.
    fn pcm_mode(&mut self) -> Result<(usize, Self::Transport), String>;
    /// Read exactly `frames` mono signed PCM16LE frames at the given offset.
    fn pcm(&mut self, slot: u8, offset: u32, frames: usize) -> Result<Vec<u8>, String>;
}

/// Expected sample identity, taken from a prior inventory or verified edit.
#[derive(Clone, Copy, Debug)]
pub struct WaveformRequest<'a> {
    /// Slot in the sample list; must fit in a byte.
    pub index: usize,
    /// Exact sample name, which must occur only once in the list.
    pub name: &'a str,
    /// Expected decoded sample header, without the reply's slot selector.
    pub header: &'a [u8],
    /// Total PCM frame count, independent of playback bounds.
    pub frames: u32,
    /// Expected sample rate, which must be known and nonzero.
    pub rate: Option<u16>,
}

/// Verified mono waveform with its final live header.
#[derive(Debug)]
pub struct MonoWaveform<T> {
    /// Decoded sample header from the final identity check.
    pub header: Vec<u8>,
    /// Sample rate in Hz.
    pub rate: u16,
    /// Signed PCM scaled to the interval [-1, 1).
    pub pcm: Vec<f32>,
    /// Time from the start of the PCM read through final verification.
    pub elapsed: Duration,
    /// Mode used for this read.
    pub transport: T,
}

/// Verified stereo waveform in requested left/right order.
#[derive(Debug)]
pub struct StereoWaveform {
    /// Final decoded headers, left first.
    pub headers: [Vec<u8>; 2],
    /// Shared sample rate in Hz.
    pub rate: u16,
    /// Interleaved left/right signed PCM scaled to the interval [-1, 1).
    pub pcm: Vec<f32>,
}

fn check_identity(
    source: &mut (impl WaveformSource + ?Sized),
    slot: u8,
    request: WaveformRequest<'_>,
) -> Result<Vec<u8>, String> {
    if !sample::identity_matches(&source.list()?, slot, request.name) {
        return Err("Akai sample changed or its name is ambiguous; refresh and try again".into());
    }
    let live = source.header(slot)?;
    sample::check_selected_header(
        slot,
        request.name,
        SampleHeader::new(request.header),
        SampleHeader::new(&live),
    )
    .map_err(|e| e.to_string())?;
    Ok(live)
}

/// Read the stored waveform from frame zero, independent of playback bounds.
/// `progress` receives each validated PCM window; the complete result is only
/// returned if the identity is still valid after the read.
pub fn read_mono<S: WaveformSource + ?Sized>(
    source: &mut S,
    request: WaveformRequest<'_>,
    mut progress: impl FnMut(&[f32]),
) -> Result<MonoWaveform<S::Transport>, String> {
    let rate = request
        .rate
        .filter(|&rate| rate > 0)
        .ok_or("Unknown Akai sample rate")?;
    let range_error = "Unsupported Akai waveform index or length";
    let slot = u8::try_from(request.index).map_err(|_| range_error)?;
    if !(1..=MAX_SAMPLE_FRAMES).contains(&request.frames) {
        return Err(range_error.into());
    }

    let (window, transport) = source.pcm_mode()?;
    if window == 0 {
        return Err("Invalid Akai waveform window size".into());
    }
    check_identity(source, slot, request)?;
    let started = Instant::now();
    let frames = request.frames as usize;
    let mut pcm = Vec::with_capacity(frames);
    for offset in (0..frames).step_by(window) {
        let count = (frames - offset).min(window);
        let bytes = source.pcm(slot, offset as u32, count)?;
        if bytes.len() != count * 2 {
            return Err(format!("Unexpected PCM length at Akai frame {offset}"));
        }
        pcm.extend(
            bytes
                .chunks_exact(2)
                .map(|word| f32::from(i16::from_le_bytes([word[0], word[1]])) / 32768.0),
        );
        progress(&pcm[offset..]);
    }
    let header = check_identity(source, slot, request)?;
    Ok(MonoWaveform {
        header,
        rate,
        pcm,
        elapsed: started.elapsed(),
        transport,
    })
}

/// Read both channels, report progress for the first, and recheck both live
/// headers against the ones returned after their respective PCM reads.
pub fn read_stereo(
    source: &mut (impl WaveformSource + ?Sized),
    [left, right]: [WaveformRequest<'_>; 2],
    progress: impl FnMut(&[f32]),
) -> Result<StereoWaveform, String> {
    if left.index == right.index || left.frames != right.frames || left.rate != right.rate {
        return Err("Stereo channels must have equal lengths and rates".into());
    }
    let l = read_mono(source, left, progress)?;
    let r = read_mono(source, right, |_| {})?;
    let names = source.list()?;
    for (request, header) in [(left, &l.header), (right, &r.header)] {
        let slot = request.index as u8;
        if !sample::identity_matches(&names, slot, request.name) || source.header(slot)? != *header
        {
            return Err("Stereo pair changed while reading its waveforms".into());
        }
    }
    Ok(StereoWaveform {
        headers: [l.header, r.header],
        rate: l.rate,
        pcm: l
            .pcm
            .into_iter()
            .zip(r.pcm)
            .flat_map(|(l, r)| [l, r])
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Source {
        ambiguous: bool,
        change_after_pcm: bool,
        windows: Vec<(u8, u32, usize)>,
    }

    impl WaveformSource for Source {
        type Transport = ();

        fn list(&mut self) -> Result<Vec<SampleListEntry>, String> {
            let mut entries = vec![SampleListEntry {
                slot: 1,
                name: "SINE".into(),
            }];
            if self.ambiguous {
                entries.push(SampleListEntry {
                    slot: 2,
                    name: "SINE".into(),
                });
            }
            Ok(entries)
        }

        fn header(&mut self, _: u8) -> Result<Vec<u8>, String> {
            Ok(vec![
                u8::from(
                    self.change_after_pcm && !self.windows.is_empty()
                );
                192
            ])
        }

        fn pcm_mode(&mut self) -> Result<(usize, ()), String> {
            Ok((2, ()))
        }

        fn pcm(&mut self, slot: u8, offset: u32, frames: usize) -> Result<Vec<u8>, String> {
            self.windows.push((slot, offset, frames));
            Ok((-16384i16).to_le_bytes().repeat(frames))
        }
    }

    #[test]
    fn mono_publishes_pcm_by_window_and_verifies_identity_at_both_ends() {
        let request = WaveformRequest {
            index: 1,
            name: "SINE",
            header: &[0; 192],
            frames: 3,
            rate: Some(44100),
        };
        for (ambiguous, change_after_pcm) in [(false, false), (true, false), (false, true)] {
            let mut source = Source {
                ambiguous,
                change_after_pcm,
                windows: vec![],
            };
            let mut progress = vec![];
            let result = read_mono(&mut source, request, |pcm| progress.push(pcm.len()));
            if ambiguous {
                assert!(result.unwrap_err().contains("ambiguous"));
                assert!(source.windows.is_empty());
                assert!(progress.is_empty());
                continue;
            }
            assert_eq!(source.windows, [(1, 0, 2), (1, 2, 1)]);
            assert_eq!(progress, [2, 1]);
            if change_after_pcm {
                assert!(result.unwrap_err().contains("header changed"));
            } else {
                assert_eq!(result.unwrap().pcm, [-0.5; 3]);
            }
        }
    }
}
