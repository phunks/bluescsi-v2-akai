import asyncio
import argparse
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import AsyncMock, call, patch

from bluescsi_akai_panel_dump import compare, decode, load_snapshot, main, parse_range, snapshot


MODE = "byte[91]  0x05  f0470034485b0001000001000500f7\n"
PAGE = "word[15]  0x0905  f0470034480f00020000020005000900f7\n"


class PanelDumpTests(unittest.TestCase):
    def test_capture_uses_read_opcode_and_decodes_little_endian(self):
        akai = AsyncMock()
        akai.metadata.side_effect = [bytes.fromhex(line.split()[2]) for line in (MODE, PAGE)]
        result = asyncio.run(snapshot(akai, [(2, 15), (1, 91), (1, 91)]))
        self.assertEqual(result, MODE + PAGE)
        self.assertEqual(akai.metadata.await_args_list, [
            call(0x33, bytes.fromhex("5b000100000100")),
            call(0x33, bytes.fromhex("0f000200000200")),
        ])

    def test_invalid_reply_is_rejected(self):
        for malformed in ("", "f0470034485b0001000001001500f7", "f0470034485b000100000100050000f7",
                          "f0470034484b0001000001000500f7", "f0470034485b000100000100050000"):
            with self.subTest(reply=malformed), self.assertRaisesRegex(ValueError, "unexpected RMISCDATA"):
                decode((1, 91), bytes.fromhex(malformed))

    def test_detects_drift_without_hiding_changes(self):
        before = {(1, 91): "0x05", (2, 15): "0x0905"}
        control = {(1, 91): "0x04", (2, 15): "0x0905"}
        after = {(1, 91): "0x00", (2, 15): "0x0000"}
        result = compare(before, after, control)
        self.assertIn("No-operation changes: 1", result)
        self.assertIn("After operation: 2 changed / 2 read", result)
        self.assertIn("byte[91]: 0x04 -> 0x00 (also changed without operation)", result)
        self.assertIn("word[15]: 0x0905 -> 0x0000", result)
        with self.assertRaisesRegex(ValueError, "different entries"):
            compare(before, {}, control)

    def test_compare_cli_reads_legacy_format_and_checks_raw_reply(self):
        with TemporaryDirectory() as folder:
            before, after = (Path(folder) / name for name in ("before.txt", "after.txt"))
            before.write_text(MODE + PAGE)
            after.write_text(PAGE + MODE)
            with redirect_stdout(StringIO()) as output:
                self.assertEqual(main(["compare", str(before), str(after)]), 0)
            self.assertIn("0 changed / 2 read", output.getvalue())
            after.write_text(MODE.replace("0x05", "0x07"))
            with self.assertRaisesRegex(ValueError, "value does not match raw reply"):
                load_snapshot(after)

    def test_capture_cli_accepts_extras_and_does_not_overwrite(self):
        with TemporaryDirectory() as folder, patch("bluescsi_akai_panel_dump.capture", return_value=MODE) as read:
            path = Path(folder) / "dump.txt"
            args = ["capture", "test-port", str(path), "--entry", "2:0x10", "--range", "3:0x10-18"]
            with redirect_stdout(StringIO()):
                self.assertEqual(main(args), 0)
            read.assert_called_once_with("test-port", 6, False,
                                         ((1, 75), (1, 91), (2, 15), (3, 51), (2, 16), (3, 16), (3, 17), (3, 18)))
            with redirect_stderr(StringIO()):
                self.assertEqual(main(args), 1)
            self.assertEqual(read.call_count, 1)
            self.assertEqual(path.read_text(), MODE)

    def test_rejects_invalid_ranges(self):
        for text in ("1:5-4", "0:0-3", "3:0-128", "2:1", "1:-1-3", "1:0-2-3"):
            with self.subTest(text=text), self.assertRaises(argparse.ArgumentTypeError):
                parse_range(text)

    def test_reports_entry_on_transport_failure(self):
        akai = AsyncMock()
        akai.metadata.side_effect = OSError("disconnected")
        with self.assertRaisesRegex(ValueError, r"byte\[91\]: read failed: disconnected"):
            asyncio.run(snapshot(akai, [(1, 91), (2, 15)]))
        self.assertEqual(akai.metadata.await_count, 1)


if __name__ == "__main__":
    unittest.main()