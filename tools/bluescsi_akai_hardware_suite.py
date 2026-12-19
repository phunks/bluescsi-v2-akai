#!/usr/bin/env python3
"""Run the same guarded RAM write tests on each AKAI sampler."""

import argparse
import json
import os
from pathlib import Path
import sys
import tempfile
import termios
import time
import wave

import bluescsi_akai_global as global_settings
from bluescsi_akai_info import report_os_version
from bluescsi_akai_list import encode_name, serial_port
from bluescsi_akai_program_ops import lifecycle, program_index, program_list, require_cap
import bluescsi_akai_roundtrip as roundtrip
from bluescsi_akai_sample_edit import rename_sample
from bluescsi_akai_stereo_pointers import operate as stereo_pointers
from bluescsi_akai_stereo_upload import load_stereo, stereo_names, upload_stereo
from bluescsi_akai_xl152_mode_probe import SETTLE_SECONDS, hybrid_probe


FIXTURES = Path(__file__).resolve().parents[1] / "tests"
S3200XL_AUTO_MULTI_VERSIONS = ("1.50", "2.00")
ERRORS = (OSError, ValueError, EOFError, termios.error, wave.Error, KeyboardInterrupt)
OUTSIDE_SCOPE = ("physical audio and MIDI input", "optional Program/Multi-header FX and individual outputs",
                 "Sample deletion, RAM exhaustion, and interrupted transfers", "standalone Keygroup deletion")


def global_roundtrip(fd, backup, record, *, apply):
    require_cap(fd, b"GSETCAPS", b"AKAI-GLOBAL-WRITE-1")
    before = global_settings.decode_block(global_settings.run(fd, "read")["misc_header_hex"])
    channel = 1 if before[:3] != bytes((0, 0, 1)) else 2
    semitones = 0 if before[7] != 9 else 1
    cents = 0 if before[6] != 50 else 1
    target = global_settings.proposed_block(before, channel, semitones, cents)
    global_settings.check_restorable(before, target)
    record("global-plan", before_hex=before.hex(), target_hex=target.hex(), backup=str(backup))
    if not apply:
        return
    # Use the same guarded write/backup format as the standalone Global CLI.
    global_settings.save_backup(backup, before, target)
    global_settings.write_block(fd, before, target)
    global_settings.run(fd, "restore", backup=backup, apply=True)
    if global_settings.decode_block(global_settings.run(fd, "read")["misc_header_hex"]) != before:
        raise ValueError("Global restore did not match the original block")
    record("global-restore-verified", backup=str(backup))


def hardware_stages(fd, args, directory, record):
    prefix = args.prefix
    sample, program = prefix + " MONO", prefix + " PROG"
    lifecycle_name, lifecycle_renamed = prefix + " LIFE", prefix + " DONE"
    base = prefix + " ST"
    names = stereo_names(FIXTURES / "TEST-L", base)
    left, right = (item[0] for item in names)
    temporary = prefix + " RN"
    fixture = roundtrip.load_fixture(FIXTURES / "sine_mono_22050.wav", None)
    stereo_rate, channels = load_stereo(FIXTURES / "TEST-L", FIXTURES / "TEST-R")
    # Keep both channels within the Sample Rename PCM verification limit, but exercise multiple blocks.
    channels = tuple(channel[:4097 * 2] for channel in channels)
    roundtrip.query(fd, ping_only=True)
    provision_args = argparse.Namespace(mode="provision-suite", model=args.model, apply=args.apply,
                                        sample=sample, program=program, template=args.template, keygroup=1,
                                        multi_part=args.multi_part or 1, multi_routing=args.multi_routing,
                                        multi_fx=args.multi_fx)

    def program_lifecycle():
        template = args.template
        if template is None:
            programs, headers = roundtrip.inventory(fd, limit=253)
            template = next((name for name in programs if len(headers[name][1]) == 1), None)
        if template is None:
            raise ValueError("Need a resident one-Keygroup Program as a read-only template")
        record("lifecycle-result", **lifecycle(fd, lifecycle_name, template, lifecycle_renamed, apply=args.apply))

    def stereo_upload():
        require_cap(fd, b"SRENCAPS", b"AKAI-SREN-1")
        roundtrip.write_line(fd, b"SPTRCAPS\n", 2)
        if roundtrip.read_line(fd, 3) not in (b"AKAI-SPTR-1", b"AKAI-SPTR-2"):
            raise ValueError("Stereo linking requires InitiatorAkaiStereoPointers=true")
        record("stereo-upload-result", **upload_stereo(fd, names, stereo_rate, channels,
                                                       apply=args.apply, verify_pcm=True))

    def sample_rename():
        for old, new in ((left, temporary), (temporary, left)):
            options = argparse.Namespace(sample=old, rename_to=new, apply=True, verify_pcm=True)
            record("sample-rename-result", **rename_sample(fd, options))

    def stereo_link():
        caps = {}
        for key in ("INFOCAPS", "READCAPS", "WRITECAPS", "KSETCAPS"):
            roundtrip.write_line(fd, key.encode() + b"\n", 2)
            caps[key] = roundtrip.read_line(fd, 3)
        # Keygroup 0 belongs to this run and is separate from the mono test at index 1.
        for zone, name in enumerate((left, right), 1):
            roundtrip.assign_zone2(fd, caps, name, record, zone, program_name=program, keygroup=0)
        index = program_index(program_list(fd), program)
        for clear in (False, True):
            record("stereo-link-result", **stereo_pointers(fd, left, right, index, 0, clear=clear, apply=True))

    return (
        ("multi-assignment", lambda: roundtrip.provision_multi_assignment(fd, record, args.multi_part,
                                                                          apply=args.apply, allow_empty=True), None),
        ("program-lifecycle", program_lifecycle, None),
        ("global-roundtrip", lambda: global_roundtrip(fd, directory / "global-backup.json", record,
                                                      apply=args.apply), None),
        ("provision-suite", lambda: roundtrip.run(fd, provision_args, record, fixture), None),
        ("stereo-upload", stereo_upload, None),
        ("sample-rename", sample_rename, "Requires the disposable stereo-upload Samples"),
        ("stereo-link", stereo_link, "Requires the uploaded Samples and new Program/Keygroup"),
    )


def run_stages(stages, record, *, apply):
    results = {}
    failed = False
    blocked = False
    for name, action, dependency in stages:
        if failed:
            status, detail = "not-run", "Stopped after an earlier failure; inspect sampler RAM"
        elif not apply and dependency:
            status, detail = "not-run", dependency
        else:
            record("stage-start", stage=name)
            try:
                action()
                status, detail = ("pass" if apply else "preflight-ok"), None
            except roundtrip.NoRestorablePart as exc:
                blocked = True
                status, detail = "not-run", str(exc)
            except ERRORS as exc:
                failed = True
                status, detail = "fail", str(exc) or "Interrupted; inspect sampler RAM"
        results[name] = status
        record("stage-result", stage=name, status=status, detail=detail)
        print(f"{name}: {status}" + (f" ({detail})" if detail else ""), flush=True)
    record("summary", stages=results, complete=apply and not (failed or blocked), outside_scope=OUTSIDE_SCOPE)
    return not (failed or blocked)


def confirm_multi_mode(model):
    if not sys.stdin.isatty():
        print("--apply requires an interactive terminal to confirm the sampler's Multi mode.", file=sys.stderr)
        return False
    print(f"On the {model} front panel, switch to MULTI mode (not SINGLE/PROGRAM mode).\n"
          "Back up RAM and use disposable test data. Do not change the Part's Program manually.\n"
          "Type MULTI to confirm and begin the write tests (Enter alone cancels): ", file=sys.stderr, end="", flush=True)
    try:
        return input().strip().upper() == "MULTI"
    except (EOFError, KeyboardInterrupt):
        return False


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="BlueSCSI USB CDC serial port")
    parser.add_argument("--model", choices=roundtrip.MODELS, required=True)
    parser.add_argument("--os-version", help="Override the OS version recorded from STAT")
    parser.add_argument("--multi-part", type=int, choices=range(1, 17),
                        help="Disposable Part for both tests (default: auto-select for assignment, Part 1 for pitch)")
    parser.add_argument("--template", help="Resident one-Keygroup Program to use as a read-only template")
    parser.add_argument("--prefix", default="BS RT", help="Akai name prefix, at most 7 characters")
    parser.add_argument("--multi-routing", action="store_true", help="Also test Part individual output readback")
    parser.add_argument("--multi-fx", action="store_true", help="Also test Part FX bus/send readback")
    parser.add_argument("--manual-multi", action="store_true", help="Use the front panel and confirm Multi interactively")
    parser.add_argument("--apply", action="store_true",
                        help="Permit RAM writes and automatic Multi on S3200XL OS 1.50 or 2.00")
    args = parser.parse_args(argv)
    try:
        encode_name(args.prefix)
        if len(args.prefix) > 7:
            raise ValueError("--prefix must have at most 7 characters")
        if args.template is not None:
            encode_name(args.template)
    except ValueError as exc:
        parser.error(str(exc))

    auto_multi = args.apply and args.model == "S3200XL" and not args.manual_multi
    if args.apply and not auto_multi and not confirm_multi_mode(args.model):
        print("Cancelled before connecting to the sampler; nothing written.", file=sys.stderr)
        return 1
    try:
        directory = Path(tempfile.mkdtemp(prefix=f"akai-hardware-{args.model}-"))
        path = directory / "report.jsonl"
        print(f"Report: {path}", flush=True)
        with path.open("x", encoding="utf-8") as report:
            def record(event, **values):
                report.write(json.dumps(dict(event=event, **values), ensure_ascii=False) + "\n")
                report.flush()
                os.fsync(report.fileno())

            try:
                if auto_multi:
                    with serial_port(args.port) as fd:
                        status = report_os_version(fd)
                        record("start", **{**vars(args), **status})
                        if (status["os_version"] not in S3200XL_AUTO_MULTI_VERSIONS
                                or status["os_version_source"] != "STAT"):
                            raise ValueError("Automatic Multi requires S3200XL OS 1.50 or 2.00 from STAT; use --manual-multi")
                        state = hybrid_probe(fd, "multi", ensure=True)
                    # Drop DTR and close before opening a fresh AKAI text session.
                    time.sleep(SETTLE_SECONDS)
                    record("multi-mode-confirmed", source="panel-readback", **state)
                with serial_port(args.port) as fd:
                    if not auto_multi:
                        record("start", **{**vars(args), **report_os_version(fd, args.os_version)})
                        if args.apply:
                            record("multi-mode-confirmed", source="operator")
                    stages = hardware_stages(fd, args, directory, record)
                    passed = run_stages(stages, record, apply=args.apply)
            except ERRORS as exc:
                record("error", message=str(exc) or "Interrupted; inspect sampler RAM")
                raise
    except ERRORS as exc:
        print(str(exc) or "Interrupted; inspect sampler RAM", file=sys.stderr)
        return 1
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
