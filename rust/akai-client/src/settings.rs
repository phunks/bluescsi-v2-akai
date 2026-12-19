//! AKAI Global settings and hardware-status decoding.

use crate::{
    metadata::{self, Exchange},
    Capability, HardwareStatus, Presence,
};

/// How the sampler reacts to MIDI Program Change messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramChangeReception {
    /// Program Change reception is disabled.
    Off,
    /// Program Change messages are accepted on every MIDI channel.
    Omni,
    /// Program Change messages are accepted on the given one-based MIDI channel.
    Channel(u8),
}

/// Known fields of the AKAI Global settings block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobalSettings {
    /// Program Change reception, or `None` for an unrecognized encoding.
    pub program_change: Option<ProgramChangeReception>,
    /// Master tune in semitones, or `None` when outside `-50..=50`.
    pub master_tune: Option<i8>,
    /// Fine tune in cents, or `None` when outside `-50..=50`.
    pub fine_tune: Option<i8>,
}

/// Read Global settings over CDC, returning `Ok(None)` on firmware without `GDATCAPS`.
pub fn read_global(
    mut exchange: impl FnMut(&str) -> Result<Vec<u8>, String>,
) -> Result<Option<GlobalSettings>, String> {
    match exchange(Capability::GlobalRead.probe())?.as_slice() {
        reply if reply == Capability::GlobalRead.reply() => {}
        b"ERR invalid-command" => return Ok(None),
        reply => {
            return Err(format!(
                "GDATCAPS: {}",
                String::from_utf8_lossy(&reply[..reply.len().min(120)])
            ));
        }
    }

    decode_global(&exchange("GDAT")?).map(Some)
}

/// Decode the 48-byte nibble-encoded Global block from a `GDAT` or `RMDATA` reply.
pub fn global_bytes(reply: &[u8]) -> Result<Vec<u8>, String> {
    let data = crate::sysex::decode_header(reply, 0x11, &[], 48).map_err(|e| e.to_string())?;
    if data.len() != 48 {
        return Err("Unexpected Akai Global block length".into());
    }
    Ok(data)
}

/// Decode the known fields of a `GDAT` or `RMDATA` reply.
pub fn decode_global(reply: &[u8]) -> Result<GlobalSettings, String> {
    let data = global_bytes(reply)?;
    let program_change = match (data[0], data[1], data[2]) {
        (_, 0 | 1, 0) => Some(ProgramChangeReception::Off),
        (_, 1, 1) => Some(ProgramChangeReception::Omni),
        (channel @ 0..=15, 0, 1) => Some(ProgramChangeReception::Channel(channel + 1)),
        _ => None,
    };
    let tune = |value| (-50..=50).contains(&value).then_some(value as i8);
    Ok(GlobalSettings {
        program_change,
        master_tune: tune(i16::from(data[7] as i8) - 9),
        fine_tune: tune(i16::from(data[6]) - 50),
    })
}

/// Hardware report decoded from the CDC `HWSTAT` JSON reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CdcHardware {
    /// Total addressable sample RAM, in bytes.
    pub total: u64,
    /// Currently unused sample RAM, in bytes.
    pub free: u64,
    /// The two OS version bytes from STAT, in wire order.
    pub version: [u8; 2],
    /// Board names in report order and their detected presence.
    pub boards: [(&'static str, Presence); 5],
}

impl CdcHardware {
    /// Format the CDC hardware report used by the Hardware status tool.
    pub fn summary(&self) -> String {
        use std::fmt::Write as _;

        let [version_lo, version_hi] = self.version;
        let mut result = format!(
            "Sample RAM: {} / {} bytes free\nSTAT version (raw): {version_lo} {version_hi}",
            self.free, self.total
        );
        for &(board, state) in &self.boards {
            write!(
                result,
                "\n{}: {}",
                board.to_ascii_uppercase(),
                state.as_str()
            )
            .unwrap();
        }
        result
    }
}

/// Decode and validate a CDC `HWSTAT` JSON reply.
pub fn decode_hardware(reply: &[u8]) -> Result<CdcHardware, String> {
    let data: serde_json::Value = serde_json::from_slice(
        reply
            .strip_prefix(b"OK ")
            .ok_or_else(|| format!("HWSTAT: {}", String::from_utf8_lossy(reply)))?,
    )
    .map_err(|e| format!("Invalid HWSTAT JSON: {e}"))?;
    let total = data["sample_ram_total_bytes"]
        .as_u64()
        .ok_or("Missing total RAM")?;
    let free = data["sample_ram_free_bytes"]
        .as_u64()
        .ok_or("Missing free RAM")?;
    if total == 0 || free > total {
        return Err("Inconsistent HWSTAT RAM counters".into());
    }
    let version = data["stat_version_raw"]
        .as_array()
        .filter(|v| v.len() == 2 && v.iter().all(|b| b.as_u64().is_some_and(|n| n < 128)))
        .ok_or("Invalid STAT version bytes")?;
    let version = [
        version[0].as_u64().unwrap() as u8,
        version[1].as_u64().unwrap() as u8,
    ];
    let mut boards =
        ["eb16", "ib304f", "ibm208p", "simm", "flash_rom"].map(|key| (key, Presence::Unknown));
    for (key, state) in &mut boards {
        *state = match data["boards"][*key].as_str() {
            Some("unknown") => Presence::Unknown,
            Some("present") => Presence::Present,
            Some("absent") => Presence::Absent,
            _ => return Err("Missing or invalid board status".into()),
        };
    }
    Ok(CdcHardware {
        total,
        free,
        version,
        boards,
    })
}

/// Format a typed SCP1 `HardwareStatus` for the Hardware status tool.
pub fn xl_hardware_summary(status: &HardwareStatus) -> String {
    let [version_lo, version_hi] = status.stat_version_raw;
    format!(
        "Sample RAM: {} / {} bytes free\nSTAT version (raw): {version_lo} {version_hi}\n\
         EB16: {}\nIB304F / second filter: {}\nDigital I/O (IBM208P): {}\n\
         SIMM: unknown\nFLASH_ROM: unknown",
        status.sample_ram_free_bytes,
        status.sample_ram_total_bytes,
        status.eb16.as_str(),
        status.second_filter.as_str(),
        status.digital_io.as_str(),
    )
}

/// Send `GSET` for a complete 48-byte before/after image and verify both replies.
pub fn write_global(
    exchange: &mut Exchange<'_>,
    before: &[u8],
    after: &[u8],
) -> Result<(), String> {
    if before.len() != 48 || after.len() != 48 {
        return Err("Unexpected Akai Global block length".into());
    }
    let reply = exchange(&metadata::hex("GSET", &[before, after].concat()))?;
    if global_bytes(&reply)? != after || global_bytes(&exchange("GDAT")?)? != after {
        return Err("Global readback mismatch".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(opcode: u8, data: &[u8]) -> Vec<u8> {
        let mut reply = vec![0xf0, 0x47, 0, opcode, 0x48];
        reply.extend_from_slice(data);
        reply.push(0xf7);
        reply
    }

    fn encode_nibbles(data: &[u8]) -> Vec<u8> {
        crate::sysex::encode_nibbles(data).collect()
    }

    #[test]
    fn global_decodes_known_fields_and_keeps_unknown_encodings_distinct() {
        use ProgramChangeReception::*;

        for (prefix, reception) in [
            ([15, 0, 1], Some(Channel(16))),
            ([255, 1, 1], Some(Omni)),
            ([255, 0, 0], Some(Off)),
            ([16, 0, 1], None),
            ([0, 1, 2], None),
        ] {
            let mut bytes = [0; 48];
            bytes[..3].copy_from_slice(&prefix);
            bytes[6] = if reception.is_some() { 100 } else { 101 };
            bytes[7] = if reception.is_some() { 215 } else { 214 };
            assert_eq!(
                decode_global(&frame(0x11, &encode_nibbles(&bytes))),
                Ok(GlobalSettings {
                    program_change: reception,
                    master_tune: reception.is_some().then_some(-50),
                    fine_tune: reception.is_some().then_some(50),
                })
            );
        }
    }

    #[test]
    fn global_rejects_malformed_blocks() {
        let mut bad_nibble = [0; 96];
        bad_nibble[0] = 16;
        for reply in [
            frame(0x11, &encode_nibbles(&[0; 47])),
            frame(0x11, &encode_nibbles(&[0; 49])),
            frame(0x12, &encode_nibbles(&[0; 48])),
            frame(0x11, &bad_nibble),
            frame(0x11, &[0; 95]),
        ] {
            assert!(global_bytes(&reply).is_err());
            assert!(decode_global(&reply).is_err());
        }
    }

    #[test]
    fn read_global_checks_capability_before_reading_the_block() {
        let mut requests = Vec::new();
        let settings = read_global(|command| {
            requests.push(command.to_string());
            Ok(if command == "GDATCAPS" {
                b"AKAI-GLOBAL-READ-1".to_vec()
            } else {
                let mut bytes = [0; 48];
                bytes[6] = 50;
                bytes[7] = 9;
                frame(0x11, &encode_nibbles(&bytes))
            })
        });
        assert_eq!(requests, ["GDATCAPS", "GDAT"]);
        assert_eq!(
            settings,
            Ok(Some(GlobalSettings {
                program_change: Some(ProgramChangeReception::Off),
                master_tune: Some(0),
                fine_tune: Some(0),
            }))
        );

        for (reply, expected) in [
            (&b"ERR invalid-command"[..], Ok(None)),
            (&b"ERR initiator-id-must-be-7"[..], Err(())),
            (&b"AKAI-GLOBAL-READ-2"[..], Err(())),
        ] {
            let mut requests = Vec::new();
            let result = read_global(|command| {
                requests.push(command.to_string());
                Ok(reply.to_vec())
            });
            assert_eq!(requests, ["GDATCAPS"]);
            assert_eq!(result.map_err(|_| ()), expected);
        }
    }

    #[test]
    fn hardware_decodes_report_and_rejects_invalid_status() {
        let good = br#"OK {"sample_ram_total_bytes":25165824,"sample_ram_free_bytes":24901632,"stat_version_raw":[52,16],"boards":{"eb16":"present","ib304f":"absent","ibm208p":"unknown","simm":"unknown","flash_rom":"unknown"}}"#;
        let report = decode_hardware(good).unwrap();
        assert_eq!(report.total, 25_165_824);
        assert_eq!(report.free, 24_901_632);
        assert_eq!(report.version, [52, 16]);
        assert_eq!(
            report.boards,
            [
                ("eb16", Presence::Present),
                ("ib304f", Presence::Absent),
                ("ibm208p", Presence::Unknown),
                ("simm", Presence::Unknown),
                ("flash_rom", Presence::Unknown),
            ]
        );
        assert_eq!(
            report.summary(),
            "Sample RAM: 24901632 / 25165824 bytes free\nSTAT version (raw): 52 16\n\
             EB16: present\nIB304F: absent\nIBM208P: unknown\nSIMM: unknown\nFLASH_ROM: unknown"
        );

        for bad in [
            &b"ERR unsupported-stat-layout"[..],
            &b"OK {}"[..],
            &b"OK {"[..],
            br#"OK {"sample_ram_total_bytes":0,"sample_ram_free_bytes":0,"stat_version_raw":[1,2],"boards":{"eb16":"unknown","ib304f":"unknown","ibm208p":"unknown","simm":"unknown","flash_rom":"unknown"}}"#,
            br#"OK {"sample_ram_total_bytes":10,"sample_ram_free_bytes":11,"stat_version_raw":[1,2],"boards":{"eb16":"unknown","ib304f":"unknown","ibm208p":"unknown","simm":"unknown","flash_rom":"unknown"}}"#,
            br#"OK {"sample_ram_total_bytes":10,"sample_ram_free_bytes":5,"stat_version_raw":[1],"boards":{"eb16":"unknown","ib304f":"unknown","ibm208p":"unknown","simm":"unknown","flash_rom":"unknown"}}"#,
            br#"OK {"sample_ram_total_bytes":10,"sample_ram_free_bytes":5,"stat_version_raw":[1,128],"boards":{"eb16":"unknown","ib304f":"unknown","ibm208p":"unknown","simm":"unknown","flash_rom":"unknown"}}"#,
            br#"OK {"sample_ram_total_bytes":10,"sample_ram_free_bytes":5,"stat_version_raw":[1,2],"boards":{"eb16":"unknown","ib304f":"unknown","ibm208p":"unknown","simm":"unknown"}}"#,
            br#"OK {"sample_ram_total_bytes":10,"sample_ram_free_bytes":5,"stat_version_raw":[1,2],"boards":{"eb16":"unknown","ib304f":"unknown","ibm208p":"unknown","simm":"invalid","flash_rom":"unknown"}}"#,
        ] {
            assert!(decode_hardware(bad).is_err());
        }
    }

    #[test]
    fn xl_hardware_summary_preserves_unknown_boards() {
        let status = HardwareStatus {
            sample_ram_total_bytes: 2000,
            sample_ram_free_bytes: 1000,
            stat_version_raw: [1, 2],
            eb16: Presence::Unknown,
            second_filter: Presence::Present,
            digital_io: Presence::Absent,
        };
        assert_eq!(
            xl_hardware_summary(&status),
            "Sample RAM: 1000 / 2000 bytes free\nSTAT version (raw): 1 2\n\
             EB16: unknown\nIB304F / second filter: present\nDigital I/O (IBM208P): absent\n\
             SIMM: unknown\nFLASH_ROM: unknown"
        );
    }

    #[test]
    fn write_global_verifies_echo_and_fresh_readback() {
        let before = [0u8; 48];
        let mut after = before;
        after[7] = (-41i8) as u8;
        let command = metadata::hex("GSET", &[before.as_slice(), after.as_slice()].concat());
        let mut verified = Vec::new();
        write_global(
            &mut |request| {
                verified.push(request.to_string());
                Ok(if request == command {
                    frame(0x11, &encode_nibbles(&after))
                } else {
                    assert_eq!(request, "GDAT");
                    frame(0x11, &encode_nibbles(&after))
                })
            },
            &before,
            &after,
        )
        .unwrap();
        assert_eq!(verified, [command.clone(), "GDAT".into()]);

        let mut requests = Vec::new();
        let result = write_global(
            &mut |request| {
                requests.push(request.to_string());
                Ok(if request == command {
                    frame(0x11, &encode_nibbles(&before))
                } else {
                    assert_eq!(request, "GDAT");
                    frame(0x11, &encode_nibbles(&after))
                })
            },
            &before,
            &after,
        );
        assert_eq!(result, Err("Global readback mismatch".into()));
        assert_eq!(requests, [command]);

        assert!(write_global(
            &mut |_| panic!("invalid block length reached transport"),
            &[],
            &after
        )
        .is_err());
    }
}
