#!/usr/bin/env python3
"""Manage Akai RAM Programs and Keygroups through BlueSCSI."""

import argparse
from collections import Counter
import json
import sys
import termios

from bluescsi_akai_info import parse_status
from bluescsi_akai_list import encode_name, list_samples, query, read_line, serial_port, write_line
from bluescsi_akai_program import exchange, header_bytes, parse_keygroup, parse_program_list, payload

CAPS = {"create": (b"PNEWCAPS", b"AKAI-PNAME-NEW-1"),
        "add-keygroup": (b"KADDCAPS", b"AKAI-KADD-1"),
        "delete-keygroup": (b"KDELCAPS", b"AKAI-KDEL-1"),
        "rename": (b"PRENCAPS", b"AKAI-PREN-1"),
        "delete": (b"PDELCAPS", b"AKAI-PDEL-1")}


def program_list(fd):
    return parse_program_list(exchange(fd, b"PLIST"))


def program_index(names, name):
    if names.count(name) != 1 or names.index(name) > 255:
        raise ValueError(f"Expected exactly one addressable Program named {name!r}")
    return names.index(name)


def program_header(fd, index, name):
    raw = header_bytes(exchange(fd, f"PDAT {index:02x}".encode()), index)
    if len(raw) != 192 or raw[0] != 1 or raw[3:15] != encode_name(name) or raw[42] > 128:
        raise ValueError("Unexpected Program header format or name")
    return raw


def send_write(fd, op, data):
    if payload(exchange(fd, op + b" " + data.hex().encode()), 0x16) != b"\0":
        raise ValueError(f"Akai did not acknowledge {op.decode()}")


def nibbles(data):
    return bytes(n for byte in data for n in (byte & 15, byte >> 4))


def keygroup_header(fd, index, group):
    raw = header_bytes(exchange(fd, f"KDAT {index:02x}{group:02x}".encode()), index, group)
    if len(raw) != 192 or raw[0] != 2:
        raise ValueError("Unexpected Keygroup header format")
    return raw


def require_cap(fd, command, expected):
    write_line(fd, command + b"\n", 2)
    if read_line(fd, 3) != expected:
        raise ValueError(f"{command.decode()} requires {expected.decode()} and its INI option")


def operate(fd, operation, name, other=None, *, apply=False, midi_number=None):
    if midi_number is not None and (operation != "create" or not 0 <= midi_number <= 127):
        raise ValueError("MIDI Program number must be 0–127 and is only supported on create")
    name_bytes = encode_name(name)
    other_bytes = encode_name(other) if operation in ("create", "rename") else None
    query(fd, ping_only=True)
    require_cap(fd, *CAPS[operation])
    before = program_list(fd)
    expected = Counter(before)
    if operation == "create":
        if name in before or len(before) >= 254:
            raise ValueError("Program name already exists or no supported list index is available")
        index = program_index(before, other)
        program = bytearray(program_header(fd, index, other))
        if program[42] == 0:
            raise ValueError("Create requires a template Program with at least one Keygroup")
        group = bytearray(header_bytes(exchange(fd, f"KDAT {index:02x}00".encode()), index, 0))
        if len(group) != 192 or group[0] != 2:
            raise ValueError("Unexpected template Keygroup format")
        if (parse_status(exchange(fd, b"STAT")).get("free_header_blocks") or 0) < 2:
            raise ValueError("Create requires at least two free header blocks")
        program[1:3] = group[1:3] = b"\0\0"
        program[3:15] = name_bytes
        program[42] = 1  # Clone only Keygroup 0; never copy the template's chain.
        if midi_number is not None:
            numbers = [program[15] if i == index else program_header(fd, i, resident)[15]
                       for i, resident in enumerate(before)]
            if midi_number in numbers:
                raise ValueError("Requested MIDI Program number is already in use")
            program[15] = midi_number
        program[19:21] = group[3:5] = bytes((0, 127))
        for zone in range(4):
            base = 0x22 + zone * 0x18
            group[base:base + 12] = bytes((10,)) * 12
            group[base + 12:base + 14] = bytes((0, 127 if zone == 0 else 0))
            group[base + 20:base + 22] = b"\0\0"
            group[base + 22:base + 24] = b"\xff\xff"
        expected[name] += 1
    elif operation == "add-keygroup":
        index = program_index(before, name)
        original = program_header(fd, index, name)
        count = original[42]
        if index > 253 or not 1 <= count < 99:
            raise ValueError("Append requires Program index 0–253 and 1–98 existing Keygroups")
        if not (parse_status(exchange(fd, b"STAT")).get("free_header_blocks") or 0):
            raise ValueError("Append requires at least one free header block")
        groups = [keygroup_header(fd, index, group) for group in range(count)]
    elif operation == "delete-keygroup":
        index = program_index(before, name)
        original = program_header(fd, index, name)
        count = original[42]
        if index > 253 or not 2 <= count <= 99:
            raise ValueError("Delete requires Program index 0–253 and 2–99 existing Keygroups; cannot delete the last Keygroup")
        if not isinstance(other, int) or not 0 <= other < count:
            raise ValueError(f"Keygroup index must be in 0–{count - 1}")
        groups = [keygroup_header(fd, index, group) for group in range(count)]
        links = [original[1:3], *(group[1:3] for group in groups)]
        if len(set(links)) != len(links):
            raise ValueError("Refusing to delete from a Keygroup chain with repeated addresses")
        samples_before = list_samples(fd)
    else:
        index = program_index(before, name)
        original = program_header(fd, index, name)
        expected[name] -= 1
        if operation == "rename":
            if other in before:
                raise ValueError("Destination Program name already exists")
            expected[other] += 1
        elif len(before) < 2:
            raise ValueError("Refusing to delete the last Program")

    plan = {"operation": operation, "name": name, "applied": apply}
    if operation == "create":
        plan["template"] = other
        if midi_number is not None:
            plan["midi_program_raw"] = midi_number
    elif operation == "rename":
        plan["new_name"] = other
    elif operation == "add-keygroup":
        plan["keygroup"] = count
    elif operation == "delete-keygroup":
        plan["keygroup"] = other
        plan["remaining_keygroups"] = count - 1
    if not apply:
        return plan

    def verify_list():
        names = program_list(fd)
        if Counter(names) != +expected:
            raise ValueError("Program list does not match the expected change")
        return names

    if program_list(fd) != before:
        raise ValueError("Program list changed during preflight; nothing written")
    try:
        if operation == "create":
            send_write(fd, b"PNEW", nibbles(program))
            created = program_index(verify_list(), name)
            if program_header(fd, created, name)[42] not in (0, 1):
                raise ValueError("Unexpected Keygroup count before KNEW")
            send_write(fd, b"KNEW", nibbles(group))
            created = program_index(verify_list(), name)
            actual = program_header(fd, created, name)
            if actual[42] != 1:
                raise ValueError("New Program does not have one Keygroup")
            if midi_number is not None and actual[15] != midi_number:
                raise ValueError("New Program did not retain its requested MIDI Program number")
            info = parse_keygroup(exchange(fd, f"KDAT {created:02x}00".encode()), created, 0)
            if any(zone["sample"] for zone in info["zones"]):
                raise ValueError("New Keygroup is not empty")
        elif operation == "add-keygroup":
            send_write(fd, b"KADD", bytes((index, count)) + name_bytes)
            if verify_list() != before:
                raise ValueError("Program order changed after append")
            actual = program_header(fd, index, name)
            if actual[42] != count + 1 or actual[:42] != original[:42] or actual[44:] != original[44:]:
                raise ValueError("Unexpected Program header after append")
            used_links = {original[1:3], *(group[1:3] for group in groups)}
            for group, old in enumerate(groups):
                actual = keygroup_header(fd, index, group)
                if group == count - 1:
                    if actual[1:3] in used_links or actual[3:] != old[3:]:
                        raise ValueError("Previous tail did not link to a new block cleanly")
                elif actual != old:
                    raise ValueError(f"Existing Keygroup {group} changed during append")
            new = keygroup_header(fd, index, count)
            if new[1:3] != groups[-1][1:3] or any(new[34 + 24*z:46 + 24*z] != b"\x0a" * 12 for z in range(4)):
                raise ValueError("New Keygroup is not an empty tail")
        elif operation == "delete-keygroup":
            send_write(fd, b"KDEL", bytes((index, count, other)) + links[other] + name_bytes)
            if verify_list() != before or list_samples(fd) != samples_before:
                raise ValueError("Program or Sample list changed after Keygroup deletion")
            actual = program_header(fd, index, name)
            first = links[1] if other == 0 else links[0]
            if (actual[42] != count - 1 or actual[1:3] != first or actual[3:42] != original[3:42]
                    or actual[44:] != original[44:]):
                raise ValueError("Unexpected Program header after Keygroup deletion")
            survivors = groups[:other] + groups[other + 1:]
            if other:
                previous = survivors[other - 1]
                survivors[other - 1] = previous[:1] + links[other + 1] + previous[3:]
            for group, raw in enumerate(survivors):
                if keygroup_header(fd, index, group) != raw:
                    raise ValueError(f"Surviving Keygroup {group} changed or is out of order")
        elif operation == "rename":
            send_write(fd, b"PREN", bytes((index,)) + name_bytes + other_bytes)
            renamed = program_index(verify_list(), other)
            if program_header(fd, renamed, other) != original[:3] + other_bytes + original[15:]:
                raise ValueError("Program header differs outside the name field")
        else:
            send_write(fd, b"PDEL", bytes((index,)) + name_bytes)
            verify_list()
    except (OSError, ValueError, termios.error) as exc:
        raise ValueError(f"Change not verified: {exc}. Inspect sampler RAM; no retry or rollback sent") from exc
    return plan


def lifecycle(fd, name, template, new_name, *, apply=False):
    """Exercise only a new RAM fixture. Leave it in place on ambiguous failure."""
    for value in (name, template, new_name):
        encode_name(value)
    if name == new_name:
        raise ValueError("Fixture and renamed Program must have different names")
    query(fd, ping_only=True)
    for operation in ("create", "add-keygroup", "rename", "delete"):
        require_cap(fd, *CAPS[operation])
    require_cap(fd, b"KSETCAPS", b"AKAI-KSET-2")
    before = program_list(fd)
    if name in before or new_name in before:
        raise ValueError("Both fixture names must be unused")
    if (parse_status(exchange(fd, b"STAT")).get("free_header_blocks") or 0) < 3:
        raise ValueError("Lifecycle requires at least three free header blocks")
    operate(fd, "create", name, template)
    plan = {"operation": "lifecycle", "name": name, "template": template, "new_name": new_name,
            "keygroup": 1, "applied": apply}
    if not apply:
        return plan

    try:
        operate(fd, "create", name, template, apply=True)
        operate(fd, "add-keygroup", name, apply=True)
        index = program_index(program_list(fd), name)
        group0, original = (keygroup_header(fd, index, group) for group in (0, 1))
        change = bytearray(original)
        change[3:5] = bytes((60, 60) if original[3:5] != bytes((60, 60)) else (61, 61))
        for expected in (bytes(change), original):
            if program_index(program_list(fd), name) != index or program_header(fd, index, name)[42] != 2:
                raise ValueError("Fixture identity or Keygroup count changed")
            send_write(fd, b"KSET", bytes((index & 127, index >> 7, 1)) + nibbles(expected))
            if keygroup_header(fd, index, 1) != expected or keygroup_header(fd, index, 0) != group0:
                raise ValueError("Keygroup edit/restore not verified")
        operate(fd, "rename", name, new_name, apply=True)
        names = program_list(fd)
        renamed = program_index(names, new_name)
        if Counter(names) != Counter([*before, new_name]) or any(
                keygroup_header(fd, renamed, group) != expected for group, expected in enumerate((group0, original))):
            raise ValueError("Renamed fixture did not retain both verified Keygroups")
        operate(fd, "delete", new_name, apply=True)
        if program_list(fd) != before:
            raise ValueError("Program list differs from the initial list")
    except (OSError, ValueError, termios.error) as exc:
        raise ValueError(f"Lifecycle stopped: {exc}. Inspect {name!r} / {new_name!r}; no automatic recovery sent") from exc
    return plan


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="BlueSCSI CDC device, e.g. /dev/cu.usbmodem1234")
    sub = parser.add_subparsers(dest="operation", required=True)
    for operation in CAPS:
        cmd = sub.add_parser(operation)
        cmd.add_argument("name")
        if operation == "create":
            cmd.add_argument("--template", dest="other", required=True)
        elif operation == "rename":
            cmd.add_argument("other", metavar="NEW_NAME")
        elif operation == "delete-keygroup":
            cmd.add_argument("other", type=int, metavar="KEYGROUP", help="Zero-based Keygroup index")
        cmd.add_argument("--apply", action="store_true", help="Write to sampler RAM; default is read-only preflight")
    cmd = sub.add_parser("lifecycle", help="Create, append, edit/restore, rename, and delete a fresh fixture")
    cmd.add_argument("name")
    cmd.add_argument("new_name")
    cmd.add_argument("--template", required=True)
    cmd.add_argument("--apply", action="store_true", help="Run the RAM test; default is read-only preflight")
    args = parser.parse_args()
    try:
        with serial_port(args.port) as fd:
            if args.operation == "lifecycle":
                plan = lifecycle(fd, args.name, args.template, args.new_name, apply=args.apply)
            else:
                plan = operate(fd, args.operation, args.name, getattr(args, "other", None), apply=args.apply)
    except (OSError, ValueError, termios.error) as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(plan))
    return 0


if __name__ == "__main__":
    sys.exit(main())