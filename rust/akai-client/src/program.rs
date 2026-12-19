//! S2000/XL Program and Keygroup records shared by disk files and live metadata.
pub const RECORD: usize = 192;
pub const ZONE_OFFSETS: [usize; 4] = [34, 58, 82, 106];
#[derive(Clone, Copy)]
pub struct ProgramHeader<'a>(&'a [u8]);
impl<'a> ProgramHeader<'a> {
    pub fn new(raw: &'a [u8]) -> Option<Self> {
        (raw.len() == RECORD && raw[0] == 1 && raw[42] <= 128).then_some(Self(raw))
    }
    pub fn group_count(self) -> u8 {
        self.0[42]
    }
    pub fn midi_number(self) -> u8 {
        self.0[15]
    }
}
#[derive(Clone, Copy)]
pub struct KeygroupHeader<'a>(&'a [u8]);
impl<'a> KeygroupHeader<'a> {
    pub fn new(raw: &'a [u8]) -> Option<Self> {
        (raw.len() == RECORD && raw[0] == 2).then_some(Self(raw))
    }
    pub fn zones(self) -> [Zone<'a>; 4] {
        ZONE_OFFSETS.map(|at| Zone(&self.0[at..at + 24]))
    }
}
#[derive(Clone, Copy)]
pub struct Zone<'a>(&'a [u8]);
impl<'a> Zone<'a> {
    pub fn name(self) -> &'a [u8] {
        &self.0[..12]
    }
    pub fn is_empty(self) -> bool {
        self.name() == [10; 12]
    }
    pub fn address(self) -> [u8; 2] {
        [self.0[22], self.0[23]]
    }
    pub fn pan(self) -> i8 {
        self.0[18] as i8
    }
    pub fn velocity(self) -> (u8, u8) {
        (self.0[12], self.0[13])
    }
}
pub mod empty_headers {
    // Baseline CD3000XL headers. Creation paths set the name, MIDI number and note
    // range before sending them; no resident template or sampler address is needed.
    pub const PROGRAM: [u8; 192] = {
        let mut bytes = [0; 192];
        let prefix = [
            1, 0, 0, 32, 29, 30, 10, 33, 25, 28, 21, 10, 10, 10, 10, 0, 0, 31, 1, 60, 60, 0, 255,
            99, 0, 80, 20, 0, 0, 1, 99, 0, 0, 50, 0, 0, 30, 0, 0, 2, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10, 10, 10, 0, 0, 0, 0, 0, 50, 0, 0, 2, 0, 0, 8, 6,
            12, 6, 3, 6, 6, 6, 5, 8, 10, 10, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 8, 14, 0, 8, 8, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 25,
        ];
        bytes.split_at_mut(prefix.len()).0.copy_from_slice(&prefix);
        bytes
    };

    pub const KEYGROUP: [u8; 192] = [
        2, 0, 0, 60, 60, 0, 0, 99, 0, 0, 0, 0, 25, 50, 99, 45, 0, 0, 0, 0, 0, 50, 99, 45, 0, 0, 0,
        0, 25, 0, 1, 4, 255, 255, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 0, 127, 0, 0, 0,
        0, 0, 0, 255, 255, 255, 255, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 0, 0, 0, 0, 0,
        0, 0, 0, 255, 255, 255, 255, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 0, 0, 0, 0, 0,
        0, 0, 0, 255, 255, 255, 255, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 0, 0, 0, 0, 0,
        0, 0, 0, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        50, 0, 0, 0, 0, 0, 99, 50, 99, 0, 255, 0, 25, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 99,
        0, 0, 99, 50, 99, 0, 99, 45, 0, 0, 0, 0, 0, 25,
    ];
}
pub struct Field {
    pub name: String,
    offset: usize,
    lo: i64,
    hi: i64,
    extra: Option<i64>,
    width: usize,
}

impl Field {
    pub fn bounds(&self) -> (i64, i64, Option<i64>) {
        (self.lo, self.hi, self.extra)
    }

    pub fn read(&self, bytes: &[u8]) -> i64 {
        let raw = if self.width == 1 {
            u16::from(bytes[self.offset])
        } else {
            u16::from_le_bytes([bytes[self.offset], bytes[self.offset + 1]])
        };
        if self.lo >= 0 {
            raw as i64
        } else if self.width == 1 {
            i64::from(raw as i8)
        } else {
            i64::from(raw as i16)
        }
    }
    pub fn range(&self) -> String {
        match self.extra {
            Some(extra) if self.lo == self.hi => format!("{} or {extra}", self.lo),
            Some(extra) => format!("{}–{} or {extra}", self.lo, self.hi),
            None => format!("{}–{}", self.lo, self.hi),
        }
    }
    pub fn write(&self, raw: &mut [u8], value: &str) -> Result<(), String> {
        let hi = self.extra.unwrap_or(self.hi);
        let n = value
            .parse::<i64>()
            .ok()
            .filter(|n| (self.lo..=hi).contains(n))
            .ok_or_else(|| format!("Enter an integer in {}–{hi}, not {value:?}", self.lo))?;
        self.set(raw, n)
    }
    pub fn set(&self, raw: &mut [u8], n: i64) -> Result<(), String> {
        if !(self.lo..=self.hi).contains(&n) && self.extra != Some(n) {
            return Err(format!("Expected {}", self.range()));
        }
        if raw.len() < self.offset + self.width {
            return Err("Truncated header".into());
        }
        raw[self.offset..self.offset + self.width].copy_from_slice(&n.to_le_bytes()[..self.width]);
        Ok(())
    }
}

type Spec = (&'static str, usize, i64, i64);
// Offsets and conservative ranges from bluescsi_akai_fields.py (S2000 / XL).
const PROGRAM: &[Spec] = &[
    ("midi-program", 15, 0, 128),
    ("midi-channel-raw", 16, 0, 15),
    ("polyphony", 17, 0, 31),
    ("priority", 18, 0, 3),
    ("program-note-low", 19, 0, 127),
    ("program-note-high", 20, 0, 127),
    ("output-raw", 22, 0, 7),
    ("stereo-level", 23, 0, 99),
    ("program-pan", 24, -50, 50),
    ("program-level", 25, 0, 99),
    ("velocity-to-level", 26, -50, 50),
    ("lfo2-rate", 29, 0, 99),
    ("lfo2-depth", 30, 0, 99),
    ("lfo2-delay", 31, 0, 99),
    ("lfo1-rate", 33, 0, 99),
    ("lfo1-depth", 34, 0, 99),
    ("lfo1-delay", 35, 0, 99),
    ("lfo1-wheel", 36, 0, 99),
    ("lfo1-pressure", 37, 0, 99),
    ("lfo1-velocity", 38, 0, 99),
    ("bend-up", 39, 0, 12),
    ("pressure-to-pitch", 40, -50, 50),
    ("keygroup-crossfade", 41, 0, 1),
    ("lfo1-desync", 59, 0, 1),
    ("voice-stealing", 61, 0, 1),
    ("soft-level", 62, 0, 99),
    ("soft-attack", 63, 0, 99),
    ("soft-filter", 64, 0, 99),
    ("program-tune-fine", 66, -50, 50),
    ("output-level", 70, 0, 99),
    ("legato", 72, 0, 1),
    ("bend-down-raw", 73, 0, 12),
    ("bend-mode", 74, 0, 1),
    ("transpose", 75, -50, 50),
    ("lfo1-wave", 97, 0, 2),
    ("lfo2-wave", 98, 0, 2),
    ("lfo2-retrigger", 102, 0, 1),
    ("portamento-time", 110, 0, 99),
    ("portamento-type", 111, 0, 1),
    ("portamento-enable", 112, 0, 1),
    ("program-fx-bus", 113, 0, 4),
];
const KEYGROUP: &[Spec] = &[
    ("kg-note-low", 3, 0, 127),
    ("kg-note-high", 4, 0, 127),
    ("kg-tune-fine", 6, -50, 50),
    ("cutoff", 7, 0, 99),
    ("filter-key-track", 8, -50, 50),
    ("filter-velocity", 9, -50, 50),
    ("filter-pressure", 10, -50, 50),
    ("filter-env", 11, -50, 50),
    ("attack", 12, 0, 99),
    ("decay", 13, 0, 99),
    ("sustain", 14, 0, 99),
    ("release", 15, 0, 99),
    ("env1-velocity-attack", 16, -50, 50),
    ("env1-velocity-release", 17, -50, 50),
    ("env1-off-velocity-release", 18, -50, 50),
    ("env1-key-decay-release", 19, -50, 50),
    ("env2-rate1", 20, 0, 99),
    ("env2-rate3", 21, 0, 99),
    ("env2-level3", 22, 0, 99),
    ("env2-rate4", 23, 0, 99),
    ("env2-velocity-attack", 24, -50, 50),
    ("env2-velocity-release", 25, -50, 50),
    ("env2-off-velocity-release", 26, -50, 50),
    ("env2-key-decay-release", 27, -50, 50),
    ("env2-velocity-level", 28, -50, 50),
    ("velocity-crossfade", 30, 0, 1),
    ("resonance", 149, 0, 8),
    ("lfo1-to-pitch", 150, -50, 50),
    ("mod-filter1-amount", 151, -50, 50),
    ("mod-filter2-amount", 152, -50, 50),
    ("mod-filter3-amount", 153, -50, 50),
    ("mod-pitch-amount", 154, -50, 50),
    ("mod-amp3-amount", 155, -50, 50),
    ("env2-level1", 156, 0, 99),
    ("env2-rate2", 157, 0, 99),
    ("env2-level2", 158, 0, 99),
    ("env2-level4", 159, 0, 99),
    ("mute-group-raw", 160, 0, 31),
    ("keygroup-fx-bus", 161, 0, 5),
    ("keygroup-fx-send", 162, 0, 99),
];

pub fn fields(keygroup: bool) -> Vec<Field> {
    let make = |name: String, offset, lo, hi, width| {
        let extra = matches!(
            name.as_str(),
            "output-raw" | "midi-channel-raw" | "mute-group-raw"
        )
        .then_some(255);
        Field {
            name,
            offset,
            lo,
            hi,
            extra,
            width,
        }
    };
    let mut result: Vec<_> = (if keygroup { KEYGROUP } else { PROGRAM })
        .iter()
        .map(|&(name, at, lo, hi)| make(name.into(), at, lo, hi, 1))
        .collect();
    if keygroup {
        for zone in 1..=4 {
            let base = ZONE_OFFSETS[zone - 1];
            for (name, at, lo, hi) in [
                ("velocity-low", 12, 0, 127),
                ("velocity-high", 13, 0, 127),
                ("tune-fine", 15, -50, 50),
                ("level", 16, -50, 50),
                ("filter", 17, -50, 50),
                ("pan", 18, -50, 50),
                ("playback", 19, 0, 4),
            ] {
                result.push(make(format!("zone{zone}-{name}"), base + at, lo, hi, 1));
            }
            result.push(make(format!("zone{zone}-fixed-pitch"), 131 + zone, 0, 1, 1));
            result.push(make(
                format!("zone{zone}-velocity-start"),
                138 + 2 * zone,
                -9999,
                9999,
                2,
            ));
        }
    } else {
        for (i, name) in [
            "pan1",
            "pan2",
            "pan3",
            "amp1",
            "amp2",
            "lfo-rate",
            "lfo-depth",
            "lfo-delay",
            "filter1",
            "filter2",
            "filter3",
            "pitch",
            "amp3",
        ]
        .into_iter()
        .enumerate()
        {
            result.push(make(format!("mod-{name}-source"), 76 + i, 0, 13, 1));
            if i < 8 {
                result.push(make(format!("mod-{name}-amount"), 89 + i, -50, 50, 1));
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_individual_output_accepts_eight_outputs_and_off_only() {
        let output = fields(false)
            .into_iter()
            .find(|field| field.name == "output-raw")
            .unwrap();
        let mut raw = [0; 192];
        for value in (0..=7).chain([255]) {
            output.write(&mut raw, &value.to_string()).unwrap();
            assert_eq!(output.read(&raw), value);
        }
        for value in ["-1", "8", "254", "256"] {
            assert!(output.write(&mut raw, value).is_err());
        }
        assert_eq!(raw[22], 255);
    }
}
