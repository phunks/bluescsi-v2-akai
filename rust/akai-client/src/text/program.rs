use std::{fmt, io};

use super::AkaiTextClient;
use crate::{invalid, sample, PanelMode};

/// Identity of a resident Program resolved from the Single-mode MIDI Program number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramId {
    /// Volatile, zero-based PLIST index (not the MIDI Program number).
    pub index: u8,
    /// Display name with trailing padding removed and unknown characters shown as `?`.
    pub name: String,
    /// Zero-based MIDI Program number; the panel displays this value plus one.
    pub midi_program_raw: u8,
}

/// Failure to resolve the current Program in [`AkaiTextClient::read_single_program`].
#[derive(Debug)]
pub enum ReadError {
    /// The caller could not confirm the front-panel mode.
    UnknownPanelMode,
    /// An I/O error or invalid reply prevented the Program scan.
    Read(io::Error),
    /// No resident Program has the selected zero-based MIDI Program number.
    NoMatchingProgram(u8),
    /// Multiple resident Programs have the selected zero-based MIDI Program number.
    AmbiguousProgram(u8),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownPanelMode => f.write_str("AKAI front-panel mode could not be confirmed"),
            Self::Read(error) => error.fmt(f),
            Self::NoMatchingProgram(number) => {
                write!(f, "no resident PROGRAM matches MIDI Program {number}")
            }
            Self::AmbiguousProgram(number) => {
                write!(f, "multiple resident PROGRAMs match MIDI Program {number}")
            }
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            _ => None,
        }
    }
}

impl<'a, P: io::Read + io::Write + ?Sized> AkaiTextClient<'a, P> {
    /// Read the current Single-family Program given a confirmed panel mode,
    /// for example from [`Self::panel_mode`].
    /// Neither GDAT nor a successful MDAT distinguishes SINGLE from MULTI.
    /// Keep the mode, selected number and RAM inventory unchanged during the scan.
    /// `Ok(None)` is reserved for confirmed non-SINGLE mode.
    pub fn read_single_program(&mut self, mode: PanelMode) -> Result<Option<ProgramId>, ReadError> {
        match mode {
            PanelMode::Single | PanelMode::SingleEdit => {}
            PanelMode::Unknown => return Err(ReadError::UnknownPanelMode),
            _ => return Ok(None),
        }

        let number = self
            .metadata("GDAT", selected_number)
            .map_err(ReadError::Read)?;
        let names = self
            .metadata("PLIST", program_names)
            .map_err(ReadError::Read)?;
        let mut matching = None;
        for (index, name) in names.chunks_exact(12).enumerate() {
            let index = index as u8;
            let raw = self
                .metadata(&format!("PDAT {index:02x}"), |reply| {
                    program_number(reply, index, name)
                })
                .map_err(ReadError::Read)?;
            if raw == number {
                if matching.is_some() {
                    return Err(ReadError::AmbiguousProgram(number));
                }
                matching = Some(ProgramId {
                    index,
                    name: sample::display_name(name),
                    midi_program_raw: number,
                });
            }
        }
        matching
            .map(Some)
            .ok_or(ReadError::NoMatchingProgram(number))
    }
}

fn selected_number(reply: &[u8]) -> io::Result<u8> {
    let data = crate::settings::global_bytes(reply).map_err(invalid)?;
    if data.len() != 48 || data[3] > 127 {
        return Err(invalid("invalid AKAI Global block length or SELPNM"));
    }
    Ok(data[3])
}

fn program_names(reply: &[u8]) -> io::Result<Vec<u8>> {
    let data = sample::payload(reply, 0x03)?;
    if data.len() < 2 {
        return Err(invalid("missing AKAI Program count"));
    }
    let count = sample::septet_value(&data[..2]) as usize;
    if count > 256 || data.len() - 2 != 12 * count {
        return Err(invalid("invalid AKAI Program list length"));
    }
    Ok(data[2..].to_vec())
}

fn program_number(reply: &[u8], index: u8, expected_name: &[u8]) -> io::Result<u8> {
    let nibbles = sample::payload(reply, 0x07)?
        .strip_prefix(&[index & 15, index >> 4][..])
        .ok_or_else(|| invalid("unexpected AKAI Program index"))?;
    let data = sample::decode_nibbles(nibbles, 0)?;
    if data.len() < 0x2b || data[0] != 1 || &data[3..15] != expected_name {
        return Err(invalid("AKAI Program header does not match PLIST"));
    }
    Ok(data[15])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fmt::Write as _, io::Cursor};

    struct Port(Cursor<Vec<u8>>, Vec<u8>);

    impl io::Read for Port {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.0.read(out)
        }
    }

    impl io::Write for Port {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.1.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    const A: [u8; 12] = [11, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10];
    const B: [u8; 12] = [12, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10];

    fn nibble_encode(bytes: &[u8]) -> Vec<u8> {
        bytes.iter().flat_map(|b| [b & 15, b >> 4]).collect()
    }

    fn frame(opcode: u8, payload: &[u8]) -> String {
        let mut line = String::from("OK ");
        for byte in [0xf0, 0x47, 0, opcode, 0x48]
            .into_iter()
            .chain(payload.iter().copied())
            .chain([0xf7])
        {
            write!(line, "{byte:02x}").unwrap();
        }
        line.push('\n');
        line
    }

    fn gdat(number: u8) -> String {
        let mut data = [0; 48];
        data[3] = number;
        frame(0x11, &nibble_encode(&data))
    }

    fn pdat(index: u8, name: &[u8; 12], number: u8) -> String {
        let mut header = [0; 192];
        header[0] = 1;
        header[3..15].copy_from_slice(name);
        header[15] = number;
        let mut data = vec![index & 15, index >> 4];
        data.extend(nibble_encode(&header));
        frame(0x07, &data)
    }

    fn run(mode: PanelMode, replies: String) -> (Result<Option<ProgramId>, ReadError>, Vec<u8>) {
        let input = format!("AKAI-INFO-1\n{replies}");
        let mut port = Port(Cursor::new(input.into_bytes()), Vec::new());
        let result = AkaiTextClient::connect(&mut port)
            .unwrap()
            .read_single_program(mode);
        (result, port.1)
    }

    #[test]
    fn selected_number_is_not_the_list_index() {
        let list = frame(0x03, &[&[2, 0][..], &A, &B].concat());
        for mode in [PanelMode::Single, PanelMode::SingleEdit] {
            let (result, sent) = run(
                mode,
                gdat(127) + &list + &pdat(0, &A, 0) + &pdat(1, &B, 127),
            );
            assert_eq!(
                result.unwrap(),
                Some(ProgramId {
                    index: 1,
                    name: "B".into(),
                    midi_program_raw: 127
                })
            );
            assert_eq!(sent, b"INFOCAPS\nGDAT\nPLIST\nPDAT 00\nPDAT 01\n");
        }
    }

    #[test]
    fn skips_io_without_confirmed_single_mode() {
        for mode in [
            PanelMode::NotSingle,
            PanelMode::Multi,
            PanelMode::MultiEdit,
            PanelMode::Sample,
            PanelMode::Global,
            PanelMode::Other(11),
        ] {
            let (result, sent) = run(mode, String::new());
            assert_eq!(result.unwrap(), None);
            assert_eq!(sent, b"INFOCAPS\n");
        }
        let (result, sent) = run(PanelMode::Unknown, String::new());
        assert!(matches!(result, Err(ReadError::UnknownPanelMode)));
        assert_eq!(sent, b"INFOCAPS\n");
    }

    #[test]
    fn lookup_failures_are_not_non_single_mode() {
        let list = frame(0x03, &[&[2, 0][..], &A, &B].concat());
        let replies = gdat(127) + &list + &pdat(0, &A, 0);
        assert!(matches!(
            run(PanelMode::Single, replies.clone() + &pdat(1, &B, 1)).0,
            Err(ReadError::NoMatchingProgram(127))
        ));
        assert!(matches!(
            run(PanelMode::Single, replies + &pdat(1, &A, 127)).0,
            Err(ReadError::Read(_))
        ));
        assert!(matches!(
            run(
                PanelMode::Single,
                gdat(127) + &list + &pdat(0, &A, 127) + &pdat(1, &B, 127)
            )
            .0,
            Err(ReadError::AmbiguousProgram(127))
        ));
        let (result, sent) = run(PanelMode::Single, gdat(128));
        assert!(matches!(result, Err(ReadError::Read(_))));
        assert_eq!(sent, b"INFOCAPS\nGDAT\n");
    }

    #[test]
    fn rejects_malformed_nibble_encoding_in_global_and_program_headers() {
        let mut bad_gdat = vec![0; 96];
        bad_gdat[0] = 16;
        let (result, sent) = run(PanelMode::Single, frame(0x11, &bad_gdat));
        assert!(matches!(result, Err(ReadError::Read(_))));
        assert_eq!(sent, b"INFOCAPS\nGDAT\n");

        let list = frame(0x03, &[&[1, 0][..], &A].concat());
        let mut bad_header = [0; 192];
        bad_header[0] = 1;
        bad_header[3..15].copy_from_slice(&A);
        bad_header[15] = 127;
        let mut body = vec![0, 0];
        body.extend(nibble_encode(&bad_header));
        body[2] = 16;
        let replies = gdat(127) + &list + &frame(0x07, &body);
        let (result, sent) = run(PanelMode::Single, replies);
        assert!(matches!(result, Err(ReadError::Read(_))));
        assert_eq!(sent, b"INFOCAPS\nGDAT\nPLIST\nPDAT 00\n");
    }
}
