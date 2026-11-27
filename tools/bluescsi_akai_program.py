#!/usr/bin/env python3
"""Read resident AKAI programs and keygroups via BlueSCSI USB serial."""

import argparse
import json
import sys
import termios

from bluescsi_akai_list import decode_name, query, read_line, serial_port, write_line


def payload(reply, opcode):
    if (len(reply) < 6 or reply[:5] != bytes((0xf0, 0x47, 0, opcode, 0x48))
            or any(b > 0x7f for b in reply[1:-1])):
        raise ValueError(f"Expected AKAI SysEx 0x{opcode:02x}, got {reply[:32].hex()}")
    if reply[-1] != 0xf7:
        raise ValueError(f"Incomplete AKAI SysEx 0x{opcode:02x}: {len(reply)} bytes, missing F7; "
                         "check that BlueSCSI is running the multipart-reply firmware")
    return reply[5:-1]


def parse_program_list(reply):
    data = payload(reply, 0x03)
    if len(data) < 2 or len(data) - 2 != 12 * (data[0] | (data[1] << 7)):
        raise ValueError("Invalid AKAI program list length")
    return [decode_name(data[i:i+12]) for i in range(2, len(data), 12)]


def decode_header(reply, opcode, *prefixes):
    data = payload(reply, opcode)
    prefix = next((prefix for prefix in prefixes if data.startswith(prefix)), None)
    if prefix is None:
        raise ValueError(f"Unexpected AKAI header index: {data[:len(prefixes[0])].hex()}")
    nibbles = data[len(prefix):]
    if len(nibbles) % 2 or any(b > 0xf for b in nibbles):
        raise ValueError("Malformed AKAI header nibbles")
    return bytes(lo | (hi << 4) for lo, hi in zip(nibbles[::2], nibbles[1::2]))


def header_bytes(reply, program, keygroup=None):
    # Requests use 7-bit words; responses nibble-encode the program index.
    prefix = bytes((program & 0xf, program >> 4))
    if keygroup is not None:
        prefix += bytes((keygroup,))
    return decode_header(reply, 0x07 if keygroup is None else 0x09, prefix)


def signed_byte(data, offset):
    return int.from_bytes(data[offset:offset+1], "little", signed=True)


def optional_byte(data, offset):
    return data[offset] if len(data) > offset else None


def lfo(data, offset, waveform):
    return {"rate_raw": data[offset], "depth_raw": data[offset + 1],
            "delay_raw": data[offset + 2],
            "waveform_raw": data[waveform] if len(data) > waveform else None}


def parse_program(reply, program):
    data = header_bytes(reply, program)
    if len(data) < 0x2b or data[0] != 1 or data[0x2a] > 0x80:
        raise ValueError("Invalid AKAI program header")
    return {"index": program, "name": decode_name(data[3:15]),
            "midi_program_raw": data[15], "keygroup_count": data[0x2a],
            "velocity_to_loudness_raw": signed_byte(data, 26),
            "tuning_raw_bytes": list(data[65:67]) if len(data) >= 67 else None,
            "transpose_raw": signed_byte(data, 75) if len(data) > 75 else None,
            "pitch_bend": {"up_raw": data[39], "down_raw": optional_byte(data, 73),
                           "mode_raw": optional_byte(data, 74)},
            "portamento": {"time_raw": optional_byte(data, 110), "type_raw": optional_byte(data, 111),
                           "enabled_raw": optional_byte(data, 112)},
            "lfo1": lfo(data, 33, 97), "lfo2": lfo(data, 29, 98),
            "individual_output_raw": data[22],
            "individual_output_level_raw": data[70] if len(data) > 70 else None}


def parse_keygroup(reply, program, keygroup):
    data = header_bytes(reply, program, keygroup)
    if len(data) < 0x7d or data[0] != 2:
        raise ValueError("Invalid AKAI keygroup header")
    zones = []
    for zone in range(4):
        offset = 0x22 + zone * 0x18
        zones.append({"zone": zone + 1, "sample": decode_name(data[offset:offset+12]),
                      "velocity": list(data[offset+12:offset+14]),
                      "tuning_raw_bytes": list(data[offset+14:offset+16]),
                      "loudness_offset_raw": signed_byte(data, offset + 16),
                      "filter_offset_raw": signed_byte(data, offset + 17),
                      "pan_offset": signed_byte(data, offset + 18),
                      "playback_mode_raw": data[offset + 19] if len(data) > offset + 19 else None,
                      "sample_block_address_raw": int.from_bytes(data[offset+22:offset+24], "little")
                      if len(data) >= offset + 24 else None,
                      "individual_output_offset_raw": data[136 + zone] if len(data) > 136 + zone else None})
    return {"index": keygroup, "notes": list(data[3:5]), "zones": zones,
            "amp_envelope": {"attack_raw": data[12], "decay_raw": data[13],
                             "sustain_raw": data[14], "release_raw": data[15],
                             "velocity_to_attack_raw": signed_byte(data, 16),
                             "velocity_to_release_raw": signed_byte(data, 17)},
            "velocity_crossfade_raw": data[30],
            "filter": {"cutoff_raw": data[7], "resonance_raw": data[149] if len(data) > 149 else None,
                       "key_tracking_raw": signed_byte(data, 8),
                       "velocity_to_cutoff_raw": signed_byte(data, 9)},
            "tuning_raw_bytes": list(data[5:7]),
            "lfo1_to_pitch_raw": signed_byte(data, 150) if len(data) > 150 else None}


def exchange(fd, command):
    write_line(fd, command + b"\n", 2)
    reply = read_line(fd, 35)
    if not reply.startswith(b"OK "):
        raise ValueError(f"BlueSCSI: {reply.decode('ascii', 'replace')}")
    return bytes.fromhex(reply[3:].decode("ascii"))


def require_program_reads(fd):
    query(fd, ping_only=True)
    write_line(fd, b"READCAPS\n", 2)
    if read_line(fd, 3) != b"AKAI-PROGRAM-1":
        raise ValueError("Program reads require the AKAI-PROGRAM-1 UF2")


def read_program_header(fd, names, index):
    if not 0 <= index < len(names) or index > 255:
        raise ValueError(f"Program index {index} is outside the available range (list: {len(names)} entries, max index: 255)")
    program = parse_program(exchange(fd, f"PDAT {index:02x}".encode()), index)
    if program["name"] != names[index]:
        raise ValueError("Program name changed between list and header; stopped before keygroup reads")
    return program


def read_programs(fd, index=None):
    require_program_reads(fd)
    names = parse_program_list(exchange(fd, b"PLIST"))
    if index is None:
        return [{"index": i, "name": name} for i, name in enumerate(names)]
    program = read_program_header(fd, names, index)
    program["keygroups"] = [
        parse_keygroup(exchange(fd, f"KDAT {index:02x}{kg:02x}".encode()), index, kg)
        for kg in range(program["keygroup_count"])
    ]
    return program


def read_program_keygroup(fd, index, keygroup):
    require_program_reads(fd)
    names = parse_program_list(exchange(fd, b"PLIST"))
    program = read_program_header(fd, names, index)
    if not 0 <= keygroup < program["keygroup_count"]:
        raise ValueError(f"Keygroup index {keygroup} is outside Program {index}'s {program['keygroup_count']} keygroups")
    group = parse_keygroup(exchange(fd, f"KDAT {index:02x}{keygroup:02x}".encode()), index, keygroup)
    if parse_program_list(exchange(fd, b"PLIST")) != names:
        raise ValueError("Program list changed during Keygroup read")
    return program, group


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="BlueSCSI CDC device, e.g. /dev/cu.usbmodem1234")
    parser.add_argument("--program", type=int, metavar="INDEX",
                        help="Read one 0-based list index and its keygroups; default: list only")
    args = parser.parse_args()
    if args.program is not None and not 0 <= args.program <= 255:
        parser.error("--program must be a 0-based index between 0 and 255")
    try:
        with serial_port(args.port) as fd:
            result = read_programs(fd, args.program)
    except (OSError, ValueError, termios.error) as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())