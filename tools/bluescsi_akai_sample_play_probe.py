#!/usr/bin/env python3
"""Probe CD3000XL SAMPLE-mode selection and one SCP1 MIDI Note On/Off."""

import argparse
import asyncio
from contextlib import suppress
import fcntl
import struct
import sys
import termios
import time

from bluescsi_akai_info import parse_sample_header
from bluescsi_akai_list import query, read_line, serial_port, write_line
from bluescsi_akai_passthrough import Akai, NO_SAMPLE_HEADER, septets, transfer_cdb
from bluescsi_akai_program import decode_header
from bluescsi_akai_roundtrip import sample_snapshot
from bluescsi_scsi_bridge import Command, ScsiBridge


ENTER_MIDI = bytes((9, 0, 1, 0, 0, 0))
LEAVE_MIDI = bytes.fromhex("090000000000")


def le32(header, offset):
    return int.from_bytes(header[offset:offset + 4], "little")


def audition_frame(header):
    """Return the crate SampleHeader::audition_frame offset for decoded bytes."""
    if len(header) < 38:
        return 0
    frames, start, end = le32(header, 26), le32(header, 30), le32(header, 34)
    if end == 0xffffffff:
        return 0
    end += 1
    return start if start < end and end <= frames else 0


def sspair(header):
    bytes_pair = header[136:138]
    if len(bytes_pair) != 2 or bytes_pair in (b"\0\0", b"\xff\xff"):
        return None
    return int.from_bytes(bytes_pair, "little")


def standalone_mono(header):
    return bool(header) and header[0] == 3 and (len(header) < 140 or sspair(header) is None)


def mono_flag_changed(expected, live):
    return (len(expected) == 192 and len(live) == 192 and standalone_mono(expected)
            and (expected[134], live[134]) in ((0, 1), (1, 0))
            and expected[:134] == live[:134] and expected[135:] == live[135:])


def equivalent_after_select(expected, live):
    return expected == live or mono_flag_changed(expected, live)


def header_from_reply(reply, slot):
    if reply == NO_SAMPLE_HEADER:
        raise ValueError(f"Sampler reports no header at slot {slot}")
    data = decode_header(reply, 0x0b, bytes((slot & 15, slot >> 4)), bytes((slot & 127, slot >> 7)))
    parse_sample_header(data, slot)
    return data


async def enable_pcm(bridge):
    """Mirror Scp1Client::enable_pcm: CP64, CP32, CPI1, else buffered 4 KiB."""
    if await bridge.probe_pcm_in(full=True):
        return True
    if await bridge.probe_pcm_in(extended=True):
        return True
    return await bridge.probe_pcm_in()


async def read_one_frame(akai, slot, offset, pcm_in):
    async with akai.mode(bulk=True):
        await akai.send(bytes.fromhex("f047000c48") + septets(slot, 2) + septets(offset, 4)
                        + septets(1, 4) + bytes.fromhex("0100f7"))
        deadline = time.monotonic() + 2
        while True:
            ready = await akai.pending(bulk=True)
            if ready == 2:
                break
            if ready:
                raise ValueError(f"Sampler advertised {ready} PCM bytes, expected 2")
            if time.monotonic() >= deadline:
                raise ValueError("Sampler PCM not ready")
            await asyncio.sleep(0.01)
        command = Command(akai.target, transfer_cdb(0x0e, 2, True), 2, pcm_in=pcm_in)
        return (await akai.batch((command,)))[0]


async def select_sample_for_play(akai, slot, name, expected, pcm_in):
    """Crate select_sample_for_play equivalent for one PCM frame."""
    names = await akai.names()
    matches = [index for index, entry in enumerate(names) if entry == name]
    if matches != [slot]:
        raise ValueError(f"Akai sample #{slot} {name} is missing, moved, or ambiguous; refresh before selecting it")
    live = header_from_reply(await akai.metadata(0x0a, septets(slot, 2)), slot)
    if not equivalent_after_select(expected, live):
        raise ValueError(f"Akai sample #{slot} {name} header changed; refresh before selecting it")
    offset = audition_frame(expected)
    pcm = await read_one_frame(akai, slot, offset, pcm_in)
    if len(pcm) != 2:
        raise ValueError("Expected exactly one PCM frame")
    return offset, int.from_bytes(pcm, "little", signed=True)


async def play_midi_note(akai, channel, note, velocity, hold_ms):
    note_on = bytes((0x90 | (channel - 1), note, velocity))
    note_off = bytes((0x80 | (channel - 1), note, 0))
    mode_attempted = on_attempted = off_attempted = False
    failure = None
    cleanup_failures = []
    try:
        mode_attempted = True
        await akai.command(ENTER_MIDI)
        if await akai.pending():
            raise ValueError("Sampler MIDI queue is not empty")
        on_attempted = True
        await akai.send(note_on)
        await asyncio.sleep(hold_ms / 1000)
        off_attempted = True
        await akai.send(note_off)
    except BaseException as exc:
        failure = exc
    finally:
        if on_attempted and not off_attempted:
            off_attempted = True
            try:
                await akai.send(note_off)
            except BaseException as exc:
                cleanup_failures.append(f"Note Off: {exc}")
        if mode_attempted:
            try:
                await akai.command(LEAVE_MIDI)
            except BaseException as exc:
                cleanup_failures.append(f"leave MIDI mode: {exc}")
    if failure is not None:
        if cleanup_failures:
            text = f"{failure}; MIDI cleanup failed: {'; '.join(cleanup_failures)}"
            if isinstance(failure, (OSError, ValueError)):
                raise type(failure)(text) from failure
            print(f"Warning: {text}. Inspect the sampler before continuing.", file=sys.stderr)
        raise failure
    if cleanup_failures:
        raise ValueError("MIDI cleanup failed: " + "; ".join(cleanup_failures))


async def probe(akai, bridge, slot, name, expected, channel, note, velocity, hold_ms):
    await bridge.probe()
    pcm_in = await enable_pcm(bridge)
    offset, pcm = await select_sample_for_play(akai, slot, name, expected, pcm_in)
    await play_midi_note(akai, channel, note, velocity, hold_ms)
    return {"slot": slot, "name": name, "offset": offset, "pcm": pcm, "pcm_in": pcm_in}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="BlueSCSI CDC device, e.g. /dev/cu.usbmodem1234")
    parser.add_argument("--sample", required=True, help="Exact resident sample name to select and play")
    parser.add_argument("--channel", type=int, default=1, help="MIDI channel 1–16 (default 1)")
    parser.add_argument("--note", type=int, default=60, help="MIDI note 0–127 (default 60)")
    parser.add_argument("--velocity", type=int, default=127, help="Note On velocity 1–127 (default 127)")
    parser.add_argument("--hold-ms", type=int, default=200, help="Note On to Note Off hold in ms (default 200)")
    parser.add_argument("--target", type=int, choices=range(8), default=6)
    parser.add_argument("--confirm-sample-mode", action="store_true",
                        help="Confirm the CD3000XL was manually put in SAMPLE mode; no panel key is sent")
    args = parser.parse_args(argv)
    if not 1 <= args.channel <= 16:
        parser.error("--channel must be 1–16")
    if not 0 <= args.note <= 127:
        parser.error("--note must be 0–127")
    if not 1 <= args.velocity <= 127:
        parser.error("--velocity must be 1–127")
    if not 0 <= args.hold_ms <= 5000:
        parser.error("--hold-ms must be 0–5000 (short hold)")
    if not args.confirm_sample_mode:
        parser.error("--confirm-sample-mode is required after manually putting the CD3000XL in SAMPLE mode; "
                     "this tool does not guess or send a panel key")
    try:
        with serial_port(args.port) as fd:
            try:
                query(fd, ping_only=True)
                _, slot, expected, _ = sample_snapshot(fd, args.sample)
                write_line(fd, b"SCP1BEGIN\n", 2)
                reply = read_line(fd, 2)
                if reply != b"OK SCP1-1":
                    raise ValueError(f"SCP1 switch rejected: {reply!r}")
                bridge = ScsiBridge(fd)
                akai = Akai(bridge, args.target)
                result = asyncio.run(probe(akai, bridge, slot, args.sample, expected,
                                           args.channel, args.note, args.velocity, args.hold_ms))
            finally:
                with suppress(OSError):
                    fcntl.ioctl(fd, termios.TIOCMBIC, struct.pack("i", termios.TIOCM_DTR))
    except (OSError, ValueError, termios.error, EOFError, KeyboardInterrupt) as exc:
        print(f"Error: {exc or type(exc).__name__}", file=sys.stderr)
        return 1
    print(f"Selected sample {result['slot']} {result['name']} with PCM frame {result['offset']} = {result['pcm']}")
    print(f"Sent MIDI Note On/Off on channel {args.channel}, note {args.note}, "
          f"velocity {args.velocity}, hold {args.hold_ms} ms")
    return 0


if __name__ == "__main__":
    sys.exit(main())
