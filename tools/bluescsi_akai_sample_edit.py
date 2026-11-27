#!/usr/bin/env python3
"""Edit or rename a resident Akai XL sample without replacing its PCM."""

import argparse
from collections import Counter
import json
import sys
import termios

from bluescsi_akai_list import query, read_line, serial_port, write_line
from bluescsi_akai_program import decode_header, exchange, payload
from bluescsi_akai_program_ops import encode_name, require_cap
from bluescsi_akai_roundtrip import MAX_SAMPLE_FRAMES, pcm, sample_snapshot, xset_expected


MODES = {"loop": 0, "loop-until-release": 1, "no-loop": 2, "one-shot": 3}
FIELDS = {"bandwidth": (1, 1, 0, 1), "root_key": (2, 1, 21, 127),
          "tune_raw": (20, 2, -12800, 12800), "rate": (138, 2, 1, 65535),
          "hold_loop_tune": (140, 1, -50, 50)}


def target_header(before, args):
    if len(before) != 192 or before[0] != 3 or before[15] != 0x80:
        raise ValueError("Sample edit requires a 192-byte XL sample header with a valid rate field")
    if before[136:138] not in (b"\0\0", b"\xff\xff"):
        raise ValueError("Stereo-linked samples are not supported")
    target = bytearray(before)

    def put(offset, size, value, minimum, maximum, name):
        if not minimum <= value <= maximum:
            raise ValueError(f"{name} must be in {minimum}–{maximum}")
        target[offset:offset + size] = value.to_bytes(size, "little", signed=minimum < 0)

    for name, (offset, size, minimum, maximum) in FIELDS.items():
        value = getattr(args, name)
        if value is not None:
            put(offset, size, value, minimum, maximum, name)
    if args.mode is not None:
        target[19] = MODES[args.mode]
    seen = set()
    for slot, at, frames, fraction, dwell in args.loop:
        if slot not in range(1, 5) or slot in seen:
            raise ValueError("Specify each loop slot (1–4) at most once")
        seen.add(slot)
        base = 38 + (slot - 1) * 12
        put(base, 4, at, 0, 0xffffffff, "AT")
        put(base + 4, 2, fraction, 0, 65535, "loop fraction")
        put(base + 6, 4, frames, 0, 0xffffffff, "loop length")
        put(base + 10, 2, dwell, 0, 9999, "Dwell")
    for slot in args.loop_off:
        if slot not in range(1, 5) or slot in seen:
            raise ValueError("Specify each loop slot (1–4) at most once")
        seen.add(slot)
        base = 38 + (slot - 1) * 12
        target[base + 10:base + 12] = b"\0\0"

    if before[38:86] != target[38:86] or before[19] != target[19]:
        def le(offset, size):
            return int.from_bytes(target[offset:offset + size], "little")

        first, last = le(30, 4), le(34, 4)
        if target[19] > 3 or not first <= last < le(26, 4):
            raise ValueError("Invalid current playback range or target playback mode")
        active = False
        for slot in range(4):
            base = 38 + slot * 12
            dwell = le(base + 10, 2)
            if not dwell:
                continue
            active = True
            at, length = le(base, 4), le(base + 4, 6)
            if not (dwell <= 9999 and first <= at <= last and 0 < length <= (at - first) * 65536):
                raise ValueError(f"Loop {slot + 1} has invalid Dwell or extends outside the current playback range")
        if target[19] < 2 and not active:
            raise ValueError("Looping mode requires at least one active loop")
    return bytes(target)


def edit_sample(fd, args):
    query(fd, ping_only=True)
    write_line(fd, b"XSETCAPS\n", 2)
    if read_line(fd, 3) != b"AKAI-SAMPLE-EDIT-1":
        raise ValueError("Sample editing requires AKAI-SAMPLE-EDIT-1 and InitiatorAkaiSampleEdit=true")
    names, index, before, info = sample_snapshot(fd, args.sample)
    target = target_header(before, args)
    result = {"sample": args.sample, "index": index, "before_hex": before.hex(), "target_hex": target.hex(),
              "changed_offsets": [i for i, (old, new) in enumerate(zip(before, target)) if old != new],
              "applied": False}
    if not args.apply or before == target:
        return result
    original_pcm = None
    if args.verify_pcm:
        if not 1 <= info["frames"] <= MAX_SAMPLE_FRAMES:
            raise ValueError(f"--verify-pcm requires 1–{MAX_SAMPLE_FRAMES} sample frames")
        original_pcm = pcm(fd, index, info["frames"])
    try:
        reply = exchange(fd, b"XSET " + (bytes((index,)) + before + target).hex().encode())
        readback = decode_header(reply, 0x0b, bytes((index & 15, index >> 4)), bytes((index & 127, index >> 7)))
        actual_names, actual_index, actual, _ = sample_snapshot(fd, args.sample)
        if (actual_names != names or actual_index != index or readback != actual
                or actual != xset_expected(before, target, actual)):
            raise ValueError("Sample list or header readback differs from the planned edit")
        if original_pcm is not None and pcm(fd, index, info["frames"]) != original_pcm:
            raise ValueError("PCM differs after the edit")
    except (OSError, ValueError, termios.error) as exc:
        raise ValueError(f"Edit not verified: {exc}. Inspect sampler RAM; no retry or rollback sent") from exc
    return {**result, "applied": True, "readback_hex": actual.hex(), "pcm_verified": original_pcm is not None}


def rename_sample(fd, args):
    old = encode_name(args.sample)
    new = encode_name(args.rename_to)
    if old == new:
        raise ValueError("Choose a different Sample name")
    query(fd, ping_only=True)
    require_cap(fd, b"SRENCAPS", b"AKAI-SREN-1")
    names, index, before, info = sample_snapshot(fd, args.sample)
    if len(before) != 192 or before[0] != 3 or before[15] != 0x80 or before[3:15] != old:
        raise ValueError("Rename requires a matching 192-byte XL Sample header")
    if before[136:138] not in (b"\0\0", b"\xff\xff"):
        raise ValueError("Stereo-linked samples are not supported")
    if args.rename_to in names:
        raise ValueError("Destination Sample name already exists")
    result = {"sample": args.sample, "new_name": args.rename_to, "index": index, "applied": False}
    if not args.apply:
        return result
    original_pcm = None
    if args.verify_pcm:
        if not 1 <= info["frames"] <= MAX_SAMPLE_FRAMES:
            raise ValueError(f"--verify-pcm requires 1–{MAX_SAMPLE_FRAMES} sample frames")
        require_cap(fd, b"PCMCAPS", b"AKAI-PCM-1")
        original_pcm = pcm(fd, index, info["frames"])
    expected = Counter(args.rename_to if name == args.sample else name for name in names)
    try:
        reply = exchange(fd, b"SREN " + (bytes((index,)) + before + new).hex().encode())
        if payload(reply, 0x16) != b"\0":
            raise ValueError("Rename was not acknowledged")
        actual_names, actual_index, actual, _ = sample_snapshot(fd, args.rename_to)
        if Counter(actual_names) != expected or actual != before[:3] + new + before[15:]:
            raise ValueError("Sample list or header differs from the planned rename")
        if original_pcm is not None and pcm(fd, actual_index, info["frames"]) != original_pcm:
            raise ValueError("PCM differs after the rename")
    except (OSError, ValueError, termios.error) as exc:
        raise ValueError(f"Rename not verified: {exc}. Inspect sampler RAM; no retry or rollback sent") from exc
    return {**result, "applied": True, "new_index": actual_index, "pcm_verified": original_pcm is not None}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="BlueSCSI CDC device, e.g. /dev/cu.usbmodem1234")
    parser.add_argument("--sample", required=True, help="Exact name of an unpaired RAM sample")
    parser.add_argument("--rename-to", help="Rename the Sample; cannot be combined with settings edits")
    parser.add_argument("--root-key", type=int)
    parser.add_argument("--tune-raw", type=int, help="Signed tuning in 1/256 semitone units")
    parser.add_argument("--bandwidth", type=int, choices=(0, 1))
    parser.add_argument("--rate", type=int, help="Header sample rate in Hz (does not resample PCM)")
    parser.add_argument("--hold-loop-tune", type=int, help="Signed cents")
    parser.add_argument("--mode", choices=MODES)
    parser.add_argument("--loop", action="append", nargs=5, type=int, default=[],
                        metavar=("SLOT", "AT", "FRAMES", "FRACTION", "DWELL"))
    parser.add_argument("--loop-off", action="append", type=int, default=[], metavar="SLOT")
    parser.add_argument("--apply", action="store_true", help="Write to RAM; default only previews the changes")
    parser.add_argument("--verify-pcm", action="store_true", help="Compare full SDS PCM before and after --apply")
    args = parser.parse_args()
    settings = args.loop or args.loop_off or args.mode or any(getattr(args, name) is not None for name in FIELDS)
    if args.rename_to is None and not settings:
        parser.error("specify --rename-to or at least one sample setting to change")
    if args.rename_to is not None and settings:
        parser.error("--rename-to cannot be combined with settings edits")
    if args.verify_pcm and not args.apply:
        parser.error("--verify-pcm requires --apply")
    try:
        with serial_port(args.port) as fd:
            result = edit_sample(fd, args) if args.rename_to is None else rename_sample(fd, args)
    except (OSError, ValueError, termios.error) as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(result, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())