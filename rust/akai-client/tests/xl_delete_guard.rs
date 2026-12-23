use bluescsi_akai_client::operations::Change;
use bluescsi_akai_client::sysex::encode_name;

fn list_reply(names: &[&str]) -> Vec<u8> {
    let mut reply = vec![0xf0, 0x47, 0, 5, 0x48, names.len() as u8, 0];
    for name in names {
        reply.extend(encode_name(name).unwrap());
    }
    reply.push(0xf7);
    reply
}

fn program_list_reply(names: &[&str]) -> Vec<u8> {
    let mut reply = vec![
        0xf0,
        0x47,
        0,
        3,
        0x48,
        (names.len() & 127) as u8,
        (names.len() >> 7) as u8,
    ];
    for name in names {
        reply.extend(encode_name(name).unwrap());
    }
    reply.push(0xf7);
    reply
}

const INQUIRY_S3200XL: &[u8] = &[
    0xc7, 0x00, 0x00, 0x00, 0x06, 0x01, 0x48, 0x10, 0x32, 0x0c, 0x00,
];
const INQUIRY_CD3000XL_LEGACY: &[u8] = &[
    0xc7, 0x00, 0x00, 0x00, 0x06, 0x01, 0x48, 0x10, 0x34, 0x0d, 0x00,
];
const INQUIRY_CD3000XL_STANDARD: &[u8] =
    b"\x03\x00\x01\x01\x20\x00\x00\x00AKAI EMICD3000XL SAMPLER2.00";

fn ack_reply() -> Vec<u8> {
    vec![0xf0, 0x47, 0, 0x16, 0x48, 0, 0xf7]
}

fn stat_reply(free_words: u32, free_blocks: u32) -> Vec<u8> {
    let mut data = vec![0, 0];
    for value in [10u32, free_blocks] {
        data.push((value & 0x7f) as u8);
        data.push(((value >> 7) & 0x7f) as u8);
    }
    for value in [free_words + 10, free_words] {
        for shift in 0..4 {
            data.push(((value >> (7 * shift)) & 0x7f) as u8);
        }
    }
    data.push(0);
    [&[0xf0, 0x47, 0, 1, 0x48][..], &data, &[0xf7]].concat()
}

fn indexed_reply(opcode: u8, selector: &[u8], raw: &[u8]) -> Vec<u8> {
    let mut reply = vec![0xf0, 0x47, 0, opcode, 0x48];
    reply.extend_from_slice(selector);
    for &byte in raw {
        reply.push(byte & 15);
        reply.push(byte >> 4);
    }
    reply.push(0xf7);
    reply
}

fn sample_reply(slot: u8, raw: &[u8]) -> Vec<u8> {
    indexed_reply(0x0b, &[slot & 15, slot >> 4], raw)
}

fn program_reply(slot: u8, raw: &[u8]) -> Vec<u8> {
    indexed_reply(7, &[slot & 15, slot >> 4], raw)
}

fn group_reply(program: u8, group: u8, raw: &[u8]) -> Vec<u8> {
    indexed_reply(9, &[program & 15, program >> 4, group], raw)
}

fn sample_raw(name: &str, tag: u8) -> Vec<u8> {
    let mut raw = vec![0; 192];
    raw[0] = tag;
    raw[3..15].copy_from_slice(&encode_name(name).unwrap());
    raw[15] = 0x80;
    raw[136..138].fill(0xff);
    raw
}

fn parse_slot(command: &str, offset: usize) -> usize {
    let width = if command.starts_with("SDAT ") { 4 } else { 2 };
    usize::from_str_radix(&command[offset..offset + width], 16).unwrap()
}

#[test]
fn unrelated_existing_unresolved_sspair_sends_no_sdel() {
    let names = ["TARGET", "OTHER"];
    let mut other = sample_raw("OTHER", 3);
    other[136..138].copy_from_slice(&[0xfe, 0xff]);
    let headers = [sample_raw("TARGET", 3), other];
    let change = Change::DeleteXlSample {
        names: names.iter().map(|name| name.to_string()).collect(),
        headers: headers.to_vec(),
        programs: Vec::new(),
        tree: Vec::new(),
        free: 0,
        name: "TARGET".into(),
    };
    let mut commands = Vec::new();
    let result = change.execute(&mut |command| {
        commands.push(command.to_owned());
        match command {
            "LIST" => Ok(list_reply(&names)),
            command if command.starts_with("SDAT ") => {
                let slot = parse_slot(command, 5);
                Ok(sample_reply(slot as u8, &headers[slot]))
            }
            _ => panic!("Unexpected command: {command}"),
        }
    });
    let error = result.unwrap_err();
    assert!(error.contains("0xfffe"), "{error}");
    assert!(
        commands
            .iter()
            .all(|command| command == "LIST" || command.starts_with("SDAT ")),
        "Unexpected preflight commands: {commands:?}"
    );
    assert!(
        commands
            .iter()
            .all(|command| !command.starts_with("SDEL")),
        "SDEL was sent: {commands:?}"
    );
}

#[test]
fn unrelated_existing_0x83_tag_sends_no_sdel() {
    let names = ["TARGET", "OTHER"];
    let headers = [sample_raw("TARGET", 3), sample_raw("OTHER", 0x83)];
    let change = Change::DeleteXlSample {
        names: names.iter().map(|name| name.to_string()).collect(),
        headers: headers.to_vec(),
        programs: Vec::new(),
        tree: Vec::new(),
        free: 0,
        name: "TARGET".into(),
    };
    let mut commands = Vec::new();
    let result = change.execute(&mut |command| {
        commands.push(command.to_owned());
        match command {
            "LIST" => Ok(list_reply(&names)),
            command if command.starts_with("SDAT ") => {
                let slot = parse_slot(command, 5);
                Ok(sample_reply(slot as u8, &headers[slot]))
            }
            "INQUIRY" => Ok(INQUIRY_S3200XL.to_vec()),
            _ => panic!("Unexpected command: {command}"),
        }
    });
    let error = result.unwrap_err();
    assert!(error.contains("0x83"), "{error}");
    assert!(error.contains("OTHER") && error.contains("slot 1"), "{error}");
    assert!(error.contains("no deletion sent"), "{error}");
    assert_eq!(
        commands
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        ["LIST", "SDAT 0000", "SDAT 0001", "INQUIRY"],
        "Unexpected preflight commands"
    );
    assert!(
        commands
            .iter()
            .all(|command| !command.starts_with("SDEL")),
        "SDEL was sent: {commands:?}"
    );
}

#[test]
fn unreferenced_target_0x83_tag_sends_no_sdel() {
    let names = ["TARGET"];
    let headers = [sample_raw("TARGET", 0x83)];
    let change = Change::DeleteXlSample {
        names: names.iter().map(|name| name.to_string()).collect(),
        headers: headers.to_vec(),
        programs: Vec::new(),
        tree: Vec::new(),
        free: 0,
        name: "TARGET".into(),
    };
    let mut commands = Vec::new();
    let result = change.execute(&mut |command| {
        commands.push(command.to_owned());
        match command {
            "LIST" => Ok(list_reply(&names)),
            command if command.starts_with("SDAT ") => {
                let slot = parse_slot(command, 5);
                Ok(sample_reply(slot as u8, &headers[slot]))
            }
            "INQUIRY" => Ok(INQUIRY_S3200XL.to_vec()),
            _ => panic!("Unexpected command: {command}"),
        }
    });
    let error = result.unwrap_err();
    assert!(error.contains("0x83"), "{error}");
    assert!(error.contains("TARGET") && error.contains("slot 0"), "{error}");
    assert!(error.contains("no deletion sent"), "{error}");
    assert_eq!(
        commands
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        ["LIST", "SDAT 0000", "INQUIRY"],
        "Unexpected preflight commands"
    );
    assert!(
        commands
            .iter()
            .all(|command| !command.starts_with("SDEL")),
        "SDEL was sent: {commands:?}"
    );
}

#[test]
fn cd3000xl_mixed_0x83_tag_allows_guarded_sdel() {
    for inquiry in [INQUIRY_CD3000XL_LEGACY, INQUIRY_CD3000XL_STANDARD] {
        let names = ["TARGET", "OTHER"];
        let headers = [
            sample_raw("TARGET", 3),
            sample_raw("OTHER", 0x83),
        ];
        let change = Change::DeleteXlSample {
            names: names.iter().map(|name| name.to_string()).collect(),
            headers: headers.to_vec(),
            programs: Vec::new(),
            tree: Vec::new(),
            free: 0,
            name: "TARGET".into(),
        };
        let mut commands = Vec::new();
        let mut deleted = false;
        let result = change.execute(&mut |command| {
            commands.push(command.to_owned());
            match command {
                "LIST" => Ok(if deleted {
                    list_reply(&["OTHER"])
                } else {
                    list_reply(&names)
                }),
                "INQUIRY" => Ok(inquiry.to_vec()),
                "PLIST" => Ok(program_list_reply(&[])),
                "SDEL 00" => {
                    deleted = true;
                    Ok(ack_reply())
                }
                "STAT" => Ok(stat_reply(100, 9)),
                command if command.starts_with("SDAT ") => {
                    let slot = parse_slot(command, 5);
                    if deleted {
                        assert_eq!(slot, 0);
                        Ok(sample_reply(0, &headers[1]))
                    } else {
                        Ok(sample_reply(slot as u8, &headers[slot]))
                    }
                }
                _ => panic!("Unexpected command: {command}"),
            }
        });
        result.unwrap();
        assert!(deleted);
        assert_eq!(
            commands
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice(),
            [
                "LIST",
                "SDAT 0000",
                "SDAT 0001",
                "INQUIRY",
                "PLIST",
                "SDEL 00",
                "LIST",
                "SDAT 0000",
                "PLIST",
                "STAT"
            ],
            "Unexpected guarded deletion commands"
        );
    }
}

#[test]
fn program_zone_referenced_target_sends_no_sdel() {
    let names = ["TARGET"];
    let headers = [sample_raw("TARGET", 0x83)];
    let programs = ["PROGRAM"];
    let mut program = vec![0; 192];
    program[0] = 1;
    program[3..15].copy_from_slice(&encode_name("PROGRAM").unwrap());
    program[42] = 1;
    let mut group = vec![0; 192];
    group[0] = 2;
    for at in [34, 58, 82, 106] {
        group[at..at + 12].copy_from_slice(&[10; 12]);
    }
    group[34..46].copy_from_slice(&encode_name("TARGET").unwrap());
    let tree = vec![(program, vec![group])];
    let change = Change::DeleteXlSample {
        names: names.iter().map(|name| name.to_string()).collect(),
        headers: headers.to_vec(),
        programs: programs.iter().map(|name| name.to_string()).collect(),
        tree: tree.clone(),
        free: 0,
        name: "TARGET".into(),
    };
    let mut commands = Vec::new();
    let result = change.execute(&mut |command| {
        commands.push(command.to_owned());
        match command {
            "LIST" => Ok(list_reply(&names)),
            "PLIST" => Ok(program_list_reply(&programs)),
            command if command.starts_with("SDAT ") => {
                let slot = parse_slot(command, 5);
                Ok(sample_reply(slot as u8, &headers[slot]))
            }
            command if command.starts_with("PDAT ") => {
                let slot = parse_slot(command, 5);
                Ok(program_reply(slot as u8, &tree[slot].0))
            }
            command if command.starts_with("KDAT ") => {
                let program = parse_slot(command, 5);
                let group = parse_slot(command, 7);
                Ok(group_reply(
                    program as u8,
                    group as u8,
                    &tree[program].1[group],
                ))
            }
            _ => panic!("Unexpected command: {command}"),
        }
    });
    let error = result.unwrap_err();
    assert!(error.contains("referenced by a Program Zone"), "{error}");
    assert!(!error.contains("0x83"), "{error}");
    assert!(
        commands.iter().all(|command| {
            command == "LIST"
                || command == "PLIST"
                || command.starts_with("SDAT ")
                || command.starts_with("PDAT ")
                || command.starts_with("KDAT ")
        }),
        "Unexpected preflight commands: {commands:?}"
    );
    assert!(
        commands
            .iter()
            .all(|command| !command.starts_with("SDEL")),
        "SDEL was sent: {commands:?}"
    );
}

#[test]
fn stereo_pair_side_name_sends_no_sdel() {
    let names = ["PAD BASE  -L", "PAD BASE  -R"];
    let mut left = sample_raw(names[0], 3);
    left[136..138].copy_from_slice(&0x9054_u16.to_le_bytes());
    let mut right = sample_raw(names[1], 3);
    right[136..138].copy_from_slice(&0x9048_u16.to_le_bytes());
    let headers = [left, right];
    let change = Change::DeleteXlSample {
        names: names.iter().map(|name| name.to_string()).collect(),
        headers: headers.to_vec(),
        programs: Vec::new(),
        tree: Vec::new(),
        free: 0,
        name: names[0].into(),
    };
    let mut commands = Vec::new();
    let result = change.execute(&mut |command| {
        commands.push(command.to_owned());
        match command {
            "LIST" => Ok(list_reply(&names)),
            command if command.starts_with("SDAT ") => {
                let slot = parse_slot(command, 5);
                Ok(sample_reply(slot as u8, &headers[slot]))
            }
            _ => panic!("Unexpected command: {command}"),
        }
    });
    let error = result.unwrap_err();
    assert!(error.contains("Specify the XL stereo base"), "{error}");
    assert!(
        commands
            .iter()
            .all(|command| command == "LIST" || command.starts_with("SDAT ")),
        "Unexpected preflight commands: {commands:?}"
    );
    assert!(
        commands
            .iter()
            .all(|command| !command.starts_with("SDEL")),
        "SDEL was sent: {commands:?}"
    );
}
