from argparse import Namespace
from contextlib import nullcontext, redirect_stderr, redirect_stdout
from io import StringIO
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch

import bluescsi_akai_hardware_suite as hardware
from bluescsi_akai_info import describe_global


class HardwareSuiteTest(unittest.TestCase):
    def test_failed_stage_prevents_further_writes(self):
        stages = [("first", Mock(), None), ("fails", Mock(side_effect=ValueError("not verified")), None),
                  ("later", Mock(), None)]
        record = Mock()
        with redirect_stdout(StringIO()):
            self.assertFalse(hardware.run_stages(stages, record, apply=True))
        stages[0][1].assert_called_once_with()
        stages[2][1].assert_not_called()
        self.assertEqual(record.call_args.kwargs["stages"], {"first": "pass", "fails": "fail", "later": "not-run"})

    @patch.object(hardware.roundtrip, "query")
    def test_same_stages_and_disposable_fixtures_on_all_models(self, ping):
        def build(model):
            args = Namespace(model=model, prefix="BS RT", apply=False, template=None,
                             multi_part=None, multi_routing=False, multi_fx=False)
            return hardware.hardware_stages(42, args, Path("/tmp"), Mock())

        cd = build("CD3000XL")
        self.assertEqual(len(cd), 7)
        for model in ("CD3000XL", "S2000", "S3000XL", "S3200XL"):
            stages = build(model)
            self.assertEqual([s[0] for s in stages], [s[0] for s in cd])
            with patch.object(hardware.roundtrip, "provision_multi_assignment") as assign:
                next(action for name, action, _ in stages if name == "multi-assignment")()
            self.assertEqual(assign.call_args.args[2], None)
            self.assertEqual(assign.call_args.kwargs, {"apply": False, "allow_empty": True})
            with patch.object(hardware.roundtrip, "run") as provision:
                next(action for name, action, _ in stages if name == "provision-suite")()
            fd, args, _, fixture = provision.call_args.args
            self.assertEqual((fd, args.model, args.sample, args.keygroup, args.multi_part),
                             (42, model, "BS RT MONO", 1, 1))
            self.assertFalse(args.apply)
            self.assertEqual(len(fixture[1]), 6006)

        with patch.object(hardware, "require_cap"), patch.object(hardware.roundtrip, "write_line"), \
                patch.object(hardware.roundtrip, "read_line", return_value=b"AKAI-SPTR-2"), \
                patch.object(hardware, "upload_stereo", return_value={}) as upload:
            next(action for name, action, _ in cd if name == "stereo-upload")()
        _, names, rate, channels = upload.call_args.args
        self.assertEqual([name for name, _ in names], ["BS RT ST-L", "BS RT ST-R"])
        self.assertEqual(rate, 44100)
        self.assertEqual([len(channel) // 2 for channel in channels], [4097, 4097])

    def test_preflight_does_not_run_fixture_dependent_steps(self):
        preview, write = Mock(), Mock()
        record = Mock()
        with redirect_stdout(StringIO()):
            self.assertTrue(hardware.run_stages((("preview", preview, None), ("fixture", write, "needs RAM")),
                                                record, apply=False))
        preview.assert_called_once_with()
        write.assert_not_called()
        self.assertEqual(record.call_args.kwargs["stages"], {"preview": "preflight-ok", "fixture": "not-run"})

    def test_no_restorable_part_continues_but_reports_incomplete(self):
        assign = Mock(side_effect=hardware.roundtrip.NoRestorablePart("No restorable Part"))
        later = Mock()
        record = Mock()
        with redirect_stdout(StringIO()):
            self.assertFalse(hardware.run_stages((("assign", assign, None), ("later", later, None)),
                                                 record, apply=True))
        later.assert_called_once_with()
        record.assert_any_call("stage-result", stage="assign", status="not-run", detail="No restorable Part")
        self.assertEqual(record.call_args.kwargs["stages"], {"assign": "not-run", "later": "pass"})
        self.assertFalse(record.call_args.kwargs["complete"])

    def test_cli_reports_model_and_returns_failure_without_running_later_stages(self):
        later = Mock()
        stages = (("assign", Mock(side_effect=ValueError("not restorable")), None), ("later", later, None))
        with tempfile.TemporaryDirectory() as directory, redirect_stdout(StringIO()), redirect_stderr(StringIO()), \
                patch.object(hardware.tempfile, "mkdtemp", return_value=directory), \
                patch("sys.stdin.isatty", return_value=True), patch("builtins.input", return_value="MULTI"), \
                patch.object(hardware, "serial_port", return_value=nullcontext(42)) as port, \
                patch.object(hardware, "hardware_stages", return_value=stages) as build:
            self.assertEqual(hardware.main(["/dev/mock", "--model", "S2000", "--os-version", "1.02", "--apply"]), 1)
            events = [json.loads(line) for line in (Path(directory) / "report.jsonl").read_text().splitlines()]
        port.assert_called_once_with("/dev/mock")
        self.assertTrue(build.call_args.args[1].apply)
        later.assert_not_called()
        self.assertEqual((events[0]["model"], events[0]["os_version"]), ("S2000", "1.02"))
        self.assertEqual(events[1], {"event": "multi-mode-confirmed", "source": "operator"})
        self.assertEqual(events[-1]["stages"], {"assign": "fail", "later": "not-run"})

    def test_apply_cancels_without_opening_port_if_multi_not_confirmed(self):
        args = ["/dev/mock", "--model", "CD3000XL", "--os-version", "1.52", "--apply"]
        for tty, response in ((False, "MULTI"), (True, ""), (True, "single"), (True, KeyboardInterrupt()), (True, EOFError())):
            with self.subTest(tty=tty, response=response), redirect_stderr(StringIO()), \
                    patch("sys.stdin.isatty", return_value=tty), patch("builtins.input") as read, \
                    patch.object(hardware, "serial_port") as port:
                if isinstance(response, BaseException):
                    read.side_effect = response
                else:
                    read.return_value = response
                self.assertEqual(hardware.main(args), 1)
                port.assert_not_called()
                self.assertEqual(read.call_count, int(tty))

    def test_preflight_opens_port_without_confirmation(self):
        with tempfile.TemporaryDirectory() as directory, redirect_stdout(StringIO()), \
                patch.object(hardware.tempfile, "mkdtemp", return_value=directory), \
                patch.object(hardware, "confirm_multi_mode") as confirm, \
                patch.object(hardware, "serial_port", return_value=nullcontext(42)) as port, \
                patch.object(hardware, "hardware_stages", return_value=()), \
                patch("bluescsi_akai_info.read_info", side_effect=ValueError("STAT unavailable")) as info:
            self.assertEqual(hardware.main(["/dev/mock", "--model", "S3200XL"]), 0)
            start = json.loads((Path(directory) / "report.jsonl").read_text().splitlines()[0])
        info.assert_called_once_with(42)
        self.assertEqual(start["model"], "S3200XL")
        self.assertIsNone(start["os_version"])
        self.assertEqual(start["os_version_error"], "STAT unavailable")
        port.assert_called_once_with("/dev/mock")
        confirm.assert_not_called()

    def test_s3200xl_verifies_multi_before_opening_the_write_session(self):
        for os_version, probe_error, supported in (("1.50", None, True), ("2.00", None, True),
                                                   ("1.52", None, False), ("2.00", ValueError("bad state"), True)):
            with self.subTest(os_version=os_version, probe_error=probe_error), tempfile.TemporaryDirectory() as directory, \
                    redirect_stdout(StringIO()), redirect_stderr(StringIO()), \
                    patch.object(hardware.tempfile, "mkdtemp", return_value=directory), \
                    patch.object(hardware, "confirm_multi_mode") as confirm, patch.object(hardware.time, "sleep"), \
                    patch.object(hardware, "serial_port", side_effect=[nullcontext(42), nullcontext(43)]) as port, \
                    patch.object(hardware, "report_os_version", return_value={"os_version": os_version,
                                                                             "os_version_source": "STAT"}), \
                    patch.object(hardware, "hybrid_probe", return_value={"switched": True}, side_effect=probe_error) as probe, \
                    patch.object(hardware, "hardware_stages", return_value=()) as build:
                success = supported and probe_error is None
                self.assertEqual(hardware.main(["/dev/mock", "--model", "S3200XL", "--apply"]), 0 if success else 1)
                confirm.assert_not_called()
                self.assertEqual(port.call_count, 2 if success else 1)
                if supported:
                    probe.assert_called_once_with(42, "multi", ensure=True)
                else:
                    probe.assert_not_called()
                if success:
                    self.assertEqual(build.call_args.args[0], 43)
                else:
                    build.assert_not_called()

    @patch.object(hardware, "require_cap")
    @patch.object(hardware.global_settings, "run")
    @patch.object(hardware.global_settings, "write_block")
    def test_global_selects_changed_values_and_backs_up_before_writing(self, write, run, cap):
        before = bytes((0, 0, 1, 0, 0, 0, 50, 9)) + bytes(40)
        run.return_value = describe_global(before)
        target = hardware.global_settings.proposed_block(before, 2, 1, 1)
        with tempfile.TemporaryDirectory() as directory:
            backup = Path(directory) / "backup.json"
            hardware.global_roundtrip(42, backup, Mock(), apply=False)
            self.assertFalse(backup.exists())
            write.assert_not_called()

            def verify_backup(fd, original, changed):
                self.assertEqual((fd, original, changed), (42, before, target))
                self.assertEqual(hardware.global_settings.load_backup(backup), (before, target))

            write.side_effect = verify_backup
            hardware.global_roundtrip(42, backup, Mock(), apply=True)
            run.assert_any_call(42, "restore", backup=backup, apply=True)
            write.assert_called_once_with(42, before, target)
