use crate::{panel, sample};
use std::io;

/// Sampler detection result, not a physical inventory of installed parts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Presence {
    /// The sampler reports that the option is available.
    Present,
    /// The sampler reports that the option is unavailable.
    Absent,
    /// No supported probe supplied a conclusive result.
    #[default]
    Unknown,
}

impl Presence {
    /// Return the lowercase detection label: `present`, `absent`, or `unknown`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Absent => "absent",
            Self::Unknown => "unknown",
        }
    }

    fn from_detected(detected: bool) -> Self {
        if detected {
            Self::Present
        } else {
            Self::Absent
        }
    }
}

/// RSTAT memory counters and read-only XL option detection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwareStatus {
    /// Total addressable sample RAM, in bytes.
    pub sample_ram_total_bytes: u32,
    /// Currently unused sample RAM, in bytes.
    pub sample_ram_free_bytes: u32,
    /// The two OS version bytes from STAT, in wire order.
    pub stat_version_raw: [u8; 2],
    /// Whether the sampler detects the EB16 effects option.
    pub eb16: Presence,
    /// Whether the sampler detects the second filter option.
    pub second_filter: Presence,
    /// Digital I/O functionality; does not identify the actual expansion board.
    pub digital_io: Presence,
}

pub(crate) fn read(
    mut metadata: impl FnMut(u8, &[u8]) -> io::Result<Vec<u8>>,
) -> io::Result<HardwareStatus> {
    let reply = metadata(0, &[])?;
    let (memory, total_bytes, version) = sample::stat(&reply)?;
    let mut status = HardwareStatus {
        sample_ram_total_bytes: total_bytes,
        sample_ram_free_bytes: memory.free_bytes,
        stat_version_raw: version,
        eb16: Presence::Unknown,
        second_filter: Presence::Unknown,
        digital_io: Presence::Unknown,
    };
    // Tested on S3000XL 1.50 and CD3000XL 2.00. STAT identifies an OS
    // version, not a model: the caller must opt in for a compatible XL.
    if !matches!(status.stat_version_raw, [0x32, 0x10] | [0, 0x11]) {
        return Ok(status);
    }
    let mut flag = |index| {
        let register = [index, 0, 1, 0, 0, 1, 0];
        let reply = metadata(panel::REQUEST_OPCODE, &register)?;
        if reply == sample::NO_HEADER {
            return Ok(None);
        }
        panel::register_value(&reply, &register).map(Some)
    };
    let boolean = |value| match value {
        Some(n @ (0 | 1)) => Presence::from_detected(n == 1),
        _ => Presence::Unknown,
    };
    status.digital_io =
        flag(18)?.map_or(Presence::Unknown, |n| Presence::from_detected(n & 1 != 0));
    status.second_filter = boolean(flag(73)?);
    status.eb16 = boolean(flag(74)?);
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(opcode: u8, data: &[u8]) -> Vec<u8> {
        [&[0xf0, 0x47, 0, opcode, 0x48], data, &[0xf7]].concat()
    }

    fn stat(version: [u8; 2]) -> Vec<u8> {
        reply(
            1,
            &[&version[..], &[10, 0, 5, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0]].concat(),
        )
    }

    #[test]
    fn reports_only_supported_and_validated_register_values() {
        let mut reads = vec![];
        let status = read(|op, body| {
            reads.push((op, body.to_vec()));
            Ok(match body.first() {
                None => stat([0, 0x11]),
                Some(18) => reply(0x34, &[body, &[3, 0]].concat()),
                Some(73) => reply(0x34, &[body, &[0, 0]].concat()),
                Some(74) => reply(0x34, &[body, &[2, 0]].concat()),
                _ => unreachable!(),
            })
        })
        .unwrap();
        assert_eq!(
            reads,
            vec![
                (0, vec![]),
                (0x33, vec![18, 0, 1, 0, 0, 1, 0]),
                (0x33, vec![73, 0, 1, 0, 0, 1, 0]),
                (0x33, vec![74, 0, 1, 0, 0, 1, 0])
            ]
        );
        assert_eq!(status.digital_io, Presence::Present);
        assert_eq!(status.second_filter, Presence::Absent);
        assert_eq!(status.eb16, Presence::Unknown);
        assert_eq!(
            (status.sample_ram_free_bytes, status.sample_ram_total_bytes),
            (256, 512)
        );
        let unsupported = read(|op, _| {
            assert_eq!(op, 0);
            Ok(stat([0x34, 0x10]))
        })
        .unwrap();
        assert_eq!(unsupported.digital_io, Presence::Unknown);
        assert_eq!(unsupported.second_filter, Presence::Unknown);
        assert_eq!(unsupported.eb16, Presence::Unknown);
    }
}
impl HardwareStatus {
    /// Whether the client's Single-mode effects read path is supported (XL OS 1.50 with EB16 detected).
    pub fn supports_single_effects(&self) -> bool {
        self.stat_version_raw == [50, 16] && self.eb16 == Presence::Present
    }
}
