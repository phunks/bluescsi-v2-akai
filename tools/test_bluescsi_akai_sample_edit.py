import argparse
import unittest
from unittest.mock import patch

import bluescsi_akai_sample_edit as se
from test_bluescsi_akai_program import header
from test_bluescsi_akai_roundtrip import S3000XL_SAMPLE


def args(**changes):
    return argparse.Namespace(**{**dict.fromkeys(se.FIELDS), "sample": "ROUNDTRIP", "mode": None,
                                "loop": [], "loop_off": [], "apply": False, "verify_pcm": False, **changes})


class SampleEditTest(unittest.TestCase):
    def test_encodes_metadata_and_two_slots(self):
        before = S3000XL_SAMPLE
        target = se.target_header(before, args(bandwidth=0, root_key=64, tune_raw=-256, rate=32000,
            hold_loop_tune=-5, mode="loop", loop=[(1, 1200, 300, 32768, 217), (4, 3500, 900, 0, 9999)]))
        self.assertEqual(target[1:3], bytes((0, 64)))
        self.assertEqual(target[19:22], b"\x00\x00\xff")
        self.assertEqual(target[38:50].hex(), "b004000000802c010000d900")
        self.assertEqual(target[74:86].hex(), "ac0d00000000840300000f27")
        self.assertEqual(target[86:138], before[86:138])
        self.assertEqual(target[138:141], b"\x00\x7d\xfb")
        self.assertEqual(target[22:38], before[22:38])

    def test_rejects_out_of_range_fraction_and_duplicate_slot(self):
        with self.assertRaisesRegex(ValueError, "playback range"):
            se.target_header(S3000XL_SAMPLE, args(loop=[(1, 800, 800, 1, 217)]))
        with self.assertRaisesRegex(ValueError, "at most once"):
            se.target_header(S3000XL_SAMPLE, args(loop=[(1, 800, 300, 0, 217)], loop_off=[1]))
        with self.assertRaisesRegex(ValueError, "active loop"):
            se.target_header(S3000XL_SAMPLE, args(mode="loop"))

    def test_preview_apply_and_pcm_comparison(self):
        before = S3000XL_SAMPLE
        name = "ROUNDTRIP"
        edit = args(root_key=64, mode="loop", loop=[(1, 1200, 300, 32768, 217)])
        target = se.target_header(before, edit)
        actual = target[:16] + b"\x01" + target[17:]
        info = {"frames": 22628}
        snapshot = ([name], 4, before, info)
        with patch.object(se, "query"), patch.object(se, "write_line"), \
                patch.object(se, "read_line", return_value=b"AKAI-SAMPLE-EDIT-1"), \
                patch.object(se, "sample_snapshot", side_effect=[snapshot, snapshot, ([name], 4, actual, info)]), \
                patch.object(se, "pcm", return_value=b"\x01\x80") as pcm, \
                patch.object(se, "exchange", return_value=header(11, b"\x04\x00", actual)) as exchange:
            self.assertFalse(se.edit_sample(0, edit)["applied"])
            exchange.assert_not_called()
            edit.apply = edit.verify_pcm = True
            result = se.edit_sample(0, edit)
            self.assertTrue(result["applied"] and result["pcm_verified"])
            self.assertEqual(result["readback_hex"], actual.hex())
            exchange.assert_called_once_with(0, b"XSET " + (bytes((4,)) + before + target).hex().encode())
            self.assertEqual(pcm.call_count, 2)

    def test_rename_dry_run_then_resolves_reordered_sample_and_compares_pcm(self):
        before = S3000XL_SAMPLE[:3] + se.encode_name("ROUNDTRIP") + S3000XL_SAMPLE[15:]
        target = before[:3] + se.encode_name("NEW NAME") + before[15:]
        info = {"frames": 3003}
        old = (["OTHER", "ROUNDTRIP"], 1, before, info)
        new = (["NEW NAME", "OTHER"], 0, target, info)
        with patch.object(se, "query"), patch.object(se, "require_cap"), \
                patch.object(se, "sample_snapshot", side_effect=[old, old, new]), \
                patch.object(se, "pcm", return_value=b"\x01\x80" * 3003) as pcm, \
                patch.object(se, "exchange", return_value=bytes.fromhex("f04700164800f7")) as exchange:
            self.assertFalse(se.rename_sample(0, args(rename_to="NEW NAME"))["applied"])
            exchange.assert_not_called()
            result = se.rename_sample(0, args(rename_to="NEW NAME", apply=True, verify_pcm=True))
        self.assertEqual(result["new_index"], 0)
        self.assertTrue(result["pcm_verified"])
        self.assertEqual([call.args for call in pcm.call_args_list], [(0, 1, 3003), (0, 0, 3003)])
        exchange.assert_called_once_with(0, b"SREN " + (b"\x01" + before + se.encode_name("NEW NAME")).hex().encode())

    def test_rename_refuses_collision_and_never_retries_changed_list(self):
        before = S3000XL_SAMPLE[:3] + se.encode_name("ROUNDTRIP") + S3000XL_SAMPLE[15:]
        target = before[:3] + se.encode_name("NEW NAME") + before[15:]
        with patch.object(se, "query"), patch.object(se, "require_cap"), \
                patch.object(se, "sample_snapshot", side_effect=[
                    (["ROUNDTRIP", "NEW NAME"], 0, before, {}),
                    (["ROUNDTRIP", "OTHER"], 0, before, {}),
                    (["NEW NAME", "WRONG"], 0, target, {})]), \
                patch.object(se, "exchange", return_value=bytes.fromhex("f04700164800f7")) as exchange:
            with self.assertRaisesRegex(ValueError, "already exists"):
                se.rename_sample(0, args(rename_to="NEW NAME", apply=True))
            exchange.assert_not_called()
            with self.assertRaisesRegex(ValueError, "no retry or rollback"):
                se.rename_sample(0, args(rename_to="NEW NAME", apply=True))
            self.assertEqual(exchange.call_count, 1)