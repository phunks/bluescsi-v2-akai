//! Shared metadata reads. CDC commands are formatted only at the transport boundary.
use crate::program::{KeygroupHeader, ProgramHeader};
use crate::{sysex, MetadataRequest};

/// CDC adapter for callers that manage their own deadlines and framing.
pub type Exchange<'a> = dyn FnMut(&str) -> Result<Vec<u8>, String> + 'a;

impl MetadataRequest {
    /// Corresponding BlueSCSI text command, without the line terminator.
    pub fn cdc_command(self) -> String {
        match self {
            Self::Status => "STAT".into(),
            Self::Programs => "PLIST".into(),
            Self::Samples => "LIST".into(),
            Self::Global => "GDAT".into(),
            Self::Program(i) => format!("PDAT {i:02x}"),
            Self::Keygroup { program, group } => format!("KDAT {program:02x}{group:02x}"),
            Self::Sample(i) => format!("SDAT {i:04x}"),
        }
    }
}

/// Metadata transport returning raw SysEx frames, not CDC hex envelopes.
pub trait MetadataSource {
    fn frame(&mut self, request: MetadataRequest) -> Result<Vec<u8>, String>;
}

impl MetadataSource for Exchange<'_> {
    fn frame(&mut self, request: MetadataRequest) -> Result<Vec<u8>, String> {
        self(&request.cdc_command())
    }
}

macro_rules! source {
    ($client:ty) => {
        impl<P: std::io::Read + std::io::Write + ?Sized> MetadataSource for $client {
            fn frame(&mut self, request: MetadataRequest) -> Result<Vec<u8>, String> {
                self.read_metadata_frame(request).map_err(|e| e.to_string())
            }
        }
    };
}
source!(crate::Scp1Client<'_, P>);
source!(crate::MidiSession<'_, '_, P>);
source!(crate::AkaiTextClient<'_, P>);

pub const ACK: &[u8] = &[0xf0, 0x47, 0, 0x16, 0x48, 0, 0xf7];

pub fn hex(verb: &str, data: &[u8]) -> String {
    crate::transfer::hex(&format!("{verb} "), data)
}

/// Send once and check the ACK. The caller must still verify live state.
pub fn send(x: &mut Exchange<'_>, verb: &str, data: &[u8]) -> Result<(), String> {
    if x(&hex(verb, data))? != ACK {
        return Err(format!("Unexpected {verb} acknowledgement"));
    }
    Ok(())
}

fn slot(index: usize) -> Result<u8, String> {
    u8::try_from(index).map_err(|_| format!("Unsupported Akai slot #{index}"))
}

pub fn program_names(x: &mut (impl MetadataSource + ?Sized)) -> Result<Vec<String>, String> {
    let reply = x.frame(MetadataRequest::Programs)?;
    let names = sysex::decode_names(&reply, 3, "PROGRAM").map_err(|e| e.to_string())?;
    if names.iter().any(String::is_empty) {
        return Err("Invalid blank name in Akai PROGRAM list".into());
    }
    Ok(names)
}

pub fn sample(
    x: &mut (impl MetadataSource + ?Sized),
    index: usize,
    expected: &str,
) -> Result<Vec<u8>, String> {
    let i = slot(index)?;
    let reply = x.frame(MetadataRequest::Sample(i))?;
    let raw = crate::sample::raw_header(&reply, i).map_err(|e| e.to_string())?;
    // Inspect even non-playable headers for administrative edits.
    if !matches!(raw[0], 3 | 0x83)
        || sysex::decode_name(&raw[3..15]).map_err(|e| e.to_string())? != expected
    {
        return Err("Sample header and list disagree".into());
    }
    Ok(raw)
}

pub fn exact(reply: &[u8], op: u8, prefix: &[u8], size: usize) -> Result<Vec<u8>, String> {
    let raw = sysex::decode_header(reply, op, prefix, size).map_err(|e| e.to_string())?;
    if raw.len() != size {
        return Err("Unexpected header size".into());
    }
    Ok(raw)
}

pub fn program(
    x: &mut (impl MetadataSource + ?Sized),
    index: usize,
    expected: &str,
) -> Result<Vec<u8>, String> {
    let i = slot(index)?;
    let raw = exact(
        &x.frame(MetadataRequest::Program(i))?,
        7,
        &[i & 15, i >> 4],
        192,
    )?;
    if ProgramHeader::new(&raw).is_none()
        || sysex::decode_name(&raw[3..15]).map_err(|e| e.to_string())? != expected
    {
        return Err("Program header and list disagree".into());
    }
    Ok(raw)
}

pub fn group(
    x: &mut (impl MetadataSource + ?Sized),
    index: usize,
    group: u8,
) -> Result<Vec<u8>, String> {
    let i = slot(index)?;
    if group > 127 {
        return Err("Invalid Keygroup index".into());
    }
    let request = MetadataRequest::Keygroup { program: i, group };
    let raw = exact(&x.frame(request)?, 9, &[i & 15, i >> 4, group], 192)?;
    if KeygroupHeader::new(&raw).is_none() {
        return Err("Unexpected Keygroup header tag".into());
    }
    Ok(raw)
}

/// An unreadable Keygroup stays at its original index.
pub struct CatalogEntry {
    pub raw: Vec<u8>,
    pub groups: Vec<Result<Vec<u8>, String>>,
}

/// Keep individual read failures, but reject the entire catalog if PLIST changed.
pub fn catalog(
    x: &mut (impl MetadataSource + ?Sized),
    names: &[String],
) -> Result<Vec<Result<CatalogEntry, String>>, String> {
    let entries = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let raw = program(x, i, n)?;
            let groups = (0..raw[42]).map(|g| group(x, i, g)).collect();
            Ok(CatalogEntry { raw, groups })
        })
        .collect();
    if program_names(x)? != names {
        return Err("Program list changed during refresh".into());
    }
    Ok(entries)
}

pub fn multi_decode(reply: &[u8], target: u8) -> Result<Vec<u8>, String> {
    let (index, kind, size) = match target {
        255 => (0, 0, 32),
        0..=15 => (target, 1, 192),
        _ => return Err("Invalid Multi target".into()),
    };
    exact(
        reply,
        0x42,
        &[index, 0, kind, 0, 0, (size & 127) as u8, (size >> 7) as u8],
        size,
    )
}

pub fn multi_read(x: &mut Exchange<'_>, target: u8) -> Result<Vec<u8>, String> {
    multi_decode(&x(&format!("MDAT {target:02x}"))?, target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_are_not_truncated() {
        let x: &mut Exchange<'_> = &mut |_| panic!("invalid selector reached transport");
        assert!(program(x, 256, "A").is_err());
        assert!(group(x, 0, 128).is_err());
        assert_eq!(MetadataRequest::Sample(255).cdc_command(), "SDAT 00ff");
        assert_eq!(
            MetadataRequest::Keygroup {
                program: 240,
                group: 127
            }
            .cdc_command(),
            "KDAT f07f"
        );
    }

    #[test]
    fn wrong_ack_is_not_retried() {
        let mut count = 0;
        assert!(send(
            &mut |cmd| {
                count += 1;
                assert_eq!(cmd, "PSET 000aff");
                Ok(sysex::NO_HEADER.to_vec())
            },
            "PSET",
            &[0, 10, 255]
        )
        .is_err());
        assert_eq!(count, 1);
    }
}
