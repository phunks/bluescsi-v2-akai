#!/usr/bin/env python3
"""Read the resident Akai Multi and edit one supported field through BlueSCSI."""

import argparse
import json
from pathlib import Path
import subprocess
import sys
import termios
import time

from bluescsi_akai_list import query, read_line, serial_port, write_line
from bluescsi_akai_program import decode_name, exchange, payload, signed_byte
from bluescsi_akai_program_ops import encode_name, program_header, program_index, program_list, require_cap

HEADER = 255
FX_FIELDS = {f"fx{slot}": (0x0f + slot, 0, 204) for slot in range(1, 5)}
PART_FIELDS = {"channel": (0x10, 1, 16), "priority": (0x12, 0, 3),
               "low-note": (0x13, 21, 127), "high-note": (0x14, 21, 127),
               "level": (0x17, 0, 99), "pan": (0x18, -50, 50),
               "transpose": (0x4b, -50, 50), "tune-cents": (0x73, -50, 50),
               "output-raw": (0x16, 0, 7), "fx-bus": (0x71, 0, 4), "fx-send": (0x72, 0, 99)}
ROUTING_FIELDS = {"output-raw", "fx-bus", "fx-send"}


def decode(reply, target):
    size = 32 if target == HEADER else 192
    selector = bytes((0, 0, 0) if target == HEADER else (target, 0, 1))
    expected = selector + bytes((0, 0, size & 127, size >> 7))
    data = payload(reply, 0x42)
    if len(data) != 7 + 2 * size or data[:7] != expected or any(x > 15 for x in data[7:]):
        raise ValueError("Invalid Multi selector, size or nibble encoding")
    return bytes(lo | hi << 4 for lo, hi in zip(data[7::2], data[8::2]))


def read_block(fd, target):
    if target != HEADER and not 0 <= target < 16:
        raise ValueError("Part index must be in 0–15")
    return decode(exchange(fd, f"MDAT {target:02x}".encode()), target)


def describe(target, raw):
    result = {"raw_hex": raw.hex()}
    if target == HEADER:
        return {**result, "name": decode_name(raw[3:15]), "fx_indices_raw": list(raw[16:20])}
    channel = raw[0x10]
    return {**result, "part": target + 1, "program": decode_name(raw[3:15]),
            "channel": "omni" if channel == 255 else min(channel + 1, 16), "channel_raw": channel,
            "priority": raw[0x12], "low_note": raw[0x13], "high_note": raw[0x14],
            "output_raw": raw[0x16], "level": raw[0x17], "pan": signed_byte(raw, 0x18),
            "transpose": signed_byte(raw, 0x4b), "fx_bus_raw": raw[0x71], "fx_send_raw": raw[0x72],
            "tune_cents": signed_byte(raw, 0x73)}


def read_multi(fd, part=None):
    query(fd, ping_only=True)
    require_cap(fd, b"MULTICAPS", b"AKAI-MULTI-READ-1")
    if part is not None:
        return describe(part - 1, read_block(fd, part - 1))
    return {"multi": describe(HEADER, read_block(fd, HEADER)),
            "parts": [describe(target, read_block(fd, target)) for target in range(16)]}


def set_field(fd, target, field, text, *, apply=False):
    if target == HEADER and field == "name":
        offset, value = 3, encode_name(text)
    else:
        fields = FX_FIELDS if target == HEADER else PART_FIELDS
        if field not in fields:
            raise ValueError(f"Unsupported field for this Multi target: {field}")
        offset, low, high = fields[field]
        if field == "channel" and text.lower() == "omni":
            value = b"\xff"
        elif field == "output-raw" and text.lower() in ("off", "255"):
            value = b"\xff"
        else:
            number = int(text)
            if not low <= number <= high:
                raise ValueError(f"{field} must be in {low}–{high}")
            value = bytes(((number - 1 if field == "channel" else number) & 255,))
    query(fd, ping_only=True)
    require_cap(fd, b"MULTICAPS", b"AKAI-MULTI-READ-1")
    if apply:
        if field in FX_FIELDS:
            require_cap(fd, b"MFXCAPS", b"AKAI-MULTI-FX-1")
        elif field in ROUTING_FIELDS:
            require_cap(fd, b"MROUTCAPS", b"AKAI-MULTI-ROUTING-1")
        elif field in ("transpose", "tune-cents"):
            require_cap(fd, b"MPITCAPS", b"AKAI-MULTI-PITCH-1")
        else:
            require_cap(fd, b"MSETCAPS", b"AKAI-MULTI-WRITE-1")
    before = read_block(fd, target)
    wanted = before[:offset] + value + before[offset + len(value):]
    if field in ("low-note", "high-note") and wanted[0x13] > wanted[0x14]:
        raise ValueError("Low note cannot exceed high note")
    result = {"before": describe(target, before), "target": describe(target, wanted), "applied": False}
    if not apply or before == wanted:
        return result
    try:
        command = b"MSET " + (bytes((target, offset)) + before + value).hex().encode()
        actual = decode(exchange(fd, command), target)
        if target != HEADER:
            wanted = wanted[:0x6d] + actual[0x6d:0x6e] + wanted[0x6e:]
        if actual != wanted:
            raise ValueError("Multi readback differs from the requested change")
    except (OSError, ValueError, termios.error) as exc:
        raise ValueError(f"Multi write not verified: {exc}. Read the Multi again before retrying") from exc
    return {**result, "actual": describe(target, actual), "applied": True}


def midi(*args):
    if sys.platform != "darwin":
        raise ValueError("The bundled MIDI sender requires macOS CoreMIDI")
    helper = Path(__file__).resolve().with_name("akai_midi_program_change.swift")
    result = subprocess.run(["swift", str(helper), *map(str, args)], capture_output=True, text=True, timeout=60)
    if result.returncode:
        raise ValueError(result.stderr.strip() or "CoreMIDI helper failed")
    return result.stdout


def assign_program(fd, target, name, destination=None, *, apply=False, via_scsi=False, empty_only=False):
    encoded = encode_name(name)
    if not 0 <= target < 16:
        raise ValueError("Part index must be in 0–15")
    if via_scsi and destination is not None:
        raise ValueError("Choose either MIDI-over-SCSI or a CoreMIDI destination")
    if apply and not via_scsi and destination is None:
        raise ValueError("Program assignment requires an explicit --midi-id")
    query(fd, ping_only=True)
    require_cap(fd, b"MULTICAPS", b"AKAI-MULTI-READ-1")
    names = program_list(fd)
    index = program_index(names, name)
    if len(names) > 256:
        raise ValueError("Cannot check all MIDI Program numbers")
    programs = [program_header(fd, i, resident)[15] for i, resident in enumerate(names)]
    number = programs[index]
    if number > 127 or programs.count(number) != 1:
        raise ValueError("Target requires a unique MIDI Program number in 0–127; no Programs were renumbered")
    parts = [read_block(fd, i) for i in range(16)]
    if empty_only and parts[target][3:15] != b"\x0a" * 12:
        raise ValueError("Target Part is no longer empty; refusing to overwrite its assignment")
    channel = parts[target][0x10]
    channels = [part[0x10] for part in parts]
    if channel > 15 or any(i != target and (ch == 255 or min(ch, 15) == channel) for i, ch in enumerate(channels)):
        raise ValueError("Part needs an unshared MIDI channel; OMNI and shared channels are not safe")
    result = {"part": target + 1, "program": name, "channel": channel + 1, "program_number_raw": number,
              "transport": "scsi" if via_scsi else "coremidi", "midi_id": destination,
              "previous_program": decode_name(parts[target][3:15]), "applied": False}
    if not apply or parts[target][3:15] == encoded:
        return result
    if program_list(fd) != names:
        raise ValueError("Program list changed during preflight")
    if via_scsi:
        require_cap(fd, b"MASGCAPS", b"AKAI-MULTI-ASSIGN-1")
        if [program_header(fd, i, resident)[15] for i, resident in enumerate(names)] != programs:
            raise ValueError("MIDI Program numbers changed during preflight")
        args = bytes((target, channel, number)) + parts[target][3:15] + encoded
        try:
            write_line(fd, b"MASG " + args.hex().encode("ascii") + b"\n", 2)
            reply = read_line(fd, 120)
            if reply != b"OK":
                raise ValueError(reply.decode("ascii", "replace"))
        except (OSError, ValueError, termios.error) as exc:
            raise ValueError(f"MIDI-over-SCSI assignment not verified: {exc}. Inspect the Multi before retrying") from exc
    else:
        midi("send", destination, channel, number)
        time.sleep(0.5)
    after = [read_block(fd, i)[3:15] for i in range(16)]
    expected = [part[3:15] for part in parts]
    expected[target] = encoded
    if after != expected:
        raise ValueError("MIDI Program Change was sent but Part assignments did not verify; inspect the Multi before retrying")
    return {**result, "applied": True}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="BlueSCSI CDC device (use '-' for midi-outputs)")
    modes = parser.add_subparsers(dest="mode", required=True)
    read = modes.add_parser("read", help="Read all 16 Parts, or one Part")
    read.add_argument("--part", type=int, choices=range(1, 17))
    name = modes.add_parser("set-name", help="Change the resident Multi name")
    name.add_argument("name")
    fx = modes.add_parser("set-fx", help="Change one experimental Multi header effect index")
    fx.add_argument("field", choices=FX_FIELDS)
    fx.add_argument("value", help="Raw index (0–204), not the one-based display number")
    part = modes.add_parser("set-part", help="Change one supported Part setting")
    part.add_argument("part", type=int, choices=range(1, 17))
    part.add_argument("field", choices=PART_FIELDS)
    part.add_argument("value")
    modes.add_parser("midi-outputs", help="List macOS CoreMIDI destination IDs")
    assign = modes.add_parser("assign-program", help="Assign a resident Program using MIDI Program Change")
    assign.add_argument("part", type=int, choices=range(1, 17))
    assign.add_argument("name")
    transport = assign.add_mutually_exclusive_group()
    transport.add_argument("--midi-id", type=int, help="Explicit CoreMIDI destination ID from midi-outputs")
    transport.add_argument("--via-scsi", action="store_true", help="Send over BlueSCSI (experimental; no MIDI cable)")
    assign.add_argument("--apply", action="store_true", help="Send MIDI Program Change; otherwise only preview")
    for command in (name, fx, part):
        command.add_argument("--apply", action="store_true", help="Write to RAM; otherwise only preview")
    args = parser.parse_args()
    try:
        if args.mode == "midi-outputs":
            print(midi("list"), end="")
            return 0
        with serial_port(args.port) as fd:
            if args.mode == "read":
                result = read_multi(fd, args.part)
            elif args.mode == "set-name":
                result = set_field(fd, HEADER, "name", args.name, apply=args.apply)
            elif args.mode == "set-fx":
                result = set_field(fd, HEADER, args.field, args.value, apply=args.apply)
            elif args.mode == "assign-program":
                result = assign_program(fd, args.part - 1, args.name, args.midi_id, apply=args.apply, via_scsi=args.via_scsi)
            else:
                result = set_field(fd, args.part - 1, args.field, args.value, apply=args.apply)
    except (OSError, ValueError, termios.error, subprocess.TimeoutExpired) as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(result, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())