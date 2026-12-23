#!/usr/bin/env python3
"""Read sampler status, hardware telemetry, Global settings or a Sample header via BlueSCSI USB serial."""

import argparse
import json
import re
import sys
import termios

from bluescsi_akai_list import list_samples, query, read_line, serial_port, write_line
from bluescsi_akai_program import decode_header, decode_name, exchange, payload, read_program_keygroup


def sample_header_bytes(reply, index):
    return decode_header(reply, 0x0b, bytes((index & 0xf, index >> 4)),
                         bytes((index & 0x7f, index >> 7)))


def parse_sample(reply, index):
    return parse_sample_header(sample_header_bytes(reply, index), index)


def parse_sample_header(data, index):
    # XL sample headers may use tag 0x83 (bit 7 set); it is not a stereo flag.
    if len(data) < 86 or data[16] > 4 or not (
            data[0] == 0x03 or (len(data) == 192 and data[0] == 0x83 and data[15] == 0x80)):
        raise ValueError("Invalid AKAI sample header")

    def le(offset, size):
        return int.from_bytes(data[offset:offset+size], "little")

    loops = []
    for slot in range(4):
        offset = 38 + slot * 12
        loops.append({"slot": slot + 1, "point_raw": le(offset, 4),
                      "length_raw": le(offset + 4, 6), "length_frames": le(offset + 6, 4),
                      "length_fraction_raw": le(offset + 4, 2), "dwell_raw": le(offset + 10, 2)})
    return {"index": index, "name": decode_name(data[3:15]), "root_note": data[2],
            "tuning_raw_bytes": list(data[20:22]), "bandwidth_raw": data[1],
            "sample_rate_hz": le(138, 2) if len(data) >= 140 and data[15] == 0x80 else None,
            "stereo_partner_address_raw": le(136, 2) if len(data) >= 138 and data[15] == 0x80 else None,
            "hold_loop_tune_raw": int.from_bytes(data[140:141], "little", signed=True)
            if len(data) >= 141 and data[15] == 0x80 else None,
            "frames": le(26, 4), "play_start_raw": le(30, 4), "play_end_raw": le(34, 4),
            "playback_mode_raw": data[19], "loop_count_raw": data[16], "loops": loops}


def decode_stat_version(raw):
    if (not isinstance(raw, (list, bytes)) or len(raw) != 2
            or any(type(value) is not int or not 0 <= value <= 127 for value in raw)):
        return None
    minor, major = raw
    if minor > 99:
        return None
    # Real S2000 STAT: OS 1.30 reports 1e 10 and OS 2.00 reports 00 11.
    # Also accept replies that send the plain major number instead of major + 15.
    if major >= 15:
        major -= 15
    return f"{major}.{minor:02d}"


def parse_status(reply):
    data = payload(reply, 0x01)
    if not data:
        raise ValueError("Empty AKAI status reply")
    result = {"status_sysex_hex": reply.hex(" "), "free_ram_bytes": None,
              "stat_version_raw": None, "os_version": None}
    # Published S1000 STAT layout: version (2), blocks (2+2), words (4+4), channel (1).
    # Retain raw data rather than interpreting unfamiliar lengths or inconsistent counters.
    if len(data) != 15:
        return result
    result.update(stat_version_raw=list(data[:2]), os_version=decode_stat_version(data[:2]))

    def septets(start, count):
        return sum(byte << (7 * i) for i, byte in enumerate(data[start:start+count]))

    total_blocks, free_blocks = septets(2, 2), septets(4, 2)
    total_words, free_words = septets(6, 4), septets(10, 4)
    if not total_blocks or free_blocks > total_blocks or not total_words or free_words > total_words:
        return result
    return {**result, "status_layout": "S1000", "total_header_blocks": total_blocks,
            "free_header_blocks": free_blocks, "total_sample_words": total_words,
            "free_sample_words": free_words, "free_ram_bytes": free_words * 2}


def parse_global(reply):
    if reply[:5] != b"\xf0\x47\x00\x11\x48":
        raise ValueError("Expected an AKAI Global reply from device 0")
    return describe_global(decode_header(reply, 0x11, b""))


def describe_global(data):
    if len(data) != 48:
        raise ValueError(f"Expected a 48-byte AKAI Misc block, got {len(data)} bytes")
    channel, omni, enabled = data[:3]
    pc = None
    if omni in (0, 1) and enabled in (0, 1):
        pc = "off" if not enabled else "omni" if omni else channel + 1 if channel < 16 else None

    def bounded(value, low, high):
        return value if low <= value <= high else None

    return {"misc_header_hex": data.hex(), "program_change_channel": pc,
            "master_tune_semitones": bounded(int.from_bytes(data[7:8], "little", signed=True) - 9, -50, 50),
            "master_tune_cents": bounded(data[6] - 50, -50, 50),
            "output_level_raw": data[8]}


def read_global(fd):
    query(fd, ping_only=True)
    write_line(fd, b"GDATCAPS\n", 2)
    if read_line(fd, 3) != b"AKAI-GLOBAL-READ-1":
        raise ValueError("Global reads require the AKAI-GLOBAL-READ-1 UF2")
    return parse_global(exchange(fd, b"GDAT"))


def require_info(fd):
    query(fd, ping_only=True)
    write_line(fd, b"INFOCAPS\n", 2)
    if read_line(fd, 3) != b"AKAI-INFO-1":
        raise ValueError("Status/sample reads require the AKAI-INFO-1 UF2")


def read_hardware(fd):
    query(fd, ping_only=True)
    write_line(fd, b"HWCAPS\n", 2)
    if read_line(fd, 3) != b"AKAI-HARDWARE-1":
        raise ValueError("Hardware status requires the AKAI-HARDWARE-1 UF2 and Initiator ID 7")
    write_line(fd, b"HWSTAT\n", 2)
    reply = read_line(fd, 35)
    if not reply.startswith(b"OK "):
        raise ValueError(f"BlueSCSI: {reply.decode('ascii', 'replace')}")
    result = json.loads(reply[3:])
    if not isinstance(result, dict):
        raise ValueError("Invalid HWSTAT report")
    result["os_version"] = decode_stat_version(result.get("stat_version_raw"))
    return result


def read_firmware_version(fd):
    query(fd, ping_only=True)
    write_line(fd, b"FWVER\n", 2)
    reply = read_line(fd, 3)
    if reply == b"ERR invalid-command":
        raise ValueError("BlueSCSI firmware does not support FWVER; update the AKAI UF2")
    if not reply.startswith(b"OK "):
        raise ValueError(f"BlueSCSI: {reply.decode('ascii', 'replace')}")
    result = json.loads(reply[3:])
    if (not isinstance(result, dict) or not isinstance(result.get("firmware_version"), str)
            or not result["firmware_version"] or type(result.get("akai_api_version")) is not int
            or result["akai_api_version"] < 1 or type(result.get("bulk_timing")) is not bool):
        raise ValueError("Invalid FWVER report")
    if "akai_firmware_version" in result:
        version = result["akai_firmware_version"]
        if not isinstance(version, str) or not version:
            raise ValueError("Invalid FWVER report")
    if "akai_patch_id" in result:
        patch_id = result["akai_patch_id"]
        if not isinstance(patch_id, str) or (patch_id != "unknown" and not re.fullmatch(r"[0-9a-f]{40}", patch_id)):
            raise ValueError("Invalid FWVER report")
    return result


def report_os_version(fd, override=None):
    """Best-effort version metadata; never use it to select test behavior."""
    if override is not None:
        return {"os_version": override, "os_version_source": "operator"}
    try:
        status = read_info(fd)
    except (OSError, ValueError, termios.error) as error:
        return {"os_version": None, "os_version_source": "unavailable", "os_version_error": str(error)}
    version = status["os_version"]
    return {"os_version": version, "os_version_source": "STAT" if version is not None else "unavailable",
            "stat_version_raw": status["stat_version_raw"]}


def read_info(fd, index=None):
    require_info(fd)
    if index is None:
        return parse_status(exchange(fd, b"STAT"))

    names = list_samples(fd)
    if not 0 <= index < len(names) or index > 255:
        raise ValueError(f"Sample index {index} is outside the available range (list: {len(names)}, max index: 255)")
    result = parse_sample(exchange(fd, f"SDAT {index:04x}".encode()), index)
    if result["name"] != names[index]:
        raise ValueError("Sample name changed between list and header")
    return result


def compare_stereo_addresses(snapshot, program, keygroup):
    zones = [{key: zone[key] for key in ("zone", "sample", "sample_block_address_raw")}
             for zone in keygroup["zones"]]

    def address_of(name):
        addresses = {z["sample_block_address_raw"] for z in zones if z["sample"] == name}
        if len(addresses) != 1:
            return None
        address = next(iter(addresses))
        if address in (None, 0, 0xffff) or any(z["sample"] and z["sample"] != name and
                                               z["sample_block_address_raw"] == address for z in zones):
            return None
        return address

    left, right = snapshot["left"], snapshot["right"]
    left_address, right_address = address_of(left["name"]), address_of(right["name"])

    def matches(sample, other_address):
        pointer = sample["stereo_partner_address_raw"]
        return None if pointer is None or other_address is None else pointer == other_address

    left_match, right_match = matches(left, right_address), matches(right, left_address)
    return {"program_index": program["index"], "program_name": program["name"], "keygroup_index": keygroup["index"],
            "zones": zones, "left_sbadd": left_address, "right_sbadd": right_address,
            "left_sspair_matches_right_sbadd": left_match, "right_sspair_matches_left_sbadd": right_match,
            "reciprocal_address_match": None if None in (left_match, right_match) else left_match and right_match}


def read_stereo_snapshot(fd, left, right, keygroup=None):
    """Read two named headers for comparison, without claiming they are a pair."""
    if not left or not right or left == right:
        raise ValueError("Specify two distinct, nonempty Sample names")
    require_info(fd)
    names = list_samples(fd)
    indices = []
    for name in (left, right):
        if names.count(name) != 1:
            raise ValueError(f"Expected exactly one resident Sample named {name!r}")
        index = names.index(name)
        if index > 255:
            raise ValueError(f"{name!r} is outside the supported index range (0–255)")
        indices.append(index)

    result = {}
    for side, index in zip(("left", "right"), indices):
        data = sample_header_bytes(exchange(fd, f"SDAT {index:04x}".encode()), index)
        info = parse_sample_header(data, index)
        if info["name"] != names[index]:
            raise ValueError("Sample name changed between list and header")
        result[side] = {"name": info["name"], "index": index, "frames": info["frames"],
                        "sample_rate_hz": info["sample_rate_hz"],
                        "stereo_partner_address_raw": info["stereo_partner_address_raw"],
                        "header_hex": data.hex()}
    if keygroup is not None:
        program, group = read_program_keygroup(fd, *keygroup)
        result["keygroup_comparison"] = compare_stereo_addresses(result, program, group)
    if list_samples(fd) != names:
        raise ValueError("Sample list changed during stereo snapshot")
    return result


def read_append_candidate(fd):
    status = read_info(fd)
    names = list_samples(fd)
    index = len(names)
    if index > 255:
        raise ValueError("Append index is outside the supported header query range")
    if names:
        last = parse_sample(exchange(fd, f"SDAT {index - 1:04x}".encode()), index - 1)
        if last["name"] != names[-1]:
            raise ValueError("Last sample does not match the list")
    reply = exchange(fd, f"SDAT {index:04x}".encode())
    if reply != bytes.fromhex("f0 47 00 16 48 01 f7"):
        raise ValueError(f"Append candidate did not return observed no-header reply: {reply[:16].hex(' ')}")
    if list_samples(fd) != names:
        raise ValueError("Sample list changed during append check")
    return {"append_candidate": index, "header_present": False, "reply_hex": reply.hex(" "),
            "free_ram_bytes": status["free_ram_bytes"], "samples": names}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="BlueSCSI CDC device, e.g. /dev/cu.usbmodem1234")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--status", action="store_true", help="Read STAT and decode the OS version and S1000-format free RAM")
    mode.add_argument("--hardware", action="store_true", help="Read sample RAM capacity and board presence status")
    mode.add_argument("--firmware-version", action="store_true", help="Read the BlueSCSI firmware version without accessing the sampler")
    mode.add_argument("--global", dest="global_settings", action="store_true", help="Read Global settings from the Misc block")
    mode.add_argument("--append-candidate", action="store_true", help="Check the next index against the observed no-header reply")
    mode.add_argument("--sample", type=int, metavar="INDEX", help="Read one 0-based sample list index (0–255)")
    mode.add_argument("--stereo-snapshot", nargs=2, metavar=("LEFT", "RIGHT"),
                      help="Read two Sample headers by exact name for before/after comparison (no writes)")
    parser.add_argument("--keygroup", nargs=2, type=int, metavar=("PROGRAM", "KEYGROUP"),
                        help="With --stereo-snapshot, compare SSPAIR with SBADD in these zero-based indices")
    args = parser.parse_args()
    if args.keygroup is not None:
        if not args.stereo_snapshot:
            parser.error("--keygroup requires --stereo-snapshot")
        if not (0 <= args.keygroup[0] <= 255 and 0 <= args.keygroup[1] <= 127):
            parser.error("--keygroup requires a Program index 0–255 and a Keygroup index 0–127")
    if args.sample is not None and not 0 <= args.sample <= 255:
        parser.error("--sample must be a 0-based index between 0 and 255")
    try:
        with serial_port(args.port) as fd:
            if args.global_settings:
                result = read_global(fd)
            elif args.hardware:
                result = read_hardware(fd)
            elif args.firmware_version:
                result = read_firmware_version(fd)
            elif args.append_candidate:
                result = read_append_candidate(fd)
            elif args.stereo_snapshot:
                result = read_stereo_snapshot(fd, *args.stereo_snapshot, keygroup=args.keygroup)
            else:
                result = read_info(fd, args.sample)
    except (OSError, ValueError, termios.error) as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())