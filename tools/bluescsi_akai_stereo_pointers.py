#!/usr/bin/env python3
"""Set or clear an XL stereo pair; SPTR-2 also writes the Sample tag."""

import argparse
import json
import sys
import termios

from bluescsi_akai_info import read_stereo_snapshot
from bluescsi_akai_list import read_line, serial_port, write_line
from bluescsi_akai_program import exchange


def operate(fd, left, right, program, keygroup, *, clear=False, apply=False):
    before = read_stereo_snapshot(fd, left, right, (program, keygroup))
    comparison = before["keygroup_comparison"]
    own = [comparison[f"{side}_sbadd"] for side in ("left", "right")]
    if None in own or own[0] == own[1]:
        raise ValueError("Assign the two Samples to separate Zones of the selected Keygroup first")
    samples = [before[side] for side in ("left", "right")]
    headers = [bytes.fromhex(sample["header_hex"]) for sample in samples]
    write_line(fd, b"SPTRCAPS\n", 2)
    capability = read_line(fd, 3)
    if capability not in (b"AKAI-SPTR-1", b"AKAI-SPTR-2"):
        raise ValueError(f"Enable InitiatorAkaiStereoPointers=true to preview the pair: {capability!r}")
    tagged = capability == b"AKAI-SPTR-2"
    allowed_tags = (3, 0x83) if tagged and clear else (3,)
    if any(len(h) != 192 or h[0] not in allowed_tags or h[15] != 0x80 for h in headers) or headers[0][0] != headers[1][0]:
        raise ValueError("Incompatible or mismatched XL Sample tags")
    if not clear and any(not samples[0][key] or samples[0][key] != samples[1][key]
                         for key in ("frames", "sample_rate_hz")):
        raise ValueError("The two Samples must have equal, nonzero lengths and rates")
    targets = [0xffff, 0xffff] if clear else own[::-1]
    reciprocal = [s["stereo_partner_address_raw"] for s in samples] == own[::-1]
    for sample, expected in zip(samples, own[::-1]):
        old = sample["stereo_partner_address_raw"]
        if (old != expected if clear else old not in (0, 0xffff) and not (tagged and reciprocal)):
            raise ValueError("Existing SSPAIR state does not match the requested operation")
    tag = 3 if clear or not tagged else 0x83
    result = {"applied": False, "operation": "clear" if clear else "set", "header_tag": f"0x{tag:02x}",
              "samples": [{"name": s["name"], "sbadd": f"{a:04x}", "sspair_before": f"{s['stereo_partner_address_raw']:04x}",
                           "sspair_after": f"{t:04x}"} for s, a, t in zip(samples, own, targets)]}
    if not apply:
        return result
    selectors = bytes((program, keygroup | (0x80 if clear else 0), *(s["index"] for s in samples)))
    try:
        if exchange(fd, b"SPTR " + (selectors + b"".join(headers)).hex().encode()) != bytes.fromhex("f04700164800f7"):
            raise ValueError("Unexpected SPTR reply")
        after = read_stereo_snapshot(fd, left, right, (program, keygroup))
        for side, header, target, address in zip(("left", "right"), headers, targets, own):
            wanted = bytes((tag,)) + header[1:136] + target.to_bytes(2, "little") + header[138:]
            if after[side]["header_hex"] != wanted.hex() or after["keygroup_comparison"][side + "_sbadd"] != address:
                raise ValueError(f"Unexpected {side} readback")
    except (OSError, ValueError, termios.error, KeyboardInterrupt) as exc:
        raise ValueError(f"SPTR not verified: {exc}. Inspect sampler RAM; no retry or rollback sent") from exc
    return {**result, "applied": True, "reciprocal_address_match": after["keygroup_comparison"]["reciprocal_address_match"]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port")
    parser.add_argument("left")
    parser.add_argument("right")
    parser.add_argument("--keygroup", nargs=2, type=int, required=True, metavar=("PROGRAM", "KEYGROUP"))
    parser.add_argument("--clear", action="store_true", help="Clear a reciprocal pair and restore tag 0x03")
    parser.add_argument("--apply", action="store_true", help="Actually write; otherwise preview only")
    args = parser.parse_args()
    program, group = args.keygroup
    if not (0 <= program <= 255 and 0 <= group <= 127):
        parser.error("Expected a Program index 0–255 and Keygroup index 0–127")
    try:
        with serial_port(args.port) as fd:
            result = operate(fd, args.left, args.right, program, group, clear=args.clear, apply=args.apply)
    except (OSError, ValueError, termios.error) as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())