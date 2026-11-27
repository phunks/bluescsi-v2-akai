#!/usr/bin/env python3
"""Query an AKAI CD3000XL through the BlueSCSI list-only CDC firmware."""

import argparse
from contextlib import contextmanager
import fcntl
import os
import select
import struct
import sys
import termios
import time
import tty


# S1000 MIDI Exclusive Communication: name bytes are indices, not ASCII.
ALPHABET = "0123456789 ABCDEFGHIJKLMNOPQRSTUVWXYZ#+-."
NAME_BYTES = 12
MAX_LINE = 2 * 4096 + 4


def encode_name(name):
    """Encode a nonblank name without silently changing case or characters."""
    if not name or name != name.rstrip() or len(name) > NAME_BYTES or any(ch not in ALPHABET for ch in name):
        raise ValueError("Use a nonblank Akai name of 1–12 characters (0–9, A–Z, space, # + - .), without trailing spaces")
    return bytes(ALPHABET.index(ch) for ch in name.ljust(NAME_BYTES))


def decode_name(data):
    """Decode returned name bytes, displaying out-of-range values as '?'."""
    return "".join(ALPHABET[b] if b < len(ALPHABET) else "?" for b in data).rstrip()


def parse_list(reply):
    if (len(reply) < 8 or reply[:5] != bytes.fromhex("f047000548")
            or reply[-1] != 0xF7 or any(byte > 0x7F for byte in reply[1:-1])):
        raise ValueError(f"Invalid AKAI sample list SysEx: {reply.hex()}")
    count = reply[5] | (reply[6] << 7)
    names = reply[7:-1]
    if len(names) != NAME_BYTES * count:
        raise ValueError(f"AKAI reported {count} names, but sent {len(names)} name bytes")
    return [decode_name(names[i:i+NAME_BYTES]) for i in range(0, len(names), NAME_BYTES)]


def write_line(fd, line, timeout):
    deadline = time.monotonic() + timeout
    while line:
        if not select.select([], [fd], [], max(0, deadline - time.monotonic()))[1]:
            raise TimeoutError("USB serial write timed out")
        try:
            line = line[os.write(fd, line):]
        except BlockingIOError:
            continue


def read_line(fd, timeout, *, handshake=False):
    deadline = time.monotonic() + timeout
    data = bytearray()
    while len(data) < MAX_LINE:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
            raise TimeoutError("No complete reply from BlueSCSI")
        try:
            chunk = os.read(fd, MAX_LINE - len(data))
        except BlockingIOError:
            continue
        if not chunk:
            raise OSError("USB serial disconnected")
        data.extend(chunk)
        if handshake and b"MSC Test Unit Ready" in data:
            raise ValueError("BlueSCSI is running USB MSC, not AKAI serial mode; "
                             "check the AKAI UF2 and bluescsi.ini")
        if b"\n" in chunk:
            line, _, extra = data.partition(b"\n")
            if extra:
                if handshake:
                    preview = bytes(data).strip()[:240]
                    raise ValueError(f"Expected AKAI-LIST-1, got serial output: {preview!r}; "
                                     "check the AKAI UF2 and bluescsi.ini")
                raise ValueError(f"Unexpected data after the BlueSCSI reply: {bytes(extra[:160])!r}")
            return bytes(line)
    raise ValueError("BlueSCSI reply exceeded the line limit")


def query(fd, ping_only):
    write_line(fd, b"PING\n", 2)
    hello = read_line(fd, 3, handshake=True)
    if hello != b"AKAI-LIST-1":
        raise ValueError(f"Wrong firmware, port, or mode: {hello!r}")
    if ping_only:
        return None

    return list_samples(fd)


def list_samples(fd):
    write_line(fd, b"LIST\n", 2)
    response = read_line(fd, 35)
    if not response.startswith(b"OK "):
        raise ValueError(f"BlueSCSI: {response.decode('ascii', 'replace')}")
    return parse_list(bytes.fromhex(response[3:].decode("ascii")))


@contextmanager
def serial_port(port):
    fd = os.open(port, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    try:
        fcntl.ioctl(fd, termios.TIOCEXCL)
        original = termios.tcgetattr(fd)
        try:
            tty.setraw(fd)
            fcntl.ioctl(fd, termios.TIOCMBIS, struct.pack("i", termios.TIOCM_DTR))
            termios.tcflush(fd, termios.TCIFLUSH)
            yield fd
        finally:
            termios.tcsetattr(fd, termios.TCSANOW, original)
    finally:
        os.close(fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="BlueSCSI CDC device, e.g. /dev/cu.usbmodem1234")
    parser.add_argument("--ping", action="store_true", help="Only check CDC; do not send SCSI commands")
    args = parser.parse_args()
    try:
        with serial_port(args.port) as fd:
            names = query(fd, args.ping)
    except (OSError, ValueError, termios.error) as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1
    if names is None:
        print("AKAI-LIST-1 (USB only)")
    else:
        print(f"{len(names)} samples")
        for index, name in enumerate(names):
            print(f"{index:3d}  {name}")
    return 0


if __name__ == "__main__":
    sys.exit(main())