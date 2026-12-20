#!/usr/bin/env python3
"""Upload a stereo WAV or two mono WAVs as BASE-L and BASE-R Akai RAM Samples."""

import argparse
import json
from pathlib import Path
import sys
import termios
import wave

from bluescsi_akai_info import parse_status, require_info
from bluescsi_akai_list import list_samples, serial_port
from bluescsi_akai_program import exchange
from bluescsi_akai_program_ops import encode_name, require_cap
from bluescsi_akai_roundtrip import FIXTURE_CAPS, NO_HEADER, bulk_upload_fixture, pcm, sample_snapshot


def stereo_names(path, base=None):
    base = path.stem.upper() if base is None else base
    if not base.strip() or base != base.strip() or len(base) > 10 or "." in base:
        raise ValueError("Use --name with an Akai base name of 1–10 characters, without an extension or outer spaces")
    return tuple((name, encode_name(name)) for name in (base + "-L", base + "-R"))


def read_wav(path, required_channels, *, rates=(22050, 44100)):
    with open(path, "rb") as source, wave.open(source, "rb") as wav:
        channels, width, rate, frames, *_ = wav.getparams()
        if channels != required_channels or width != 2 or rate not in rates or not 1 <= frames <= 0xffffff:
            layout = "stereo" if required_channels == 2 else "mono"
            raise ValueError(f"Use {layout} 16-bit PCM WAV at {' or '.join(map(str, rates))} Hz, with 1–16777215 frames")
        start = source.tell()
        expected = channels * width * frames
        data = wav.readframes(frames)
        # Some sample libraries omit the four WAVE bytes from the RIFF size.
        # Recover only if the declared data chunk ends exactly at physical EOF.
        if len(data) == expected - 4 and source.seek(0, 2) == start + expected:
            source.seek(4)
            riff_size = int.from_bytes(source.read(4), "little")
            source.seek(start - 8)
            if (riff_size + 12 == start + expected
                    and source.read(8) == b"data" + expected.to_bytes(4, "little")):
                source.seek(start + len(data))
                data += source.read(4)
        if len(data) != expected:
            raise ValueError(f"Truncated WAV: {path}")
    return rate, frames, data


def load_stereo(path, right_path=None):
    if right_path is not None:
        rate, frames, left = read_wav(path, 1)
        right_rate, right_frames, right = read_wav(right_path, 1)
        if (rate, frames) != (right_rate, right_frames):
            raise ValueError("Left and right WAVs must have the same rate and frame count")
        return rate, (left, right)
    rate, frames, data = read_wav(path, 2)
    left, right = bytearray(2 * frames), bytearray(2 * frames)
    left[::2], left[1::2] = data[::4], data[1::4]
    right[::2], right[1::2] = data[2::4], data[3::4]
    return rate, (bytes(left), bytes(right))


def upload_stereo(fd, names, rate, channels, *, apply=False, verify_pcm=False):
    require_info(fd)
    require_cap(fd, b"BULKUPLOADCAPS", FIXTURE_CAPS["BULKUPLOADCAPS"])
    if verify_pcm:
        require_cap(fd, b"PCMCAPS", b"AKAI-PCM-1")
    before = list_samples(fd)
    occupied = {name.casefold() for name in before}
    if any(name.casefold() in occupied for name, _ in names):
        raise ValueError("A destination Sample already exists; choose another --name")
    first = len(before)
    if first > 254:
        raise ValueError("Two append slots are needed within the supported Sample index range (0–255)")
    frames = len(channels[0]) // 2
    needed = sum(map(len, channels))
    status = parse_status(exchange(fd, b"STAT"))
    if (status["free_header_blocks"] or 0) < 2 or (status["free_ram_bytes"] or 0) < needed:
        raise ValueError(f"Need verified free RAM of at least {needed} bytes and two free header blocks")

    def check_append(slot, expected):
        if list_samples(fd) != expected or exchange(fd, f"SDAT {slot:04x}".encode()) != NO_HEADER:
            raise ValueError(f"Cannot verify the list and vacant append index {slot}")

    check_append(first, before)
    result = {"sample_rate_hz": rate, "frames_per_sample": frames, "applied": False, "pcm_verified": False,
              "samples": [{"name": name, "index": first + i} for i, (name, _) in enumerate(names)]}
    if not apply:
        return result

    expected = before.copy()
    for i, ((name, encoded), data) in enumerate(zip(names, channels)):
        slot = first + i
        try:
            if i:
                check_append(slot, expected)
            bulk_upload_fixture(fd, slot, encoded, rate, data, lambda *_args, **_fields: None)
            actual, index, header, info = sample_snapshot(fd, name)
            expected.append(name)
            if (actual != expected or index != slot or len(header) != 192 or header[3:15] != encoded
                    or (info["frames"], info["sample_rate_hz"]) != (frames, rate)):
                raise ValueError("LIST or SDAT did not match the planned upload")
            if verify_pcm and pcm(fd, index, frames) != data:
                raise ValueError("SDS PCM readback did not match the WAV channel")
        except (OSError, ValueError, termios.error, KeyboardInterrupt) as exc:
            verified = ", ".join(item[0] for item in names[:i]) or "none"
            raise ValueError(f"Stopped at {name!r}: {exc}. Verified earlier: {verified}. "
                             "Inspect sampler RAM before retrying; no automatic retry or deletion") from exc
    return {**result, "applied": True, "pcm_verified": verify_pcm}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="BlueSCSI CDC device, e.g. /dev/cu.usbmodem1234")
    parser.add_argument("wav", type=Path, help="Stereo 16-bit PCM WAV, or the left mono WAV (22.05 or 44.1 kHz)")
    parser.add_argument("right_wav", type=Path, nargs="?", help="Right mono WAV when supplying two mono files")
    parser.add_argument("--name", help="Akai base name, at most 10 characters (default: uppercase WAV stem, without -L for mono input)")
    parser.add_argument("--apply", action="store_true", help="Upload both channels; default only checks and previews")
    parser.add_argument("--verify-pcm", action="store_true", help="Compare both uploaded channels with full SDS readback")
    args = parser.parse_args()
    if args.verify_pcm and not args.apply:
        parser.error("--verify-pcm requires --apply")
    try:
        base = args.name
        if base is None and args.right_wav is not None:
            base = args.wav.stem.upper().removesuffix("-L")
        names = stereo_names(args.wav, base)
        rate, channels = load_stereo(args.wav, args.right_wav)
        with serial_port(args.port) as fd:
            result = upload_stereo(fd, names, rate, channels, apply=args.apply, verify_pcm=args.verify_pcm)
    except (OSError, ValueError, EOFError, wave.Error, termios.error) as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
