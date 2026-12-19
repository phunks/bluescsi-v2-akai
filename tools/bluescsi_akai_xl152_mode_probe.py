#!/usr/bin/env python3
"""Probe an XL OS 1.52 panel key via SCP1; dry run unless --apply is passed."""

import argparse
import asyncio
from contextlib import suppress
import fcntl
import struct
import sys
import termios
import time

from bluescsi_akai_panel_dump import decode, request_body
from bluescsi_akai_list import read_line, serial_port, write_line
from bluescsi_akai_passthrough import Akai
from bluescsi_scsi_bridge import ScsiBridge


KEYS = {"single": (0, 0, 0x0000), "multi": (4, 2, 0x0002)}
PLAYBACK, DISPLAY, PAGE = (1, 75), (1, 91), (2, 15)
SETTLE_SECONDS = 0.2


def key_frame(key, released):
    return bytes((0xf0, 0x47, 0, 0x20, 0x48, key, int(released), 0xf7))


async def read_state(akai):
    state = []
    for entry in (PLAYBACK, DISPLAY, PAGE):
        await akai.send(bytes.fromhex("f047003348") + request_body(entry) + b"\xf7")
        state.append(int(decode(entry, await akai.receive()), 16))
    return tuple(state)


def show(label, state):
    playback, display, page = state
    print(f"{label}: byte[75]={playback:02X} byte[91]={display:02X} word[15]={page:04X}", flush=True)


async def probe(akai, mode, *, ensure=False):
    key, display, page = KEYS[mode]
    expected = (display // 2, display, page)
    other_mode = "multi" if mode == "single" else "single"
    _, source_display, source_page = KEYS[other_mode]
    async with akai.mode():
        before = await read_state(akai)
        show("Before", before)
        if ensure and matches_mode(before, mode):
            return {"before": before, "after": before, "switched": False}
        if not (matches_mode(before, other_mode) if ensure else
                before == (source_display // 2, source_display, source_page)):
            raise ValueError(f"Start from the opposite mode using the physical {other_mode.upper()} button")
        started = time.monotonic()
        try:
            await akai.send(key_frame(key, released=False))
            await asyncio.sleep(SETTLE_SECONDS)
        finally:
            try:
                await akai.send(key_frame(key, released=True))
            except (OSError, ValueError) as exc:
                raise ValueError(f"Key release could not be sent; stop testing: {exc}") from exc
        await asyncio.sleep(SETTLE_SECONDS)
        after = await read_state(akai)
        show("After", after)
        if not (matches_mode(after, mode) if ensure else after == expected):
            raise ValueError(f"Panel/playback did not reach {mode.upper()} after {time.monotonic() - started:.2f}s")
    return {"before": before, "after": after, "switched": True}


def matches_mode(state, mode):
    _, display, _ = KEYS[mode]
    playback, actual_display, page = state
    return (playback == display // 2 and actual_display == display and page & 0xff == display
            and page >> 8 <= (6 if mode == "single" else 5))


def hybrid_probe(fd, mode, *, ensure=False):
    try:
        write_line(fd, b"SCP1BEGIN\n", 2)
        reply = read_line(fd, 2)
        if reply != b"OK SCP1-1":
            raise ValueError(f"SCP1 switch rejected: {reply!r}")
        return asyncio.run(probe(Akai(ScsiBridge(fd), 6), mode, ensure=ensure))
    finally:
        fcntl.ioctl(fd, termios.TIOCMBIC, struct.pack("i", termios.TIOCM_DTR))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=KEYS)
    parser.add_argument("--port", help="BlueSCSI CDC device")
    parser.add_argument("--target", type=int, choices=range(7), default=6)
    parser.add_argument("--direct", action="store_true", help="Port is already in SCP1 mode")
    parser.add_argument("--apply", action="store_true", help="Send to a confirmed, idle XL OS 1.52 only")
    args = parser.parse_args(argv)
    key, _, _ = KEYS[args.mode]
    if not args.apply:
        print(f"Dry run: press {key_frame(key, False).hex(' ')}; release {key_frame(key, True).hex(' ')}")
        return 0
    if not args.port:
        parser.error("--apply requires --port")
    try:
        with serial_port(args.port) as fd:
            try:
                if not args.direct:
                    write_line(fd, b"SCP1BEGIN\n", 2)
                    reply = read_line(fd, 2)
                    if reply != b"OK SCP1-1":
                        raise ValueError(f"SCP1 switch rejected: {reply!r}")
                asyncio.run(probe(Akai(ScsiBridge(fd), args.target), args.mode))
                print("Readback matched. Now test an app Fn page and listen; this probe does not verify persistence.")
            finally:
                with suppress(OSError):
                    fcntl.ioctl(fd, termios.TIOCMBIC, struct.pack("i", termios.TIOCM_DTR))
    except (OSError, ValueError, termios.error, EOFError, KeyboardInterrupt) as exc:
        print(f"Error: {exc or type(exc).__name__}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())