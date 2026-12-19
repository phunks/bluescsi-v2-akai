
#!/usr/bin/env python3
"""Inspect or round-trip disposable Akai settings through BlueSCSI USB CDC."""

import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
from statistics import median
import subprocess
import sys
import termios
import tempfile
from time import perf_counter
import wave

from bluescsi_akai_bulk import (BINARY_8K_CAP, BINARY_8K_FRAMES, BINARY_CAP, STREAM_4K_CAP, STREAM_CAP,
                               READ_CDB_CAP, STREAM_EARLY_CAP, STREAM_WIDE_CAP, read_binary_block, read_binary_stream,
                               read_scsi_pcm, upload_windows)
from bluescsi_akai_info import parse_sample, parse_status, read_firmware_version, report_os_version
from bluescsi_akai_fields import FIELDS, OBSERVATION_FIELDS, field_bytes
from bluescsi_akai_list import encode_name, list_samples, query, read_line, serial_port, write_line
import bluescsi_akai_multi as multi
from bluescsi_akai_program import (decode_header, exchange, header_bytes, parse_keygroup,
                                   parse_program, parse_program_list, payload)
from bluescsi_akai_program_ops import operate as program_operation
MODELS = ("S2000", "S3000XL", "S3200XL", "CD3000XL")
WORK_NAME = "VST WORK"
CAPS = {
    "READCAPS": b"AKAI-PROGRAM-1", "INFOCAPS": b"AKAI-INFO-1",
    "TRIMCAPS": b"AKAI-TRIM-1", "LOOPCAPS": b"AKAI-LOOP-1",
    "CLEARCAPS": b"AKAI-LOOP-CLEAR-1", "PCMCAPS": b"AKAI-PCM-1",
    "WRITECAPS": b"AKAI-KSET-1", "PSETCAPS": b"AKAI-PSET-1",
}
FIXTURE_CAPS = {"NEWCAPS": b"AKAI-WORK-NEW-1", "BULKUPLOADCAPS": b"AKAI-BULK-UPLOAD-3"}
EDIT_CAPS = {"PSET": ("PSETCAPS2", b"AKAI-PSET-2"), "KSET": ("KSETCAPS", b"AKAI-KSET-2")}
MAX_EDIT_PROGRAM = 253  # 254/255 are used for creation.
BULK_READ_CAP = b"AKAI-BULK-READ-1"
SAMPLE_EDIT_CAP = b"AKAI-SAMPLE-EDIT-1"
BULK_READ_FRAMES = 2048
NO_HEADER = bytes.fromhex("f04700164801f7")
BULK_BLOCK_BYTES = 4096
MAX_SAMPLE_FRAMES = 32768
EMPTY_LOOP = bytes(12)
CLEAR_LOOP = bytes.fromhex("000000000000010000000000")
OPTIONAL_PROGRAM_SETTINGS = {
    "program-fx-bus": "Requires optional EB16; CDC does not check installation. Use an explicit settings probe",
    "output-raw": "Requires individual outputs; CDC does not check installation. Use an explicit settings probe",
    "output-level": "Requires individual outputs; CDC does not check installation. Use an explicit settings probe",
}
OUTSIDE_SETTINGS_SUITE = {
    "sample-protected-fields": "Sample names and stereo links are not writable through XSET",
    "global-misc": "Read-only GDAT; not exercised by the settings suite",
    "multi": "Only tested when a disposable Multi Part is selected with --multi-part",
    "creation-transfer-delete": "Separate fixture/transfer workflow: PNEW/KNEW, SDS/Bulk, SDEL, collisions, RAM limits, and interruption",
    "program-lifecycle": "Program names, keygroup counts, and link pointers are not changed by PSET/KSET",
    "audio": "Settings readback only; physical outputs and audible behavior are not checked",
}


def require_caps(caps, *keys):
    for key in keys:
        expected = (CAPS if key in CAPS else FIXTURE_CAPS)[key]
        if caps.get(key) != expected:
            raise ValueError(f"{key} requires {expected.decode()}; got {caps.get(key)!r}")


def unique_index(names, name, limit):
    if not name or names.count(name) != 1:
        raise ValueError(f"Expected exactly one resident object named {name!r}")
    index = names.index(name)
    if index > limit:
        raise ValueError(f"{name!r} is outside the supported index range (0–{limit})")
    return index


def sample_snapshot(fd, name):
    names = list_samples(fd)
    index = unique_index(names, name, 255)
    reply = exchange(fd, f"SDAT {index:04x}".encode())
    info = parse_sample(reply, index)
    if info["name"] != name:
        raise ValueError("Sample header name does not match LIST")
    header = decode_header(reply, 0x0b, bytes((index & 15, index >> 4)),
                           bytes((index & 127, index >> 7)))
    return names, index, header, info


def program_snapshot(fd, name=WORK_NAME, *, writable=False, keygroup=0):
    names = parse_program_list(exchange(fd, b"PLIST"))
    index = unique_index(names, name, MAX_EDIT_PROGRAM if writable else 255)
    reply = exchange(fd, f"PDAT {index:02x}".encode())
    program = header_bytes(reply, index)
    info = parse_program(reply, index)
    if info["name"] != name:
        raise ValueError("Program header name does not match PLIST")
    group, group_info = None, None
    if keygroup is not None:
        if 0 <= keygroup < info["keygroup_count"]:
            reply = exchange(fd, f"KDAT {index:02x}{keygroup:02x}".encode())
            group = header_bytes(reply, index, keygroup)
            group_info = parse_keygroup(reply, index, keygroup)
        elif writable or keygroup != 0:
            raise ValueError(f"Keygroup {keygroup} is outside the Program's {info['keygroup_count']} keygroups")
    if writable and (len(program) != 192 or (group is not None and len(group) != 192)):
        raise ValueError("Writes need 192-byte Program and (if selected) Keygroup headers")
    return names, index, program, group, info, group_info


def require_edit_target(caps, op, name, index, program, keygroup):
    cap, expected = EDIT_CAPS[op]
    if caps.get(cap) == expected:
        return
    if (name == WORK_NAME and index <= 15 and keygroup in (None, 0)
            and program[42] == 1 and program[19] <= 60 <= program[20] <= 127):
        return
    raise ValueError(f"{cap} requires {expected.decode()} for this target; update the UF2 and enable writes")


def header_command(op, index, header, *, keygroup=0):
    prefix = bytes((index & 127, index >> 7)) + (bytes((keygroup,)) if op == "KSET" else b"")
    nibbles = bytes(nibble for byte in header for nibble in (byte & 15, byte >> 4))
    return op.encode() + b" " + (prefix + nibbles).hex().encode()


def write_header(fd, op, index, header, *, keygroup=0):
    reply = exchange(fd, header_command(op, index, header, keygroup=keygroup))
    if payload(reply, 0x16) != b"\0":
        raise ValueError(f"{op}: sampler did not acknowledge the write: {reply.hex()}")


def verified_write(fd, op, index, target, verify, record, *, keygroup=0):
    record("write-intent", command=op, index=index, target_hex=target.hex(),
           keygroup=keygroup if op == "KSET" else None)
    try:
        write_header(fd, op, index, target, keygroup=keygroup)
        actual = verify()
    except (OSError, ValueError) as error:
        raise ValueError(f"{op} not verified: {error}. Stop and inspect the sampler; no retry or rollback sent.") from error
    record("verified", command=op, actual_hex=actual.hex())
    return actual


def check_exact(expected, actual):
    if len(expected) != len(actual):
        raise ValueError(f"Header length changed ({len(expected)} → {len(actual)})")
    offsets = [f"{i}: {a:02x}→{b:02x}" for i, (a, b) in enumerate(zip(expected, actual)) if a != b]
    if offsets:
        raise ValueError("Unexpected header bytes (decimal offsets): " + ", ".join(offsets[:16]))


def pcm(fd, index, frames):
    data = bytearray()
    for offset in range(0, frames, 800):
        count = min(800, frames - offset)
        block = exchange(fd, f"PCM {index:02x}{offset:08x}{count:04x}".encode())
        if len(block) != count * 2:
            raise ValueError(f"Wrong PCM byte count at frame {offset}")
        data.extend(block)
    return bytes(data)


def bulk_pcm(fd, index, frames, *, binary=False, binary_8k=False):
    if binary_8k and not binary:
        raise ValueError("8 KiB Bulk reads require binary mode")
    block_frames = BINARY_8K_FRAMES if binary_8k else BULK_READ_FRAMES
    data = bytearray()
    for offset in range(0, frames, block_frames):
        count = min(block_frames, frames - offset)
        block = (read_binary_block(fd, index, offset, count) if binary else
                 exchange(fd, f"BPCM {index:02x}{offset:08x}{count:04x}".encode()))
        if len(block) != count * 2:
            raise ValueError(f"Wrong Bulk PCM byte count at frame {offset}")
        data.extend(block)
    return bytes(data)


def require_bulk_read(caps):
    if caps.get("BULKREADCAPS") != BULK_READ_CAP:
        raise ValueError("Bulk read requires AKAI-BULK-READ-1 and InitiatorAkaiBulkRead=true")


def compare_bulk_read(fd, caps, name, record, expected_pcm=None):
    require_caps(caps, "INFOCAPS", "PCMCAPS")
    require_bulk_read(caps)
    before = sample_snapshot(fd, name)
    _, index, header, info = before
    frames = info["frames"]
    if not 1 <= frames <= MAX_SAMPLE_FRAMES:
        raise ValueError(f"Bulk comparison needs a resident sample of 1–{MAX_SAMPLE_FRAMES} frames")
    record("bulk-read-start", sample=name, index=index, frames=frames, sample_header_hex=header.hex())
    bulk = bulk_pcm(fd, index, frames)
    if sample_snapshot(fd, name) != before:
        raise ValueError("Resident sample list or header changed during Bulk receive")
    sds = pcm(fd, index, frames)
    if sample_snapshot(fd, name) != before:
        raise ValueError("Resident sample list or header changed during SDS comparison")
    bulk_hash, sds_hash = hashlib.sha256(bulk).hexdigest(), hashlib.sha256(sds).hexdigest()
    if bulk != sds:
        first = next(i for i, (a, b) in enumerate(zip(bulk, sds)) if a != b)
        record("bulk-read-mismatch", first_byte=first, first_frame=first // 2,
               bulk_sha256=bulk_hash, sds_sha256=sds_hash)
        raise ValueError(f"Bulk and SDS PCM differ at frame {first // 2} (byte {first})")
    if expected_pcm is not None and bulk != expected_pcm:
        first = next((i for i, (a, b) in enumerate(zip(bulk, expected_pcm)) if a != b),
                     min(len(bulk), len(expected_pcm)))
        record("bulk-read-reference-mismatch", first_byte=first, first_frame=first // 2,
               bulk_sha256=bulk_hash, sds_sha256=sds_hash,
               reference_sha256=hashlib.sha256(expected_pcm).hexdigest(), reference_bytes=len(expected_pcm))
        raise ValueError(f"Bulk and SDS agree but differ from the reference WAV at frame {first // 2} (byte {first})")
    record("bulk-read-pass", frames=frames, bytes=len(bulk), pcm_sha256=bulk_hash,
           pcm_reference_matched=expected_pcm is not None,
           bulk_transport="SCSI RECEIVE 0E/80", comparison_transport="RSPACK/SDS")


def check_pcm_windows(fd, index, frames, full_pcm, record):
    # Probe independently addressed, overlapping windows including the 800-frame seam.
    windows = [(0, 1), (frames - 1, 1)]
    if frames > 800:
        windows.append((799, min(3, frames - 799)))
    for offset, count in windows:
        actual = exchange(fd, f"PCM {index:02x}{offset:08x}{count:04x}".encode())
        if actual != full_pcm[2 * offset:2 * (offset + count)]:
            raise ValueError(f"PCM window mismatch at frame {offset} ({count} frames); nothing written")
        record("pcm-window-verified", offset=offset, frames=count)


def trim(header, first, last):
    return header[:30] + first.to_bytes(4, "little") + last.to_bytes(4, "little") + header[38:]


def clear_inactive_loop(fd, caps, name, record, expected_pcm_sha256=None):
    require_caps(caps, "INFOCAPS", "CLEARCAPS", "PCMCAPS")
    names, index, original, info = sample_snapshot(fd, name)
    frames = info["frames"]
    if (len(original) != 192 or original[15] != 0x80 or original[136:138] not in (b"\0\0", b"\xff\xff")
            or not 64 <= frames <= MAX_SAMPLE_FRAMES or original[16] != 0 or original[19] not in (2, 3)
            or not 0 <= info["play_start_raw"] <= info["play_end_raw"] < frames
            or any(original[o:o+2] != b"\0\0" for o in range(48, 134, 12))):
        raise ValueError("CSET-only requires a disposable unpaired sample, a non-loop playback mode, and all loop dwells off")

    def observe():
        current_names, current_index, header, _ = sample_snapshot(fd, name)
        if (current_names, current_index) != (names, index):
            raise ValueError("Sample list/index changed")
        return header

    before = pcm(fd, index, frames)
    digest = hashlib.sha256(before).hexdigest()
    if expected_pcm_sha256 is not None and digest != expected_pcm_sha256:
        raise ValueError("Initial PCM SHA-256 does not match the supplied previous reading; nothing written")
    record("sample-backup", name=name, index=index, header_hex=original.hex(), pcm_sha256=digest, info=info)
    target = original[:38] + CLEAR_LOOP + original[50:]
    check_exact(original, observe())

    def verify():
        actual = observe()
        record("readback", command="CSET", actual_hex=actual.hex())
        # Accept either canonical inactive length, but require AT, fraction,
        # dwell, and all unrelated bytes (including Trim and playback mode) to match.
        expected = original[:38] + EMPTY_LOOP + original[50:] if actual[38:50] == EMPTY_LOOP else target
        check_exact(expected, actual)
        return actual

    actual = verified_write(fd, "CSET", index, target, verify, record)
    if pcm(fd, index, frames) != before:
        raise ValueError("PCM changed after CSET; inspect the sampler")
    check_exact(actual, observe())
    record("clear-loop-pass", pcm_unchanged=True, previous_pcm_matched=expected_pcm_sha256 is not None,
           pcm_sha256=digest, inactive_loop1_length=int.from_bytes(actual[44:48], "little"))


def require_sample_fixture(original, info):
    frames = info["frames"]
    # The S3000XL RAM snapshot of the mono test sample has SSPAIR=ffff;
    # keep the existing zero representation too. Never change this field.
    if (len(original) != 192 or original[15] != 0x80 or original[136:138] not in (b"\0\0", b"\xff\xff")
            or not 64 <= frames <= MAX_SAMPLE_FRAMES or original[16] != 0 or original[19] not in (2, 3)
            or original[38:50] not in (EMPTY_LOOP, CLEAR_LOOP)
            or any(original[o:o+2] != b"\0\0" for o in range(60, 134, 12))
            or (info["play_start_raw"], info["play_end_raw"]) != (0, frames - 1)):
        raise ValueError(f"Use a disposable, unpaired, unlooped 64–{MAX_SAMPLE_FRAMES} frame sample "
                         "with full playback range and inactive loop 1 (AT=0, length 0 or 1, Dwell=0)")


def xl_loop_coefficients(length, previous):
    """Compute the two little-endian words stored by the XL loop-length routine.

    length is the raw unsigned 48-bit 32.16 value. The ROM clears the low
    word first, leaving the high word alone if it never stores a pair.
    """
    scaled = length >> 4
    # The ROM scans downward from 0x7fff; larger divisors give quotient zero.
    best = 0xffff
    result = b"\0\0" + previous[2:4]
    if scaled > 0x3fff0001:
        return result
    for divisor in range(min(scaled, 0x7fff), 0, -1):
        quotient, remainder = divmod(scaled, divisor)
        if quotient > 0xffff:
            raise ValueError("XL loop coefficient quotient exceeds a 16-bit word")
        if remainder < best:
            best = remainder
            result = divisor.to_bytes(2, "little") + quotient.to_bytes(2, "little")
            if remainder == 0 or quotient >= divisor:
                break
    return result


def loop_edit_expected(target, actual):
    """Accept unchanged or ROM-derived coefficients, never arbitrary words."""
    if len(target) != 192 or len(actual) != len(target):
        return target
    expected = bytearray(target)
    for loop in range(38, 86, 12):
        derived = loop + 48
        old = target[derived:derived + 4]
        if (actual[derived:derived + 4] == old or target[loop + 10:loop + 12] == b"\0\0"
                or target[derived + 10:derived + 12] != b"\0\0"):
            continue
        length = int.from_bytes(target[loop + 4:loop + 10], "little")
        expected[derived:derived + 4] = xl_loop_coefficients(length, old)
    return bytes(expected)


def sample_roundtrip(fd, caps, name, model, record, expected_pcm=None):
    require_caps(caps, "INFOCAPS", "TRIMCAPS", "LOOPCAPS", "CLEARCAPS", "PCMCAPS")
    names, index, original, info = sample_snapshot(fd, name)
    require_sample_fixture(original, info)
    frames = info["frames"]

    def observe():
        current_names, current_index, header, _ = sample_snapshot(fd, name)
        if (current_names, current_index) != (names, index):
            raise ValueError("Sample list/index changed")
        return header

    baseline_pcm = pcm(fd, index, frames)
    if expected_pcm is not None and baseline_pcm != expected_pcm:
        raise ValueError("Initial PCM does not match the reference WAV")
    check_pcm_windows(fd, index, frames, baseline_pcm, record)
    record("sample-backup", name=name, index=index, header_hex=original.hex(),
           pcm_sha256=hashlib.sha256(baseline_pcm).hexdigest(), info=info)
    first, last = frames // 16, frames - frames // 16 - 1
    at, length = frames * 3 // 4, frames // 4
    current = original

    def reject_trim(case, target):
        check_exact(current, observe())
        record("reject-intent", case=case, target_hex=target.hex())
        write_line(fd, header_command("TSET", index, target) + b"\n", 2)
        reply = read_line(fd, 35)
        if reply != b"ERR invalid-trim-header":
            raise ValueError(f"{case}: unexpected rejection response {reply!r}; stop and inspect the sampler")
        check_exact(current, observe())
        record("rejection-verified", case=case)

    def change(op, target, *, cleared=False):
        nonlocal current
        check_exact(current, observe())

        def verify():
            actual = observe()
            record("readback", command=op, actual_hex=actual.hex())
            expected = target
            # CSET requires length 1 on the wire. For an originally empty
            # slot, accept the captured idle representation (length 0) or 1,
            # but only when the rest of the inactive loop slot also matches.
            if cleared and original[38:50] == EMPTY_LOOP and actual[38:50] in (EMPTY_LOOP, CLEAR_LOOP):
                expected = expected[:38] + actual[38:50] + expected[50:]
            if op == "SSET":
                expected = loop_edit_expected(expected, actual)
            check_exact(expected, actual)
            if target[86:90] != actual[86:90]:
                record("unused-loop-at-normalized", command=op, offset=86,
                       requested_hex=target[86:90].hex(), actual_hex=actual[86:90].hex())
            return actual

        current = verified_write(fd, op, index, target, verify, record)

    change("TSET", trim(current, first, last))
    reject_trim("end-at-frame-count", trim(current, first, frames))
    reject_trim("inverted-bounds", trim(current, last, first))
    for label, lo, hi in (("first-frame-only", 0, 0), ("last-frame-only", frames - 1, frames - 1),
                          ("start-only", first, frames - 1), ("end-only", 0, last),
                          ("normal-range", first, last)):
        record("trim-case", case=label, first=lo, last=hi)
        change("TSET", trim(current, lo, hi))
    target = bytearray(current)
    target[16], target[19] = 1, 1
    target[38:50] = (at.to_bytes(4, "little") + b"\0\0"
                     + length.to_bytes(4, "little") + (9999).to_bytes(2, "little"))
    change("SSET", bytes(target))
    reject_trim("trim-excludes-active-loop", trim(current, first, at - 1))
    target = bytearray(current)
    target[38:42] = (at - 1).to_bytes(4, "little")
    target[44:48] = (length + 1).to_bytes(4, "little")
    record("loop-case", case="relocate-and-resize", point=at - 1, length=length + 1)
    change("SSET", bytes(target))
    target = bytearray(current)
    target[16], target[19] = original[16], original[19]
    target[38:50] = CLEAR_LOOP
    change("CSET", bytes(target), cleared=True)
    change("TSET", trim(current, 0, frames - 1), cleared=True)
    if pcm(fd, index, frames) != baseline_pcm:
        raise ValueError("PCM changed during the test; inspect the sampler")
    check_exact(current, observe())
    record("sample-pass", frames=frames, pcm_unchanged=True, pcm_reference_matched=expected_pcm is not None,
           header_restored_exactly=current == original,
           restored_diff_offsets=[i for i, (before, after) in enumerate(zip(original, current)) if before != after],
           inactive_loop1_length_before=int.from_bytes(original[44:48], "little"),
           inactive_loop1_length_after=int.from_bytes(current[44:48], "little"))


def assign_zone2(fd, caps, name, record, zone_number=2, *, program_name=WORK_NAME, keygroup=0):
    require_caps(caps, "INFOCAPS", "READCAPS", "WRITECAPS")
    name_bytes = encode_name(name)
    source = sample_snapshot(fd, name)
    def snapshot():
        return program_snapshot(fd, program_name, writable=True, keygroup=keygroup)

    before = snapshot()
    names, index, program, group, _, info = before
    require_edit_target(caps, "KSET", program_name, index, program, keygroup)
    if not 1 <= zone_number <= 4:
        raise ValueError("Zone must be 1–4")
    if info["zones"][zone_number - 1]["sample"]:
        raise ValueError(f"Zone {zone_number} is already assigned; refusing to overwrite it")
    zone = 34 + (zone_number - 1) * 24
    label = f"zone{zone_number}"
    address = zone + 22  # Akai resolves this internal pointer from the sample name.
    target = bytearray(group)
    target[zone:zone + 12] = name_bytes
    target[zone + 12:zone + 14] = bytes((0, 127))
    target[zone + 18] = 0
    target = bytes(target)
    record(f"{label}-backup", name=program_name, index=index, keygroup=keygroup, sample=name, sample_index=source[1],
           program_hex=program.hex(), keygroup_hex=group.hex())
    if sample_snapshot(fd, name) != source or snapshot() != before:
        raise ValueError("Sample or target Program/Keygroup changed before write; nothing written")

    def verify():
        after_names, after_index, after_program, after_group, _, after_info = snapshot()
        record("readback", command="KSET", actual_hex=after_group.hex())
        if (after_names, after_index) != (names, index) or sample_snapshot(fd, name) != source:
            raise ValueError("Program list/index or source sample changed")
        check_exact(program, after_program)
        check_exact(target[:address] + after_group[address:address + 2] + target[address + 2:], after_group)
        actual_zone = after_info["zones"][zone_number - 1]
        if (actual_zone["sample"], actual_zone["velocity"], actual_zone["pan_offset"]) != (name, [0, 127], 0):
            raise ValueError(f"Zone {zone_number} sample, velocity or pan did not read back as requested")
        return after_group

    actual = verified_write(fd, "KSET", index, target, verify, record, keygroup=keygroup)
    record(f"{label}-assignment-pass", sample=name, velocity=[0, 127], pan=0,
           sample_pointer_before_hex=group[address:address + 2].hex(),
           sample_pointer_after_hex=actual[address:address + 2].hex(), assignment_retained=True)


def settings_roundtrip(fd, caps, field, value, record, during=None, *, program_name=WORK_NAME, keygroup=0, retain=False):
    observe = field in OBSERVATION_FIELDS
    if observe and retain:
        raise ValueError("Calculated observation fields cannot be retained")
    op, offset, allowed = (OBSERVATION_FIELDS if observe else FIELDS)[field]
    if value not in allowed:
        raise ValueError(f"Invalid value {value} for {field}: expected {min(allowed)}–{max(allowed)}"
                         + (" (0 or 255 only)" if field == "output-raw" else ""))
    require_caps(caps, "READCAPS", "PSETCAPS" if op == "PSET" else "WRITECAPS")
    if op == "PSET" and keygroup != 0:
        raise ValueError("A Program field does not take a Keygroup index")

    def snapshot():
        return program_snapshot(fd, program_name, writable=True, keygroup=keygroup if op == "KSET" else None)

    names, index, program, group, _, group_info = snapshot()
    require_edit_target(caps, op, program_name, index, program, keygroup)
    original = program if op == "PSET" else group
    target = bytearray(original)
    encoded = field_bytes(field, value)
    target[offset:offset + len(encoded)] = encoded
    target = bytes(target)
    if target == original:
        raise ValueError("Choose a different value; no write attempted")
    if field.startswith("zone"):
        zone = int(field[4])
        low = 46 + (zone - 1) * 24
        if not group_info["zones"][zone - 1]["sample"]:
            raise ValueError(f"Assign a disposable sample to zone {zone} first")
        if not target[low] <= target[low + 1] <= 127:
            raise ValueError(f"Invalid zone {zone} velocity interval")
    if field.startswith("kg-note-") and not target[3] <= target[4] <= 127:
        raise ValueError("Invalid keygroup note interval")
    if field.startswith("program-note-") and not target[19] <= target[20] <= 127:
        raise ValueError("Invalid Program note interval")
    if field.startswith("program-note-"):
        require_edit_target(caps, op, program_name, index, target, keygroup)

    def check(expected, *, accept_observation=False):
        actual_names, actual_index, p, g, _, _ = snapshot()
        if (actual_names, actual_index) != (names, index):
            raise ValueError("Program list/index changed")
        try:
            check_exact(expected if op == "PSET" else program, p)
            expected_group = expected if op == "KSET" else group
            if accept_observation:
                expected_group = expected_group[:offset] + g[offset:offset + 1] + expected_group[offset + 1:]
            if g is not None:
                check_exact(expected_group, g)
        except ValueError:
            record("settings-readback-mismatch", field=field, program_hex=p.hex(), keygroup_hex=g.hex() if g is not None else None)
            raise
        return p if op == "PSET" else g

    record("settings-backup", name=program_name, index=index, field=field, requested=value,
           keygroup=keygroup if op == "KSET" else None, program_hex=program.hex(),
           keygroup_hex=group.hex() if group is not None else None)
    check(original)
    actual = verified_write(fd, op, index, target, lambda: check(target, accept_observation=observe), record, keygroup=keygroup)
    if observe:
        record("settings-observation", field=field, offset=offset, before=original[offset],
               requested=value, readback=actual[offset], requested_matched=actual == target)
        check(actual)
        if actual != original:
            verified_write(fd, op, index, original, lambda: check(original), record, keygroup=keygroup)
        record("settings-observation-complete", field=field, restored=True, restore_write_needed=actual != original)
        return
    if during is not None:
        during()
    check(target)
    if not retain:
        verified_write(fd, op, index, original, lambda: check(original), record, keygroup=keygroup)
    record("settings-pass", field=field, restored=not retain, audio_verified=False)


def require_xset(caps):
    if caps.get("XSETCAPS") != SAMPLE_EDIT_CAP:
        raise ValueError("XSET requires AKAI-SAMPLE-EDIT-1 and InitiatorAkaiSampleEdit=true")


def run_sample_steps(fd, caps, name, model, record, expected_pcm):
    record("suite-step", step="bulk-read")
    compare_bulk_read(fd, caps, name, record, expected_pcm)
    record("suite-step", step="sample")
    sample_roundtrip(fd, caps, name, model, record, expected_pcm)
    record("suite-step", step="xset-suite")
    xset_suite(fd, caps, name, record, apply=True)


def multi_plan(fd, record, part, routing, fx, target_program, midi_id, *, apply, via_scsi=False, assignment_only=False):
    target = part - 1
    if not 0 <= target < 16 or (target_program is not None) != (midi_id is not None or via_scsi) or (via_scsi and midi_id is not None):
        raise ValueError("Select Part 1–16 and pair the Multi Program with exactly one assignment transport")
    multi.require_cap(fd, b"MULTICAPS", b"AKAI-MULTI-READ-1")
    if apply and via_scsi:
        multi.require_cap(fd, b"MASGCAPS", b"AKAI-MULTI-ASSIGN-1")
    if apply and not assignment_only:
        multi.require_cap(fd, b"MPITCAPS", b"AKAI-MULTI-PITCH-1")
        if routing or fx:
            multi.require_cap(fd, b"MROUTCAPS", b"AKAI-MULTI-ROUTING-1")
    baseline = {i: multi.read_block(fd, i) for i in (multi.HEADER, *range(16))}
    original = baseline[target]
    steps = {}
    for field, example in (("transpose", 5), ("tune-cents", -20), ("output-raw", 0), ("fx-bus", 1), ("fx-send", 25)):
        if assignment_only:
            break
        flag = "--multi-routing" if field == "output-raw" and not routing else "--multi-fx" if field.startswith("fx-") and not fx else None
        if flag:
            record("multi-skip", step=field, reason=f"Requires explicit {flag}; audio is not tested")
            continue
        offset, low, high = multi.PART_FIELDS[field]
        old = original[offset] if low >= 0 else int.from_bytes(original[offset:offset+1], "little", signed=True)
        if not low <= old <= high and not (field == "output-raw" and old == 255):
            raise ValueError(f"Multi Part {part} {field} original value {old} cannot be restored safely")
        steps[field] = (offset, example if example != old else example + 1)

    restore_program = None
    if target_program is None:
        record("multi-skip", step="assign-program", reason="Requires --multi-program and --multi-via-scsi or --multi-midi-id")
    else:
        restore_program = multi.decode_name(original[3:15])
        if not restore_program:
            raise ValueError(f"Multi Part {part} is unassigned. Choose an already assigned Part; this test cannot restore an empty assignment")
        if original[3:15] == multi.encode_name(target_program):
            raise ValueError(f"Multi Part {part} is already assigned to {restore_program!r}. Choose a different resident Program")
        for name in (restore_program, target_program):
            multi.assign_program(fd, target, name, midi_id, via_scsi=via_scsi)
        if apply and not via_scsi and sum(row["id"] == midi_id for row in json.loads(multi.midi("list"))) != 1:
            raise ValueError("Expected exactly one CoreMIDI destination matching --multi-midi-id")
    record("multi-plan", part=part, before_hex={str(i): raw.hex() for i, raw in baseline.items()},
           fields={field: value for field, (_, value) in steps.items()}, program=target_program,
           restore_program=restore_program, midi_id=midi_id,
           transport=("scsi" if via_scsi else "coremidi") if target_program is not None else None, audio_verified=False)
    return target, baseline, steps, target_program, restore_program, midi_id, via_scsi


def run_multi_steps(fd, record, plan):
    target, baseline, steps, target_program, restore_program, midi_id, via_scsi = plan
    original = baseline[target]

    def compare(i, expected, actual):
        if i != multi.HEADER:
            expected = expected[:0x6d] + actual[0x6d:0x6e] + expected[0x6e:]
        check_exact(expected, actual)

    def check_baseline():
        for i, raw in baseline.items():
            compare(i, raw, multi.read_block(fd, i))

    check_baseline()
    for field, (offset, value) in steps.items():
        before = original
        for action, byte in (("change", value & 255), ("restore", original[offset])):
            wanted = before[:offset] + bytes((byte,)) + before[offset+1:]
            record("multi-write-intent", part=target+1, field=field, action=action,
                   before_hex=before.hex(), target_hex=wanted.hex())
            cmd = b"MSET " + (bytes((target, offset)) + before + bytes((byte,))).hex().encode()
            actual = multi.decode(exchange(fd, cmd), target)
            record("multi-readback", part=target+1, field=field, action=action, actual_hex=actual.hex())
            compare(target, wanted, actual)
            compare(target, wanted, multi.read_block(fd, target))
            before = actual
        record("multi-field-pass", part=target+1, field=field, restored=True)

    check_baseline()
    if target_program is not None:
        for action, name in (("change", target_program), ("restore", restore_program)):
            before_name = restore_program if action == "change" else target_program
            record("multi-assign-intent", part=target+1, action=action, program=name, midi_id=midi_id,
                   channel_raw=original[0x10],
                   transport="scsi" if via_scsi else "coremidi")
            try:
                result = multi.assign_program(fd, target, name, midi_id, apply=True, via_scsi=via_scsi)
            except (OSError, ValueError, termios.error, subprocess.TimeoutExpired) as exc:
                # Capture what the sampler returned before fixture cleanup can alter it.
                try:
                    readback = [multi.read_block(fd, i) for i in range(16)]
                except (OSError, ValueError, termios.error) as read_error:
                    record("multi-assign-diagnostic-error", part=target+1, action=action,
                           assignment_error=str(exc), message=str(read_error))
                else:
                    wanted = multi.encode_name(name)
                    before = multi.encode_name(before_name)
                    actual = readback[target][3:15]
                    record("multi-assign-diagnostic", part=target+1, action=action, message=str(exc),
                           before_program=before_name, expected_program=name,
                           actual_program=multi.decode_name(actual), actual_program_hex=actual.hex(),
                           actual_channel_raw=readback[target][0x10],
                           target_assignment_unchanged=actual == before, target_assignment_matches=actual == wanted,
                           other_parts_changed=[i+1 for i, raw in enumerate(readback)
                                                if i != target and raw[3:15] != baseline[i][3:15]])
                raise
            if not result["applied"]:
                raise ValueError("Expected a distinct verified MIDI Program Change")
            record("multi-assign-verified", action=action, **result)
        check_baseline()
    record("multi-suite-pass", part=target+1, fields=list(steps), program_assignment=target_program is not None,
           restored=True, other_parts_unchanged=True, audio_verified=False)


class NoRestorablePart(ValueError):
    """Multi assignment was rejected before any writes."""


def provision_multi_assignment(fd, record, part=None, *, apply, allow_empty=False):
    for command, expected in ((b"MULTICAPS", b"AKAI-MULTI-READ-1"), (b"MASGCAPS", b"AKAI-MULTI-ASSIGN-1"),
                              (b"PDELCAPS", b"AKAI-PDEL-1")):
        multi.require_cap(fd, command, expected)
    names = multi.program_list(fd)
    if not names or len(names) >= 254 or len(set(names)) != len(names):
        raise ValueError("Need unique resident Program names and room for one temporary Program")
    headers = {name: multi.program_header(fd, i, name) for i, name in enumerate(names)}
    numbers = Counter(raw[15] for raw in headers.values())
    template = next((name for name, raw in headers.items() if raw[42] != 0), None)
    number = next((i for i in range(128) if i not in numbers), None)
    if template is None:
        raise ValueError("No resident Program has a Keygroup to use as a read-only template")
    if number is None:
        raise ValueError("No free MIDI Program number in 0–127; resident Programs will not be renumbered")
    baseline = {i: multi.read_block(fd, i) for i in (multi.HEADER, *range(16))}
    used_names = set(names) | {multi.decode_name(baseline[i][3:15]) for i in range(16)}
    name = next(f"BS RT {i:03d}" for i in range(1000) if f"BS RT {i:03d}" not in used_names)
    selected = None
    empty_part = None
    rejected = []
    for i in (range(16) if part is None else (part - 1,)):
        original = multi.decode_name(baseline[i][3:15])
        ch = baseline[i][0x10]
        reasons = []
        if original not in headers:
            reasons.append("assigned Program is empty or not resident")
        elif headers[original][15] >= 128 or numbers[headers[original][15]] != 1:
            reasons.append("assigned Program has no unique MIDI Program number in 0–127")
        if ch >= 16:
            reasons.append("Part has no dedicated MIDI channel")
        elif any(j != i and (baseline[j][0x10] == 255 or min(baseline[j][0x10], 15) == ch) for j in range(16)):
            reasons.append("MIDI channel is shared with another Part or an Omni Part")
        elif allow_empty and empty_part is None and baseline[i][3:15] == b"\x0a" * 12:
            empty_part = i
        if not reasons:
            selected = i
            break
        rejected.append(dict(part=i + 1, program=original, channel_raw=ch, reasons=reasons))
    retain_assignment = selected is None and empty_part is not None
    if retain_assignment:
        selected = empty_part
    if selected is None:
        record("multi-fixture-no-restorable-part", requested_part=part, rejected=rejected)
        raise NoRestorablePart("No eligible Part: need a restorable assignment or an empty Part with an unshared MIDI channel"
                               if allow_empty else "No restorable Part: need an assigned resident Program with a unique MIDI Program number and an unshared channel; empty Parts cannot be restored")
    restore = multi.decode_name(baseline[selected][3:15])
    program_operation(fd, "create", name, template, midi_number=number)
    record("multi-fixture-plan", part=selected+1, temporary_program=name, template=template,
           channel_raw=baseline[selected][0x10], midi_program_raw=number,
           restore_program=restore or None, restore_midi_program_raw=headers[restore][15] if restore else None,
           retain_assignment=retain_assignment, programs_before=names,
           before_hex={str(i): raw.hex() for i, raw in baseline.items()})
    if not apply:
        return

    def check_multi(*, permit_fixture=False):
        fixture_assigned = False
        for i, raw in baseline.items():
            actual = multi.read_block(fd, i)
            if i != multi.HEADER:
                raw = raw[:0x6d] + actual[0x6d:0x6e] + raw[0x6e:]
            if permit_fixture and i == selected and actual[3:15] == multi.encode_name(name):
                # A Program Change can also update sampler-managed address words in this Part.
                if actual[0x10] != raw[0x10]:
                    raise ValueError("Target Part channel changed; cannot restore safely")
                fixture_assigned = True
                continue
            check_exact(raw, actual)
        return fixture_assigned

    def cleanup():
        current_names = multi.program_list(fd)
        if current_names == names:
            check_multi()
            return
        if Counter(current_names) != Counter([*names, name]):
            raise ValueError("Resident Program inventory changed before cleanup")
        if check_multi(permit_fixture=True):
            record("multi-fixture-recovery-intent", part=selected+1, program=restore)
            multi.assign_program(fd, selected, restore, via_scsi=True, apply=True)
        check_multi()
        record("multi-fixture-delete-intent", program=name)
        program_operation(fd, "delete", name, apply=True)
        if multi.program_list(fd) != names:
            raise ValueError("Program list differs from the original after cleanup")
        check_multi()

    check_multi()
    record("multi-fixture-create-intent", program=name)
    if retain_assignment:
        try:
            program_operation(fd, "create", name, template, apply=True, midi_number=number)
            check_multi()
            record("multi-assign-intent", part=selected+1, action="assign-empty", program=name,
                   channel_raw=baseline[selected][0x10], transport="scsi")
            result = multi.assign_program(fd, selected, name, via_scsi=True, apply=True, empty_only=True)
            if not result["applied"] or not check_multi(permit_fixture=True):
                raise ValueError("New Part assignment did not verify")
            if Counter(multi.program_list(fd)) != Counter([*names, name]):
                raise ValueError("Resident Program inventory changed during assignment")
            record("multi-assign-verified", action="assign-empty", **result)
        except (OSError, ValueError, termios.error, KeyboardInterrupt) as exc:
            raise ValueError(f"New assignment not verified: {exc}. Inspect Multi Part {selected+1} and RAM for {name!r}; no automatic cleanup sent") from exc
        record("multi-fixture-retained", part=selected+1, program=name, restored=False, other_parts_unchanged=True)
        return
    try:
        program_operation(fd, "create", name, template, apply=True, midi_number=number)
        check_multi()
        run_multi_steps(fd, record, (selected, baseline, {}, name, restore, None, True))
    except (OSError, ValueError, termios.error, KeyboardInterrupt) as exc:
        record("multi-fixture-test-error", message=str(exc) or "Interrupted")
        try:
            cleanup()
        except (OSError, ValueError, termios.error, KeyboardInterrupt) as recovery:
            raise ValueError(f"{exc}. Cleanup not verified: {recovery}. Inspect Multi and RAM: restore {restore!r} on Part {selected+1} and check whether {name!r} remains") from exc
        record("multi-fixture-cleanup-pass", restored=True, temporary_program_removed=True)
        raise ValueError(f"{exc}. Cleanup verified: original Multi restored and {name!r} absent") from exc
    cleanup()
    record("multi-fixture-pass", part=selected+1, temporary_program=name, restored=True, temporary_program_removed=True)


def suite(fd, caps, name, model, record, expected_pcm, *, apply, phase="all", program_name=WORK_NAME, keygroup=0,
          multi_part=None, multi_routing=False, multi_fx=False, multi_program=None, multi_midi_id=None, multi_via_scsi=False):
    """Run preflight and, optionally, the full set of verified writes on one connection."""
    require_caps(caps, "INFOCAPS", "READCAPS")
    if phase != "settings":
        require_caps(caps, "TRIMCAPS", "LOOPCAPS", "CLEARCAPS", "PCMCAPS")
        require_xset(caps)
        require_bulk_read(caps)
    if phase != "sample":
        require_caps(caps, "PSETCAPS", "WRITECAPS")
    status = parse_status(exchange(fd, b"STAT"))
    samples, sample_index, sample, sample_info = sample_snapshot(fd, name)
    if phase != "settings":
        require_sample_fixture(sample, sample_info)
        xset_suite(fd, caps, name, record, apply=False,
                   snapshot=(samples, sample_index, sample, sample_info))
    if phase == "sample":
        record("suite-plan", phase=phase, status=status, sample=name, sample_index=sample_index,
               samples=samples, sample_hex=sample.hex(), outside_scope=OUTSIDE_SETTINGS_SUITE,
               pcm_reference_supplied=expected_pcm is not None)
        if apply:
            run_sample_steps(fd, caps, name, model, record, expected_pcm)
            record("suite-pass", phase=phase, pcm_reference_matched=expected_pcm is not None)
        return
    programs, program_index, program, group, _, group_info = program_snapshot(fd, program_name, writable=True, keygroup=keygroup)
    require_edit_target(caps, "PSET", program_name, program_index, program, None)
    require_edit_target(caps, "KSET", program_name, program_index, program, keygroup)
    if not 0 <= program[19] <= program[20] <= 127:
        raise ValueError("Invalid Program note interval")
    extended_pset = caps.get(EDIT_CAPS["PSET"][0]) == EDIT_CAPS["PSET"][1]

    def sibling_headers():
        headers = {}
        for sibling in range(program[42]):
            if sibling == keygroup:
                continue
            reply = exchange(fd, f"KDAT {program_index:02x}{sibling:02x}".encode())
            header = header_bytes(reply, program_index, sibling)
            if len(header) != 192 or header[0] != 2:
                raise ValueError(f"Invalid sibling Keygroup header at index {sibling}")
            headers[sibling] = header
        return headers

    siblings = sibling_headers()
    record("suite-baseline", status=status, samples=samples, programs=programs, sample_index=sample_index,
           program=program_name, program_index=program_index, keygroup=keygroup, sample_hex=sample.hex(),
           program_hex=program.hex(), keygroup_hex=group.hex(), sibling_keygroups=list(siblings))
    zones = group_info["zones"]
    if zones[1]["sample"] and (zones[1]["sample"], zones[1]["velocity"], zones[1]["pan_offset"]) != (name, [0, 127], 0):
        raise ValueError("Suite requires empty Zone 2 or the same sample already assigned at Velocity 0–127 / Pan 0")
    empty_zones = [zone["zone"] for zone in zones if not zone["sample"]]
    if empty_zones:
        encode_name(name)

    planned_group = bytearray(group)
    for number in empty_zones:
        low = 46 + (number - 1) * 24
        planned_group[low:low + 2] = b"\0\x7f"
        planned_group[low + 6] = 0
    preferred = {"attack": 70, "sustain": 60, "cutoff": 60, "lfo1-rate": 30, "output-raw": 0}
    steps, skipped = {}, {}
    if group[3] > group[4] or group[4] > 127:
        raise ValueError("Invalid keygroup note interval")
    for field, (op, offset, values) in FIELDS.items():
        if field in OPTIONAL_PROGRAM_SETTINGS:
            skipped[field] = OPTIONAL_PROGRAM_SETTINGS[field]
            continue
        data = program if op == "PSET" else planned_group
        if field.startswith("zone"):
            low = 46 + (int(field[4]) - 1) * 24
            if not data[low] <= data[low + 1] <= 127:
                raise ValueError(f"Invalid velocity interval for {field[:5]}")
            if field.endswith("velocity-low"):
                values = range(data[low + 1] + 1)
            elif field.endswith("velocity-high"):
                values = range(data[low], 128)
        elif field == "kg-note-low":
            values = range(data[4] + 1)
        elif field == "kg-note-high":
            values = range(data[3], 128)
        elif field == "program-note-low":
            values = range(program[20] + 1) if extended_pset else range(61)
        elif field == "program-note-high":
            values = range(program[19], 128) if extended_pset else range(60, 128)
        home = preferred.get(field, -25 if field.endswith("-pan") else
                             32 if field.endswith("velocity-low") else
                             96 if field.endswith("velocity-high") else
                             -100 if field.endswith("-velocity-start") else 1)
        for value in (home, 2, min(values), max(values)):
            encoded = field_bytes(field, value)
            if value in values and encoded != data[offset:offset + len(encoded)]:
                steps[field] = value
                break
        else:
            skipped[field] = "No distinct value within the current note/velocity interval"
    observations = {field: 2 if group[offset] == 1 else 1
                    for field, (_, offset, _) in OBSERVATION_FIELDS.items()}
    plan = (multi_plan(fd, record, multi_part, multi_routing, multi_fx, multi_program, multi_midi_id,
                       apply=apply, via_scsi=multi_via_scsi)
            if multi_part is not None else None)
    outside_scope = OUTSIDE_SETTINGS_SUITE if plan is None else {k: v for k, v in OUTSIDE_SETTINGS_SUITE.items() if k != "multi"}
    record("suite-plan", phase=phase, sample=name, program=program_name, keygroup=keygroup,
           assign_empty_zones=empty_zones, settings=steps,
           observations=observations,
           skipped_settings=skipped, outside_scope=outside_scope,
           pcm_reference_supplied=expected_pcm is not None)
    if not apply:
        return

    if phase == "all":
        run_sample_steps(fd, caps, name, model, record, expected_pcm)
    if program_snapshot(fd, program_name, writable=True, keygroup=keygroup)[:4] != (programs, program_index, program, group):
        raise ValueError("Program or selected Keygroup changed after suite preflight")

    def edit(field, value, during=None):
        op = (FIELDS if field in FIELDS else OBSERVATION_FIELDS)[field][0]
        settings_roundtrip(fd, caps, field, value, record, during,
                           program_name=program_name, keygroup=keygroup if op == "KSET" else 0)

    for zone in zones:
        number = zone["zone"]
        if number in empty_zones:
            record("suite-step", step=f"assign-zone{number}")
            assign_zone2(fd, caps, name, record, number, program_name=program_name, keygroup=keygroup)
        else:
            record("suite-skip", step=f"assign-zone{number}", reason="Zone already assigned; never overwritten")
    for field, reason in skipped.items():
        record("suite-skip", step=field, reason=reason)
    for field, value in steps.items():
        record("suite-step", step=field, value=value)
        edit(field, value)
    for field, value in observations.items():
        record("suite-step", step=field, value=value, mode="observation")
        edit(field, value)
    # Cutoff verification compares the entire KG while E_FREQ is nonzero.
    record("suite-step", step="filter-env-preserved-by-cutoff")
    env = 21 if group[11] == 20 else 20
    edit("filter-env", env, during=lambda: edit("cutoff", steps["cutoff"]))
    record("filter-env-regression-pass", field="filter-env", value=env)
    if sibling_headers() != siblings or parse_program_list(exchange(fd, b"PLIST")) != programs:
        raise ValueError("Sibling Keygroup headers or Program list changed during suite")
    record("suite-settings-target-verified", program=program_name, program_index=program_index,
           keygroup=keygroup, sibling_keygroups_unchanged=list(siblings))
    if plan is not None:
        run_multi_steps(fd, record, plan)
    record("suite-pass", phase=phase, settings=list(steps), skipped_settings=skipped, assigned_zones=empty_zones,
           observed_fields=list(observations),
           pcm_reference_matched=expected_pcm is not None)


def scan(fd, caps, record):
    require_caps(caps, "INFOCAPS", "READCAPS")
    samples = list_samples(fd)
    programs = parse_program_list(exchange(fd, b"PLIST"))
    record("scan-start", status=parse_status(exchange(fd, b"STAT")), samples=samples, programs=programs)
    for index, name in enumerate(samples[:256]):
        reply = exchange(fd, f"SDAT {index:04x}".encode())
        info = parse_sample(reply, index)
        if info["name"] != name:
            raise ValueError(f"Sample index {index} does not match LIST")
        record("scan-sample", index=index, info=info, sysex_hex=reply.hex())
    groups = 0
    for index, name in enumerate(programs[:256]):
        reply = exchange(fd, f"PDAT {index:02x}".encode())
        info = parse_program(reply, index)
        if info["name"] != name:
            raise ValueError(f"Program index {index} does not match PLIST")
        record("scan-program", index=index, info=info, sysex_hex=reply.hex())
        for kg in range(info["keygroup_count"]):
            reply = exchange(fd, f"KDAT {index:02x}{kg:02x}".encode())
            record("scan-keygroup", program_index=index, info=parse_keygroup(reply, index, kg), sysex_hex=reply.hex())
            groups += 1
    if list_samples(fd) != samples or parse_program_list(exchange(fd, b"PLIST")) != programs:
        raise ValueError("Resident lists changed during scan")
    record("scan-complete", samples_read=min(len(samples), 256), programs_read=min(len(programs), 256),
           keygroups_read=groups, samples_outside_index_limit=max(0, len(samples) - 256),
           programs_outside_index_limit=max(0, len(programs) - 256))


def inventory(fd, *, omit=None, limit=254):
    names = parse_program_list(exchange(fd, b"PLIST"))
    if len(names) > limit or len(set(names)) != len(names) or any(not n or "?" in n for n in names):
        raise ValueError(f"Fixture inventory requires unique Program names and at most {limit} Programs")
    result = {}
    for index, name in enumerate(names):
        if name == omit:
            continue
        reply = exchange(fd, f"PDAT {index:02x}".encode())
        program = header_bytes(reply, index)
        info = parse_program(reply, index)
        if len(program) != 192 or info["name"] != name:
            raise ValueError(f"Invalid template format or program identity at {index}")
        groups = []
        for kg in range(info["keygroup_count"]):
            reply = exchange(fd, f"KDAT {index:02x}{kg:02x}".encode())
            group = header_bytes(reply, index, kg)
            if len(group) != 192 or group[0] != 2:
                raise ValueError(f"Invalid keygroup header at {index}:{kg}")
            groups.append(group.hex())
        result[name] = (program.hex(), groups)
    if parse_program_list(exchange(fd, b"PLIST")) != names:
        raise ValueError("Program list changed during snapshot")
    return names, result


def bulk_upload_fixture(fd, slot, name_bytes, rate, data, record):
    frames = len(data) // 2
    metadata = bytes((slot,)) + frames.to_bytes(3, "little") + rate.to_bytes(2, "little") + name_bytes
    for offset in range(0, len(data), BULK_BLOCK_BYTES):
        block = data[offset:offset + BULK_BLOCK_BYTES]
        command = b"BDAT " + block.hex().encode() if offset else b"BNHD " + (metadata + block).hex().encode()
        expected = b"DONE" if offset + len(block) == len(data) else b"ACK"
        record("bulk-upload-block-intent", index=slot, frame_offset=offset // 2, frames=len(block) // 2)
        try:
            write_line(fd, command + b"\n", 5)
            reply = read_line(fd, 35)
            if reply != expected:
                raise ValueError(f"Expected {expected!r}, got {reply!r}")
        except (OSError, ValueError) as error:
            raise ValueError(f"Bulk upload stopped at frame {offset // 2}: {error}; no retry, SDS fallback, or cleanup sent") from error
        record("bulk-upload-block-verified", index=slot, frame_offset=offset // 2, reply=reply.decode())


def bulk_speed(fd, caps, name, record, wav_fixture, *, apply, queued=False, binary=False, binary_8k=False, stream=False):
    binary = binary or binary_8k or stream
    require_caps(caps, "INFOCAPS", "BULKUPLOADCAPS")
    require_bulk_read(caps)
    if queued and caps.get("BULKQCAPS") != b"AKAI-BULK-QUEUE-1":
        raise ValueError("Queued Bulk upload requires AKAI-BULK-QUEUE-1")
    if binary and caps.get("BULKBCAPS") != BINARY_CAP:
        raise ValueError("Binary Bulk requires AKAI-BULK-BINARY-1")
    if binary_8k and caps.get("BPR8CAPS") != BINARY_8K_CAP:
        raise ValueError("8 KiB binary Bulk read requires AKAI-BULK-READ-8K-1")
    if stream and caps.get("BPSRCAPS") != STREAM_CAP:
        raise ValueError("Streaming Bulk read requires AKAI-BULK-STREAM-1")
    encoded = encode_name(name)
    rate, data = wav_fixture
    frames = len(data) // 2
    before = list_samples(fd)
    slot = len(before)
    if slot > 255 or name.casefold() in {resident.casefold() for resident in before}:
        raise ValueError("Sample name already exists or append index is outside 0–255")
    status = parse_status(exchange(fd, b"STAT"))
    if (status["free_header_blocks"] or 0) < 1 or (status["free_ram_bytes"] or 0) < len(data):
        raise ValueError(f"Need verified free RAM of at least {len(data)} bytes and one free header block")
    if list_samples(fd) != before or exchange(fd, f"SDAT {slot:04x}".encode()) != NO_HEADER:
        raise ValueError("Cannot verify the list and vacant append slot; nothing written")
    record("bulk-speed-plan", sample=name, index=slot, frames=frames, bytes=len(data), sample_rate_hz=rate,
           queued_upload=queued or binary, binary=binary,
           stream_download=stream, download_block_bytes=2 * (BINARY_8K_FRAMES if binary_8k or stream else BULK_READ_FRAMES))
    if not apply:
        return

    if list_samples(fd) != before or exchange(fd, f"SDAT {slot:04x}".encode()) != NO_HEADER:
        raise ValueError("Resident data changed after preflight; nothing written")

    def report(direction, seconds):
        kib_per_second = len(data) / 1024 / seconds
        record(f"bulk-speed-{direction}", bytes=len(data), seconds=seconds, kib_per_second=kib_per_second)
        print(f"Bulk {direction}: {len(data)} PCM bytes in {seconds:.3f} s = {kib_per_second:.2f} KiB/s", flush=True)

    start = perf_counter()
    if queued or binary:
        upload_windows(fd, slot, encoded, rate, data, binary=binary)
    else:
        bulk_upload_fixture(fd, slot, encoded, rate, data, lambda *_args, **_fields: None)
    report("upload", perf_counter() - start)

    snapshot = sample_snapshot(fd, name)
    names, index, header, info = snapshot
    if (names != before + [name] or index != slot or len(header) != 192 or header[3:15] != encoded
            or (info["frames"], info["sample_rate_hz"]) != (frames, rate)):
        raise ValueError("LIST or SDAT did not match the planned upload; inspect sampler RAM before retrying")
    start = perf_counter()
    received = (read_binary_stream(fd, slot, 0, frames) if stream else
                bulk_pcm(fd, slot, frames, binary=binary, binary_8k=binary_8k))
    seconds = perf_counter() - start
    if sample_snapshot(fd, name) != snapshot:
        raise ValueError("Resident sample list or header changed during Bulk receive")
    if received != data:
        frame = next(i // 2 for i, (a, b) in enumerate(zip(received, data)) if a != b)
        raise ValueError(f"Bulk PCM differs from the WAV at frame {frame}; inspect sampler RAM before retrying")
    report("download", seconds)
    record("bulk-speed-pass", sample=name, pcm_sha256=hashlib.sha256(data).hexdigest())


def bulk_stream_ab(fd, caps, name, record, wav_fixture, *, wide=False, early=False, cdb=False):
    require_caps(caps, "INFOCAPS")
    comparison = ("BPSRWCAPS", STREAM_WIDE_CAP) if wide else ("BPSRCAPS", STREAM_CAP)
    required = (("BPSRWCAPS", STREAM_WIDE_CAP), ("BPSRECAPS", STREAM_EARLY_CAP)) if early else (
        comparison, ("BPSR4CAPS", STREAM_4K_CAP))
    if cdb:
        required = (("BPSRECAPS", STREAM_EARLY_CAP), ("CDBCAPS", READ_CDB_CAP))
    for key, expected in required:
        if caps.get(key) != expected:
            raise ValueError(f"{key} requires {expected.decode()}; got {caps.get(key)!r}")
    rate, data = wav_fixture
    frames = len(data) // 2
    snapshot = sample_snapshot(fd, name)
    _, index, _, info = snapshot
    if (info["frames"], info["sample_rate_hz"]) != (frames, rate):
        raise ValueError("Resident sample frame count or sample rate differs from the reference WAV")
    digest = hashlib.sha256(data).hexdigest()
    record("bulk-stream-ab-plan", sample=name, index=index, frames=frames, bytes=len(data), pcm_sha256=digest)
    labels = ("early", "cdb") if cdb else ("window", "early") if early else (8, 16) if wide else (2, 4)
    results = {label: [] for label in labels}
    for trial in range(1, 6):
        for label, speeds in results.items():
            options = {"scsi_4k": wide or label == 4}
            if wide:
                options["wide"] = label == 16
            if early or cdb:
                options = {"wide": True, "early": label == "early"}
            start = perf_counter()
            received = (read_scsi_pcm(fd, index, 0, frames) if label == "cdb" else
                        read_binary_stream(fd, index, 0, frames, **options))
            seconds = perf_counter() - start
            if received != data:
                raise ValueError(f"{label}{'' if early or cdb else ' KiB'} trial {trial}: streamed PCM differs from reference WAV")
            if sample_snapshot(fd, name) != snapshot:
                raise ValueError("Resident sample list or header changed during streaming")
            kib_per_second = len(data) / 1024 / seconds
            speeds.append(kib_per_second)
            sizes = {"block_bytes": 4096 if wide or early or cdb else label * 1024}
            if early or cdb:
                sizes.update(window_bytes=16384, delivery=label)
            elif wide:
                sizes["window_bytes"] = label * 1024
            record("bulk-stream-ab-run", **sizes, trial=trial, seconds=seconds,
                   kib_per_second=kib_per_second, pcm_sha256=digest)
    baseline, experiment = (median(speeds) for speeds in results.values())
    suffix = "" if early or cdb else "k"
    summary = {f"median_{label}{suffix}_kib_per_second": speed for label, speed in zip(labels, (baseline, experiment))}
    if early or cdb:
        summary["comparison"] = "delivery"
    elif wide:
        summary["comparison"] = "window_bytes"
    record("bulk-stream-ab-pass", **summary, speedup=experiment / baseline, pcm_sha256=digest)
    unit = "" if early or cdb else " KiB"
    print(f"Bulk stream medians (5 each, PCM verified): {labels[0]}{unit} {baseline:.2f} KiB/s, "
          f"{labels[1]}{unit} {experiment:.2f} KiB/s ({experiment / baseline:.2f}×)", flush=True)


def provision(fd, caps, args, record, wav_fixture):
    require_caps(caps, *CAPS, *FIXTURE_CAPS)
    require_xset(caps)
    require_bulk_read(caps)
    fixture_name = getattr(args, "program", None) or WORK_NAME
    keygroup = getattr(args, "keygroup", 0)
    multi_part = getattr(args, "multi_part", None)
    multi_routing = getattr(args, "multi_routing", False)
    multi_fx = getattr(args, "multi_fx", False)
    program_name_bytes = encode_name(fixture_name)
    if not 0 <= keygroup <= 98:
        raise ValueError("Fixture Keygroup index must be 0–98")
    extended = all(caps.get(cap) == expected for cap, expected in EDIT_CAPS.values())
    if (fixture_name != WORK_NAME or keygroup) and not extended:
        raise ValueError("Named or multi-Keygroup fixtures require PSETCAPS2 and KSETCAPS")
    if fixture_name != WORK_NAME:
        multi.require_cap(fd, b"PNEWCAPS", b"AKAI-PNAME-NEW-1")
    if keygroup:
        multi.require_cap(fd, b"KADDCAPS", b"AKAI-KADD-1")
    limit = 253 if extended else 15
    rate, data = wav_fixture
    frames = len(data) // 2
    wanted = encode_name(args.sample)
    programs, existing_programs = inventory(fd, limit=limit)
    if fixture_name in programs:
        raise ValueError(f"{fixture_name} already exists; refusing to overwrite or adopt it")
    template = args.template if args.template is not None else next(
        (name for name in programs if len(existing_programs[name][1]) == 1), None)
    if template not in existing_programs or len(existing_programs[template][1]) != 1:
        raise ValueError("No usable template: need an existing one-Keygroup Program (optionally select with --template)")
    program_hex, groups = existing_programs[template]
    program, group = bytearray.fromhex(program_hex), bytearray.fromhex(groups[0])
    program[1:3] = group[1:3] = bytes(2)
    program[3:15] = program_name_bytes
    program[19:21] = group[3:5] = bytes((60, 60))
    program[42] = 1
    for zone in range(4):
        base = 34 + zone * 24
        group[base:base + 12] = bytes((10,)) * 12
        group[base + 12:base + 14] = bytes((0, 127 if zone == 0 else 0))
        group[base + 22:base + 24] = b"\xff\xff"
    samples = list_samples(fd)
    slot = len(samples)
    if args.sample in samples or slot > 255:
        raise ValueError("Fixture sample name already exists or append slot is outside CDC index range")
    before_samples = [exchange(fd, f"SDAT {index:04x}".encode()).hex() for index in range(slot)]
    for index, (name, raw) in enumerate(zip(samples, before_samples)):
        if parse_sample(bytes.fromhex(raw), index)["name"] != name:
            raise ValueError(f"Existing sample changed at index {index}")
    status = parse_status(exchange(fd, b"STAT"))
    required_blocks = 3 + keygroup  # Sample + Program + Keygroups 0..keygroup.
    if ((status.get("free_header_blocks") or 0) < required_blocks or (status.get("free_ram_bytes") or 0) < len(data)):
        raise ValueError(f"Need verified free RAM and at least {required_blocks} free header blocks")
    if exchange(fd, f"SDAT {slot:04x}".encode()) != NO_HEADER:
        raise ValueError("Append slot did not return the expected no-header response")
    if multi_part is not None:
        multi_plan(fd, record, multi_part, multi_routing, multi_fx, None, None, apply=args.apply)
    record("fixture-plan", sample=args.sample, append_index=slot, template=template, rate=rate, frames=frames,
           program=fixture_name, keygroup=keygroup, keygroup_count=keygroup + 1,
           pcm_sha256=hashlib.sha256(data).hexdigest(), samples=samples, sample_replies=before_samples,
           programs=existing_programs, program_hex=program.hex(), keygroup_hex=group.hex(),
           bulk_upload=True, bulk_receive=True, receive_for_pcm_check="BPCM and PCM compared with WAV in suite",
           cleanup="manual")
    if not args.apply:
        return
    if (list_samples(fd) != samples or inventory(fd, limit=limit) != (programs, existing_programs)
            or [exchange(fd, f"SDAT {index:04x}".encode()).hex() for index in range(slot)] != before_samples
            or exchange(fd, f"SDAT {slot:04x}".encode()) != NO_HEADER):
        raise ValueError("Resident data changed after preflight; nothing written")
    bulk_upload_fixture(fd, slot, wanted, rate, data, record)
    new_samples, new_index, sample, info = sample_snapshot(fd, args.sample)
    if new_samples != samples + [args.sample] or new_index != slot or (info["frames"], info["sample_rate_hz"]) != (frames, rate):
        raise ValueError("Bulk upload readback did not match the planned append; inspect before retrying")
    require_sample_fixture(sample, info)
    if [exchange(fd, f"SDAT {index:04x}".encode()).hex() for index in range(slot)] != before_samples:
        raise ValueError("An existing sample header changed during upload")
    if pcm(fd, slot, frames) != data:
        raise ValueError("Bulk-uploaded PCM did not match the WAV via RSPACK/SDS readback")
    record("bulk-upload-verified", sample=args.sample, index=slot, readback_transport="RSPACK/SDS", bulk_receive=False)
    if inventory(fd, limit=limit) != (programs, existing_programs) or list_samples(fd) != new_samples:
        raise ValueError("Resident data changed before program creation")

    for command, raw in (("PNEW", program), ("KNEW", group)):
        record("create-intent", command=command, header_hex=raw.hex())
        encoded = bytes(n for b in raw for n in (b & 15, b >> 4))
        try:
            reply = exchange(fd, command.encode() + b" " + encoded.hex().encode())
            if payload(reply, 0x16) != b"\0":
                raise ValueError("Akai did not acknowledge object creation")
            names, remaining = inventory(fd, omit=fixture_name, limit=limit + 1)
            if (names.count(fixture_name) != 1 or Counter(names) != Counter(programs + [fixture_name])
                    or remaining != existing_programs or list_samples(fd) != new_samples):
                raise ValueError("New fixture Program or existing resident headers did not verify")
            work_index = names.index(fixture_name)
            if command == "PNEW":
                creation = parse_program(exchange(fd, f"PDAT {work_index:02x}".encode()), work_index)
                if creation["name"] != fixture_name or creation["keygroup_count"] not in (0, 1):
                    raise ValueError("New program header did not verify")
        except (OSError, ValueError) as error:
            raise ValueError(f"{command} not verified: {error}; a partial fixture may remain. No retry or cleanup sent") from error
    for current in range(keygroup + 1):
        if current:
            record("create-intent", command="KADD", program=fixture_name, keygroup=current)
            result = program_operation(fd, "add-keygroup", fixture_name, apply=True)
            if result["keygroup"] != current:
                raise ValueError("Unexpected appended Keygroup index")
            names, remaining = inventory(fd, omit=fixture_name, limit=limit + 1)
            if (Counter(names) != Counter(programs + [fixture_name]) or remaining != existing_programs
                    or list_samples(fd) != new_samples):
                raise ValueError("Resident Program headers or Sample list changed during KADD")
        _, work_index, p, g, _, gi = program_snapshot(fd, fixture_name, writable=True, keygroup=current)
        if (p[42] != current + 1 or p[19:21] != b"\x3c\x3c" or g[3:5] != b"\x3c\x3c"
                or any(z["sample"] for z in gi["zones"])):
            raise ValueError("New fixture did not read back with the expected empty Keygroup at note 60")
        record("program-create-verified", name=fixture_name, index=work_index, keygroup=current,
               program_hex=p.hex(), keygroup_hex=g.hex())
    suite(fd, caps, args.sample, args.model, record, data, apply=True, program_name=fixture_name, keygroup=keygroup,
          multi_part=multi_part, multi_routing=multi_routing, multi_fx=multi_fx)


def load_fixture(path, channel):
    with wave.open(str(path), "rb") as wav:
        channels, width, rate, frames, *_ = wav.getparams()
        if (channels not in (1, 2) or width != 2 or rate not in (22050, 44100)
                or not 64 <= frames <= MAX_SAMPLE_FRAMES):
            raise ValueError("Fixture WAV must be mono/stereo 16-bit PCM, 22050/44100 Hz, 64–32768 frames")
        if (channels == 2) != (channel is not None):
            raise ValueError("A stereo fixture requires --channel left or right; omit it for mono")
        data = wav.readframes(frames)
        if len(data) != frames * channels * width:
            raise ValueError("Truncated fixture WAV")
        if channels == 2:
            side = 0 if channel == "left" else 2
            data = b"".join(data[i + side:i + side + 2] for i in range(0, len(data), 4))
        return rate, data


def xset_expected(before, target, actual):
    if len(actual) != len(target) or (before[19] == target[19] and before[38:86] == target[38:86]):
        return target
    expected = bytearray(target)
    expected[16:19] = actual[16:19]
    return loop_edit_expected(bytes(expected), actual)


def xset_suite(fd, caps, name, record, *, apply, snapshot=None):
    require_caps(caps, "INFOCAPS", "PCMCAPS")
    require_xset(caps)
    before = sample_snapshot(fd, name) if snapshot is None else snapshot
    names, index, original, info = before
    frames, first, last = (info[k] for k in ("frames", "play_start_raw", "play_end_raw"))
    if (len(original) != 192 or original[15] != 0x80 or original[136:138] not in (b"\0\0", b"\xff\xff")
            or not 1 <= frames <= MAX_SAMPLE_FRAMES or not 0 <= first <= last < frames or last - first < 16
            or original[19] not in (2, 3) or original[16] != 0
            or any(original[o:o + 2] != b"\0\0" for o in range(48, 134, 12))):
        raise ValueError("Use a disposable unpaired XL sample with all loops off and at least 17 playable frames")

    scalar = bytearray(original)
    for offset, size, candidates, minimum, maximum, signed in (
        (2, 1, (64, 60), 21, 127, False), (20, 2, (-256, 256), -12800, 12800, True),
        (1, 1, (0, 1), 0, 1, False), (138, 2, (22050, 44100), 1, 65535, False),
        (140, 1, (-12, 12), -50, 50, True),
    ):
        old = int.from_bytes(original[offset:offset + size], "little", signed=signed)
        if not minimum <= old <= maximum:
            raise ValueError(f"Original sample setting at offset {offset} is not safely restorable")
        new = candidates[1] if old == candidates[0] else candidates[0]
        scalar[offset:offset + size] = new.to_bytes(size, "little", signed=signed)

    def loop(at, length, fraction, dwell):
        return (at.to_bytes(4, "little") + fraction.to_bytes(2, "little") +
                length.to_bytes(4, "little") + dwell.to_bytes(2, "little"))

    looped = bytearray(scalar)
    looped[19] = 1
    for slot, dwell in enumerate((1, 217, 9998, 9999)):
        base = 38 + 12 * slot
        looped[base:base + 12] = loop(first + 4 + slot * 3, 2 + slot, 32768, dwell)
    negatives = []
    for label, data in (("end-after-playback-end", loop(last + 1, 2, 0, 1)),
                        ("fractional-start-before-playback-start", loop(first + 4, 4, 1, 9999))):
        invalid = bytearray(looped)
        invalid[38:50] = data
        negatives.append((label, bytes(invalid)))
    record("xset-plan", sample=name, index=index, before_hex=original.hex(), scalar_hex=scalar.hex(),
           loops_hex=looped.hex(), rejection_cases=[case for case, _ in negatives])
    if not apply:
        return
    baseline = pcm(fd, index, frames)
    current = original

    def observe():
        snapshot = sample_snapshot(fd, name)
        if snapshot[:2] != (names, index):
            raise ValueError("Sample list/index changed during XSET")
        return snapshot[2]

    def command(target):
        return b"XSET " + (bytes((index,)) + current + target).hex().encode()

    def change(case, target):
        nonlocal current
        check_exact(current, observe())
        record("xset-write-intent", case=case, before_hex=current.hex(), target_hex=target.hex())
        try:
            reply = exchange(fd, command(target))
            actual = decode_header(reply, 0x0b, bytes((index & 15, index >> 4)), bytes((index & 127, index >> 7)))
            record("xset-readback", case=case, actual_hex=actual.hex())
            check_exact(xset_expected(current, target, actual), actual)
            check_exact(actual, observe())
        except (OSError, ValueError) as error:
            raise ValueError(f"XSET {case} not verified: {error}; inspect before retrying") from error
        current = actual
        record("xset-verified", case=case)

    change("scalar-fields", bytes(scalar))
    change("four-loops-finite-hold-fractional", bytes(looped))
    for case, invalid in negatives:
        check_exact(current, observe())
        # Bypass the editing CLI's local bounds guard to exercise the firmware guard.
        target = current[:38] + invalid[38:50] + current[50:]
        record("xset-reject-intent", case=case, target_hex=target.hex())
        write_line(fd, command(target) + b"\n", 2)
        reply = read_line(fd, 35)
        if reply != b"ERR invalid-sample-loop":
            raise ValueError(f"XSET {case}: unexpected reply {reply!r}; inspect before retrying")
        check_exact(current, observe())
        record("xset-rejection-verified", case=case, reply=reply.decode())
    for mode in (0, 2, 3):
        change(f"playback-mode-{mode}", current[:19] + bytes((mode,)) + current[20:])
    restored = bytearray(original[:16] + current[16:19] + original[19:])
    # XSET cannot write the protected slots 5–8. Keep their current AT
    # when requesting restoration; report any final normalization below.
    for slot in range(86, 134, 12):
        if original[slot+10:slot+12] == current[slot+10:slot+12] == b"\0\0":
            restored[slot:slot+4] = current[slot:slot+4]
    if current != restored:
        change("restore-original", bytes(restored))
    if current[16] != original[16]:
        raise ValueError("Original active loop count was not restored")
    if pcm(fd, index, frames) != baseline:
        raise ValueError("PCM changed during XSET suite")
    check_exact(current, observe())
    record("xset-suite-pass", sample=name, pcm_unchanged=True, pcm_sha256=hashlib.sha256(baseline).hexdigest(),
           header_restored_exactly=current == original,
           restored_diff_offsets=[i for i, (a, b) in enumerate(zip(original, current)) if a != b])


def run(fd, args, record, expected_pcm):
    query(fd, ping_only=True)
    caps = {}
    keys = (*CAPS, *FIXTURE_CAPS, "XSETCAPS", "BULKREADCAPS") if args.mode == "provision-suite" else CAPS
    if args.mode == "suite" and args.phase != "settings":
        keys = (*CAPS, "XSETCAPS", "BULKREADCAPS")
    if args.mode == "bulk-read":
        keys = ("INFOCAPS", "PCMCAPS", "BULKREADCAPS")
    if args.mode == "bulk-stream-ab":
        record("firmware", **read_firmware_version(fd))
        keys = ("INFOCAPS", "BPSR4CAPS", "BPSRWCAPS" if args.wide else "BPSRCAPS")
        if args.early:
            keys = ("INFOCAPS", "BPSRWCAPS", "BPSRECAPS")
        if args.cdb:
            keys = ("INFOCAPS", "BPSRECAPS", "CDBCAPS")
    if args.mode == "bulk-speed":
        keys = ("INFOCAPS", "BULKUPLOADCAPS", "BULKREADCAPS")
        if getattr(args, "queued", False):
            keys += ("BULKQCAPS",)
        if args.binary or args.binary_8k or args.stream:
            keys += ("BULKBCAPS",)
        if args.binary_8k:
            keys += ("BPR8CAPS",)
        if args.stream:
            keys += ("BPSRCAPS",)
    if args.mode == "xset-suite":
        keys = ("INFOCAPS", "PCMCAPS", "XSETCAPS")
    if args.mode == "multi-assignment":
        keys = ("MULTICAPS", "MASGCAPS")
    if ((args.mode == "suite" and args.phase != "sample")
            or args.mode == "provision-suite"
            or (args.apply and args.mode in ("settings", "assign-zone", "assign-zone2"))):
        keys = (*keys, *(key for key, _ in EDIT_CAPS.values()))
    for key in keys:
        write_line(fd, key.encode() + b"\n", 2)
        caps[key] = read_line(fd, 3)
    record("capabilities", replies={k: v.decode("ascii", "replace") for k, v in caps.items()})
    if args.mode == "provision-suite":
        provision(fd, caps, args, record, expected_pcm)
    elif args.mode == "bulk-read":
        compare_bulk_read(fd, caps, args.sample, record)
    elif args.mode == "bulk-stream-ab":
        bulk_stream_ab(fd, caps, args.sample, record, expected_pcm, wide=args.wide, early=args.early, cdb=args.cdb)
    elif args.mode == "bulk-speed":
        bulk_speed(fd, caps, args.sample, record, expected_pcm, apply=args.apply,
                   queued=getattr(args, "queued", False), binary=getattr(args, "binary", False),
                   binary_8k=args.binary_8k, stream=args.stream)
    elif args.mode == "xset-suite":
        xset_suite(fd, caps, args.sample, record, apply=args.apply)
    elif args.mode == "suite":
        multi_options = {key: getattr(args, key) for key in ("multi_part", "multi_routing", "multi_fx", "multi_program", "multi_midi_id", "multi_via_scsi")
                         if hasattr(args, key)}
        suite(fd, caps, args.sample, args.model, record, expected_pcm, apply=args.apply, phase=args.phase,
              program_name=args.program, keygroup=args.keygroup, **multi_options)
    elif args.mode == "multi-assignment":
        if args.target_program is None:
            provision_multi_assignment(fd, record, args.part, apply=args.apply)
        else:
            plan = multi_plan(fd, record, args.part, False, False, args.target_program, None,
                              apply=args.apply, via_scsi=True, assignment_only=True)
            if args.apply:
                run_multi_steps(fd, record, plan)
    elif args.mode == "scan":
        scan(fd, caps, record)
    elif args.apply and args.mode == "sample":
        sample_roundtrip(fd, caps, args.sample, args.model, record, expected_pcm)
    elif args.apply and args.mode == "clear-loop":
        clear_inactive_loop(fd, caps, args.sample, record, args.expected_pcm_sha256)
    elif args.apply and args.mode == "settings":
        settings_roundtrip(fd, caps, args.field, args.value, record, program_name=args.program,
                           keygroup=args.keygroup, retain=args.retain)
    elif args.apply and args.mode in ("assign-zone", "assign-zone2"):
        assign_zone2(fd, caps, args.sample, record, args.zone, program_name=args.program, keygroup=args.keygroup)
    else:
        require_caps(caps, "INFOCAPS", "READCAPS")
        record("baseline", samples=list_samples(fd), status=parse_status(exchange(fd, b"STAT")),
               programs=parse_program_list(exchange(fd, b"PLIST")))
        if args.sample:
            _, index, header, info = sample_snapshot(fd, args.sample)
            record("sample", index=index, header_hex=header.hex(), info=info)
        if args.program:
            keygroup = getattr(args, "keygroup", 0)
            if args.mode == "settings" and FIELDS.get(args.field, (None,))[0] == "PSET":
                keygroup = None
            _, index, program, group, info, group_info = program_snapshot(fd, args.program, keygroup=keygroup)
            if args.mode == "baseline":
                record("program", index=index, header_hex=program.hex(), info=info,
                       kg0_hex=group.hex() if group else None, kg0=group_info)
            else:
                record("program", index=index, header_hex=program.hex(), info=info, keygroup_index=keygroup,
                       keygroup_hex=group.hex() if group else None, keygroup=group_info)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="BlueSCSI CDC device (e.g. /dev/cu.usbmodem1234561)")
    parser.add_argument("--model", required=True, choices=MODELS)
    parser.add_argument("--os-version", help="Override the OS version recorded from STAT")
    parser.add_argument("--report", type=Path, help="New JSON Lines report; defaults to /tmp for multi-assignment only")
    modes = parser.add_subparsers(dest="mode", required=True)
    baseline = modes.add_parser("baseline", help="Read-only capabilities, names, status and optional headers")
    baseline.add_argument("--sample")
    baseline.add_argument("--program")
    modes.add_parser("scan", help="Read all addressable resident sample, program and keygroup headers")
    bulk_read = modes.add_parser("bulk-read", help="Read a sample through Bulk and SDS and compare every PCM byte")
    bulk_read.add_argument("--sample", required=True, help="Exact resident sample name")
    stream_ab = modes.add_parser("bulk-stream-ab", help="Compare 2/4 KiB SCSI streaming reads (no sampler writes)")
    stream_ab.add_argument("--sample", required=True, help="Exact resident sample name")
    stream_ab.add_argument("--wav", type=Path, required=True, help="Reference mono 16-bit PCM WAV")
    stream_comparison = stream_ab.add_mutually_exclusive_group()
    stream_comparison.add_argument("--wide", action="store_true", help="Compare 8/16 KiB windows with 4 KiB SCSI commands in both modes")
    stream_comparison.add_argument("--early", action="store_true", help="Compare whole-window versus early 4 KiB delivery with the same SCSI commands")
    stream_comparison.add_argument("--cdb", action="store_true", help="Compare BPSRE and PC-issued read CDBs with the same SCSI sizes")
    speed = modes.add_parser("bulk-speed", help="Time a Bulk WAV upload and verify a timed Bulk download")
    speed.add_argument("--wav", type=Path, default=Path(__file__).resolve().parents[1] / "tests" / "sine_mono_22050.wav",
                       help="Mono 16-bit PCM WAV (default: bundled sine_mono_22050.wav)")
    speed.add_argument("--sample", default="BULK SPEED", help="Unused RAM Sample name (default: BULK SPEED)")
    speed_transport = speed.add_mutually_exclusive_group()
    speed_transport.add_argument("--queued", action="store_true", help="Pipeline two hex upload blocks per reply")
    speed_transport.add_argument("--binary", action="store_true", help="Pipeline binary upload and use binary download")
    speed_transport.add_argument("--binary-8k", action="store_true", help="Binary transfer with up to 8 KiB per download request")
    speed_transport.add_argument("--stream", action="store_true", help="Binary transfer with pipelined download")
    xset = modes.add_parser("xset-suite", help="Probe sample settings and firmware loop bounds via XSET")
    xset.add_argument("--sample", required=True, help="Exact disposable unpaired sample name with all loops off")
    samples = modes.add_parser("sample", help="Trim, set Loop 1, clear it, restore bounds and compare PCM")
    samples.add_argument("--sample", required=True, help="Exact name of a disposable sample confirmed mono and unpaired")
    samples.add_argument("--reference-wav", type=Path, help="Optional original mono 16-bit PCM WAV")
    all_tests = modes.add_parser("suite", help="Preflight or run the sample and settings suite in one connection")
    all_tests.add_argument("--sample", required=True, help="Exact name of a disposable unpaired mono sample")
    all_tests.add_argument("--reference-wav", type=Path, help="Optional original mono 16-bit PCM WAV")
    all_tests.add_argument("--phase", choices=("all", "sample", "settings"), default="all")
    all_tests.add_argument("--multi-part", type=int, choices=range(1, 17), help="Also round-trip pitch on this disposable Multi Part")
    all_tests.add_argument("--multi-routing", action="store_true", help="Also write and restore experimental Part individual output")
    all_tests.add_argument("--multi-fx", action="store_true", help="Also write and restore experimental Part FX bus and send (readback only)")
    all_tests.add_argument("--multi-program", help="Alternate resident Program for a MIDI assignment round-trip")
    multi_transport = all_tests.add_mutually_exclusive_group()
    multi_transport.add_argument("--multi-midi-id", type=int, help="Explicit macOS CoreMIDI destination for the assignment test")
    multi_transport.add_argument("--multi-via-scsi", action="store_true", help="Use BlueSCSI for MIDI Program Change")
    multi_assignment = modes.add_parser("multi-assignment", help="Round-trip a Multi Part Program over SCSI",
                                        description="Before applying, select Multi mode on the sampler's front panel.")
    multi_assignment.add_argument("part", nargs="?", type=int, choices=range(1, 17), help="Defaults to a restorable assigned Part")
    multi_assignment.add_argument("target_program", nargs="?", help="Defaults to provisioning a temporary Program")
    fixture = modes.add_parser("provision-suite", help="Bulk upload a WAV and create a fresh Program before running suite")
    fixture.add_argument("--wav", type=Path, required=True)
    fixture.add_argument("--channel", choices=("left", "right"))
    fixture.add_argument("--sample", default="ROUNDTRIP", help="New unique sample name (default ROUNDTRIP)")
    fixture.add_argument("--template", help="Read-only source; defaults to the first resident one-Keygroup Program")
    fixture.add_argument("--program", default=WORK_NAME, help="New, unused fixture Program name (default VST WORK)")
    fixture.add_argument("--keygroup", type=int, choices=range(99), metavar="0–98", default=0,
                         help="Create through this zero-based Keygroup index and test it")
    fixture.add_argument("--multi-part", type=int, choices=range(1, 17), help="Also round-trip pitch on this disposable Multi Part")
    fixture.add_argument("--multi-routing", action="store_true", help="Also write and restore the Part's individual output")
    fixture.add_argument("--multi-fx", action="store_true", help="Also write and restore the Part's FX bus and send")
    clear = modes.add_parser("clear-loop", help="Clear residual markers from an already inactive Loop 1")
    clear.add_argument("--sample", required=True, help="Exact name of a disposable sample confirmed mono and unpaired")
    clear.add_argument("--expected-pcm-sha256", help="Optional PCM hash recorded before a previous test")
    assign = modes.add_parser("assign-zone", aliases=["assign-zone2"], help="Assign a resident sample to an empty zone")
    assign.add_argument("--sample", required=True, help="Exact resident sample name")
    assign.add_argument("--zone", type=int, choices=range(1, 5), default=2)
    settings = modes.add_parser("settings", help="Change and restore a single Program or Keygroup parameter")
    settings.add_argument("field", choices={**FIELDS, **OBSERVATION_FIELDS})
    settings.add_argument("value", type=int)
    settings.add_argument("--retain", action="store_true", help="Keep the verified new value instead of restoring it")
    for subparser in (settings, assign, all_tests):
        subparser.add_argument("--program", default=WORK_NAME, help="Exact resident Program name (default VST WORK)")
        subparser.add_argument("--keygroup", type=int, default=0, metavar="INDEX", help="0-based Keygroup index (default 0)")
    for subparser in (samples, all_tests, fixture, clear, assign, settings, xset, multi_assignment, speed):
        subparser.add_argument("--apply", action="store_true", help="Permit writes to the disposable target")
    parser.set_defaults(apply=False, sample=None, program=None, reference_wav=None)
    settings.set_defaults(program=WORK_NAME)
    assign.set_defaults(program=WORK_NAME)
    all_tests.set_defaults(program=WORK_NAME)
    args = parser.parse_args()
    if args.report is None and args.mode != "multi-assignment":
        parser.error("--report is required for this mode")
    if args.mode in ("settings", "assign-zone", "assign-zone2", "suite") and not 0 <= args.keygroup <= 127:
        parser.error("--keygroup must be between 0 and 127")
    if args.mode == "suite" and args.phase == "sample" and (args.program != WORK_NAME or args.keygroup):
        parser.error("--program and --keygroup require the settings or all phase")
    if args.mode == "suite":
        if (args.multi_program is not None) != (args.multi_midi_id is not None or args.multi_via_scsi):
            parser.error("--multi-program requires --multi-via-scsi or --multi-midi-id, and vice versa")
        if args.multi_part is None and (args.multi_routing or args.multi_fx or args.multi_program is not None):
            parser.error("Multi routing and assignment tests require --multi-part")
        if args.multi_part is not None and args.phase == "sample":
            parser.error("--multi-part requires the settings or all phase")
    if args.mode == "provision-suite" and args.multi_part is None and (args.multi_routing or args.multi_fx):
        parser.error("Multi routing and FX tests require --multi-part")
    if args.mode == "settings" and args.keygroup and FIELDS.get(args.field, (None,))[0] == "PSET":
        parser.error("--keygroup is only for Keygroup fields")
    if args.mode == "settings" and args.retain and (not args.apply or args.field in OBSERVATION_FIELDS):
        parser.error("--retain requires --apply and a writable field")
    if args.mode == "suite" and args.phase == "settings" and args.reference_wav:
        parser.error("--reference-wav requires the sample or all phase")
    if args.mode == "clear-loop" and args.expected_pcm_sha256 is not None:
        args.expected_pcm_sha256 = args.expected_pcm_sha256.lower()
        if len(args.expected_pcm_sha256) != 64 or any(ch not in "0123456789abcdef" for ch in args.expected_pcm_sha256):
            parser.error("--expected-pcm-sha256 must contain exactly 64 hexadecimal digits")
    expected_pcm = None
    try:
        if args.mode == "provision-suite":
            expected_pcm = load_fixture(args.wav, args.channel)
        elif args.mode in ("bulk-speed", "bulk-stream-ab"):
            expected_pcm = load_fixture(args.wav, None)
        elif args.reference_wav and args.apply:
            with wave.open(str(args.reference_wav), "rb") as wav:
                if (wav.getnchannels(), wav.getsampwidth()) != (1, 2) or not 64 <= wav.getnframes() <= MAX_SAMPLE_FRAMES:
                    raise ValueError(f"Reference WAV must be 64–{MAX_SAMPLE_FRAMES} frames of mono 16-bit PCM")
                expected_pcm = wav.readframes(wav.getnframes())
        if args.report is None:
            args.report = Path(tempfile.mkdtemp(prefix="bluescsi-multi.", dir="/tmp")) / "report.jsonl"
            print(f"Report: {args.report}", file=sys.stderr)
        with args.report.open("x", encoding="utf-8") as report:
            def record(event, **values):
                line = json.dumps(dict(event=event, **values), ensure_ascii=False)
                report.write(line + "\n")
                report.flush()
                os.fsync(report.fileno())

            message = None
            if args.mode == "multi-assignment" or (args.mode == "suite" and args.multi_program is not None):
                message = ("Before applying, select Multi mode on the sampler's front panel. "
                           "Do not change the Part's Program manually. This tool cannot detect the panel mode.")
                print(message, file=sys.stderr, flush=True)
            try:
                with serial_port(args.port) as fd:
                    record("start", model=args.model, port=args.port, mode=args.mode, apply=args.apply,
                           **report_os_version(fd, args.os_version))
                    if message:
                        record("multi-mode-required", message=message)
                    if args.mode == "provision-suite":
                        record("fixture-wav", path=str(args.wav), channel=args.channel)
                    elif args.mode in ("bulk-speed", "bulk-stream-ab"):
                        record("fixture-wav", path=str(args.wav))
                    run(fd, args, record, expected_pcm)
            except (OSError, ValueError, termios.error, subprocess.TimeoutExpired, KeyboardInterrupt) as error:
                record("error", message=str(error) or "Interrupted; inspect sampler before retrying")
                raise
        result = (f"Zone {args.zone} assignment verified" if args.mode in ("assign-zone", "assign-zone2") else
                  "Setting verified and retained" if args.mode == "settings" and args.retain else "Round-trip passed")
        print(f"{result if args.apply else 'Read-only inspection complete'}: {args.report}")
    except (OSError, ValueError, termios.error, wave.Error, EOFError, subprocess.TimeoutExpired, KeyboardInterrupt) as error:
        print(f"{error or 'Interrupted; inspect sampler before retrying'}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())