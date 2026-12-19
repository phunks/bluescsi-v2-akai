use std::io;

use crate::{invalid, sample};

pub(crate) const REQUEST_OPCODE: u8 = 0x33;
// MISCDATA is also the reply to RMISCDATA; decoding it does not write anything.
pub(crate) const MISCDATA_OPCODE: u8 = 0x34;
pub(crate) const REGISTER: [u8; 7] = [91, 0, 1, 0, 0, 1, 0];
pub(crate) const PLAYBACK_REGISTER: [u8; 7] = [75, 0, 1, 0, 0, 1, 0];
pub(crate) const PAGE_REGISTER: [u8; 7] = [15, 0, 2, 0, 0, 2, 0];
pub(crate) const FLAGS_REGISTER: [u8; 7] = [51, 0, 3, 0, 0, 4, 0];

pub(crate) fn parse_flags(reply: &[u8]) -> io::Result<Option<u32>> {
    if reply == crate::sample::NO_HEADER {
        return Ok(None);
    }
    let data = sample::payload(reply, MISCDATA_OPCODE)?;
    if data.len() != 15 || data[..7] != FLAGS_REGISTER || data[7..].iter().any(|n| *n > 15) {
        return Err(invalid("invalid AKAI panel flags reply"));
    }
    Ok(Some(
        data[7..]
            .iter()
            .enumerate()
            .fold(0, |value, (i, n)| value | u32::from(*n) << (4 * i)),
    ))
}
pub(crate) const SINGLE_NUMBER: [u8; 7] = [55, 0, 1, 0, 0, 1, 0];

/// XL playback routing, independent of the displayed panel mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaybackMode {
    Single,
    Multi,
}

impl PlaybackMode {
    pub(crate) fn parse(number: u8) -> io::Result<Self> {
        match number {
            0 => Ok(Self::Single),
            1 => Ok(Self::Multi),
            _ => Err(invalid("unrecognized XL playback mode")),
        }
    }
}

/// The sampler's current front-panel mode, or a caller-supplied mode hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelMode {
    /// Single Program mode.
    Single,
    /// Program editing entered from Single mode.
    SingleEdit,
    /// Multi mode for working with several Parts.
    Multi,
    /// Program editing entered from Multi mode.
    MultiEdit,
    /// Sample selection mode.
    Sample,
    /// Sample editing mode.
    SampleEdit,
    /// Requires a sampler that can open the Effects page.
    Effects,
    /// Effects parameter editing mode.
    EffectsEdit,
    /// Global sampler settings mode.
    Global,
    /// Disk save mode.
    Save,
    /// Disk load mode.
    Load,
    /// A valid reply with an unrecognized mode number.
    Other(u8),
    /// Caller-supplied: known not to be in either Single mode.
    NotSingle,
    /// Caller-supplied: the current mode has not been confirmed.
    Unknown,
}

/// A recognized XL front-panel page, with its parent mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelPage {
    /// A page in plain Single mode.
    Single(SinglePage),
    /// A Program Edit page reached from Single mode.
    SingleEdit(ProgramEditPage),
    /// A page in plain Multi mode.
    Multi(MultiPage),
    /// A Program Edit page reached from Multi mode.
    MultiEdit(ProgramEditPage),
}

/// Pages in plain Single mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinglePage {
    /// `SLCT`: Program selection and the Single mode landing page.
    Slct,
    /// `MIX`: Program mix settings.
    Mix,
    /// `MIDI`: Program MIDI settings.
    Midi,
    /// `LOUD`: Program loudness settings.
    Loud,
    /// `DISK`: Single mode disk page.
    Disk,
    /// `DEL`: Program deletion page.
    Del,
    /// `RNUM`: Program renumbering page.
    Rnum,
}

/// Pages in plain Multi mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiPage {
    /// `MIX`: Part mix settings and the Multi mode landing page.
    Mix,
    /// `OUT`: Part output settings.
    Out,
    /// `TUNE`: Part tuning settings.
    Tune,
    /// `RNGE`: Part note ranges.
    Rnge,
    /// `PRIO`: Part priority settings.
    Prio,
    /// `RNUM`: Program renumbering page.
    Rnum,
}

/// Recognized Program Edit pages shared by Single Edit and Multi Edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramEditPage {
    /// `MAIN`: Main Program Edit page.
    Main,
    /// `KGRP`: Keygroup settings.
    Kgrp,
    /// `SPAN`: Keygroup span settings.
    Span,
    /// `FILT`: Filter settings.
    Filt,
}

impl ProgramEditPage {
    fn from_number(number: u8) -> Option<Self> {
        Some(match number {
            0 => Self::Main,
            4 => Self::Kgrp,
            5 => Self::Span,
            6 => Self::Filt,
            _ => return None,
        })
    }
}

impl PanelPage {
    /// The page label used by the XL panel mapping.
    pub fn name(self) -> &'static str {
        match self {
            Self::Single(page) => match page {
                SinglePage::Slct => "SLCT",
                SinglePage::Mix => "MIX",
                SinglePage::Midi => "MIDI",
                SinglePage::Loud => "LOUD",
                SinglePage::Disk => "DISK",
                SinglePage::Del => "DEL",
                SinglePage::Rnum => "RNUM",
            },
            Self::Multi(page) => match page {
                MultiPage::Mix => "MIX",
                MultiPage::Out => "OUT",
                MultiPage::Tune => "TUNE",
                MultiPage::Rnge => "RNGE",
                MultiPage::Prio => "PRIO",
                MultiPage::Rnum => "RNUM",
            },
            Self::SingleEdit(page) | Self::MultiEdit(page) => match page {
                ProgramEditPage::Main => "MAIN",
                ProgramEditPage::Kgrp => "KGRP",
                ProgramEditPage::Span => "SPAN",
                ProgramEditPage::Filt => "FILT",
            },
        }
    }

    pub(crate) fn plain_mode(self) -> Option<PanelMode> {
        match self {
            Self::Single(_) => Some(PanelMode::Single),
            Self::Multi(_) => Some(PanelMode::Multi),
            _ => None,
        }
    }

    pub(crate) fn is_rnum(self) -> bool {
        matches!(
            self,
            Self::Single(SinglePage::Rnum) | Self::Multi(MultiPage::Rnum)
        )
    }

    // Fn indices are zero-based. Only navigation entries from the XL 1.52
    // dispatch tables are listed; an absent landing page means RNUM EXIT.
    pub(crate) fn navigation_step(self, target: Self) -> (u8, Option<Self>) {
        debug_assert!(self != target && self.plain_mode() == target.plain_mode());
        if self.is_rnum() {
            return (6, None);
        }
        use SinglePage as S;
        if matches!(self, Self::Single(S::Disk | S::Del)) && target == Self::Single(S::Rnum) {
            return (0, Some(Self::Single(S::Slct)));
        }
        use MultiPage as M;
        let index = match target {
            Self::Single(S::Slct) | Self::Multi(M::Mix) => 0,
            Self::Single(S::Mix) | Self::Multi(M::Out) => 1,
            Self::Single(S::Midi) | Self::Multi(M::Tune) => 2,
            Self::Single(S::Loud) | Self::Multi(M::Rnge) => 3,
            Self::Single(S::Disk) | Self::Multi(M::Prio) => 4,
            Self::Single(S::Del) => 5,
            Self::Single(S::Rnum) | Self::Multi(M::Rnum) => 6,
            _ => unreachable!("only plain Single/Multi pages are navigable"),
        };
        (index, Some(target))
    }
}

/// Current XL-style panel mode and the raw page word if read by the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelState {
    /// The current front-panel mode.
    pub mode: PanelMode,
    /// Raw page register, if read: low byte is the mode, high byte is the page number.
    pub page_word: Option<u16>,
}

impl PanelState {
    /// Decode a recognized page without additional I/O. Unknown or unavailable
    /// pages return `None`; the original value stays in [`Self::page_word`].
    pub fn page(self) -> Option<PanelPage> {
        let [mode, page] = self.page_word?.to_le_bytes();
        Some(match (self.mode, mode) {
            (PanelMode::Single, 0) => {
                use SinglePage::*;
                PanelPage::Single(*[Slct, Mix, Midi, Loud, Disk, Del, Rnum].get(usize::from(page))?)
            }
            (PanelMode::Multi, 2) => {
                use MultiPage::*;
                PanelPage::Multi(*[Mix, Out, Tune, Rnge, Prio, Rnum].get(usize::from(page))?)
            }
            (PanelMode::SingleEdit, 1) => {
                PanelPage::SingleEdit(ProgramEditPage::from_number(page)?)
            }
            (PanelMode::MultiEdit, 3) => PanelPage::MultiEdit(ProgramEditPage::from_number(page)?),
            _ => return None,
        })
    }

    /// Name of an observed page. Unknown pages keep their raw word.
    pub fn page_name(self) -> Option<&'static str> {
        self.page().map(PanelPage::name)
    }

    /// Whether this is the SLCT/MIX landing page of a Single/Multi mode key.
    /// This does not indicate whether the sampler is idle.
    pub fn is_mode_switch_base(self) -> bool {
        matches!(
            self.page(),
            Some(PanelPage::Single(SinglePage::Slct) | PanelPage::Multi(MultiPage::Mix))
        )
    }
}

pub(crate) fn has_page(mode: PanelMode) -> bool {
    matches!(mode, PanelMode::Single | PanelMode::Multi)
}

pub(crate) fn has_scp1_page(mode: PanelMode) -> bool {
    has_page(mode) || matches!(mode, PanelMode::SingleEdit | PanelMode::MultiEdit)
}

pub(crate) fn parse_page(mode: PanelMode, reply: &[u8]) -> io::Result<u16> {
    let data = sample::payload(reply, MISCDATA_OPCODE)?;
    if data.len() != 11 || data[..7] != PAGE_REGISTER || data[7..].iter().any(|n| *n > 15) {
        return Err(invalid("invalid AKAI panel page reply"));
    }
    let low = data[7] | data[8] << 4;
    let expected = match mode {
        PanelMode::Single => Some(0),
        PanelMode::SingleEdit => Some(1),
        PanelMode::Multi => Some(2),
        PanelMode::MultiEdit => Some(3),
        _ => None,
    };
    if expected != Some(low) {
        return Err(invalid(
            "panel mode and page disagree; read the panel again",
        ));
    }
    Ok(u16::from_le_bytes([low, data[9] | data[10] << 4]))
}

pub(crate) fn register_value(reply: &[u8], register: &[u8; 7]) -> io::Result<u8> {
    let data = sample::payload(reply, MISCDATA_OPCODE)?;
    if data.len() != 9 || &data[..7] != register || data[7] > 15 || data[8] > 15 {
        return Err(invalid("invalid AKAI panel register reply"));
    }
    Ok(data[7] | (data[8] << 4))
}

pub(crate) fn parse(reply: &[u8]) -> io::Result<PanelMode> {
    Ok(match register_value(reply, &REGISTER)? {
        0 => PanelMode::Single,
        1 => PanelMode::SingleEdit,
        2 => PanelMode::Multi,
        3 => PanelMode::MultiEdit,
        4 => PanelMode::Sample,
        5 => PanelMode::SampleEdit,
        6 => PanelMode::Effects,
        7 => PanelMode::EffectsEdit,
        8 => PanelMode::Global,
        9 => PanelMode::Save,
        10 => PanelMode::Load,
        value => PanelMode::Other(value),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_plain_page_pair_uses_only_rom_navigation_slots() {
        // ROM tables in page order: indices 0..6 for Single, 0..5 for Multi.
        // None is not a navigation operation in that source screen.
        let single = [[
            Some(0),
            Some(1),
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
        ]; 6];
        let mut single = single;
        single[4][6] = None; // DISK F7 is not RNUM.
        single[5][5] = None; // DEL F6 is not navigation from DEL.
        single[5][6] = None;
        let multi = [[Some(0), Some(1), Some(2), Some(3), Some(4), None, Some(5)]; 5];

        for (mode, raw, slots) in [
            (PanelMode::Single, 0, single.as_slice()),
            (PanelMode::Multi, 2, multi.as_slice()),
        ] {
            let rnum = slots.len() as u8;
            let page = |index| {
                PanelState {
                    mode,
                    page_word: Some(u16::from_le_bytes([raw, index])),
                }
                .page()
                .unwrap()
            };
            for source in 0..=rnum {
                for target in (0..=rnum).filter(|&target| target != source) {
                    // EXIT may land on any ordinary page of the same mode.
                    for exit in 0..rnum {
                        let mut from = source;
                        for _ in 0..2 {
                            if from == target {
                                break;
                            }
                            let (key, landing) = page(from).navigation_step(page(target));
                            if from == rnum {
                                assert_eq!((key, landing), (6, None));
                                from = exit;
                            } else {
                                from = slots[usize::from(from)][usize::from(key)]
                                    .expect("must not send an action key");
                                assert_eq!(landing, Some(page(from)));
                            }
                        }
                        assert_eq!(from, target);
                    }
                }
            }
        }
    }
}
