import asyncio
from contextlib import asynccontextmanager, nullcontext, redirect_stderr, redirect_stdout
from io import StringIO
import unittest
from unittest.mock import AsyncMock, call, patch

from bluescsi_akai_list import encode_name
from bluescsi_akai_passthrough import septets, transfer_cdb
import bluescsi_akai_sample_play_probe as probe


def sample_header(name="SINE", start=5, end=19, frames=20):
    raw = bytearray(192)
    raw[0], raw[2], raw[15], raw[19] = 3, 60, 0x80, 3
    raw[3:15] = encode_name(name)
    raw[26:30] = frames.to_bytes(4, "little")
    raw[30:34] = start.to_bytes(4, "little")
    raw[34:38] = end.to_bytes(4, "little")
    raw[136:138] = b"\xff\xff"
    raw[138:140] = (22050).to_bytes(2, "little")
    return bytes(raw)


def header_reply(slot, data, septet=False):
    selector = septets(slot, 2) if septet else bytes((slot & 15, slot >> 4))
    return (bytes((0xf0, 0x47, 0, 0x0b, 0x48)) + selector
            + bytes(n for b in data for n in (b & 15, b >> 4)) + b"\xf7")


class FakeAkai:
    def __init__(self, pending=2, pcm=b"\x34\x12"):
        self.target = 6
        self.send = AsyncMock()
        self.command = AsyncMock(return_value=b"")
        self.pending = AsyncMock(return_value=pending)
        self.batch = AsyncMock(return_value=[pcm])
        self.modes = []

    @asynccontextmanager
    async def mode(self, bulk=False):
        self.modes.append(("enter", bulk))
        try:
            yield
        finally:
            self.modes.append(("leave", bulk))


class SamplePlayProbeTests(unittest.TestCase):
    def test_requires_explicit_sample_mode_confirmation_before_opening_port(self):
        with patch.object(probe, "serial_port") as serial, redirect_stderr(StringIO()) as errors:
            with self.assertRaises(SystemExit) as raised:
                probe.main(["unused", "--sample", "SINE"])
        self.assertEqual(raised.exception.code, 2)
        serial.assert_not_called()
        self.assertIn("--confirm-sample-mode", errors.getvalue())

    def test_rejects_out_of_range_midi_and_hold_arguments(self):
        for flag in (["--channel", "0"], ["--channel", "17"], ["--note", "128"], ["--velocity", "0"],
                     ["--hold-ms", "-1"], ["--hold-ms", "5001"]):
            with self.subTest(flag=flag), patch.object(probe, "serial_port") as serial, \
                    redirect_stderr(StringIO()):
                with self.assertRaises(SystemExit) as raised:
                    probe.main(["unused", "--sample", "SINE", "--confirm-sample-mode", *flag])
                self.assertEqual(raised.exception.code, 2)
                serial.assert_not_called()

    def test_audition_frame_matches_crate_playback_range_rules(self):
        raw = sample_header()
        self.assertEqual(probe.audition_frame(raw), 5)
        self.assertEqual(probe.audition_frame(sample_header(start=0, end=19)), 0)
        self.assertEqual(probe.audition_frame(sample_header(end=20)), 0)
        self.assertEqual(probe.audition_frame(sample_header(start=10, end=9)), 0)
        self.assertEqual(probe.audition_frame(raw[:38]), 5)
        self.assertEqual(probe.audition_frame(raw[:37]), 0)
        raw_end = bytearray(raw)
        raw_end[34:38] = b"\xff\xff\xff\xff"
        self.assertEqual(probe.audition_frame(bytes(raw_end)), 0)

    def test_header_equivalence_allows_only_cd3000xl_mono_flag_toggle(self):
        before = sample_header()
        toggled = bytearray(before)
        toggled[134] = 1
        self.assertTrue(probe.equivalent_after_select(before, bytes(toggled)))
        self.assertTrue(probe.equivalent_after_select(bytes(toggled), before))
        for mutate in (lambda h: h.__setitem__(135, 1), lambda h: h.__setitem__(134, 2),
                       lambda h: h.__setitem__(0, 0x83), lambda h: h.__setitem__(3, h[3] ^ 1)):
            changed = bytearray(toggled)
            mutate(changed)
            self.assertFalse(probe.equivalent_after_select(before, bytes(changed)))

    def test_enable_pcm_matches_crate_probe_order_and_buffered_fallback(self):
        for results, expected_calls, expected in (
                ([True], [call(full=True)], True),
                ([False, True], [call(full=True), call(extended=True)], True),
                ([False, False, True], [call(full=True), call(extended=True), call()], True),
                ([False, False, False], [call(full=True), call(extended=True), call()], False)):
            bridge = AsyncMock()
            bridge.probe_pcm_in.side_effect = results
            self.assertEqual(asyncio.run(probe.enable_pcm(bridge)), expected)
            self.assertEqual(bridge.probe_pcm_in.await_args_list, expected_calls)

    def test_select_verifies_identity_header_and_reads_one_frame_at_audition_offset(self):
        expected = sample_header()
        akai = AsyncMock()
        akai.names.return_value = ["OTHER", "SINE"]
        akai.metadata.return_value = header_reply(1, expected, septet=True)
        with patch.object(probe, "read_one_frame", new_callable=AsyncMock, return_value=b"\x34\x12") as read:
            offset, pcm = asyncio.run(probe.select_sample_for_play(akai, 1, "SINE", expected, True))
        self.assertEqual((offset, pcm), (5, 0x1234))
        akai.names.assert_awaited_once_with()
        akai.metadata.assert_awaited_once_with(0x0a, b"\x01\x00")
        read.assert_awaited_once_with(akai, 1, 5, True)

    def test_select_accepts_mono_flag_change_but_rejects_identity_or_header_changes(self):
        expected = sample_header()
        toggled = bytearray(expected)
        toggled[134] = 1
        akai = AsyncMock()
        akai.names.return_value = ["SINE"]
        akai.metadata.return_value = header_reply(0, bytes(toggled))
        with patch.object(probe, "read_one_frame", new_callable=AsyncMock, return_value=b"\0\0"):
            self.assertEqual(asyncio.run(probe.select_sample_for_play(akai, 0, "SINE", expected, False)), (5, 0))

        for names in (["OTHER"], ["SINE", "SINE"], ["SINE", "OTHER"]):
            with self.subTest(names=names), patch.object(probe, "read_one_frame") as read:
                akai = AsyncMock()
                akai.names.return_value = names
                with self.assertRaisesRegex(ValueError, "missing, moved, or ambiguous"):
                    asyncio.run(probe.select_sample_for_play(akai, 1, "SINE", expected, False))
                akai.metadata.assert_not_awaited()
                read.assert_not_called()

        changed = bytearray(expected)
        changed[3] ^= 1
        akai = AsyncMock()
        akai.names.return_value = ["SINE"]
        akai.metadata.return_value = header_reply(0, bytes(changed))
        with patch.object(probe, "read_one_frame") as read:
            with self.assertRaisesRegex(ValueError, "header changed"):
                asyncio.run(probe.select_sample_for_play(akai, 0, "SINE", expected, False))
            read.assert_not_called()

    def test_read_one_frame_uses_exact_scp1_request_and_one_frame_read(self):
        for pcm_in in (False, True):
            with self.subTest(pcm_in=pcm_in):
                akai = FakeAkai()
                result = asyncio.run(probe.read_one_frame(akai, 17, 0x1234, pcm_in))
                self.assertEqual(result, b"\x34\x12")
                self.assertEqual(akai.modes, [("enter", True), ("leave", True)])
                akai.send.assert_awaited_once_with(
                    bytes.fromhex("f047000c48") + septets(17, 2) + septets(0x1234, 4)
                    + septets(1, 4) + bytes.fromhex("0100f7"))
                akai.pending.assert_awaited_once_with(bulk=True)
                command, = akai.batch.await_args.args[0]
                self.assertEqual((command.target, command.cdb, command.data_in, command.pcm_in),
                                 (6, transfer_cdb(0x0e, 2, True), 2, pcm_in))

    def test_read_one_frame_rejects_wrong_advertised_size(self):
        akai = FakeAkai(pending=4)
        with self.assertRaisesRegex(ValueError, "advertised 4 PCM bytes, expected 2"):
            asyncio.run(probe.read_one_frame(akai, 0, 0, False))
        akai.batch.assert_not_awaited()
        self.assertEqual(akai.modes, [("enter", True), ("leave", True)])

    def test_play_midi_sends_note_on_hold_note_off_and_leaves_mode(self):
        akai = FakeAkai(pending=0)
        with patch.object(probe.asyncio, "sleep", new_callable=AsyncMock) as sleep:
            asyncio.run(probe.play_midi_note(akai, 2, 60, 100, 150))
        self.assertEqual(akai.command.await_args_list, [
            call(bytes((9, 0, 1, 0, 0, 0))), call(bytes.fromhex("090000000000"))])
        akai.pending.assert_awaited_once_with()
        self.assertEqual(akai.send.await_args_list, [
            call(bytes((0x91, 60, 100))), call(bytes((0x81, 60, 0)))])
        sleep.assert_awaited_once_with(0.15)

    def test_ctrl_c_during_hold_sends_note_off_and_leaves_mode(self):
        akai = FakeAkai(pending=0)
        with patch.object(probe.asyncio, "sleep", side_effect=KeyboardInterrupt):
            with self.assertRaises(KeyboardInterrupt):
                asyncio.run(probe.play_midi_note(akai, 1, 60, 127, 200))
        self.assertEqual(akai.send.await_args_list, [
            call(bytes((0x90, 60, 127))), call(bytes((0x80, 60, 0)))])
        self.assertEqual(akai.command.await_args_list, [
            call(bytes((9, 0, 1, 0, 0, 0))), call(bytes.fromhex("090000000000"))])

    def test_uncertain_note_on_send_still_sends_note_off_and_leaves_mode(self):
        akai = FakeAkai(pending=0)
        akai.send.side_effect = [OSError("SEND timed out"), None]
        with patch.object(probe.asyncio, "sleep", new_callable=AsyncMock) as sleep:
            with self.assertRaisesRegex(OSError, "SEND timed out"):
                asyncio.run(probe.play_midi_note(akai, 1, 60, 127, 200))
        sleep.assert_not_awaited()
        self.assertEqual(akai.send.await_args_list, [
            call(bytes((0x90, 60, 127))), call(bytes((0x80, 60, 0)))])
        self.assertEqual(akai.command.await_args_list, [
            call(bytes((9, 0, 1, 0, 0, 0))), call(bytes.fromhex("090000000000"))])

    def test_uncertain_note_off_send_is_not_retried_but_mode_is_left(self):
        akai = FakeAkai(pending=0)
        akai.send.side_effect = [None, OSError("Note Off timed out")]
        with patch.object(probe.asyncio, "sleep", new_callable=AsyncMock):
            with self.assertRaisesRegex(OSError, "Note Off timed out"):
                asyncio.run(probe.play_midi_note(akai, 1, 60, 127, 200))
        self.assertEqual(akai.send.await_count, 2)
        self.assertEqual(akai.command.await_args_list, [
            call(bytes((9, 0, 1, 0, 0, 0))), call(bytes.fromhex("090000000000"))])

    def test_nonempty_midi_queue_leaves_mode_without_sending(self):
        akai = FakeAkai(pending=3)
        with self.assertRaisesRegex(ValueError, "MIDI queue is not empty"):
            asyncio.run(probe.play_midi_note(akai, 1, 60, 127, 200))
        akai.send.assert_not_awaited()
        self.assertEqual(akai.command.await_args_list, [
            call(bytes((9, 0, 1, 0, 0, 0))), call(bytes.fromhex("090000000000"))])

    def test_probe_runs_bridge_pcm_selection_then_midi(self):
        akai, bridge = object(), AsyncMock()
        bridge.probe_pcm_in.side_effect = [False, True]
        expected = sample_header()
        with patch.object(probe, "select_sample_for_play", new_callable=AsyncMock,
                          return_value=(5, -2)) as select, \
                patch.object(probe, "play_midi_note", new_callable=AsyncMock) as midi:
            result = asyncio.run(probe.probe(akai, bridge, 1, "SINE", expected, 2, 60, 100, 150))
        self.assertEqual(result, {"slot": 1, "name": "SINE", "offset": 5, "pcm": -2, "pcm_in": True})
        bridge.probe.assert_awaited_once_with()
        self.assertEqual([c.kwargs for c in bridge.probe_pcm_in.await_args_list],
                         [{"full": True}, {"extended": True}])
        select.assert_awaited_once_with(akai, 1, "SINE", expected, True)
        midi.assert_awaited_once_with(akai, 2, 60, 100, 150)

    def test_main_preflight_switches_to_scp1_runs_probe_and_drops_dtr(self):
        expected = sample_header()

        async def fake_probe(*args, **kwargs):
            return {"slot": 0, "name": "SINE", "offset": 5, "pcm": 0x1234, "pcm_in": False}

        with patch.object(probe, "serial_port", return_value=nullcontext(12)), \
                patch.object(probe, "query") as query, \
                patch.object(probe, "sample_snapshot", return_value=(["SINE"], 0, expected, {"frames": 20})) as snap, \
                patch.object(probe, "write_line") as write, \
                patch.object(probe, "read_line", return_value=b"OK SCP1-1") as read, \
                patch.object(probe, "ScsiBridge") as bridge_type, \
                patch.object(probe, "Akai") as akai_type, \
                patch.object(probe, "probe", side_effect=fake_probe) as run_probe, \
                patch.object(probe.fcntl, "ioctl") as ioctl, \
                redirect_stdout(StringIO()) as output:
            self.assertEqual(probe.main(["test-port", "--sample", "SINE", "--channel", "2",
                                         "--note", "61", "--velocity", "99", "--hold-ms", "150",
                                         "--confirm-sample-mode"]), 0)
        query.assert_called_once_with(12, ping_only=True)
        snap.assert_called_once_with(12, "SINE")
        self.assertEqual(write.call_args_list, [call(12, b"SCP1BEGIN\n", 2)])
        read.assert_called_once_with(12, 2)
        bridge_type.assert_called_once_with(12)
        akai_type.assert_called_once_with(bridge_type.return_value, 6)
        run_args = run_probe.call_args.args
        self.assertEqual(run_args[0], akai_type.return_value)
        self.assertEqual(run_args[1], bridge_type.return_value)
        self.assertEqual(run_args[2:], (0, "SINE", expected, 2, 61, 99, 150))
        ioctl.assert_called_once()
        self.assertIn("Selected sample 0 SINE", output.getvalue())
        self.assertIn("hold 150 ms", output.getvalue())

    def test_main_rejects_scp1_switch_failure_and_drops_dtr(self):
        with patch.object(probe, "serial_port", return_value=nullcontext(12)), \
                patch.object(probe, "query"), \
                patch.object(probe, "sample_snapshot", return_value=(["SINE"], 0, sample_header(), {})), \
                patch.object(probe, "write_line"), \
                patch.object(probe, "read_line", return_value=b"ERR busy"), \
                patch.object(probe.fcntl, "ioctl") as ioctl, \
                redirect_stderr(StringIO()) as errors:
            self.assertEqual(probe.main(["test-port", "--sample", "SINE", "--confirm-sample-mode"]), 1)
        ioctl.assert_called_once()
        self.assertIn("SCP1 switch rejected", errors.getvalue())


if __name__ == "__main__":
    unittest.main()
