#!/usr/bin/env python3
"""Preview, apply and restore guarded AKAI Global/Misc edits over BlueSCSI CDC."""

import argparse
import json
import os
from pathlib import Path
import sys
import termios

from bluescsi_akai_info import describe_global, parse_global, read_global
from bluescsi_akai_list import serial_port
from bluescsi_akai_program import exchange
from bluescsi_akai_program_ops import require_cap


BLOCK_BYTES = 48
BACKUP_FORMAT = "bluescsi-akai-global-1"


def program_channel(text):
    if text.lower() in ("off", "omni"):
        return text.lower()
    try:
        number = int(text)
    except ValueError:
        number = 0
    if not 1 <= number <= 16:
        raise argparse.ArgumentTypeError("channel must be 1–16, off or omni")
    return number


def tuning(text):
    try:
        number = int(text)
    except ValueError as exc:
        raise argparse.ArgumentTypeError("tune must be an integer in -50–50") from exc
    if not -50 <= number <= 50:
        raise argparse.ArgumentTypeError("tune must be in -50–50")
    return number


def decode_block(text):
    if not isinstance(text, str) or len(text) != 2 * BLOCK_BYTES:
        raise ValueError("Expected a 48-byte Global block in hex")
    raw = bytes.fromhex(text)
    if len(raw) != BLOCK_BYTES:
        raise ValueError("Expected a 48-byte Global block in hex")
    return raw


def proposed_block(before, channel=None, semitones=None, cents=None):
    after = bytearray(before)
    if channel == "off":
        after[1:3] = b"\x00\x00"
    elif channel == "omni":
        after[1:3] = b"\x01\x01"
    elif channel is not None:
        after[:3] = bytes((channel - 1, 0, 1))
    if cents is not None:
        after[6] = cents + 50
    if semitones is not None:
        after[7] = (semitones + 9) & 255
    return bytes(after)


def check_restorable(before, target):
    # A backup is not sufficient if GSET would refuse to write its original values.
    if before[:3] != target[:3]:
        channel, omni, enabled = before[:3]
        if omni > 1 or enabled > 1 or (channel > 15 and
                                       (channel != target[0] or (enabled and not omni))):
            raise ValueError("Original Program Change bytes cannot be restored via GSET")
    if before[6] != target[6] and before[6] > 100:
        raise ValueError("Original Fine Tune byte cannot be restored via GSET")
    if before[7] != target[7] and 59 < before[7] < 215:
        raise ValueError("Original Master Tune byte cannot be restored via GSET")


def save_backup(path, before, target):
    # Exclusive creation: a previous recovery record must never be overwritten.
    with path.open("x", encoding="utf-8") as output:
        json.dump({"format": BACKUP_FORMAT, "before_hex": before.hex(), "target_hex": target.hex()},
                  output, indent=2)
        output.write("\n")
        output.flush()
        os.fsync(output.fileno())


def load_backup(path):
    with path.open(encoding="utf-8") as source:
        record = json.load(source)
    if not isinstance(record, dict) or record.get("format") != BACKUP_FORMAT:
        raise ValueError("Not a BlueSCSI Global backup")
    before, target = (decode_block(record.get(key)) for key in ("before_hex", "target_hex"))
    if before[3:6] != target[3:6] or before[8:] != target[8:]:
        raise ValueError("Backup changes protected Global bytes")
    return before, target


def write_block(fd, before, target):
    try:
        actual = parse_global(exchange(fd, b"GSET " + (before + target).hex().encode("ascii")))
        if decode_block(actual["misc_header_hex"]) != target:
            raise ValueError("Global readback differs from target")
    except (OSError, ValueError, termios.error) as exc:
        raise ValueError(f"Global write not verified: {exc}. Read Global before retrying; do not resend blindly") from exc
    return actual


def run(fd, operation, *, channel=None, semitones=None, cents=None, backup=None, apply=False):
    snapshot = read_global(fd)
    if operation == "read":
        return snapshot
    before = decode_block(snapshot["misc_header_hex"])
    if operation == "restore":
        target, previous_target = load_backup(backup)
        if before not in (target, previous_target):
            raise ValueError("Live Global block matches neither backup state; inspect it before restoring")
    else:
        target = proposed_block(before, channel, semitones, cents)
    result = {"operation": operation, "before": snapshot, "target": describe_global(target),
              "changed_offsets": [i for i, (a, b) in enumerate(zip(before, target)) if a != b], "applied": False}
    if not apply or before == target:
        return result
    require_cap(fd, b"GSETCAPS", b"AKAI-GLOBAL-WRITE-1")
    if operation == "set":
        if backup is None:
            raise ValueError("--apply requires a new --backup file; nothing written")
        check_restorable(before, target)
        save_backup(backup, before, target)
    return {**result, "backup": str(backup), "actual": write_block(fd, before, target), "applied": True}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="BlueSCSI USB CDC serial port")
    sub = parser.add_subparsers(dest="operation", required=True)
    sub.add_parser("read", help="Read Global settings without writing")
    edit = sub.add_parser("set", help="Preview or update one or more settings")
    edit.add_argument("--program-change-channel", dest="channel", type=program_channel)
    edit.add_argument("--tune-semitones", dest="semitones", type=tuning)
    edit.add_argument("--tune-cents", dest="cents", type=tuning)
    edit.add_argument("--backup", type=Path, help="New backup file, required for --apply")
    restore = sub.add_parser("restore", help="Preview or restore a verified matching backup")
    restore.add_argument("backup", type=Path)
    for command in (edit, restore):
        command.add_argument("--apply", action="store_true", help="Write to the sampler; default is preview")
    args = vars(parser.parse_args())
    port = args.pop("port")
    if args["operation"] == "set":
        if all(args[key] is None for key in ("channel", "semitones", "cents")):
            parser.error("set requires at least one setting")
        if args["apply"] and args["backup"] is None:
            parser.error("set --apply requires --backup")
    try:
        with serial_port(port) as fd:
            result = run(fd, **args)
        print(json.dumps(result, indent=2))
    except (OSError, ValueError, termios.error) as exc:
        print(str(exc), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())