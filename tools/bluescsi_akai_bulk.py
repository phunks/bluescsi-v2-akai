"""Reusable host-side Bulk transport over an open, raw BlueSCSI CDC port."""

import os
import select
import time

from bluescsi_akai_list import read_line, write_line


BLOCK_BYTES = 4096
BINARY_CAP = b"AKAI-BULK-BINARY-1"
BINARY_8K_CAP = b"AKAI-BULK-READ-8K-1"
BINARY_8K_FRAMES = 4096
STREAM_CAP = b"AKAI-BULK-STREAM-1"
STREAM_4K_CAP = b"AKAI-BULK-STREAM-4K-1"
STREAM_WIDE_CAP = b"AKAI-BULK-STREAM-WIDE-1"
STREAM_EARLY_CAP = b"AKAI-BULK-STREAM-EARLY-1"
READ_CDB_CAP = b"AKAI-READ-CDB-1"
STREAM_MAX_FRAMES = 32768


def upload_windows(fd, slot, name_bytes, rate, data, *, binary=False):
    if (len(name_bytes) != 12 or not 0 <= slot <= 255 or rate not in (22050, 44100)
            or not len(data) or len(data) % 2 or len(data) // 2 > 0xffffff):
        raise ValueError("Invalid Bulk sample metadata or PCM length")
    metadata = bytes((slot,)) + (len(data) // 2).to_bytes(3, "little") + rate.to_bytes(2, "little") + name_bytes
    for offset in range(0, len(data), 2 * BLOCK_BYTES):
        end = min(offset + 2 * BLOCK_BYTES, len(data))
        middle = min(offset + BLOCK_BYTES, end)
        if binary:
            header = b"BBDT " + f"{offset:08x}".encode() if offset else b"BBHD " + metadata.hex().encode()
            batch = header + b"\n" + data[offset:end]
        else:
            header = b"BQDT " + f"{offset:08x}".encode() if offset else b"BQHD " + metadata.hex().encode()
            batch = header + data[offset:middle].hex().encode() + b"\n"
            if middle < end:
                batch += b"BQNX " + f"{middle:08x}".encode() + data[middle:end].hex().encode() + b"\n"
        expected = f"{'DONE' if end == len(data) else 'ACK'}; received={end} scsi_done={end}".encode()
        try:
            write_line(fd, batch, 5)
            reply = read_line(fd, 35)
            if reply != expected:
                raise ValueError(f"Expected {expected!r}, got {reply!r}")
        except (OSError, ValueError) as error:
            raise ValueError(f"Bulk stopped in window starting at byte {offset}: {error}; "
                             "inspect sampler RAM before retrying; no automatic retransmission") from error


def read_binary_block(fd, index, offset, frames):
    if not 0 <= index <= 255 or not 1 <= frames <= BINARY_8K_FRAMES or not 0 <= offset <= 0xffffff - frames:
        raise ValueError("Invalid binary Bulk read range")
    write_line(fd, f"BPRW {index:02x}{offset:08x}{frames:04x}\n".encode(), 2)
    return _read_binary_reply(fd, frames)


def read_binary_stream(fd, index, offset, frames, *, scsi_4k=False, wide=False, early=False, pcm_times=None):
    """Return PCM only after all streamed frames and the final DONE were received."""
    if not 0 <= index <= 255 or not 1 <= frames <= STREAM_MAX_FRAMES or not 0 <= offset <= 0xffffff - frames:
        raise ValueError("Invalid streaming Bulk read range")
    if pcm_times is not None and (not wide or early):
        raise ValueError("PCM timing requires a non-early wide read")
    command = "BPSRT" if pcm_times is not None else "BPSRE" if early else "BPSRW" if wide else "BPSR4" if scsi_4k else "BPSR"
    window_frames = BINARY_8K_FRAMES // 2 if early else 2 * BINARY_8K_FRAMES if wide else BINARY_8K_FRAMES
    write_line(fd, f"{command} {index:02x}{offset:08x}{frames:04x}\n".encode(), 2)
    data = bytearray()
    for start in range(0, frames, window_frames):
        data.extend(_read_binary_reply(fd, min(window_frames, frames - start)))
    reply = read_line(fd, 3)
    if pcm_times is not None:
        pcm_times.append(parse_pcm_us(reply, b"DONE PCM_US "))
    elif reply != b"DONE":
        raise ValueError(f"Expected streaming Bulk DONE, got {reply!r}")
    return bytes(data)


def parse_pcm_us(reply, prefix=b"PCM_US "):
    value = reply[len(prefix):]
    if not reply.startswith(prefix) or not value.isdigit() or len(value) > 10 or int(value) > 0xffffffff:
        raise ValueError(f"Invalid Pico PCM timing reply: {reply!r}")
    return int(value)


def _read_binary_reply(fd, frames):
    return _read_fixed_reply(fd, 2 * frames)


def read_scsi_pcm(fd, index, offset, frames):
    """Drive the read-only S2000 Bulk sequence on the PC, one CDB per reply."""
    if not 0 <= index <= 255 or not 1 <= frames <= STREAM_MAX_FRAMES or not 0 <= offset <= 0xffffff - frames:
        raise ValueError("Invalid CDB Bulk read range")

    def command(cdb, count=0, payload=b""):
        write_line(fd, b"CDB " + (bytes.fromhex(cdb) + payload).hex().encode() + b"\n", 2)
        return _read_fixed_reply(fd, count)

    data = bytearray()
    for start in range(0, frames, 8192):
        count = min(8192, frames - start)
        def packed(value):
            return bytes((value >> (7 * i)) & 127 for i in range(4))

        # Do not send more commands after transport loss: firmware disconnect/
        # idle cleanup will leave Bulk mode. A complete ERR can be cleaned up.
        try:
            command("090001010000")
            if command("0d0000000000", 3) != bytes(3):
                raise ValueError("Sampler MIDI queue is not empty")
            request = (bytes.fromhex("f047000c48") + bytes((index & 127, index >> 7))
                       + packed(offset + start) + packed(count) + bytes.fromhex("0100f7"))
            command("0c0000001200", payload=request)
            deadline = time.monotonic() + 2
            while True:
                ready = int.from_bytes(command("0d0000000080", 3), "big")
                if ready:
                    break
                if time.monotonic() >= deadline:
                    raise ValueError("Sampler did not advertise PCM")
                time.sleep(0.01)
            if ready != 2 * count:
                raise ValueError(f"Sampler advertised {ready} bytes, expected {2 * count}")
            for start_byte in range(0, ready, BLOCK_BYTES):
                size = min(BLOCK_BYTES, ready - start_byte)
                data.extend(command(f"0e0000{size:04x}80", size))
        except ValueError as error:
            try:
                command("090000000000")
            except (ValueError, OSError) as cleanup:
                raise ValueError(f"{error}; CDB cleanup failed: {cleanup}") from error
            raise
        command("090000000000")
    return bytes(data)


def _read_fixed_reply(fd, count):
    deadline = time.monotonic() + 35

    def receive(count):
        data = bytearray()
        while len(data) < count:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
                raise TimeoutError("Incomplete binary Bulk reply")
            try:
                block = os.read(fd, count - len(data))
            except BlockingIOError:
                continue
            if not block:
                raise OSError("USB serial disconnected")
            data.extend(block)
        return bytes(data)

    prefix = receive(3)
    if prefix == b"OK\n":
        return receive(count)
    if prefix == b"ERR":
        tail = bytearray(prefix)
        while len(tail) < 384:
            tail.extend(receive(1))
            if tail.endswith(b"\n"):
                raise ValueError(f"BlueSCSI: {tail.decode('ascii', 'replace').rstrip()}")
    raise OSError("Invalid binary Bulk reply; reconnect before issuing more commands")