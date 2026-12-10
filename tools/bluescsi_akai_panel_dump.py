#!/usr/bin/env python3
"""Capture read-only XL panel snapshots and compare them offline."""

import argparse
import asyncio
from contextlib import suppress
import fcntl
from pathlib import Path
import re
import struct
import sys
import termios

from bluescsi_akai_list import read_line, serial_port, write_line
from bluescsi_akai_passthrough import Akai, septets
from bluescsi_scsi_bridge import ScsiBridge


BANKS = {1: ("byte", 1), 2: ("word", 2), 3: ("dword", 4)}
BASE_ENTRIES = ((1, 75), (1, 91), (2, 15), (3, 51))
LINE = re.compile(r"(byte|word|dword)\[(\d+)\]\s+0x([0-9a-fA-F]+)\s+([0-9a-fA-F]+)")


def parse_entry(text):
    try:
        bank, index = (int(part, 0) for part in text.split(":"))
        if bank in BANKS and 0 <= index < 128:
            return bank, index
    except ValueError:
        pass
    raise argparse.ArgumentTypeError("expected BANK:INDEX (bank 1–3, index 0–127)")


def parse_range(text):
    try:
        bank, bounds = text.split(":")
        first, last = bounds.split("-")
        bank, first = parse_entry(f"{bank}:{first}")
        _, last = parse_entry(f"{bank}:{last}")
        if first <= last:
            return tuple((bank, index) for index in range(first, last + 1))
    except (argparse.ArgumentTypeError, ValueError):
        pass
    raise argparse.ArgumentTypeError("expected BANK:START-END (bank 1–3, 0 <= START <= END <= 127)")


def name(entry):
    bank, index = entry
    return f"{BANKS[bank][0]}[{index}]"


def request_body(entry):
    bank, index = entry
    return septets(index, 2) + bytes((bank, 0, 0, BANKS[bank][1], 0))


def decode(entry, reply):
    header = bytes.fromhex("f047003448") + request_body(entry)
    width = BANKS[entry[0]][1]
    data = reply[len(header):-1]
    if (not reply.startswith(header) or not reply.endswith(b"\xf7")
            or len(data) != 2 * width or any(nibble > 15 for nibble in data)):
        raise ValueError(f"{name(entry)}: unexpected RMISCDATA reply {reply.hex()}")
    raw = bytes(lo | (hi << 4) for lo, hi in zip(data[::2], data[1::2]))
    return f"0x{int.from_bytes(raw, 'little'):0{2 * width}X}"


async def snapshot(akai, entries):
    lines = []
    for entry in sorted(set(entries)):
        try:
            reply = await akai.metadata(0x33, request_body(entry))
        except (OSError, ValueError) as exc:
            raise ValueError(f"{name(entry)}: read failed: {exc}") from exc
        lines.append(f"{name(entry):9} {decode(entry, reply)}  {reply.hex()}")
    return "\n".join(lines) + "\n"


def capture(port, target, direct, entries):
    with serial_port(port) as fd:
        try:
            if not direct:
                write_line(fd, b"SCP1BEGIN\n", 2)
                reply = read_line(fd, 2)
                if reply != b"OK SCP1-1":
                    raise ValueError(f"SCP1 switch rejected: {reply!r}")
            return asyncio.run(snapshot(Akai(ScsiBridge(fd), target), entries))
        finally:
            with suppress(OSError):
                fcntl.ioctl(fd, termios.TIOCMBIC, struct.pack("i", termios.TIOCM_DTR))


def load_snapshot(path):
    banks = {label: bank for bank, (label, _) in BANKS.items()}
    records = {}
    for line_no, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if not line.strip():
            continue
        try:
            match = LINE.fullmatch(line)
            if not match:
                raise ValueError("expected name, value and raw reply")
            label, index, value, raw = match.groups()
            entry = banks[label], int(index)
            if entry in records or not 0 <= entry[1] < 128:
                raise ValueError("duplicate entry or index out of range")
            decoded = decode(entry, bytes.fromhex(raw))
            if int(decoded, 16) != int(value, 16):
                raise ValueError("value does not match raw reply")
            records[entry] = decoded
        except ValueError as exc:
            raise ValueError(f"{path}:{line_no}: {exc}") from exc
    if not records:
        raise ValueError(f"{path}: empty snapshot")
    return records


def compare(before, after, control=None):
    if before.keys() != after.keys() or (control is not None and before.keys() != control.keys()):
        raise ValueError("snapshots contain different entries; capture with the same entry list")
    baseline = before if control is None else control
    drift = [entry for entry in sorted(before) if before[entry] != baseline[entry]]
    changes = [entry for entry in sorted(before) if baseline[entry] != after[entry]]
    lines = []
    if control is not None:
        lines.append(f"No-operation changes: {len(drift)}")
        lines.extend(f"  {name(entry)}: {before[entry]} -> {baseline[entry]}" for entry in drift)
    lines.append(f"After operation: {len(changes)} changed / {len(before)} read")
    for entry in changes:
        flag = " (also changed without operation)" if entry in drift else ""
        lines.append(f"  {name(entry)}: {baseline[entry]} -> {after[entry]}{flag}")
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="action", required=True)
    read = actions.add_parser("capture", help="Read the four known entries plus any explicit additions")
    read.add_argument("port")
    read.add_argument("output", type=Path, help="New snapshot file (does not overwrite)")
    read.add_argument("--target", type=int, choices=range(7), default=6)
    read.add_argument("--direct", action="store_true", help="Port is already in SCP1 mode")
    read.add_argument("--entry", action="append", type=parse_entry, default=[], metavar="BANK:INDEX",
                      help="Add a read-only entry verified for the target OS; repeat as needed")
    read.add_argument("--range", action="append", type=parse_range, default=[], metavar="BANK:START-END",
                      help="Add an explicit inclusive index range; repeat as needed (no bank auto-discovery)")
    diff = actions.add_parser("compare", help="Compare saved snapshots without hardware")
    diff.add_argument("before", type=Path)
    diff.add_argument("after", type=Path)
    diff.add_argument("--control", type=Path, help="Second pre-operation snapshot taken without touching the panel")
    args = parser.parse_args(argv)
    try:
        if args.action == "capture":
            if args.output.exists():
                raise FileExistsError(f"Output already exists: {args.output}")
            extra = tuple(entry for group in args.range for entry in group)
            data = capture(args.port, args.target, args.direct, (*BASE_ENTRIES, *args.entry, *extra))
            with args.output.open("x", encoding="utf-8") as output:
                output.write(data)
            print(f"Saved {args.output}")
        else:
            print(compare(load_snapshot(args.before), load_snapshot(args.after),
                          load_snapshot(args.control) if args.control is not None else None))
    except (OSError, ValueError, termios.error, EOFError, KeyboardInterrupt) as exc:
        print(f"Error: {exc or type(exc).__name__}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())