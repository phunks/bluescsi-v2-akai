"""Async client for the BlueSCSI SCP1 raw SCSI-over-CDC bridge (POSIX)."""

import asyncio
from dataclasses import dataclass
import os
import struct
import time


MAX_DATA = 4096
MAX_WIDE_DATA_IN = 16384
WIDE_DATA_IN_CAP = 16
DISCARD_IN_FLAG = 16
FULL_DISCARD_FLAG = 32
DISCARD_IN_CAP = 32
PCM_IN_FLAG = 64
FULL_IN_FLAG = 0x80
PCM_64_FLAGS = PCM_IN_FLAG | FULL_IN_FLAG
PCM_IN_CHUNK = 2048
PCM_IN_TAG = int.from_bytes(b"CPI1", "little")
PCM_IN_32_TAG = int.from_bytes(b"CP32", "little")
PCM_IN_64_TAG = int.from_bytes(b"CP64", "little")
MAX_PCM_DATA_IN = 32768
MAX_PCM_64_DATA_IN = 65536
PCM_64_READ_CDB = bytes.fromhex("0e0001000080")
PCM_IN_LIMITS = {PCM_IN_TAG: MAX_WIDE_DATA_IN, PCM_IN_32_TAG: MAX_PCM_DATA_IN,
                 PCM_IN_64_TAG: MAX_PCM_64_DATA_IN}
MAX_DATA_OUT = 8192
LARGE_DATA_OUT = 65536
LARGE_FLAG = 2
STREAM_WRITE_FLAG = 4
PIO_WRITE_FLAG = 8
CAPS_TAG = int.from_bytes(b"CAP1", "little")
USB_RX_TAG = int.from_bytes(b"URX1", "little")
USB_RX_FLAG = 0x8000
USB_IN_TAG = int.from_bytes(b"UTX1", "little")
USB_IN_FLAG = 0x4000
USB_IN_REPLY_FLAG = 0x40
USB_IN_BYTES = 65536
QUEUE_DEPTH = 2
# SCP1 has two resident slots; CDC applies backpressure while both are occupied.
STREAM_DEPTH = 4
MAX_READ_STREAM_DEPTH = 16
WRITE_DEPTHS = (QUEUE_DEPTH, STREAM_DEPTH, 6, 8, 16)
REQUEST = struct.Struct("<4sIBBHHH")
REPLY = struct.Struct("<4sIBBBBHH")


class BridgeError(OSError):
    """Transport is no longer usable; disconnect before issuing more CDBs."""


@dataclass(frozen=True)
class Command:
    target: int
    cdb: bytes
    data_in: int = 0
    data_out: bytes = b""
    after_good: bool = False
    stream_data_out: bool = False
    pio_data_out: bool = False
    discard_in: bool = False
    full_discard: bool = False
    pcm_in: bool = False

    def _is_bulk_read(self):
        return len(self.cdb) == 6 and self.cdb[0] == 0x0e and self.cdb[5] == 0x80 and self.data_in > 0

    def _is_full_pcm_read(self):
        return self.pcm_in and self.data_in == MAX_PCM_64_DATA_IN

    def encode(self, tag):
        size = len(self.data_out)
        large = size > MAX_DATA_OUT
        in_limit = MAX_PCM_64_DATA_IN if self.pcm_in else MAX_WIDE_DATA_IN
        pcm_full = self._is_full_pcm_read()
        pcm_valid = (self.cdb == PCM_64_READ_CDB and not self.data_out) if pcm_full else (
            self._is_bulk_read() and 1 <= self.data_in <= MAX_PCM_DATA_IN
            and int.from_bytes(self.cdb[2:5], "big") == self.data_in)
        in16 = 0 if pcm_full else self.data_in
        if (not 0 <= self.target <= 7 or not 0 <= self.data_in <= in_limit
                or size > LARGE_DATA_OUT or (self.data_in and self.data_out) or (large and self.after_good)
                or (self.stream_data_out and not large)
                or (self.pio_data_out and not self.stream_data_out)
                or (self.full_discard and not self.discard_in)
                or (self.pcm_in and (self.discard_in or not pcm_valid))
                or (self.discard_in and not self._is_bulk_read())
                or (self.cdb and not 6 <= len(self.cdb) <= 16)
                or (not self.cdb and (self.target or self.data_in or self.data_out or self.after_good))):
            raise ValueError("Invalid SCP1 command or transfer length")
        flags = (LARGE_FLAG if large else int(self.after_good)) | (STREAM_WRITE_FLAG if self.stream_data_out else 0)
        if self.pio_data_out:
            flags |= PIO_WRITE_FLAG
        if self.discard_in:
            flags |= DISCARD_IN_FLAG | (FULL_DISCARD_FLAG if self.full_discard else 0)
        if self.pcm_in:
            flags |= PCM_IN_FLAG | (FULL_IN_FLAG if pcm_full else 0)
        return REQUEST.pack(b"SCP1", tag, self.target, len(self.cdb), in16,
                            size & 0xffff, flags) + self.cdb + self.data_out


@dataclass(frozen=True)
class Reply:
    result: int
    status: int
    message: int
    data: bytes
    written: int
    discarded: int = 0


async def _ready(fd, write):
    loop = asyncio.get_running_loop()
    waiting = loop.create_future()

    def wake():
        if not waiting.done():
            waiting.set_result(None)

    add, remove = (loop.add_writer, loop.remove_writer) if write else (loop.add_reader, loop.remove_reader)
    add(fd, wake)
    try:
        await waiting
    finally:
        remove(fd)


async def _read_exact(fd, size):
    data = bytearray()
    while len(data) < size:
        try:
            part = os.read(fd, size - len(data))
        except BlockingIOError:
            await _ready(fd, False)
            continue
        if not part:
            raise BridgeError("USB CDC disconnected")
        data.extend(part)
    return bytes(data)


async def _write_all(fd, data):
    remaining = memoryview(data)
    while remaining:
        try:
            count = os.write(fd, remaining)
        except BlockingIOError:
            await _ready(fd, True)
            continue
        if not count:
            raise BridgeError("USB CDC write made no progress")
        remaining = remaining[count:]


class ScsiBridge:
    """One client per open nonblocking CDC descriptor; responses stay ordered."""

    def __init__(self, fd, timeout=8):
        self.fd = fd
        self.timeout = timeout
        self._lock = asyncio.Lock()
        self._tag = 0
        self._failed = False
        self.max_data_out = MAX_DATA
        self.max_data_in = MAX_DATA
        self.supports_discard_in = False
        self.max_pcm_data_in = 0
        self.supports_stream_write = False
        self.supports_pio_write = False

    async def probe(self):
        await self._exchange((Command(0, b""),), 1, probe_tag=CAPS_TAG)

    @property
    def supports_pcm_in(self):
        return self.max_pcm_data_in > 0

    @property
    def supports_pcm_64(self):
        return self.max_pcm_data_in >= MAX_PCM_64_DATA_IN

    async def probe_pcm_in(self, *, extended=False, full=False):
        tag = PCM_IN_64_TAG if full else PCM_IN_32_TAG if extended else PCM_IN_TAG
        await self._exchange((Command(0, b""),), 1, probe_tag=tag)
        return self.supports_pcm_64 if full else self.supports_pcm_in

    async def probe_pcm_64(self):
        return await self.probe_pcm_in(full=True)

    async def _receive_pcm_chunks(self, header, command, tag):
        provisional = bytearray()
        while header[:4] == b"SPD1":
            _, actual_tag, a, b, c, d, size, offset = REPLY.unpack(header)
            if (actual_tag != tag or a or b or c or d or offset != len(provisional)
                    or not 0 < size <= min(PCM_IN_CHUNK, command.data_in - offset)):
                raise BridgeError(f"Invalid SCP1 PCM chunk for tag {tag}: {header.hex()}")
            provisional.extend(await _read_exact(self.fd, size))
            header = await _read_exact(self.fd, REPLY.size)
        return header, provisional

    async def measure_usb_rx(self, payload):
        """Receive exactly 64 KiB into Pico scratch without selecting SCSI."""
        if len(payload) != LARGE_DATA_OUT:
            raise ValueError("USB RX measurement requires exactly 65536 bytes")
        async with self._lock:
            if self._failed:
                raise BridgeError("SCP1 session failed; disconnect before measuring USB RX")

            async def exchange(flags, body, reply_flag):
                await _write_all(self.fd, REQUEST.pack(b"SCP1", USB_RX_TAG, 0, 0, 0, 0, flags) + body)
                expected = REPLY.pack(b"SPR1", USB_RX_TAG, 0, 0xff, 0xff, reply_flag, 0, 0)
                return await _read_exact(self.fd, REPLY.size) == expected

            try:
                if not await asyncio.wait_for(exchange(0, b"", 0x80), self.timeout):
                    raise BridgeError("USB RX control unavailable: flash the control UF2 and enable SCP1 timing")
                if not await asyncio.wait_for(exchange(USB_RX_FLAG, payload, LARGE_FLAG), self.timeout):
                    raise BridgeError("USB RX control did not acknowledge all 65536 bytes")
            except (OSError, asyncio.CancelledError):
                self._failed = True
                raise

    async def measure_usb_in(self):
        """Return host elapsed seconds for a verified 64 KiB USB-only reply."""
        async with self._lock:
            if self._failed:
                raise BridgeError("SCP1 session failed; disconnect before measuring USB IN")
            expected = REPLY.pack(b"SPR1", USB_IN_TAG, 0, 0xff, 0xff, USB_IN_REPLY_FLAG, 0, 0)

            async def exchange(flags, size):
                await _write_all(self.fd, REQUEST.pack(b"SCP1", USB_IN_TAG, 0, 0, 0, 0, flags))
                if await _read_exact(self.fd, REPLY.size) != expected:
                    raise BridgeError("USB IN fixed-slot diagnostic unavailable or invalid reply")
                return await _read_exact(self.fd, size)

            try:
                await asyncio.wait_for(exchange(0, 0), self.timeout)
                start = time.perf_counter()
                payload = await asyncio.wait_for(exchange(USB_IN_FLAG, USB_IN_BYTES), self.timeout)
                elapsed = time.perf_counter() - start
                if payload != bytes((i ^ (i >> 8)) & 0xff for i in range(USB_IN_BYTES)):
                    raise BridgeError("USB IN diagnostic payload mismatch")
                return elapsed
            except (OSError, asyncio.CancelledError):
                self._failed = True
                raise

    async def run(self, command):
        return (await self.batch((command,)))[0]

    async def batch(self, commands):
        """Send up to two commands without waiting for reply 1; read and write concurrently."""
        return await self._exchange(commands, QUEUE_DEPTH)

    async def stream_reads(self, commands):
        """Keep the two firmware slots fed without a host barrier every two CDBs."""
        commands = tuple(commands)
        if any(not command.cdb or not command.data_in or command.data_out for command in commands):
            raise ValueError("SCP1 read stream requires DATA IN commands")
        if len(commands) > STREAM_DEPTH and any(not c.after_good for c in commands[1:]):
            raise ValueError("Extended SCP1 read streams require dependent follow-up commands")
        return await self._exchange(commands, MAX_READ_STREAM_DEPTH)

    async def stream_writes(self, commands):
        """Offer up to sixteen DATA OUT commands through the two resident slots."""
        commands = tuple(commands)
        if (any(not c.cdb or not c.data_out or c.data_in for c in commands)
                or any(not c.after_good for c in commands[1:])):
            raise ValueError("SCP1 write stream requires DATA OUT and dependent follow-up commands")
        return await self._exchange(commands, WRITE_DEPTHS[-1])

    async def _exchange(self, commands, limit, *, probe_tag=None):
        commands = tuple(commands)
        if not 1 <= len(commands) <= limit or commands[0].after_good:
            raise ValueError(f"SCP1 requires 1–{limit} commands with an independent first command")
        async with self._lock:
            if self._failed:
                raise BridgeError("SCP1 session failed; disconnect and inspect target before retrying")
            if any(not c.pcm_in and c.data_in > self.max_data_in for c in commands):
                raise ValueError(f"SCP1 device supports at most {self.max_data_in} DATA IN bytes per command")
            if any(c.discard_in for c in commands) and not self.supports_discard_in:
                raise ValueError("SCP1 discard DATA IN requires diagnostic firmware and PIO")
            if any(c.pcm_in for c in commands) and not self.supports_pcm_in:
                raise ValueError("SCP1 streaming PCM DATA IN requires compatible firmware and PIO")
            if any(c.pcm_in and c.data_in > self.max_pcm_data_in for c in commands):
                raise ValueError(f"SCP1 device supports at most {self.max_pcm_data_in} streaming PCM bytes per command")
            if any(len(c.data_out) > self.max_data_out for c in commands):
                raise ValueError(f"SCP1 device supports at most {self.max_data_out} DATA OUT bytes per command")
            if any(c.stream_data_out for c in commands) and not self.supports_stream_write:
                raise ValueError("SCP1 device does not support streaming DATA OUT")
            if any(c.pio_data_out for c in commands) and not self.supports_pio_write:
                raise ValueError("SCP1 device does not support PIO DATA OUT")
            if len(commands) > 1 and any(len(c.data_out) > MAX_DATA_OUT for c in commands):
                raise ValueError("Large SCP1 writes must be sent one command at a time")
            capability_probe = probe_tag is not None
            pcm_probe_limit = PCM_IN_LIMITS.get(probe_tag, 0)
            tags = [probe_tag] if capability_probe else [(self._tag + i) & 0xffffffff for i in range(len(commands))]
            request = b"".join(command.encode(tag) for command, tag in zip(commands, tags))
            if not capability_probe:
                self._tag = (tags[-1] + 1) & 0xffffffff

            async def receive():
                replies = []
                for command, tag in zip(commands, tags):
                    header = await _read_exact(self.fd, REPLY.size)
                    if command.pcm_in:
                        header, pcm = await self._receive_pcm_chunks(header, command, tag)
                    magic, actual_tag, code, status, message, reserved, size, written = REPLY.unpack(header)
                    pcm_full = command.pcm_in and command.data_in == MAX_PCM_64_DATA_IN
                    pcm_reply_size = None
                    if pcm_probe_limit:
                        valid_flags = (0, PCM_64_FLAGS) if probe_tag == PCM_IN_64_TAG else (0, PCM_IN_FLAG)
                    elif capability_probe:
                        valid_flags = (0, 1, 3, 7, 15, 23, 31, 55, 63)
                    elif command.pcm_in:
                        if pcm_full:
                            complete = len(pcm) == MAX_PCM_64_DATA_IN
                            valid_flags = (PCM_64_FLAGS,) if complete else (PCM_IN_FLAG,)
                            pcm_reply_size = 0 if complete else len(pcm)
                        else:
                            valid_flags = (PCM_IN_FLAG,)
                            pcm_reply_size = len(pcm)
                    elif command.discard_in:
                        valid_flags = (DISCARD_IN_FLAG,)
                    else:
                        valid_flags = (0, LARGE_FLAG) if len(command.data_out) == LARGE_DATA_OUT else (0,)
                    if not capability_probe and reserved == LARGE_FLAG and written == 0:
                        written = LARGE_DATA_OUT
                    elif not capability_probe and reserved == LARGE_FLAG:
                        valid_flags = (0,)  # Full-count marker requires a zero low word.
                    if (magic != b"SPR1" or actual_tag != tag or reserved not in valid_flags or code > 5
                            or size > command.data_in or written > len(command.data_out)
                            or (code == 0 and message != (0 if command.cdb else 0xff))
                            or (code == 0 and not command.cdb and status != 0xff)
                            or (command.pcm_in and size != pcm_reply_size)):
                        raise BridgeError(f"Invalid SCP1 response for tag {tag}: {header.hex()}")
                    if command.pcm_in:
                        if code or status or len(pcm) != command.data_in:
                            raise BridgeError(f"SCP1 PCM not committed: tag {tag}, result {code}, status 0x{status:02x}, "
                                              f"in={len(pcm)}/{command.data_in}")
                        replies.append(Reply(code, status, message, bytes(pcm), written))
                    elif command.discard_in:
                        replies.append(Reply(code, status, message, b"", written, discarded=size))
                    else:
                        replies.append(Reply(code, status, message, await _read_exact(self.fd, size), written))
                    if 0 < code < 5:
                        reasons = ("ok", "selection failed", "unexpected phase", "PHY error", "SCSI timeout")
                        raise BridgeError(f"SCP1: {reasons[code]} (status 0x{status:02x}, "
                                          f"message 0x{message:02x}, in={size}, out={written})")
                    if capability_probe:
                        if code:
                            raise BridgeError("SCP1 capability probe rejected")
                        if pcm_probe_limit:
                            if probe_tag == PCM_IN_64_TAG:
                                self.max_pcm_data_in = pcm_probe_limit if reserved == PCM_64_FLAGS else 0
                            else:
                                self.max_pcm_data_in = pcm_probe_limit if reserved & PCM_IN_FLAG else 0
                            continue
                        self.max_data_out = LARGE_DATA_OUT if reserved & LARGE_FLAG else MAX_DATA_OUT if reserved & 1 else MAX_DATA
                        self.max_data_in = MAX_WIDE_DATA_IN if reserved & WIDE_DATA_IN_CAP else MAX_DATA
                        self.supports_discard_in = bool(reserved & DISCARD_IN_CAP)
                        self.supports_stream_write = bool(reserved & STREAM_WRITE_FLAG)
                        self.supports_pio_write = bool(reserved & PIO_WRITE_FLAG)
                return replies

            tx = asyncio.create_task(_write_all(self.fd, request))
            rx = asyncio.create_task(receive())
            try:
                _, replies = await asyncio.wait_for(asyncio.gather(tx, rx), self.timeout)
                return replies
            except asyncio.TimeoutError as exc:
                self._failed = True
                raise TimeoutError("SCP1 timed out waiting for a complete response") from exc
            except (OSError, asyncio.CancelledError):
                self._failed = True
                raise
            finally:
                for task in (tx, rx):
                    if not task.done():
                        task.cancel()
                await asyncio.gather(tx, rx, return_exceptions=True)