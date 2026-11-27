import unittest
from unittest.mock import patch

import bluescsi_akai_multi as multi
from test_bluescsi_akai_program import sysex


def frame(target, raw):
    selector = bytes((0, 0, 0) if target == multi.HEADER else (target, 0, 1))
    return sysex(0x42, selector + bytes((0, 0, len(raw) & 127, len(raw) >> 7))
                 + bytes(n for value in raw for n in (value & 15, value >> 4)))


class MultiTest(unittest.TestCase):
    def test_fx_preview_and_single_byte_write_for_each_slot(self):
        before = bytes([7] * 32)
        for slot, raw in enumerate((0, 1, 203, 204), 1):
            with self.subTest(slot=slot):
                offset = 0x0f + slot
                changed = bytearray(before)
                changed[offset] = raw
                frames = [frame(multi.HEADER, before)] * 2 + [frame(multi.HEADER, changed)]
                with patch.object(multi, "query"), patch.object(multi, "require_cap") as cap, \
                        patch.object(multi, "exchange", side_effect=frames) as exchange:
                    preview = multi.set_field(0, multi.HEADER, f"fx{slot}", str(raw))
                    self.assertEqual(preview["target"]["fx_indices_raw"][slot - 1], raw)
                    self.assertFalse(preview["applied"])
                    cap.assert_called_once_with(0, b"MULTICAPS", b"AKAI-MULTI-READ-1")
                    exchange.assert_called_once_with(0, b"MDAT ff")
                    result = multi.set_field(0, multi.HEADER, f"fx{slot}", str(raw), apply=True)
                    cap.assert_called_with(0, b"MFXCAPS", b"AKAI-MULTI-FX-1")
                    self.assertTrue(result["applied"])
                    self.assertEqual(result["actual"]["raw_hex"], changed.hex())
                    self.assertEqual(exchange.call_args.args[1], b"MSET " + (bytes((255, offset)) + before + bytes((raw,))).hex().encode())

    def test_fx_rejects_invalid_values_and_missing_capability_before_write(self):
        with patch.object(multi, "query") as query, patch.object(multi, "exchange") as exchange, \
                patch.object(multi, "require_cap", side_effect=[None, ValueError("firmware upgrade required")]):
            for text in ("-1", "205", "255"):
                with self.assertRaisesRegex(ValueError, "0–204"):
                    multi.set_field(0, multi.HEADER, "fx1", text, apply=True)
            query.assert_not_called()
            with self.assertRaisesRegex(ValueError, "firmware upgrade required"):
                multi.set_field(0, multi.HEADER, "fx1", "204", apply=True)
        exchange.assert_not_called()

    def test_fx_refuses_collateral_readback_and_does_not_retry(self):
        before = bytes(32)
        changed = bytearray(before)
        changed[0x13], changed[0x14] = 204, 1
        with patch.object(multi, "query"), patch.object(multi, "require_cap"), \
                patch.object(multi, "exchange", side_effect=[frame(multi.HEADER, before), frame(multi.HEADER, changed)]) as exchange:
            with self.assertRaisesRegex(ValueError, "Read the Multi again before retrying"):
                multi.set_field(0, multi.HEADER, "fx4", "204", apply=True)
        self.assertEqual(exchange.call_count, 2)

    def test_read_all_uses_header_then_exactly_sixteen_parts(self):
        targets = [255, *range(16)]
        with patch.object(multi, "query"), patch.object(multi, "require_cap"), \
                patch.object(multi, "exchange", side_effect=[frame(t, bytes(32 if t == 255 else 192)) for t in targets]) as exchange:
            result = multi.read_multi(0)
        self.assertEqual([part["part"] for part in result["parts"]], list(range(1, 17)))
        self.assertEqual([call.args[1] for call in exchange.call_args_list], [f"MDAT {t:02x}".encode() for t in targets])
        with self.assertRaisesRegex(ValueError, "selector"):
            multi.decode(frame(2, bytes(192)), 3)

    def test_preview_and_pan_write_accept_only_last_note_drift(self):
        before = bytes(192)
        changed = bytearray(before)
        changed[0x18], changed[0x6d] = 236, 64
        with patch.object(multi, "query"), patch.object(multi, "require_cap"), \
                patch.object(multi, "exchange", side_effect=[frame(1, before), frame(1, before), frame(1, changed)]) as exchange:
            self.assertFalse(multi.set_field(0, 1, "pan", "-20")["applied"])
            self.assertEqual(exchange.call_count, 1)
            self.assertEqual(multi.set_field(0, 1, "pan", "-20", apply=True)["actual"]["pan"], -20)
        self.assertEqual(exchange.call_args.args[1], b"MSET " + (b"\x01\x18" + before + b"\xec").hex().encode())

    def test_reject_inverted_note_range_without_sending_write(self):
        raw = bytearray(192)
        raw[0x13:0x15] = bytes((21, 60))
        with patch.object(multi, "query"), patch.object(multi, "require_cap"), \
                patch.object(multi, "exchange", return_value=frame(0, raw)) as exchange:
            with self.assertRaisesRegex(ValueError, "Low note"):
                multi.set_field(0, 0, "low-note", "61", apply=True)
        exchange.assert_called_once_with(0, b"MDAT 00")

    def test_pitch_writes_signed_values_using_extended_capability(self):
        before = bytes(192)
        for field, offset, text, raw, key in (("transpose", 0x4b, "-50", 206, "transpose"),
                                              ("tune-cents", 0x73, "+50", 50, "tune_cents")):
            with self.subTest(field=field):
                changed = bytearray(before)
                changed[offset] = raw
                with patch.object(multi, "query"), patch.object(multi, "require_cap") as cap, \
                        patch.object(multi, "exchange", side_effect=[frame(1, before), frame(1, changed)]) as exchange:
                    result = multi.set_field(0, 1, field, text, apply=True)
                self.assertEqual(result["actual"][key], int(text))
                cap.assert_called_with(0, b"MPITCAPS", b"AKAI-MULTI-PITCH-1")
                self.assertEqual(exchange.call_args.args[1], b"MSET " + (bytes((1, offset)) + before + bytes((raw,))).hex().encode())

    def test_pitch_rejects_out_of_range_and_old_firmware_before_writes(self):
        with patch.object(multi, "query"), patch.object(multi, "exchange") as exchange, \
                patch.object(multi, "require_cap", side_effect=[None, ValueError("firmware upgrade required")]):
            with self.assertRaisesRegex(ValueError, "must be in"):
                multi.set_field(0, 1, "transpose", "-51", apply=True)
            with self.assertRaisesRegex(ValueError, "must be in"):
                multi.set_field(0, 1, "tune-cents", "51", apply=True)
            with self.assertRaisesRegex(ValueError, "upgrade required"):
                multi.set_field(0, 1, "transpose", "5", apply=True)
        exchange.assert_not_called()

    def test_routing_checks_separate_capability(self):
        before = bytes(192)
        after = bytearray(before)
        after[0x16] = 255
        with patch.object(multi, "query"), patch.object(multi, "require_cap") as cap, \
                patch.object(multi, "exchange", side_effect=[frame(0, before), frame(0, after)]) as exchange:
            self.assertEqual(multi.set_field(0, 0, "output-raw", "off", apply=True)["actual"]["output_raw"], 255)
        cap.assert_called_with(0, b"MROUTCAPS", b"AKAI-MULTI-ROUTING-1")
        self.assertEqual(exchange.call_args.args[1], b"MSET " + (b"\0\x16" + before + b"\xff").hex().encode())

    def test_assign_program_uses_program_number_not_list_index(self):
        parts = [bytearray(192) for _ in range(16)]
        for i, part in enumerate(parts):
            part[0x10] = i
            part[3:15] = multi.encode_name("OLD")
        changed = [part.copy() for part in parts]
        changed[1][3:15] = multi.encode_name("NEW")
        with patch.object(multi, "query"), patch.object(multi, "require_cap"), patch.object(multi.time, "sleep"), \
                patch.object(multi, "program_list", return_value=["OLD", "NEW"]), \
                patch.object(multi, "program_header", side_effect=[bytes(15) + bytes((4,)), bytes(15) + bytes((37,))]), \
                patch.object(multi, "read_block", side_effect=parts + changed), patch.object(multi, "midi") as midi:
            result = multi.assign_program(0, 1, "NEW", -12, apply=True)
        self.assertTrue(result["applied"])
        midi.assert_called_once_with("send", -12, 1, 37)

    def test_assign_program_refuses_conflicts_and_checks_readback(self):
        for case in ("duplicate", "shared", "omni", "unchanged"):
            with self.subTest(case=case):
                parts = [bytearray(192) for _ in range(16)]
                for i, part in enumerate(parts):
                    part[0x10] = i
                if case in ("shared", "omni"):
                    parts[0][0x10] = 1 if case == "shared" else 255
                numbers = [37 if case == "duplicate" else 4, 37]
                with patch.object(multi, "query"), patch.object(multi, "require_cap"), patch.object(multi.time, "sleep"), \
                        patch.object(multi, "program_list", return_value=["OLD", "NEW"]), \
                        patch.object(multi, "program_header", side_effect=[bytes(15) + bytes((n,)) for n in numbers]), \
                        patch.object(multi, "read_block", side_effect=parts * 2), patch.object(multi, "midi") as midi:
                    with self.assertRaisesRegex(ValueError, "unique" if case == "duplicate" else
                                                "unshared" if case != "unchanged" else "did not verify"):
                        multi.assign_program(0, 1, "NEW", 10, apply=True)
                self.assertEqual(midi.call_count, int(case == "unchanged"))

    def test_scsi_assignment_preview_success_and_failure_never_use_external_midi(self):
        for case in ("preview", "success", "failure", "renumbered"):
            with self.subTest(case=case):
                old, new = multi.encode_name("OLD"), multi.encode_name("NEW")
                parts = [bytearray(192) for _ in range(16)]
                for i, part in enumerate(parts):
                    part[0x10], part[3:15] = i, old
                changed = [part.copy() for part in parts]
                changed[1][3:15] = new
                numbers = [4, 37, 4, 38 if case == "renumbered" else 37]
                with patch.object(multi, "query"), patch.object(multi, "require_cap") as cap, \
                        patch.object(multi, "program_list", return_value=["OLD", "NEW"]), \
                        patch.object(multi, "program_header", side_effect=[bytes(15) + bytes((n,)) for n in numbers]), \
                        patch.object(multi, "read_block", side_effect=parts + changed), patch.object(multi, "midi") as midi, \
                        patch.object(multi, "write_line") as send, \
                        patch.object(multi, "read_line", return_value=b"ERR readback" if case == "failure" else b"OK"):
                    if case in ("failure", "renumbered"):
                        with self.assertRaisesRegex(ValueError, "Inspect the Multi" if case == "failure" else "changed"):
                            multi.assign_program(0, 1, "NEW", via_scsi=True, apply=True)
                    else:
                        result = multi.assign_program(0, 1, "NEW", via_scsi=True, apply=case == "success")
                        self.assertEqual(result["applied"], case == "success")
                        self.assertEqual(result["previous_program"], "OLD")
                midi.assert_not_called()
                if case != "preview":
                    cap.assert_called_with(0, b"MASGCAPS", b"AKAI-MULTI-ASSIGN-1")
                if case in ("success", "failure"):
                    send.assert_called_once_with(0, b"MASG " + (b"\x01\x01\x25" + old + new).hex().encode() + b"\n", 2)
                else:
                    send.assert_not_called()