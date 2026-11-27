import tempfile
from pathlib import Path
import unittest
from unittest.mock import patch

from bluescsi_akai_global import load_backup, proposed_block, run, save_backup, write_block
from bluescsi_akai_info import describe_global
from test_bluescsi_akai_program import header


class GlobalTest(unittest.TestCase):
    before = bytes((5, 0, 1, 211, 0, 0, 50, 9, 12)) + bytes(range(39))

    def test_field_encoding_preserves_other_bytes(self):
        for channel, raw in ((1, (0, 0, 1)), (16, (15, 0, 1)), ("off", (5, 0, 0)), ("omni", (5, 1, 1))):
            with self.subTest(channel=channel):
                block = proposed_block(self.before, channel, -50, 50)
                self.assertEqual(block[:3], bytes(raw))
                self.assertEqual(block[6:8], bytes((100, 215)))
                self.assertEqual(block[3:6] + block[8:], self.before[3:6] + self.before[8:])

    @patch("bluescsi_akai_global.write_block")
    @patch("bluescsi_akai_global.require_cap")
    @patch("bluescsi_akai_global.read_global")
    def test_preview_apply_restore_and_exclusive_backup(self, read, cap, write):
        with tempfile.TemporaryDirectory() as directory:
            backup = Path(directory) / "before.json"
            read.return_value = describe_global(self.before)
            target = proposed_block(self.before, cents=-50)
            preview = run(42, "set", cents=-50, backup=backup)
            self.assertEqual(preview["target"]["master_tune_cents"], -50)
            self.assertEqual(preview["changed_offsets"], [6])
            self.assertFalse(backup.exists())
            cap.assert_not_called()
            write.assert_not_called()

            def check_backup(fd, before, after):
                self.assertEqual((fd, before, after), (42, self.before, target))
                self.assertEqual(load_backup(backup), (before, after))
                return describe_global(after)

            write.side_effect = check_backup
            self.assertTrue(run(42, "set", cents=-50, backup=backup, apply=True)["applied"])
            cap.assert_called_once_with(42, b"GSETCAPS", b"AKAI-GLOBAL-WRITE-1")
            with self.assertRaises(FileExistsError):
                run(42, "set", cents=-50, backup=backup, apply=True)
            write.assert_called_once()
            read.return_value = describe_global(proposed_block(target, cents=1))
            with self.assertRaisesRegex(ValueError, "neither backup state"):
                run(42, "restore", backup=backup, apply=True)
            read.return_value = describe_global(target)
            write.side_effect = None
            self.assertFalse(run(42, "restore", backup=backup)["applied"])
            write.assert_called_once()
            self.assertTrue(run(42, "restore", backup=backup, apply=True)["applied"])
            write.assert_called_with(42, target, self.before)
            read.return_value = describe_global(self.before)
            self.assertFalse(run(42, "restore", backup=backup, apply=True)["applied"])
            self.assertEqual(write.call_count, 2)

    def test_rejects_backup_with_protected_change(self):
        with tempfile.TemporaryDirectory() as directory:
            backup = Path(directory) / "before.json"
            save_backup(backup, self.before, self.before[:-1] + b"\xff")
            with self.assertRaisesRegex(ValueError, "protected"):
                load_backup(backup)

    @patch("bluescsi_akai_global.write_block")
    @patch("bluescsi_akai_global.require_cap")
    @patch("bluescsi_akai_global.read_global")
    def test_nonrestorable_baseline_is_not_written(self, read, cap, write):
        before = self.before[:6] + b"\xff" + self.before[7:]
        read.return_value = describe_global(before)
        with tempfile.TemporaryDirectory() as directory:
            backup = Path(directory) / "before.json"
            with self.assertRaisesRegex(ValueError, "cannot be restored"):
                run(42, "set", cents=0, backup=backup, apply=True)
            self.assertFalse(backup.exists())
            write.assert_not_called()

    @patch("bluescsi_akai_global.exchange")
    def test_wire_encoding_and_no_retry_after_uncertain_write(self, exchange):
        target = proposed_block(self.before, "omni")
        command = b"GSET " + (self.before + target).hex().encode("ascii")
        exchange.return_value = header(0x11, b"", target)
        self.assertEqual(write_block(42, self.before, target), describe_global(target))
        exchange.assert_called_once_with(42, command)
        for frame in (header(0x11, b"", self.before), b"bad frame"):
            exchange.reset_mock()
            exchange.return_value = frame
            with self.assertRaisesRegex(ValueError, "do not resend blindly"):
                write_block(42, self.before, target)
            exchange.assert_called_once_with(42, command)


if __name__ == "__main__":
    unittest.main()