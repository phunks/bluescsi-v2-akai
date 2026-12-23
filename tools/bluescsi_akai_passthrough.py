#!/usr/bin/env python3
"""List, download or append Akai samples using AKAI CDC and/or raw SCP1."""

import argparse
import asyncio
from contextlib import asynccontextmanager, suppress
import fcntl
import hashlib
import json
from pathlib import Path
from statistics import median
import struct
import sys
import termios
import time
import wave

from bluescsi_akai_bulk import STREAM_WIDE_CAP, parse_pcm_us, read_binary_stream
from bluescsi_akai_info import parse_sample, parse_sample_header, parse_status, sample_header_bytes
from bluescsi_akai_list import encode_name, list_samples, parse_list, read_line, serial_port, write_line
from bluescsi_akai_program import exchange
from bluescsi_akai_stereo_upload import read_wav
from bluescsi_scsi_bridge import (LARGE_DATA_OUT, MAX_DATA, MAX_DATA_OUT, MAX_PCM_DATA_IN,
                                  MAX_PCM_64_DATA_IN, MAX_READ_STREAM_DEPTH, MAX_WIDE_DATA_IN,
                                  QUEUE_DEPTH, STREAM_DEPTH, WRITE_DEPTHS, Command, ScsiBridge)


NO_SAMPLE_HEADER = bytes.fromhex("f04700164801f7")
LAST_TIMING_FIELDS = (
    "commands", "failed", "interrupted", "in_bytes", "out_bytes", "chunks",
    "boundaries", "dma_us", "decode_us", "rearm_us", "frame_wait_us",
    "frame_wait_count", "immediate_rearms", "bulk_commands", "bulk_bytes",
    "inner_gaps", "inner_us", "boundary_gaps", "boundary_us",
)
SCP1_RATES = (11025, 22050, 44100)
DEFAULT_READ_WINDOW = 16 * 1024
CDC_REQUESTS = (DEFAULT_READ_WINDOW, 32 * 1024, 64 * 1024)
READ_WINDOWS = (*CDC_REQUESTS, 128 * 1024, 256 * 1024, 512 * 1024)
EXPERIMENTAL_READ_WINDOWS = (1024 * 1024, 2 * 1024 * 1024)
EXTENDED_READ_WINDOWS = (*READ_WINDOWS, *EXPERIMENTAL_READ_WINDOWS)
FAST_READ_WINDOW = 512 * 1024
FAST_READ_BLOCK = MAX_PCM_DATA_IN
FAST_READ_PIPELINE = QUEUE_DEPTH
DEFAULT_BENCHMARK_DEPTHS = (1, QUEUE_DEPTH, STREAM_DEPTH)
READ_DEPTHS = (*DEFAULT_BENCHMARK_DEPTHS, MAX_READ_STREAM_DEPTH)
READ_BLOCKS = (MAX_DATA, 8192, MAX_WIDE_DATA_IN, MAX_PCM_DATA_IN, MAX_PCM_64_DATA_IN)
WRITE_BLOCKS = (MAX_DATA, MAX_DATA_OUT, 16384, 32768, LARGE_DATA_OUT)


def septets(value, size):
    return bytes((value >> (7 * i)) & 127 for i in range(size))


def transfer_cdb(op, size, bulk=False):
    return bytes((op, 0)) + size.to_bytes(3, "big") + bytes((0x80 if bulk else 0,))


def print_roundtrip_timing(started, pcm_started, verify_started, ended, size):
    for label, seconds in (
        ("Upload (PCM + Bulk exit)", verify_started - pcm_started),
        ("Readback (header + PCM verification)", ended - verify_started),
        ("End-to-end", ended - started),
    ):
        rate = f", {size / 1024 / seconds:.2f} KiB/s" if seconds > 0 else ""
        print(f"{label}: {seconds * 1000:.2f} ms{rate}")


def sample_sysex(index, name, frames, rate):
    raw = bytearray(192)
    raw[:3] = bytes((3, 1, 60))
    raw[3:15] = encode_name(name)
    raw[15], raw[19] = 0x80, 3
    raw[26:30] = frames.to_bytes(4, "little")
    raw[34:38] = (frames - 1).to_bytes(4, "little")
    raw[136:138] = b"\xff\xff"
    raw[138:140] = rate.to_bytes(2, "little")
    nibbles = bytearray(2 * len(raw))
    nibbles[::2] = bytes(byte & 15 for byte in raw)
    nibbles[1::2] = bytes(byte >> 4 for byte in raw)
    return bytes.fromhex("f047000b48") + septets(index, 2) + nibbles + b"\xf7"


class Akai:
    def __init__(self, bridge, target):
        self.bridge, self.target = bridge, target

    async def batch(self, commands, *, read_stream=False, write_stream=False):
        exchange = self.bridge.stream_reads if read_stream else self.bridge.stream_writes if write_stream else self.bridge.batch
        replies = await exchange(commands)
        for command, reply in zip(commands, replies):
            count = reply.discarded if command.discard_in else len(reply.data)
            if (reply.result or reply.status or count != command.data_in
                    or reply.written != len(command.data_out)):
                raise ValueError(f"CDB {command.cdb.hex()}: result={reply.result}, status=0x{reply.status:02x}, "
                                 f"in={count}/{command.data_in}, out={reply.written}/{len(command.data_out)}")
        return [reply.data for reply in replies]

    async def command(self, cdb, size=0, data=b""):
        return (await self.batch((Command(self.target, cdb, size, data),)))[0]

    @asynccontextmanager
    async def mode(self, bulk=False):
        await self.command(bytes((9, 0, 1, int(bulk), 0, 0)))
        try:
            if await self.pending():
                raise ValueError("Sampler MIDI queue is not empty")
            yield
        except ValueError as exc:
            try:
                await self.command(bytes.fromhex("090000000000"))
            except (ValueError, OSError) as cleanup:
                raise ValueError(f"{exc}; leaving sampler mode failed: {cleanup}") from exc
            raise
        else:
            await self.command(bytes.fromhex("090000000000"))

    async def pending(self, bulk=False):
        return int.from_bytes(await self.command(transfer_cdb(0x0d, 0, bulk), 3), "big")

    async def send(self, msg):
        await self.command(transfer_cdb(0x0c, len(msg)), data=msg)

    async def receive(self, timeout=2, accept_wait=False, trace=None):
        deadline = time.monotonic() + timeout
        data = bytearray()
        while time.monotonic() < deadline:
            started = time.perf_counter()
            count = await self.pending()
            if trace is not None:
                trace.append({"poll_ms": (time.perf_counter() - started) * 1000, "pending_bytes": count, "waits": 0})
            if count:
                if count > MAX_DATA - len(data):
                    raise ValueError("Oversized sampler SysEx reply")
                started = time.perf_counter()
                data.extend(await self.command(transfer_cdb(0x0e, count), count))
                if trace is not None:
                    trace[-1]["read_ms"] = (time.perf_counter() - started) * 1000
                while (accept_wait and len(data) >= 6 and data[:4] == bytes.fromhex("f07e007c")
                       and (data[4] < 128 or data[4] == 255) and data[5] == 0xf7):
                    del data[:6]
                    if trace is not None:
                        trace[-1]["waits"] += 1
                if data and data[-1] == 0xf7:
                    return bytes(data)
            await asyncio.sleep(0.01)
        raise ValueError(f"Incomplete sampler SysEx reply: {data.hex()}")

    async def metadata(self, opcode, body=b""):
        async with self.mode():
            await self.send(bytes((0xf0, 0x47, 0, opcode, 0x48)) + body + b"\xf7")
            return await self.receive()

    async def names(self):
        return parse_list(await self.metadata(4))

    async def sample(self, index):
        reply = await self.metadata(0x0a, septets(index, 2))
        if reply == NO_SAMPLE_HEADER:
            raise ValueError(f"No sample in slot {index}; run 'list' to see available slots (numbered from 0)")
        return parse_sample(reply, index)

    def check_read_block(self, block_bytes, *, pcm_in=False):
        if block_bytes not in READ_BLOCKS:
            raise ValueError("Invalid SCP1 read CDB size")
        if block_bytes in (MAX_PCM_DATA_IN, MAX_PCM_64_DATA_IN) and not pcm_in:
            raise ValueError(f"{block_bytes // 1024} KiB READ requires --pcm-in; nothing sent to the sampler")
        limit = self.bridge.max_pcm_data_in if pcm_in else self.bridge.max_data_in
        if (pcm_in or block_bytes > MAX_DATA) and block_bytes > limit:
            raise ValueError(f"Firmware does not support {block_bytes} DATA IN bytes; nothing sent to the sampler")

    async def download(self, index, frames, *, pipeline=STREAM_DEPTH, window_bytes=DEFAULT_READ_WINDOW,
                       block_bytes=MAX_DATA, timing=None, discard=None, pcm_in=False):
        if not 0 <= index <= 255 or not 1 <= frames <= 0xffffff:
            raise ValueError("Invalid sample slot or frame count")
        if pipeline not in READ_DEPTHS:
            raise ValueError("Invalid SCP1 read pipeline depth")
        if window_bytes not in EXTENDED_READ_WINDOWS:
            raise ValueError("Invalid SCP1 read window size")
        if window_bytes in EXPERIMENTAL_READ_WINDOWS and not pcm_in:
            raise ValueError(f"{window_bytes // 1024} KiB READ window requires --pcm-in; nothing sent to the sampler")
        self.check_read_block(block_bytes, pcm_in=pcm_in)
        if discard not in (None, "chunked", "full") or (discard and not self.bridge.supports_discard_in):
            raise ValueError("Discard DATA IN requires diagnostic firmware and PIO")
        if pcm_in and (discard or not self.bridge.supports_pcm_in):
            raise ValueError("Streaming PCM DATA IN requires compatible firmware and cannot be combined with discard")
        # The sampler request is in 16-bit frames; the CDB size is independent of the window.
        window_frames = window_bytes // 2
        data = bytearray()
        for start in range(0, frames, window_frames):
            count = min(window_frames, frames - start)
            if timing is not None:
                entered = time.perf_counter()
            async with self.mode(bulk=True):
                if timing is not None:
                    request_at = time.perf_counter()
                await self.send(bytes.fromhex("f047000c48") + septets(index, 2) + septets(start, 4)
                                + septets(count, 4) + bytes.fromhex("0100f7"))
                if timing is not None:
                    poll_at = time.perf_counter()
                    polls = 0
                deadline = time.monotonic() + 2
                while True:
                    ready = await self.pending(bulk=True)
                    if timing is not None:
                        polls += 1
                    if ready or time.monotonic() >= deadline:
                        break
                    await asyncio.sleep(0.01)
                if ready != 2 * count:
                    raise ValueError(f"Sampler advertised {ready} PCM bytes, expected {2 * count}")
                if timing is not None:
                    pcm_at = time.perf_counter()
                    batches = []
                    previous_reply_at = None
                window_sizes = [min(block_bytes, ready - offset)
                                for offset in range(0, ready, block_bytes)]
                if block_bytes == MAX_PCM_64_DATA_IN:
                    sizes = []
                    for size in window_sizes:
                        if size == MAX_PCM_64_DATA_IN:
                            sizes.append(size)
                            continue
                        while size > MAX_PCM_DATA_IN:
                            sizes.append(MAX_PCM_DATA_IN)
                            size -= MAX_PCM_DATA_IN
                        if size:
                            sizes.append(size)
                else:
                    sizes = window_sizes
                cdb_count = len(sizes)
                offset_bytes = 0
                for batch_start in range(0, len(sizes), pipeline):
                    batch_sizes = sizes[batch_start:batch_start + pipeline]
                    commands = [Command(self.target, transfer_cdb(0x0e, size, True), size, after_good=i != 0,
                                        discard_in=discard is not None, full_discard=discard == "full", pcm_in=pcm_in)
                                for i, size in enumerate(batch_sizes)]
                    if timing is not None:
                        submit_at = time.perf_counter()
                    blocks = await self.batch(commands, read_stream=len(batch_sizes) > QUEUE_DEPTH)
                    if timing is not None:
                        reply_at = time.perf_counter()
                    for block in blocks:
                        data.extend(block)
                    if timing is not None:
                        # Host exchange boundaries, not USB packet or SCSI bus timestamps.
                        batches.append(dict(offset_bytes=offset_bytes, pcm_bytes=sum(batch_sizes),
                                            cdbs=len(batch_sizes),
                                            exchange_ms=(reply_at - submit_at) * 1000,
                                            host_gap_ms=None if previous_reply_at is None else
                                            (submit_at - previous_reply_at) * 1000))
                        previous_reply_at = reply_at
                    offset_bytes += sum(batch_sizes)
                if timing is not None:
                    leave_at = time.perf_counter()
            if timing is not None:
                left = time.perf_counter()
                timing.append(dict(start_frame=start, frames=count, advertised_bytes=ready, ready_polls=polls,
                                   pcm_cdbs=cdb_count,
                                   bulk_enter_ms=(request_at - entered) * 1000,
                                   request_ms=(poll_at - request_at) * 1000,
                                   ready_ms=(pcm_at - poll_at) * 1000,
                                   pcm_ms=(leave_at - pcm_at) * 1000,
                                   bulk_exit_ms=(left - leave_at) * 1000, batches=batches))
        return bytes(data)

    async def append(self, name, rate, frames, pcm, *, pipeline=QUEUE_DEPTH, block_bytes=MAX_DATA,
                     stream_data_out=False, pio_data_out=False, timing=None,
                     readback_window_bytes=DEFAULT_READ_WINDOW, roundtrip=None):
        encode_name(name)
        if pipeline not in (1, *WRITE_DEPTHS) or rate not in SCP1_RATES or not 1 <= frames <= 0xffffff or len(pcm) != 2 * frames:
            raise ValueError("Invalid SCP1 upload parameters")
        if readback_window_bytes not in READ_WINDOWS:
            raise ValueError("Invalid SCP1 readback window size; nothing sent to the sampler")
        if block_bytes not in WRITE_BLOCKS or (block_bytes > MAX_DATA_OUT and pipeline != 1):
            raise ValueError("Large SCP1 writes require --pipeline 1 and a supported block size")
        if block_bytes > MAX_DATA and block_bytes > self.bridge.max_data_out:
            raise ValueError(f"Firmware does not support {block_bytes} DATA OUT bytes; nothing sent to the sampler")
        if stream_data_out and (block_bytes <= MAX_DATA_OUT or not self.bridge.supports_stream_write):
            raise ValueError("--stream-data-out requires a large block and streaming firmware; nothing sent to the sampler")
        if pio_data_out and (not stream_data_out or not self.bridge.supports_pio_write):
            raise ValueError("--pio-data-out requires --stream-data-out and PIO-write firmware; nothing sent to the sampler")
        names = await self.names()
        index = len(names)
        if name in names or index > 255:
            raise ValueError("Use a unique sample name and an available slot in 0–255")
        if names and (await self.sample(index - 1))["name"] != names[-1]:
            raise ValueError("Last slot does not match sampler list")
        if await self.metadata(0x0a, septets(index, 2)) != NO_SAMPLE_HEADER:
            raise ValueError("Append candidate did not return the expected no-header reply")
        status = parse_status(await self.metadata(0))
        if (status["free_ram_bytes"] is None or status["free_ram_bytes"] < len(pcm)
                or not status["free_header_blocks"] or await self.names() != names):
            raise ValueError("Sampler capacity unknown, insufficient, or sample list changed")
        async with self.mode(bulk=True):
            header_start = time.perf_counter()
            await self.send(sample_sysex(index, name, frames, rate))
            header_sent = time.perf_counter()
            polls = []
            if timing is None:
                ack = await self.receive(5, accept_wait=True)
            else:
                ack = await self.receive(5, accept_wait=True, trace=polls)
            ack_end = time.perf_counter()
            if timing is not None:
                timing.update(header_send_ms=(header_sent - header_start) * 1000,
                              ack_wait_ms=(ack_end - header_sent) * 1000, ack=ack.hex(), ack_polls=polls)
            if ack not in (bytes.fromhex("f04700164800f7"), bytes.fromhex("f07e007f00f7")):
                raise ValueError(f"Sampler rejected the sample header: {ack.hex()}")
            pcm_start = time.perf_counter()
            for start in range(0, len(pcm), block_bytes * pipeline):
                blocks = [pcm[offset:offset + block_bytes]
                          for offset in range(start, min(len(pcm), start + block_bytes * pipeline), block_bytes)]
                await self.batch([Command(self.target, transfer_cdb(0x0c, len(block), True), data_out=block,
                                          after_good=i != 0, stream_data_out=stream_data_out and len(block) > MAX_DATA_OUT,
                                          pio_data_out=pio_data_out and len(block) > MAX_DATA_OUT)
                                  for i, block in enumerate(blocks)],
                                 write_stream=len(blocks) > QUEUE_DEPTH)
            pcm_end = time.perf_counter()
            if timing is not None:
                timing.update(pcm_ms=(pcm_end - pcm_start) * 1000,
                              header_to_last_pcm_ms=(pcm_end - header_start) * 1000)
        verify_started = time.perf_counter()
        header = await self.sample(index)
        if (header["name"], header["frames"], header["sample_rate_hz"]) != (name, frames, rate):
            raise ValueError("Uploaded sample header does not match")
        read_start = time.perf_counter()
        if await self.download(index, frames, window_bytes=readback_window_bytes) != pcm:
            raise ValueError("Uploaded PCM differs on readback")
        if roundtrip is not None:
            roundtrip.update(pcm_started=pcm_start, verify_started=verify_started, ended=time.perf_counter())
        if timing is not None:
            timing.update(readback_ms=(time.perf_counter() - read_start) * 1000, slot=index,
                          rate_hz=rate, bytes=len(pcm), pipeline=pipeline, block_bytes=block_bytes,
                              readback_window_bytes=readback_window_bytes,
                          stream_data_out=stream_data_out, pio_data_out=pio_data_out,
                          pcm_commands=(len(pcm) + block_bytes - 1) // block_bytes, sha256=hashlib.sha256(pcm).hexdigest())
        return index


def verify_cdc_pcm(fd, slot, pcm, request_bytes, timed):
    times = [] if timed else None
    for start in range(0, len(pcm), request_bytes):
        expected = pcm[start:start + request_bytes]
        actual = read_binary_stream(fd, slot, start // 2, len(expected) // 2, wide=True, pcm_times=times)
        if actual != expected:
            context = f"PCM mismatch in request starting at frame {start // 2}"
            if len(actual) != len(expected):
                raise ValueError(f"{context}: expected {len(expected)} bytes, got {len(actual)}")
            # Only scan the failed request; successful timings are unaffected.
            first = next(i for i, pair in enumerate(zip(expected, actual)) if pair[0] != pair[1])
            last = first
            changed = bits = 0
            for i in range(first, len(expected)):
                delta = expected[i] ^ actual[i]
                if delta:
                    last = i
                    changed += 1
                    bits += delta.bit_count()
            frame = first & ~1
            raise ValueError(
                f"{context}: first frame {(start + first) // 2}, absolute byte {start + first}, "
                f"offset in 16 KiB payload {first % 16384}, offset in 4 KiB block {first % 4096}, "
                f"PCM16LE expected {expected[frame:frame + 2].hex()}, got {actual[frame:frame + 2].hex()}, "
                f"first byte XOR 0x{expected[first] ^ actual[first]:02x}, "
                f"{changed} differing bytes ({bits} bits), last frame {(start + last) // 2}")
    return sum(times) if timed else None


def benchmark_readback(args, fd):
    rate, frames, pcm = read_wav(args.reference, 1, rates=SCP1_RATES)
    if len(pcm) < max(CDC_REQUESTS):
        raise ValueError("Use at least 64 KiB of mono PCM to compare request sizes")
    write_line(fd, b"BPSRTCAPS\n", 2)
    if read_line(fd, 2) != b"AKAI-BULK-STREAM-TIMED-1":
        raise ValueError("Timed BPSRT readback is unavailable")
    header = parse_sample(exchange(fd, f"SDAT {args.index:04x}".encode()), args.index)
    if (header["frames"], header["sample_rate_hz"], header["stereo_partner_address_raw"]) != (frames, rate, 0xffff):
        raise ValueError("Resident mono sample does not match the reference WAV metadata")
    print(f"Sample {args.index} {header['name']}, {len(pcm)} PCM bytes, BPSRT verified reads", flush=True)
    sizes = (args.request_kib * 1024,) if args.request_kib else CDC_REQUESTS
    timings = {size: [] for size in sizes}
    for trial in range(args.runs):
        shift = trial % len(sizes)
        for size in sizes[shift:] + sizes[:shift]:
            started = time.perf_counter()
            try:
                pcm_us = verify_cdc_pcm(fd, args.index, pcm, size, True)
            except ValueError as exc:
                raise ValueError(f"trial {trial + 1}, {size // 1024} KiB, slot {args.index}: {exc}") from exc
            elapsed = time.perf_counter() - started
            timings[size].append(elapsed)
            print(f"trial {trial + 1}, {size // 1024} KiB: host {elapsed * 1000:.3f} ms, "
                  f"Pico PCM {pcm_us / 1000:.3f} ms", flush=True)
    baseline = median(timings[DEFAULT_READ_WINDOW]) if len(sizes) > 1 else None
    for size, samples in timings.items():
        elapsed = median(samples)
        comparison = f", time saved vs 16 KiB: {1 - elapsed / baseline:+.2%}" if baseline else ""
        print(f"{size // 1024} KiB: median {elapsed * 1000:.3f} ms "
              f"(min {min(samples) * 1000:.3f}, max {max(samples) * 1000:.3f}), "
              f"{len(pcm) / 1024 / elapsed:.2f} KiB/s{comparison}")


async def split_upload(args, fd, fixture):
    started = time.perf_counter()
    timed = getattr(args, "roundtrip_timing", False)
    scp1_readback = getattr(args, "scp1_readback", False)
    rate, frames, pcm = fixture
    readback_windows = READ_WINDOWS if scp1_readback else CDC_REQUESTS
    if (not args.hybrid or args.target != 6 or args.pipeline != 1 or args.block_bytes != LARGE_DATA_OUT
            or not args.stream_data_out or not args.pio_data_out or args.readback_window_bytes not in readback_windows
            or not 1 <= frames <= 0xffffff or len(pcm) != 2 * frames or rate not in SCP1_RATES):
        readback = "16–512 KiB" if scp1_readback else "16/32/64 KiB"
        raise ValueError("Split upload requires --hybrid, target 6, --pipeline 1, --block-bytes 65536, "
                         f"--stream-data-out, --pio-data-out and {readback} readback requests")
    encoded_name = encode_name(args.name)
    write_line(fd, b"SCP1WRITECAPS\n", 2)
    if read_line(fd, 2) != b"SCP1WRITE-1":
        raise ValueError("Firmware does not advertise split PCM upload")
    # BPSRTCAPS/BPSRWCAPS also preflight bulk-read and wide-stream firmware
    # support before any write, even when --scp1-readback replaces the data
    # readback transport later.
    write_line(fd, b"BPSRTCAPS\n" if timed else b"BPSRWCAPS\n", 2)
    if read_line(fd, 2) != (b"AKAI-BULK-STREAM-TIMED-1" if timed else STREAM_WIDE_CAP):
        raise ValueError("Split upload requires compatible AKAI CDC wide PCM readback firmware")
    names = list_samples(fd)
    index = len(names)
    if any(not name or "?" in name for name in names):
        raise ValueError("Invalid sample name in LIST; nothing written")
    encoded_names = [encode_name(name) for name in names]
    if len(set(encoded_names)) != len(encoded_names):
        raise ValueError("Duplicate sample name in LIST; nothing written")
    if encoded_name in encoded_names or index >= 255:
        raise ValueError("Use a unique sample name and an available slot in 0–254")
    left_suffix = encode_name("A" * 10 + "-L")[-2:]
    right_suffix = encode_name("A" * 10 + "-R")[-2:]
    if encoded_name.endswith(left_suffix) or encoded_name.endswith(right_suffix):
        opposite = encoded_name[:-2] + (
            right_suffix if encoded_name.endswith(left_suffix) else left_suffix)
        if opposite in encoded_names:
            raise ValueError("Requested name has an existing opposite -L/-R sample; nothing written")

    def raw_header(slot):
        return exchange(fd, f"SDAT {slot:04x}".encode())

    for slot, name in enumerate(names):
        data = sample_header_bytes(raw_header(slot), slot)
        header = parse_sample_header(data, slot)
        if header["name"] != name:
            raise ValueError(f"SDAT does not match LIST for slot {slot}; nothing written")
        if data[0] == 0x83:
            raise ValueError(f"Resident 0x83-tagged sample (slot {slot}) prevents safe append; nothing written")
        if (len(data) == 192 and data[15] == 0x80
                and header["stereo_partner_address_raw"] not in (0, 0xffff)):
            raise ValueError(f"Resident stereo-paired sample (slot {slot}) prevents safe append; nothing written")
    if raw_header(index) != NO_SAMPLE_HEADER:
        raise ValueError("Append candidate did not return the expected no-header reply")
    status = parse_status(exchange(fd, b"STAT"))
    if (status["free_ram_bytes"] is None or status["free_ram_bytes"] < len(pcm)
            or not status["free_header_blocks"] or list_samples(fd) != names):
        raise ValueError("Sampler capacity unknown, insufficient, or sample list changed")
    meta = bytes((index,)) + frames.to_bytes(3, "little") + rate.to_bytes(2, "little") + encoded_name
    prepare_at = time.perf_counter()
    bridge = ScsiBridge(fd)
    args.write_attempted = True
    write_line(fd, b"SCP1WRITE " + meta.hex().encode() + b"\n", 2)
    ready = read_line(fd, 15)
    if ready != b"OK SCP1WRITE-1":
        raise ValueError(f"Split upload preparation failed: {ready!r}")
    # The prepared session accepts PCM CDBs only, not CAP1. The split CLI
    # requires the explicit 64 KiB streaming PIO configuration above; allow
    # that framing locally and validate every firmware reply as usual.
    bridge.max_data_out = LARGE_DATA_OUT
    bridge.supports_stream_write = bridge.supports_pio_write = True
    pcm_at = time.perf_counter()
    for offset in range(0, len(pcm), LARGE_DATA_OUT):
        block = pcm[offset:offset + LARGE_DATA_OUT]
        stream = len(block) > MAX_DATA_OUT
        reply = await bridge.run(Command(6, transfer_cdb(0x0c, len(block), True), data_out=block,
                                         stream_data_out=stream, pio_data_out=stream))
        if reply.result or reply.status or reply.written != len(block):
            raise ValueError("Split upload PCM or Bulk exit failed; inspect sampler RAM before retrying")
    verify_at = time.perf_counter()
    actual_names = list_samples(fd)
    if actual_names.count(args.name) != 1 or [name for name in actual_names if name != args.name] != names:
        raise ValueError("Sample inventory changed unexpectedly after split upload; inspect sampler RAM")
    index = actual_names.index(args.name)
    header = parse_sample(raw_header(index), index)
    if (header["name"], header["frames"], header["sample_rate_hz"]) != (args.name, frames, rate):
        raise ValueError("Uploaded header does not match")
    upload_pcm_us = None
    timing_excluded = 0.0
    if timed and scp1_readback:
        # SCP1PCMTIME is text-mode only, and SCP1BEGIN is one-way. Query it
        # after the text metadata checks but before leaving text mode. Keep
        # this diagnostic query out of the reported upload/readback spans.
        pcmtime_started = time.perf_counter()
        write_line(fd, b"SCP1PCMTIME\n", 2)
        upload_pcm_reply = read_line(fd, 2)
        upload_pcm_us = parse_pcm_us(upload_pcm_reply)
        timing_excluded = time.perf_counter() - pcmtime_started
    read_pcm_us = None
    if scp1_readback:
        write_line(fd, b"SCP1BEGIN\n", 2)
        reply = read_line(fd, 2)
        if reply != b"OK SCP1-1":
            raise ValueError(f"SCP1 switch rejected: {reply!r}")
        # SCP1BEGIN is one-way, so SCP1 capabilities can only be validated
        # after the switch. Probe before reading and never fall back to text.
        await bridge.probe()
        if not await bridge.probe_pcm_in(extended=True):
            raise ValueError("SCP1 readback requires CP32 streaming support; upload already completed")
        actual = await Akai(bridge, 6).download(index, frames, window_bytes=args.readback_window_bytes,
                                                pipeline=FAST_READ_PIPELINE, block_bytes=FAST_READ_BLOCK, pcm_in=True)
        if actual != pcm:
            raise ValueError("Uploaded PCM differs on readback")
    else:
        read_pcm_us = verify_cdc_pcm(fd, index, pcm, args.readback_window_bytes, timed)
    ended = time.perf_counter()
    metrics = {}
    if timed:
        if not scp1_readback:
            write_line(fd, b"SCP1PCMTIME\n", 2)
            upload_pcm_us = parse_pcm_us(read_line(fd, 2))
        metrics = dict(upload_ms=(verify_at - started) * 1000,
                       upload_pcm_ms=upload_pcm_us / 1000)
        metrics["read_ms"] = (ended - verify_at - timing_excluded) * 1000
        if not scp1_readback:
            # BPSRT supplies Pico SCSI PCM timing; SCP1 readback has no
            # equivalent firmware counter, so do not report host time as it.
            metrics["read_pcm_ms"] = read_pcm_us / 1000
        metrics["elapsed_ms"] = (ended - started - timing_excluded) * 1000
    print(f"Sample {index} {args.name}: header and PCM verified by readback")
    elapsed = ended - started
    if timed:
        for name, value in metrics.items():
            print(f"{name}: {value:.3f} ms" if not name.endswith("_pcm_ms") else f"{name}: {value:.3f} ms (Pico SCSI PCM commands)")
    else:
        print(f"End-to-end through readback: {elapsed * 1000:.2f} ms, {len(pcm) / 1024 / elapsed:.2f} KiB/s")
    if args.timing:
        print(json.dumps(dict(preflight_ms=(prepare_at - started) * 1000, prepare_ms=(pcm_at - prepare_at) * 1000,
                              pcm_and_exit_ms=(verify_at - pcm_at) * 1000,
                              readback_ms=(ended - verify_at - timing_excluded) * 1000,
                              **(metrics or {"elapsed_ms": elapsed * 1000}))))


def parse_last_timing(reply):
    if reply in (b"ERR no-timing", b"ERR timing-disabled"):
        raise ValueError(f"Last timing unavailable: {reply.decode('ascii')}")
    try:
        text = reply.decode("ascii")
    except UnicodeDecodeError as exc:
        raise ValueError("Malformed SCP1LASTTIMING reply: non-ASCII data") from exc
    tokens = text.split()
    if not tokens or tokens[0] != "SCP1LASTTIMING":
        raise ValueError(f"Unexpected reply to SCP1LASTTIMING: {text[:160]!r}; "
                         "firmware may not support last-timing")
    values = {}
    for token in tokens[1:]:
        key, sep, value = token.partition("=")
        if (not sep or not key or not value.isascii() or not value.isdigit()
                or key in values):
            raise ValueError(f"Malformed SCP1LASTTIMING reply: {text[:160]!r}")
        values[key] = int(value)
    missing = [field for field in LAST_TIMING_FIELDS if field not in values]
    if missing:
        raise ValueError(f"Malformed SCP1LASTTIMING reply; missing {', '.join(missing)}: {text[:160]!r}")
    return text, values


def query_last_timing(fd, as_json=False):
    write_line(fd, b"SCP1LASTTIMING\n", 2)
    text, values = parse_last_timing(read_line(fd, 2))
    print(json.dumps(values) if as_json else text)


async def run(args):
    if not args.port or not args.port.strip():
        raise ValueError("Port must not be empty; pass the BlueSCSI CDC device path "
                         "(for example /dev/cu.usbmodem1234)")
    if args.action == "last-timing":
        if not getattr(args, "hybrid", False):
            raise ValueError("last-timing requires --hybrid")
        with serial_port(args.port) as fd:
            try:
                query_last_timing(fd, getattr(args, "json", False))
            finally:
                with suppress(OSError):
                    fcntl.ioctl(fd, termios.TIOCMBIC, struct.pack("i", termios.TIOCM_DTR))
        return
    fixture = None
    if args.action == "upload":
        encode_name(args.name)
        fixture = read_wav(args.wav, 1, rates=SCP1_RATES)
        if not args.apply:
            rate, frames, _ = fixture
            print(f"Dry run: {args.name}, {frames} mono frames at {rate} Hz; no device accessed")
            return
    with serial_port(args.port) as fd:
        try:
            if args.action == "benchmark-readback":
                return benchmark_readback(args, fd)
            operation_started = time.perf_counter() if args.action == "upload" else None
            if args.action == "upload" and not args.legacy_direct:
                await split_upload(args, fd, fixture)
                return
            if args.action == "upload":
                print("Warning: --legacy-direct is deprecated; use --hybrid upload without --legacy-direct.", file=sys.stderr)
            metadata = metadata_started = None
            if getattr(args, "hybrid", False):
                if args.action in ("list", "download", "benchmark") and args.target != 6:
                    raise ValueError("Hybrid AKAI CDC metadata commands require sampler target 6")
                if args.action == "list":
                    for i, name in enumerate(list_samples(fd)):
                        print(f"{i:3d}  {name}")
                    return
                if args.action in ("download", "benchmark"):
                    if args.action == "download":
                        if Path(args.wav).exists():
                            raise ValueError(f"Output already exists: {args.wav}")
                        metadata_started = time.perf_counter()
                    raw = exchange(fd, f"SDAT {args.index:04x}".encode())
                    if raw == NO_SAMPLE_HEADER:
                        raise ValueError(f"No sample in slot {args.index}; run 'list' to see available slots (numbered from 0)")
                    header = parse_sample(raw, args.index)
                    status = parse_status(exchange(fd, b"STAT")) if args.action == "benchmark" else None
                    metadata = header, status
                write_line(fd, b"SCP1BEGIN\n", 2)
                reply = read_line(fd, 2)
                if reply != b"OK SCP1-1":
                    raise ValueError(f"SCP1 switch rejected: {reply!r}")
            await operate(args, ScsiBridge(fd), fixture, metadata=metadata, metadata_started=metadata_started,
                          operation_started=operation_started)
        finally:
            with suppress(OSError):
                fcntl.ioctl(fd, termios.TIOCMBIC, struct.pack("i", termios.TIOCM_DTR))


async def operate(args, bridge, fixture, *, metadata=None, metadata_started=None, operation_started=None):
    if args.action == "upload" and getattr(args, "roundtrip_timing", False) and operation_started is None:
        operation_started = time.perf_counter()
    pcm_in = getattr(args, "pcm_in", False)
    if (args.action in ("download", "benchmark")
            and getattr(args, "window_bytes", None) in EXPERIMENTAL_READ_WINDOWS and not pcm_in):
        raise ValueError(f"{args.window_bytes // 1024} KiB READ window requires --pcm-in; nothing sent to the sampler")
    await bridge.probe()
    if pcm_in:
        if args.block_bytes == MAX_PCM_64_DATA_IN:
            supported = await bridge.probe_pcm_in(full=True)
        else:
            supported = await bridge.probe_pcm_in(extended=args.block_bytes > MAX_WIDE_DATA_IN)
        if not supported:
            raise ValueError(f"{args.block_bytes}-byte streaming PCM READ requires compatible firmware and PIO")
    akai = Akai(bridge, args.target)
    if args.action == "probe":
        print(f"SCP1 (USB only), max DATA OUT {bridge.max_data_out} bytes")
        print(f"Max DATA IN {bridge.max_data_in} bytes")
        if bridge.supports_discard_in:
            print("Discard DATA IN diagnostic supported")
        if bridge.supports_stream_write:
            print("Streaming DATA OUT supported")
        if bridge.supports_pio_write:
            print("PIO DATA OUT supported")
    elif args.action == "usb-rx":
        payload = bytes(range(256)) * (LARGE_DATA_OUT // 256)
        await bridge.measure_usb_rx(payload)
        print("USB-only: Pico acknowledged 65536 bytes; check the SCP1 USB RX row on the SD card")
    elif args.action == "usb-in":
        elapsed = await bridge.measure_usb_in()
        print(f"USB-only IN: 65536 bytes verified, {elapsed * 1000:.3f} ms, {64 / elapsed:.2f} KiB/s")
    elif args.action == "list":
        for i, name in enumerate(await akai.names()):
            print(f"{i:3d}  {name}")
    elif args.action == "download":
        akai.check_read_block(args.block_bytes, pcm_in=pcm_in)
        if Path(args.wav).exists():
            raise ValueError(f"Output already exists: {args.wav}")
        header = metadata[0] if metadata is not None else await akai.sample(args.index)
        if not header["sample_rate_hz"] or header["stereo_partner_address_raw"] != 0xffff:
            raise ValueError("Download requires a mono sample header with a known rate")
        started = time.monotonic()
        pcm = await akai.download(args.index, header["frames"], pipeline=args.pipeline, window_bytes=args.window_bytes,
                                  block_bytes=args.block_bytes, pcm_in=pcm_in)
        seconds = time.monotonic() - started
        with open(args.wav, "xb") as output, wave.open(output, "wb") as wav:
            wav.setparams((1, 2, header["sample_rate_hz"], 0, "NONE", "not compressed"))
            wav.writeframes(pcm)
        print(f"{len(pcm)} PCM bytes, Bulk read {len(pcm) / 1024 / seconds:.2f} KiB/s, SHA-256 {hashlib.sha256(pcm).hexdigest()}")
        if metadata_started is not None:
            total = time.perf_counter() - metadata_started
            print(f"End-to-end through WAV output: {total * 1000:.2f} ms, {len(pcm) / 1024 / total:.2f} KiB/s")
    elif args.action == "benchmark":
        akai.check_read_block(args.block_bytes, pcm_in=pcm_in)
        if args.discard and not bridge.supports_discard_in:
            raise ValueError("Discard DATA IN requires diagnostic firmware and PIO")
        rate, frames, pcm = read_wav(args.reference, 1, rates=SCP1_RATES)
        header = metadata[0] if metadata is not None else await akai.sample(args.index)
        if (header["frames"], header["sample_rate_hz"], header["stereo_partner_address_raw"]) != (frames, rate, 0xffff):
            raise ValueError("Resident mono sample does not match the reference WAV metadata")
        status = metadata[1] if metadata is not None else parse_status(await akai.metadata(0))
        actual_request = min(args.window_bytes, len(pcm))
        request_info = f"{args.window_bytes} bytes/request"
        if actual_request != args.window_bytes:
            request_info += f" (actual max {actual_request} bytes)"
        print(f"Sample {args.index} {header['name']}, OS {status['os_version']}, {len(pcm)} PCM bytes, "
              f"{request_info}, {args.block_bytes} bytes/CDB", flush=True)
        timings = {depth: [] for depth in (DEFAULT_BENCHMARK_DEPTHS if args.pipeline is None else (args.pipeline,))}
        for trial in range(args.runs):
            depths = list(timings)
            for depth in depths[trial % len(depths):] + depths[:trial % len(depths)]:
                windows = [] if args.timing else None
                started = time.perf_counter()
                actual = await akai.download(args.index, frames, pipeline=depth, window_bytes=args.window_bytes,
                                             block_bytes=args.block_bytes, timing=windows, discard=args.discard, pcm_in=pcm_in)
                elapsed = time.perf_counter() - started
                if not args.discard and actual != pcm:
                    raise ValueError(f"PCM mismatch on trial {trial + 1}, pipeline {depth}")
                timings[depth].append(elapsed)
                print(f"trial {trial + 1}, pipeline {depth}: {elapsed * 1000:.2f} ms", flush=True)
                if windows is not None:
                    print(json.dumps(dict(trial=trial + 1, slot=args.index, pipeline=depth, window_bytes=args.window_bytes,
                                          block_bytes=args.block_bytes, elapsed_ms=elapsed * 1000, windows=windows)), flush=True)
        for depth, results in timings.items():
            elapsed = median(results)
            print(f"pipeline {depth}: median {elapsed * 1000:.2f} ms, {len(pcm) / 1024 / elapsed:.2f} KiB/s")
        if args.discard:
            print(f"Discard DATA IN ({args.discard}): exact counts and GOOD status checked; no PCM compared. "
                  "See SCP1 DISCARD IN on the SD card for Pico timings, and SCP1 DISCARD RAW if present for the raw-slot mode.")
        else:
            print(f"All reads matched reference PCM SHA-256 {hashlib.sha256(pcm).hexdigest()}")
    else:
        timing = {} if args.timing else None
        roundtrip = {} if getattr(args, "roundtrip_timing", False) else None
        args.write_attempted = True
        index = await akai.append(args.name, *fixture, pipeline=args.pipeline, block_bytes=args.block_bytes,
                                  stream_data_out=args.stream_data_out, pio_data_out=args.pio_data_out, timing=timing,
                                  readback_window_bytes=args.readback_window_bytes, roundtrip=roundtrip)
        if operation_started is not None:
            elapsed = (roundtrip["ended"] if roundtrip is not None else time.perf_counter()) - operation_started
            if roundtrip is None:
                print(f"End-to-end through readback: {elapsed * 1000:.2f} ms, {len(fixture[2]) / 1024 / elapsed:.2f} KiB/s")
            if timing is not None:
                timing["elapsed_ms"] = elapsed * 1000
        print(f"Sample {index} {args.name}: header and PCM verified by readback")
        if roundtrip is not None:
            print_roundtrip_timing(operation_started, **roundtrip, size=len(fixture[2]))
        if timing is not None:
            print(json.dumps(timing))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="BlueSCSI CDC device, e.g. /dev/cu.usbmodem1234")
    parser.add_argument("--target", type=int, choices=range(8), default=6)
    parser.add_argument("--hybrid", action="store_true",
                        help="Use AKAI CDC for list/read metadata, then switch to SCP1 for reads; uploads still switch first")
    parser.add_argument("--json", action="store_true", default=False,
                        help="Print last-timing reply as numeric JSON")
    actions = parser.add_subparsers(dest="action", required=True)
    actions.add_parser("probe")
    actions.add_parser("usb-rx", help="Measure 64 KiB of CDC OUT without selecting SCSI")
    actions.add_parser("usb-in", help="Verify 64 KiB of CDC IN from fixed slots without selecting SCSI")
    actions.add_parser("list")
    last_timing = actions.add_parser("last-timing", help="Read the firmware's last SCSI timing counters via CDC text")
    last_timing.add_argument("--json", action="store_true", default=argparse.SUPPRESS,
                             help="Print the timing fields as numeric JSON")
    compare = actions.add_parser("benchmark-readback", help="Read-only BPSRT comparison: 16/32/64 KiB requests")
    compare.add_argument("index", type=int, choices=range(256), metavar="SLOT")
    compare.add_argument("reference", help="Matching mono WAV with at least 64 KiB of PCM")
    compare.add_argument("--runs", type=int, choices=range(1, 21), default=6, metavar="1–20")
    compare.add_argument("--request-kib", type=int, choices=(16, 32, 64), help="Test only one BPSRT request size")
    download = actions.add_parser("download")
    download.add_argument("index", type=int, choices=range(256), metavar="SLOT")
    download.add_argument("wav")
    download.add_argument("--pipeline", type=int, choices=READ_DEPTHS,
                          help=f"SCP1 read pipeline depth (default: {STREAM_DEPTH})")
    benchmark = actions.add_parser("benchmark", help="Compare read-only stop-and-wait, paired and streamed reads")
    benchmark.add_argument("index", type=int, choices=range(256), metavar="SLOT")
    benchmark.add_argument("reference", help="Mono WAV expected to match the resident sample")
    benchmark.add_argument("--runs", type=int, choices=range(1, 21), default=5, metavar="1–20")
    benchmark.add_argument("--pipeline", type=int, choices=READ_DEPTHS, help="Use only this depth (default: compare 1, 2 and 4)")
    benchmark.add_argument("--timing", action="store_true", help="Print window and CDB batch timings as JSON after each verified read")
    modes = benchmark.add_mutually_exclusive_group()
    modes.add_argument("--discard", choices=("chunked", "full"),
                       help="Diagnostic only: discard PCM on Pico (2 KiB DMA runs or one run per CDB)")
    modes.add_argument("--pcm-in", action="store_true", default=None, help="Overlap SCSI PCM reception with USB IN")
    download.add_argument("--pcm-in", action="store_true", default=None, help="Overlap SCSI PCM reception with USB IN")
    for action in (download, benchmark):
        action.add_argument("--fast-read", action="store_true",
                            help=f"Preset: --window-bytes {FAST_READ_WINDOW}, --block-bytes {FAST_READ_BLOCK}, "
                                 f"--pipeline {FAST_READ_PIPELINE}, --pcm-in")
        action.add_argument("--window-bytes", type=int, choices=EXTENDED_READ_WINDOWS,
                            help=f"PCM bytes per sampler request (default: {DEFAULT_READ_WINDOW}; "
                                 "1/2 MiB require --pcm-in)")
        action.add_argument("--block-bytes", type=int, choices=READ_BLOCKS,
                            help=f"DATA IN bytes per CDB (default: {MAX_DATA}; larger sizes require experimental firmware)")
    upload = actions.add_parser("upload", description="Upload with --hybrid: prepare over AKAI CDC and send only PCM over SCP1.")
    upload.add_argument("name")
    upload.add_argument("wav")
    upload.add_argument("--apply", action="store_true")
    upload_mode = upload.add_mutually_exclusive_group()
    upload_mode.add_argument("--split-control", dest="legacy_direct", action="store_false",
                             help="Use split control (the default)")
    upload_mode.add_argument("--legacy-direct", action="store_true",
                             help="Deprecated: send both SHDR and PCM over direct SCP1")
    upload.set_defaults(legacy_direct=False)
    upload.add_argument("--pipeline", type=int, choices=(1, *WRITE_DEPTHS))
    upload.add_argument("--block-bytes", type=int, choices=WRITE_BLOCKS)
    upload.add_argument("--stream-data-out", action="store_true", default=None,
                        help="Overlap USB reception and SCSI within a large CDB")
    upload.add_argument("--pio-data-out", action="store_true", default=None,
                        help="Use PIO+DMA for streaming DATA OUT")
    upload.add_argument("--readback-window-bytes", type=int, choices=READ_WINDOWS,
                        help="PCM bytes per request (default: 16384, or 524288 with --scp1-readback)")
    upload.add_argument("--scp1-readback", action="store_true",
                        help="Verify via streaming SCP1 after upload; first confirm CP32 with benchmark --fast-read")
    upload.add_argument("--timing", action="store_true", help="Print per-stage and ACK-poll timing as JSON")
    upload.add_argument("--roundtrip-timing", action="store_true",
                        help="Report upload, verified readback and end-to-end times and effective rates")
    args = parser.parse_args()
    if args.action == "last-timing" and not args.hybrid:
        parser.error("last-timing requires --hybrid")
    if args.action == "benchmark-readback" and (not args.hybrid or args.target != 6):
        parser.error("benchmark-readback requires --hybrid and target 6")
    if args.action in ("download", "benchmark"):
        if args.fast_read:
            if args.action == "benchmark" and args.discard is not None:
                parser.error("--fast-read cannot be combined with --discard")
            if args.pipeline not in (None, FAST_READ_PIPELINE):
                parser.error(f"--fast-read requires --pipeline {FAST_READ_PIPELINE}")
            if args.window_bytes not in (None, FAST_READ_WINDOW):
                parser.error(f"--fast-read requires --window-bytes {FAST_READ_WINDOW}")
            if args.block_bytes not in (None, FAST_READ_BLOCK):
                parser.error(f"--fast-read requires --block-bytes {FAST_READ_BLOCK}")
            args.pipeline = FAST_READ_PIPELINE
            args.window_bytes = FAST_READ_WINDOW
            args.block_bytes = FAST_READ_BLOCK
            args.pcm_in = True
        else:
            if args.action == "download" and args.pipeline is None:
                args.pipeline = STREAM_DEPTH
            if args.window_bytes is None:
                args.window_bytes = DEFAULT_READ_WINDOW
            if args.block_bytes is None:
                args.block_bytes = MAX_DATA
            args.pcm_in = bool(args.pcm_in)
    if (args.action in ("download", "benchmark")
            and args.window_bytes in EXPERIMENTAL_READ_WINDOWS and not args.pcm_in):
        parser.error(f"--window-bytes {args.window_bytes} requires --pcm-in")
    if args.action == "upload":
        split = not args.legacy_direct
        if args.readback_window_bytes is None:
            args.readback_window_bytes = FAST_READ_WINDOW if args.scp1_readback else DEFAULT_READ_WINDOW
        if args.scp1_readback and not split:
            parser.error("--scp1-readback requires split upload; remove --legacy-direct")
        if split and not args.scp1_readback and args.readback_window_bytes not in CDC_REQUESTS:
            parser.error("split readback accepts 16384, 32768 or 65536 bytes")
        if split and not args.hybrid:
            parser.error("split upload requires --hybrid; direct upload requires --legacy-direct")
        if args.pipeline is None:
            args.pipeline = 1 if split else QUEUE_DEPTH
        if args.block_bytes is None:
            args.block_bytes = LARGE_DATA_OUT if split else MAX_DATA
        if args.stream_data_out is None:
            args.stream_data_out = split
        if args.pio_data_out is None:
            args.pio_data_out = split
    try:
        asyncio.run(run(args))
    except (OSError, ValueError, termios.error, wave.Error, EOFError, KeyboardInterrupt) as exc:
        print(f"Error: {exc or type(exc).__name__}", file=sys.stderr)
        if getattr(args, "write_attempted", False):
            print("Inspect sampler RAM before retrying; a sample may have been partially written.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
