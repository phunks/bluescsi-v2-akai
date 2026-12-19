import argparse
import hashlib
from io import StringIO
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch
import wave

import bluescsi_akai_roundtrip as rt
import bluescsi_akai_bulk as bulk
from bluescsi_akai_list import ALPHABET


# Captured from the S3000XL OS 1.52 ROUNDTRIP sample, SDAT index 4.
S3000XL_SAMPLE = bytes.fromhex(
    "03013c1c191f180e1e1c131a0a0a0a8000000003000000040200645800000000"
    "0000635800000000000000000000000000000000000000000000000000000000"
    "0000000000000000000000000000000000000000000000000000000000000000"
    "0000000000000000000000000000000000000000000000000000000000000000"
    "0000000000000000ffff22560000000000000000000000000000000000000000"
    "0000000000000000000000000000000000000000000000000000000000000000"
)


def sysex(op, data):
    return bytes((0xf0, 0x47, 0, op, 0x48)) + data + b"\xf7"


def name_bytes(name):
    return bytes(ALPHABET.index(ch) for ch in name.ljust(12))


SUITE_CAPS = {**rt.CAPS, "XSETCAPS": rt.SAMPLE_EDIT_CAP, "BULKREADCAPS": rt.BULK_READ_CAP}
PROVISION_CAPS = {**SUITE_CAPS, **rt.FIXTURE_CAPS}


class BulkSpeedTests(unittest.TestCase):
    def test_pc_drives_cdb_sequence_and_checks_advertised_size(self):
        with patch.object(bulk, "write_line") as write, \
                patch.object(bulk, "_read_fixed_reply", side_effect=[b"", bytes(3), b"", b"\0\x10\x02",
                                                                    bytes(4096), b"\xff\n", b""]):
            self.assertEqual(bulk.read_scsi_pcm(1, 130, 384, 2049), bytes(4096) + b"\xff\n")
        self.assertEqual([call.args[1] for call in write.call_args_list], [
            b"CDB 090001010000\n", b"CDB 0d0000000000\n",
            b"CDB 0c0000001200f047000c48020100030000011000000100f7\n",
            b"CDB 0d0000000080\n", b"CDB 0e0000100080\n", b"CDB 0e0000000280\n", b"CDB 090000000000\n",
        ])
        with patch.object(bulk, "write_line") as write, \
                patch.object(bulk, "_read_fixed_reply", side_effect=[b"", bytes(3), b"", b"\0\0\x04", b""]):
            with self.assertRaisesRegex(ValueError, "advertised 4 bytes, expected 2"):
                bulk.read_scsi_pcm(1, 0, 0, 1)
        self.assertEqual(write.call_count, 5)
        self.assertEqual(write.call_args.args[1], b"CDB 090000000000\n")
        with patch.object(bulk, "write_line") as write, \
                patch.object(bulk, "_read_fixed_reply", side_effect=TimeoutError):
            with self.assertRaises(TimeoutError):
                bulk.read_scsi_pcm(1, 0, 0, 1)
        write.assert_called_once()

    def test_early_stream_frames_and_rejects_cleanup_failure(self):
        with patch.object(bulk, "write_line") as write, \
                patch.object(bulk, "_read_binary_reply", side_effect=[bytes(4096), b"\xff\n"]) as read, \
                patch.object(bulk, "read_line", return_value=b"DONE"):
            self.assertEqual(bulk.read_binary_stream(1, 3, 0, 2049, early=True), bytes(4096) + b"\xff\n")
        write.assert_called_once_with(1, b"BPSRE 03000000000801\n", 2)
        self.assertEqual([call.args for call in read.call_args_list], [(1, 2048), (1, 1)])
        with patch.object(bulk, "write_line") as write, \
                patch.object(bulk, "_read_binary_reply", return_value=b"\x01\x02"), \
                patch.object(bulk, "read_line", return_value=b"ERR bulk-read-disable 2"):
            with self.assertRaisesRegex(ValueError, "bulk-read-disable"):
                bulk.read_binary_stream(1, 3, 0, 1, early=True)
        write.assert_called_once()

    def test_early_ab_uses_same_sampler_window_and_alternates_delivery(self):
        caps = {"INFOCAPS": rt.CAPS["INFOCAPS"], "BPSRWCAPS": bulk.STREAM_WIDE_CAP,
                "BPSRECAPS": bulk.STREAM_EARLY_CAP}
        data = bytes(256)
        snapshot = (["STREAM TEST"], 0, bytes(192), {"frames": 128, "sample_rate_hz": 22050})
        with patch.object(rt, "sample_snapshot", return_value=snapshot), \
                patch.object(rt, "read_binary_stream", return_value=data) as read, \
                patch.object(rt, "perf_counter", side_effect=range(20)), patch("sys.stdout", new=StringIO()):
            record = Mock()
            rt.bulk_stream_ab(1, caps, "STREAM TEST", record, (22050, data), early=True)
        self.assertEqual([call.kwargs for call in read.call_args_list],
                         [{"wide": True, "early": flag} for flag in (False, True) * 5])
        self.assertEqual(record.call_args.kwargs["comparison"], "delivery")

    def test_stream_uses_one_request_and_requires_done(self):
        with patch.object(bulk, "write_line") as write, \
                patch.object(bulk, "_read_binary_reply", side_effect=[bytes(8192), b"\xff\n"]) as read, \
                patch.object(bulk, "read_line", return_value=b"DONE"):
            self.assertEqual(bulk.read_binary_stream(1, 3, 0, 4097), bytes(8192) + b"\xff\n")
        write.assert_called_once_with(1, b"BPSR 03000000001001\n", 2)
        self.assertEqual([call.args for call in read.call_args_list], [(1, 4096), (1, 1)])
        with patch.object(bulk, "write_line") as write, patch.object(bulk, "_read_binary_reply", return_value=b"\0\0"), \
                patch.object(bulk, "read_line", return_value=b"ERR incomplete"):
            with self.assertRaisesRegex(ValueError, "Expected streaming Bulk DONE"):
                bulk.read_binary_stream(1, 3, 0, 1, scsi_4k=True)
        write.assert_called_once_with(1, b"BPSR4 03000000000001\n", 2)

    def test_read_only_stream_ab_alternates_and_reports_verified_medians(self):
        caps = {"INFOCAPS": rt.CAPS["INFOCAPS"], "BPSRCAPS": bulk.STREAM_CAP, "BPSR4CAPS": bulk.STREAM_4K_CAP}
        data = bytes(range(256))
        snapshot = (["STREAM TEST"], 0, bytes(192), {"frames": 128, "sample_rate_hz": 22050})
        times = [value for start in range(0, 20, 4) for value in (start, start + 2, start + 2, start + 3)]
        with patch.object(rt, "sample_snapshot", return_value=snapshot) as inspect, \
                patch.object(rt, "read_binary_stream", return_value=data) as read, \
                patch.object(rt, "perf_counter", side_effect=times), patch("sys.stdout", new=StringIO()):
            record = Mock()
            rt.bulk_stream_ab(1, caps, "STREAM TEST", record, (22050, data))
        self.assertEqual([(call.args, call.kwargs) for call in read.call_args_list],
                         [((1, 0, 0, 128), {"scsi_4k": flag}) for flag in (False, True) * 5])
        self.assertEqual(inspect.call_count, 11)
        record.assert_called_with("bulk-stream-ab-pass", median_2k_kib_per_second=0.125,
                                  median_4k_kib_per_second=0.25, speedup=2, pcm_sha256=rt.hashlib.sha256(data).hexdigest())

    def test_wide_stream_framing_and_ab_keep_scsi_commands_at_four_kib(self):
        with patch.object(bulk, "write_line") as write, \
                patch.object(bulk, "_read_binary_reply", side_effect=[bytes(16384), b"\xff\n"]) as read, \
                patch.object(bulk, "read_line", return_value=b"DONE"):
            self.assertEqual(bulk.read_binary_stream(1, 3, 0, 8193, wide=True), bytes(16384) + b"\xff\n")
        write.assert_called_once_with(1, b"BPSRW 03000000002001\n", 2)
        self.assertEqual([call.args for call in read.call_args_list], [(1, 8192), (1, 1)])
        caps = {"INFOCAPS": rt.CAPS["INFOCAPS"], "BPSR4CAPS": bulk.STREAM_4K_CAP, "BPSRWCAPS": bulk.STREAM_WIDE_CAP}
        data = bytes(256)
        snapshot = (["STREAM TEST"], 0, bytes(192), {"frames": 128, "sample_rate_hz": 22050})
        with patch.object(rt, "sample_snapshot", return_value=snapshot), \
                patch.object(rt, "read_binary_stream", return_value=data) as read, \
                patch.object(rt, "perf_counter", side_effect=range(20)), patch("sys.stdout", new=StringIO()):
            record = Mock()
            rt.bulk_stream_ab(1, caps, "STREAM TEST", record, (22050, data), wide=True)
        self.assertEqual([call.kwargs for call in read.call_args_list],
                         [{"scsi_4k": True, "wide": flag} for flag in (False, True) * 5])
        self.assertEqual(record.call_args.kwargs["comparison"], "window_bytes")

    def test_stream_ab_stops_on_missing_capability_or_mismatched_pcm(self):
        caps = {"INFOCAPS": rt.CAPS["INFOCAPS"], "BPSRCAPS": bulk.STREAM_CAP}
        snapshot = (["STREAM TEST"], 0, bytes(192), {"frames": 128, "sample_rate_hz": 22050})
        with patch.object(rt, "sample_snapshot", return_value=snapshot) as inspect, \
                patch.object(rt, "read_binary_stream", side_effect=[bytes(256), bytes(255) + b"\x01"]) as read:
            with self.assertRaisesRegex(ValueError, "BPSR4CAPS"):
                rt.bulk_stream_ab(1, caps, "STREAM TEST", Mock(), (22050, bytes(256)))
            inspect.assert_not_called()
            read.assert_not_called()
            caps["BPSR4CAPS"] = bulk.STREAM_4K_CAP
            with self.assertRaisesRegex(ValueError, "4 KiB trial 1.*differs"):
                rt.bulk_stream_ab(1, caps, "STREAM TEST", Mock(), (22050, bytes(256)))
            self.assertEqual(read.call_count, 2)

    def test_binary_8k_read_batches_and_requires_capability_before_writing(self):
        with patch.object(rt, "read_binary_block", side_effect=[bytes(8192)] * 8 + [bytes(2)]) as read:
            self.assertEqual(rt.bulk_pcm(1, 3, 32769, binary=True, binary_8k=True), bytes(65538))
            self.assertEqual([call.args for call in read.call_args_list],
                             [(1, 3, offset, 4096) for offset in range(0, 32768, 4096)] + [(1, 3, 32768, 1)])
        caps = {**PROVISION_CAPS, "BULKBCAPS": bulk.BINARY_CAP}
        with patch.object(rt, "list_samples") as list_samples:
            with self.assertRaisesRegex(ValueError, "AKAI-BULK-READ-8K-1"):
                rt.bulk_speed(1, caps, "BULK SPEED", Mock(), (22050, bytes(128)), apply=True, binary_8k=True)
        list_samples.assert_not_called()

    def test_binary_window_and_fragmented_read_preserve_raw_bytes(self):
        data = b"\x00\n\xff\r" * 1025
        with patch.object(bulk, "write_line") as write, patch.object(bulk, "read_line", return_value=
                b"DONE; received=4100 scsi_done=4100"):
            bulk.upload_windows(1, 4, name_bytes("BULK SPEED"), 22050, data, binary=True)
            command, body = write.call_args.args[1].split(b"\n", 1)
            self.assertTrue(command.startswith(b"BBHD "))
            self.assertEqual(body, data)
        with patch.object(bulk, "write_line") as write, patch.object(bulk.select, "select", return_value=([1], [], [])), \
                patch.object(bulk.os, "read", side_effect=[b"O", b"K\n", b"\0", b"\n\xff\r"]):
            self.assertEqual(bulk.read_binary_block(1, 4, 0, 2), data[:4])
            write.assert_called_once_with(1, b"BPRW 04000000000002\n", 2)

    def test_queue_writes_both_blocks_before_reading_window_reply(self):
        data = bytes(8194)
        events = Mock()
        with patch.object(bulk, "write_line", side_effect=events.write), patch.object(bulk, "read_line", side_effect=events.read):
            events.read.side_effect = [b"ACK; received=8192 scsi_done=8192", b"DONE; received=8194 scsi_done=8194"]
            bulk.upload_windows(1, 4, name_bytes("BULK SPEED"), 22050, data)
        self.assertEqual([call[0] for call in events.mock_calls], ["write", "read", "write", "read"])
        first, second = events.write.call_args_list[0].args[1].splitlines()
        self.assertTrue(first.startswith(b"BQHD "))
        self.assertEqual(second, b"BQNX 00001000" + b"0" * 8192)
        self.assertEqual(events.write.call_args_list[1].args[1], b"BQDT 000020000000\n")

    def test_queue_does_not_retry_after_partial_scsi_failure(self):
        with patch.object(bulk, "write_line") as write, patch.object(bulk, "read_line", return_value=
                b"ERR bulk-pcm 2; disable 0; received=8192 scsi_done=4096"):
            with self.assertRaisesRegex(ValueError, "no automatic retransmission"):
                bulk.upload_windows(1, 4, name_bytes("BULK SPEED"), 22050, bytes(8194))
        write.assert_called_once()

    def test_preflight_and_timed_roundtrip(self):
        wav = Path(__file__).resolve().parents[1] / "tests" / "sine_mono_22050.wav"
        rate, data = rt.load_fixture(wav, None)
        name = "BULK SPEED"
        header = bytes(3) + name_bytes(name) + bytes(177)
        snapshot = (["OTHER", name], 1, header, {"frames": 3003, "sample_rate_hz": rate})
        for apply in (False, True):
            with self.subTest(apply=apply), \
                    patch.object(rt, "list_samples", return_value=["OTHER"]), \
                    patch.object(rt, "parse_status", return_value={"free_header_blocks": 1, "free_ram_bytes": 6006}), \
                    patch.object(rt, "exchange", side_effect=[b"status", rt.NO_HEADER, rt.NO_HEADER,
                                                              data[:4096], data[4096:]]) as exchange, \
                    patch.object(rt, "sample_snapshot", return_value=snapshot), \
                    patch.object(rt, "write_line") as write, patch.object(rt, "read_line", side_effect=[b"ACK", b"DONE"]), \
                    patch.object(rt, "perf_counter", side_effect=[1, 3, 5, 6]), patch("sys.stdout", new=StringIO()) as output:
                record = Mock()
                rt.bulk_speed(1, PROVISION_CAPS, name, record, (rate, data), apply=apply)
                commands = [call.args[1] for call in exchange.call_args_list]
                self.assertEqual(commands[:2], [b"STAT", b"SDAT 0001"])
                if apply:
                    self.assertEqual(commands[2:], [b"SDAT 0001", b"BPCM 01000000000800", b"BPCM 010000080003bb"])
                    self.assertEqual([call.args[1].split()[0] for call in write.call_args_list], [b"BNHD", b"BDAT"])
                    record.assert_any_call("bulk-speed-upload", bytes=6006, seconds=2, kib_per_second=6006 / 2048)
                    record.assert_any_call("bulk-speed-download", bytes=6006, seconds=1, kib_per_second=6006 / 1024)
                    self.assertIn("5.87 KiB/s", output.getvalue())
                else:
                    self.assertEqual(len(commands), 2)
                    write.assert_not_called()
                    self.assertEqual(output.getvalue(), "")

    def test_existing_name_prevents_upload(self):
        with patch.object(rt, "list_samples", return_value=["BULK SPEED"]), patch.object(rt, "bulk_upload_fixture") as upload:
            with self.assertRaisesRegex(ValueError, "already exists"):
                rt.bulk_speed(1, PROVISION_CAPS, "BULK SPEED", Mock(), (22050, bytes(128)), apply=True)
        upload.assert_not_called()

    def test_list_change_after_preflight_prevents_upload(self):
        with patch.object(rt, "list_samples", side_effect=[[], [], ["OTHER"]]), \
                patch.object(rt, "parse_status", return_value={"free_header_blocks": 1, "free_ram_bytes": 128}), \
                patch.object(rt, "exchange", side_effect=[b"status", rt.NO_HEADER]), \
                patch.object(rt, "bulk_upload_fixture") as upload:
            with self.assertRaisesRegex(ValueError, "changed after preflight"):
                rt.bulk_speed(1, PROVISION_CAPS, "BULK SPEED", Mock(), (22050, bytes(128)), apply=True)
        upload.assert_not_called()


class Sampler:
    def __init__(self):
        self.sample = bytearray(192)
        self.sample[0], self.sample[15], self.sample[19], self.sample[44] = 3, 128, 2, 1
        self.sample[3:15] = name_bytes("ROUNDTRIP")
        self.sample[2] = 60
        self.sample[138:140] = (22050).to_bytes(2, "little")
        self.sample[26:30] = (801).to_bytes(4, "little")
        self.sample[34:38] = (800).to_bytes(4, "little")
        self.program = bytearray(192)
        self.program[0], self.program[20], self.program[42] = 1, 127, 1
        self.program[3:15] = name_bytes(rt.WORK_NAME)
        self.program[22] = 255
        self.group = bytearray(192)
        self.group[0], self.group[4] = 2, 127
        for zone in range(4):
            offset = 0x22 + zone * 0x18
            self.group[offset:offset + 12] = name_bytes("ROUNDTRIP" if zone == 1 else "")
            self.group[offset + 13] = 127
        self.commands = []
        self.nack = False
        self.corrupt = False
        self.normalize = False
        self.sset_unused_at = None
        self.sset_other_offset = None
        self.sample_index = 0
        self.clear_length = 1
        self.zone2_pointer = None
        self.recalculate_crossfade = False

    def exchange(self, _, command):
        self.commands.append(command)
        op = command.split(b" ")[0]
        if op == b"PLIST":
            return sysex(3, b"\1\0" + name_bytes(rt.WORK_NAME))
        if op == b"STAT":
            return sysex(1, b"\0")
        if op in (b"SDAT", b"PDAT", b"KDAT"):
            code, data, prefix = {b"SDAT": (11, self.sample, bytes((self.sample_index, 0))),
                                  b"PDAT": (7, self.program, b"\0\0"),
                                  b"KDAT": (9, self.group, b"\0\0\0")}[op]
            return sysex(code, prefix + bytes(n for byte in data for n in (byte & 15, byte >> 4)))
        if op in (b"PCM", b"BPCM"):
            count = int(command[-4:], 16)
            return b"\x01\x80" * count
        assert op in (b"TSET", b"SSET", b"CSET", b"PSET", b"KSET"), command
        data = bytes.fromhex(command.split()[1].decode())
        prefix = 3 if op == b"KSET" else 2
        index = self.sample_index if op in (b"TSET", b"SSET", b"CSET") else 0
        assert len(data) == prefix + 384 and data[:prefix] == bytes((index,)) + bytes(prefix - 1)
        target = bytearray(lo | hi << 4 for lo, hi in zip(data[prefix::2], data[prefix + 1::2]))
        if self.nack:
            return sysex(0x16, b"\1")
        if op == b"PSET":
            self.program = target
        elif op == b"KSET":
            self.group = target
            if self.recalculate_crossfade:
                self.group[32:34] = b"\xff\xff"
            if self.zone2_pointer is not None:
                self.group[80:82] = self.zone2_pointer
        else:
            self.sample = target
            if op == b"CSET":
                assert target[38:50] == rt.CLEAR_LOOP
                self.sample[44] = self.clear_length
            if self.normalize:
                self.sample[86] = 9
            if op == b"SSET" and self.sset_unused_at is not None:
                self.sample[86:90] = self.sset_unused_at
                if self.sset_other_offset is not None:
                    self.sample[self.sset_other_offset] ^= 1
        if self.corrupt:
            target[185] ^= 1
        return sysex(0x16, b"\0")


class RoundTripTest(unittest.TestCase):
    def test_xset_suite_exercises_four_loops_rejects_bounds_and_restores(self):
        original = bytearray(S3000XL_SAMPLE)
        original[30:34] = (10).to_bytes(4, "little")  # Check a nonzero playback start.
        original[34:38] = (100).to_bytes(4, "little")
        self.sampler.sample = original[:]
        caps = {**rt.CAPS, "XSETCAPS": rt.SAMPLE_EDIT_CAP}
        sent = []

        def decode(command):
            body = bytes.fromhex(command.split()[1].decode())
            self.assertEqual((body[0], len(body)), (0, 385))
            self.assertEqual(body[1:193], self.sampler.sample)
            return bytearray(body[193:])

        def exchange(fd, command):
            if not command.startswith(b"XSET "):
                return self.sampler.exchange(fd, command)
            target = decode(command)
            sent.append(target[:])
            target[16] = sum(bool(int.from_bytes(target[o:o + 2], "little")) for o in range(48, 86, 12))
            self.sampler.sample = target
            return self.sampler.exchange(fd, b"SDAT 0000")

        with patch.object(rt, "exchange", side_effect=exchange), patch.object(rt, "write_line") as write, \
                patch.object(rt, "read_line", return_value=b"ERR invalid-sample-loop"):
            rt.xset_suite(0, caps, "ROUNDTRIP", self.record, apply=False)
            self.assertFalse(sent)
            write.assert_not_called()
            rt.xset_suite(0, caps, "ROUNDTRIP", self.record, apply=True)
        self.assertEqual([h[19] for h in sent], [3, 1, 0, 2, 3, 3])
        self.assertEqual([int.from_bytes(sent[1][o:o + 2], "little") for o in range(48, 86, 12)], [1, 217, 9998, 9999])
        self.assertEqual(sent[1][42:44], b"\0\x80")
        negative = [bytes.fromhex(call.args[1].split()[1].decode())[193:] for call in write.call_args_list]
        self.assertEqual(int.from_bytes(negative[0][38:42], "little"), 101)
        self.assertEqual(negative[1][38:48], b"\x0e\0\0\0\x01\0\x04\0\0\0")
        self.assertEqual(self.sampler.sample, original)
        self.assertEqual(self.record.call_args.args, ("xset-suite-pass",))

    def test_xset_suite_stops_on_wrong_rejection_or_sample_mutation(self):
        caps = {**rt.CAPS, "XSETCAPS": rt.SAMPLE_EDIT_CAP}
        for reply, mutate, error in ((b"OK unexpected", False, "unexpected reply"),
                                     (b"ERR invalid-sample-loop", True, "Unexpected header bytes")):
            self.sampler.sample = bytearray(S3000XL_SAMPLE)

            def exchange(fd, command):
                if command.startswith(b"XSET "):
                    self.sampler.sample = bytearray(bytes.fromhex(command.split()[1].decode())[193:])
                    command = b"SDAT 0000"
                return self.sampler.exchange(fd, command)

            def write(*_):
                if mutate:
                    self.sampler.sample[2] ^= 1

            with self.subTest(reply=reply), patch.object(rt, "exchange", side_effect=exchange) as exc, \
                    patch.object(rt, "write_line", side_effect=write), patch.object(rt, "read_line", return_value=reply):
                with self.assertRaisesRegex(ValueError, error):
                    rt.xset_suite(0, caps, "ROUNDTRIP", self.record, apply=True)
                self.assertEqual(sum(call.args[1].startswith(b"XSET ") for call in exc.call_args_list), 2)

    def test_bulk_read_window_commands_and_exact_lengths(self):
        with patch.object(rt, "exchange", side_effect=[bytes(4096), b"\x34\x12"]) as exchange:
            self.assertEqual(rt.bulk_pcm(0, 130, 2049), bytes(4096) + b"\x34\x12")
            self.assertEqual([call.args[1] for call in exchange.call_args_list],
                             [b"BPCM 82000000000800", b"BPCM 82000008000001"])
        with patch.object(rt, "exchange", return_value=b"\0") as exchange:
            with self.assertRaisesRegex(ValueError, "Wrong Bulk PCM byte count"):
                rt.bulk_pcm(0, 0, 2049)
            self.assertEqual(exchange.call_count, 1)  # No SDS fallback or retry.

    def test_suite_compares_bulk_sds_and_reference_before_sample_writes(self):
        self.sampler.sample[26:30] = (3003).to_bytes(4, "little")
        self.sampler.sample[34:38] = (3002).to_bytes(4, "little")
        pcm = b"\x01\x80" * 3003
        with patch.object(rt, "sample_roundtrip") as trim, patch.object(rt, "xset_suite") as xset:
            rt.suite(1, SUITE_CAPS, "ROUNDTRIP", "CD3000XL", self.record, pcm, apply=True, phase="sample")
            trim.assert_called_once()
            self.assertTrue(xset.call_args.kwargs["apply"])
        bulk = [c for c in self.sampler.commands if c.startswith(b"BPCM ")]
        self.assertEqual(bulk, [b"BPCM 00000000000800", b"BPCM 000000080003bb"])
        self.record.assert_any_call("bulk-read-pass", frames=3003, bytes=6006,
                                    pcm_sha256=hashlib.sha256(pcm).hexdigest(), pcm_reference_matched=True,
                                    bulk_transport="SCSI RECEIVE 0E/80", comparison_transport="RSPACK/SDS")

    def test_suite_matching_reads_with_wrong_reference_stop_before_writes(self):
        with patch.object(rt, "sample_roundtrip") as trim:
            with self.assertRaisesRegex(ValueError, "differ from the reference WAV at frame 0"):
                rt.suite(1, SUITE_CAPS, "ROUNDTRIP", "CD3000XL", self.record, bytes(1602), apply=True, phase="sample")
        trim.assert_not_called()
        self.assertEqual(self.record.call_args.args, ("bulk-read-reference-mismatch",))

    def test_suite_and_provision_require_bulk_capability_before_writing(self):
        caps = {key: value for key, value in PROVISION_CAPS.items() if key != "BULKREADCAPS"}
        with self.assertRaisesRegex(ValueError, "AKAI-BULK-READ-1"):
            rt.suite(1, caps, "ROUNDTRIP", "CD3000XL", self.record, None, apply=True, phase="sample")
        with self.assertRaisesRegex(ValueError, "AKAI-BULK-READ-1"):
            rt.provision(1, caps, None, self.record, None)
        self.assertFalse(self.sampler.commands)

    def test_read_only_bulk_mode_compares_and_reports_mismatch(self):
        args = argparse.Namespace(mode="bulk-read", sample="ROUNDTRIP", apply=False)
        snapshot = (["ROUNDTRIP"], 0, bytes(192), {"frames": 2})
        for sds, event in ((b"\x01\x80\x34\x12", "bulk-read-pass"),
                           (b"\x01\x80\x12\x34", "bulk-read-mismatch")):
            record = Mock()
            with patch.object(rt, "query"), patch.object(rt, "write_line") as write, \
                    patch.object(rt, "read_line", side_effect=[rt.CAPS["INFOCAPS"], rt.CAPS["PCMCAPS"], rt.BULK_READ_CAP]), \
                    patch.object(rt, "sample_snapshot", return_value=snapshot), \
                    patch.object(rt, "exchange", side_effect=[b"\x01\x80\x34\x12", sds]) as exchange:
                if event.endswith("mismatch"):
                    with self.assertRaisesRegex(ValueError, "frame 1"):
                        rt.run(0, args, record, None)
                    self.assertEqual(record.call_args.kwargs["first_byte"], 2)
                else:
                    rt.run(0, args, record, None)
                self.assertEqual(record.call_args.args[0], event)
                self.assertEqual([c.args[1] for c in write.call_args_list],
                                 [b"INFOCAPS\n", b"PCMCAPS\n", b"BULKREADCAPS\n"])
                self.assertEqual([c.args[1] for c in exchange.call_args_list],
                                 [b"BPCM 00000000000002", b"PCM 00000000000002"])

    def setUp(self):
        self.sampler = Sampler()
        exchange = patch.object(rt, "exchange", side_effect=self.sampler.exchange)
        exchange.start()
        self.addCleanup(exchange.stop)
        names = patch.object(rt, "list_samples", return_value=["ROUNDTRIP"])
        self.names = names.start()
        self.addCleanup(names.stop)
        self.record = Mock()

    def test_assign_zone2_sets_defaults_and_accepts_only_zone2_pointer_change(self):
        self.sampler.group[58:72] = name_bytes("") + bytes(2)
        self.sampler.group[76] = 25
        self.sampler.zone2_pointer = b"\x18\x90"
        expected = self.sampler.group[:]
        expected[58:72] = name_bytes("ROUNDTRIP") + b"\0\x7f"
        expected[76] = 0
        expected[80:82] = self.sampler.zone2_pointer
        rt.assign_zone2(1, rt.CAPS, "ROUNDTRIP", self.record)
        self.assertEqual(self.sampler.group, expected)
        self.record.assert_called_with("zone2-assignment-pass", sample="ROUNDTRIP", velocity=[0, 127], pan=0,
                                       sample_pointer_before_hex="0000", sample_pointer_after_hex="1890",
                                       assignment_retained=True)

    def test_repository_mono_fixture_preserves_exact_pcm(self):
        path = Path(__file__).resolve().parents[1] / "tests" / "sine_mono_22050.wav"
        rate, pcm = rt.load_fixture(path, None)
        with wave.open(str(path), "rb") as wav:
            self.assertEqual((wav.getnchannels(), wav.getsampwidth(), rate), (1, 2, 22050))
            self.assertEqual(pcm, wav.readframes(wav.getnframes()))
        with self.assertRaisesRegex(ValueError, "omit it for mono"):
            rt.load_fixture(path, "left")

    def test_stereo_fixture_requires_explicit_side_and_keeps_exact_samples(self):
        with TemporaryDirectory() as root:
            path = Path(root) / "stereo.wav"
            with wave.open(str(path), "wb") as wav:
                wav.setparams((2, 2, 22050, 64, "NONE", "not compressed"))
                wav.writeframes(b"\x34\x12\x00\x80" * 64)
            with self.assertRaisesRegex(ValueError, "requires --channel"):
                rt.load_fixture(path, None)
            self.assertEqual(rt.load_fixture(path, "left"), (22050, b"\x34\x12" * 64))
            self.assertEqual(rt.load_fixture(path, "right"), (22050, b"\x00\x80" * 64))

    def test_fixture_bulk_blocks_preserve_wav_bytes_and_require_ack_done(self):
        data = bytes(range(256)) * 17
        name = rt.encode_name("ROUNDTRIP")
        with patch.object(rt, "write_line") as send, patch.object(rt, "read_line", side_effect=[b"ACK", b"DONE"]):
            rt.bulk_upload_fixture(1, 4, name, 22050, data, self.record)
        lines = [call.args[1] for call in send.call_args_list]
        meta = b"\x04" + (len(data) // 2).to_bytes(3, "little") + b"\x22\x56" + name
        self.assertEqual(lines, [b"BNHD " + (meta + data[:4096]).hex().encode() + b"\n",
                                 b"BDAT " + data[4096:].hex().encode() + b"\n"])
        with patch.object(rt, "write_line") as send, patch.object(rt, "read_line", return_value=b"ERR bulk"):
            with self.assertRaisesRegex(ValueError, "no retry, SDS fallback"):
                rt.bulk_upload_fixture(1, 4, name, 22050, data, self.record)
            self.assertEqual(send.call_count, 1)

    def test_provision_preflight_checks_vacancy_and_never_mutates(self):
        args = argparse.Namespace(sample="ROUNDTRIP", template="TEMPLATE", apply=False)
        headers = {"TEMPLATE": (self.sampler.program.hex(), [self.sampler.group.hex()])}
        self.names.return_value = []
        with patch.object(rt, "inventory", return_value=(["TEMPLATE"], headers)), \
                patch.object(rt, "parse_status", return_value={"free_header_blocks": 3, "free_ram_bytes": 4096}), \
                patch.object(rt, "exchange", side_effect=[b"status", rt.NO_HEADER]) as exchange, \
                patch.object(rt, "bulk_upload_fixture") as upload:
            rt.provision(1, PROVISION_CAPS, args, self.record, (22050, bytes(128)))
        self.assertEqual([call.args[1] for call in exchange.call_args_list], [b"STAT", b"SDAT 0000"])
        upload.assert_not_called()

    def test_provision_checks_pcm_then_creates_program_and_runs_settings(self):
        args = argparse.Namespace(sample="ROUNDTRIP", template="TEMPLATE", apply=True, model="CD3000XL")
        headers = {"TEMPLATE": (self.sampler.program.hex(), [self.sampler.group.hex()])}
        group = bytes(3) + b"\x3c\x3c" + bytes(187)
        program = bytes(19) + b"\x3c\x3c" + bytes(21) + b"\x01" + bytes(149)
        pcm = b"\x01\x80" * 64
        with patch.object(rt, "inventory", side_effect=[(["TEMPLATE"], headers)] * 3
                          + [(["TEMPLATE", "VST WORK"], headers)] * 2), \
                patch.object(rt, "list_samples", side_effect=[[], [], ["ROUNDTRIP"], ["ROUNDTRIP"], ["ROUNDTRIP"]]), \
                patch.object(rt, "parse_status", return_value={"free_header_blocks": 3, "free_ram_bytes": 4096}), \
                patch.object(rt, "exchange", side_effect=[b"status", rt.NO_HEADER, rt.NO_HEADER,
                             sysex(0x16, b"\0"), b"created", sysex(0x16, b"\0")]) as exchange, \
                patch.object(rt, "parse_program", return_value={"name": "VST WORK", "keygroup_count": 1}), \
                patch.object(rt, "sample_snapshot", return_value=(["ROUNDTRIP"], 0, b"", {"frames": 64, "sample_rate_hz": 22050})), \
                patch.object(rt, "require_sample_fixture"), patch.object(rt, "pcm", return_value=pcm), \
                patch.object(rt, "program_snapshot", return_value=(["VST WORK"], 1, program, group, {},
                                                                   {"zones": [{"sample": ""}] * 4})), \
                patch.object(rt, "bulk_upload_fixture") as upload, patch.object(rt, "suite") as suite:
            rt.provision(1, PROVISION_CAPS, args, self.record, (22050, pcm))
        self.assertEqual([call.args[1].split()[0] for call in exchange.call_args_list],
                         [b"STAT", b"SDAT", b"SDAT", b"PNEW", b"PDAT", b"KNEW"])
        upload.assert_called_once()
        suite.assert_called_once_with(1, PROVISION_CAPS, "ROUNDTRIP", "CD3000XL", self.record, pcm, apply=True,
                                      program_name="VST WORK", keygroup=0, multi_part=None, multi_routing=False, multi_fx=False)

    def test_provision_named_multi_group_runs_without_existing_fixture(self):
        args = argparse.Namespace(sample="ROUNDTRIP", template=None, apply=True, model="CD3000XL",
                                  program="RT MULTI", keygroup=1, multi_part=1)
        caps = {**PROVISION_CAPS, **dict(rt.EDIT_CAPS.values())}
        headers = {"BASE": (self.sampler.program.hex(), [self.sampler.group.hex()])}
        before, after = (["BASE"], headers), (["BASE", "RT MULTI"], headers)
        data = b"\x01\x80" * 64
        group = bytes(3) + b"\x3c\x3c" + bytes(187)
        snapshots = [(after[0], 1, bytes(19) + b"\x3c\x3c" + bytes(21) + bytes((count,)) + bytes(149),
                      group, {}, {"zones": [{"sample": ""}] * 4}) for count in (1, 2)]
        with patch.object(rt, "inventory", side_effect=[before] * 3 + [after] * 3), \
                patch.object(rt, "list_samples", side_effect=[[], []] + [["ROUNDTRIP"]] * 4), \
                patch.object(rt.multi, "require_cap") as require, patch.object(rt, "multi_plan") as plan, \
                patch.object(rt, "parse_status", return_value={"free_header_blocks": 4, "free_ram_bytes": 4096}), \
                patch.object(rt, "exchange", side_effect=[b"status", rt.NO_HEADER, rt.NO_HEADER,
                             sysex(0x16, b"\0"), b"created", sysex(0x16, b"\0")]) as exchange, \
                patch.object(rt, "parse_program", return_value={"name": "RT MULTI", "keygroup_count": 1}), \
                patch.object(rt, "sample_snapshot", return_value=(["ROUNDTRIP"], 0, b"", {"frames": 64, "sample_rate_hz": 22050})), \
                patch.object(rt, "require_sample_fixture"), patch.object(rt, "pcm", return_value=data), \
                patch.object(rt, "program_snapshot", side_effect=snapshots), patch.object(rt, "bulk_upload_fixture"), \
                patch.object(rt, "program_operation", return_value={"keygroup": 1}) as add, patch.object(rt, "suite") as suite:
            rt.provision(1, caps, args, self.record, (22050, data))
        require.assert_any_call(1, b"KADDCAPS", b"AKAI-KADD-1")
        plan.assert_called_once_with(1, self.record, 1, False, False, None, None, apply=True)
        add.assert_called_once_with(1, "add-keygroup", "RT MULTI", apply=True)
        pnew = next(call.args[1] for call in exchange.call_args_list if call.args[1].startswith(b"PNEW "))
        expected = bytes(n for byte in name_bytes("RT MULTI") for n in (byte & 15, byte >> 4))
        self.assertEqual(bytes.fromhex(pnew[5:].decode())[6:30], expected)
        suite.assert_called_once_with(1, caps, "ROUNDTRIP", "CD3000XL", self.record, data, apply=True,
                                      program_name="RT MULTI", keygroup=1, multi_part=1, multi_routing=False, multi_fx=False)

    def test_assign_zone2_refuses_occupied_zone_and_ambiguous_sample(self):
        with self.assertRaisesRegex(ValueError, "already assigned"):
            rt.assign_zone2(1, rt.CAPS, "ROUNDTRIP", self.record)
        self.names.return_value = ["ROUNDTRIP", "ROUNDTRIP"]
        with self.assertRaisesRegex(ValueError, "exactly one"):
            rt.assign_zone2(1, rt.CAPS, "ROUNDTRIP", self.record)
        self.assertFalse(any(c.startswith(b"KSET ") for c in self.sampler.commands))

    def test_named_provision_refuses_collision_or_insufficient_headers_before_upload(self):
        args = argparse.Namespace(sample="ROUNDTRIP", template=None, apply=True, program="RT MULTI", keygroup=1)
        caps = {**PROVISION_CAPS, **dict(rt.EDIT_CAPS.values())}
        for name, error in (("RT MULTI", "already exists"), ("BASE", "four|4 free header blocks")):
            headers = {name: (self.sampler.program.hex(), [self.sampler.group.hex()])}
            with patch.object(rt, "inventory", return_value=([name], headers)), patch.object(rt.multi, "require_cap"), \
                    patch.object(rt, "list_samples", return_value=[]), patch.object(rt, "exchange") as exchange, \
                    patch.object(rt, "parse_status", return_value={"free_header_blocks": 3, "free_ram_bytes": 4096}), \
                    patch.object(rt, "bulk_upload_fixture") as upload, self.assertRaisesRegex(ValueError, error):
                rt.provision(1, caps, args, self.record, (22050, bytes(128)))
            upload.assert_not_called()
            self.assertTrue(all(call.args[1] == b"STAT" for call in exchange.call_args_list))

    def test_assign_zone2_stops_on_unrelated_header_change(self):
        self.sampler.group[58:70] = name_bytes("")
        self.sampler.corrupt = True
        with self.assertRaisesRegex(ValueError, "KSET not verified"):
            rt.assign_zone2(1, rt.CAPS, "ROUNDTRIP", self.record)
        self.assertEqual(sum(c.startswith(b"KSET ") for c in self.sampler.commands), 1)

    def test_suite_preflight_is_read_only_and_refuses_nonmatching_zone(self):
        rt.suite(1, SUITE_CAPS, "ROUNDTRIP", "S3000XL", self.record, None, apply=False)
        self.assertFalse(any(b"SET " in c for c in self.sampler.commands))
        plan = next(call.kwargs for call in self.record.call_args_list if call.args == ("suite-plan",))
        for field in ("program-fx-bus", "output-raw", "output-level"):
            self.assertNotIn(field, plan["settings"])
            self.assertIn(field, plan["skipped_settings"])
        self.assertIn("cutoff", plan["settings"])
        self.sampler.group[76] = 1
        with self.assertRaisesRegex(ValueError, "Suite requires empty Zone 2"):
            rt.suite(1, SUITE_CAPS, "ROUNDTRIP", "S3000XL", self.record, None, apply=True)
        self.assertFalse(any(b"SET " in c for c in self.sampler.commands))

    def test_suite_runs_base_fields_and_leaves_verified_assignment(self):
        self.sampler.group[58:72] = name_bytes("") + bytes(2)
        self.sampler.group[12] = 70  # Force a different test value.
        original_program = bytes(self.sampler.program)
        original_sample = bytes(self.sampler.sample)
        preflight_xset = rt.xset_suite
        with patch.object(rt, "write_line"), patch.object(rt, "read_line", return_value=b"ERR invalid-trim-header"), \
                patch.object(rt, "xset_suite", side_effect=lambda *a, **kw: None if kw["apply"] else preflight_xset(*a, **kw)) as xset:
            rt.suite(1, SUITE_CAPS, "ROUNDTRIP", "S3000XL", self.record, None, apply=True)
            self.assertEqual([c.kwargs["apply"] for c in xset.call_args_list], [False, True])
        settings = [call.kwargs["field"] for call in self.record.call_args_list if call.args == ("settings-pass",)]
        base_fields = [field for field in rt.FIELDS if field not in ("program-fx-bus", "output-raw", "output-level")]
        self.assertEqual(set(settings), set(base_fields))
        self.assertEqual(len(settings), len(base_fields) + 2)  # Nested E_FREQ / cutoff regression.
        self.assertEqual(bytes(self.sampler.program), original_program)
        self.assertEqual(bytes(self.sampler.sample), original_sample)
        self.assertEqual(self.sampler.group[12], 70)
        self.assertEqual(self.sampler.group[58:72], name_bytes("ROUNDTRIP") + b"\0\x7f")
        for field, reason in rt.OPTIONAL_PROGRAM_SETTINGS.items():
            self.record.assert_any_call("suite-skip", step=field, reason=reason)
        self.record.assert_called_with("suite-pass", phase="all", settings=base_fields, skipped_settings=rt.OPTIONAL_PROGRAM_SETTINGS,
                                       assigned_zones=[1, 2, 3, 4], observed_fields=list(rt.OBSERVATION_FIELDS),
                                       pcm_reference_matched=False)
        self.record.assert_any_call("filter-env-regression-pass", field="filter-env", value=20)

    def test_calculated_crossfade_factors_are_planned_as_observations(self):
        self.sampler.group[32:34] = b"\xff\xff"
        rt.suite(1, rt.CAPS, "ROUNDTRIP", "CD3000XL", self.record, None, apply=False, phase="settings")
        plan = next(call.kwargs for call in self.record.call_args_list if call.args == ("suite-plan",))
        self.assertNotIn("key-crossfade-low", plan["settings"])
        self.assertNotIn("key-crossfade-high", plan["settings"])
        self.assertIn("keygroup-crossfade", plan["settings"])
        self.assertIn("velocity-crossfade", plan["settings"])
        self.assertEqual(plan["observations"], {"key-crossfade-low": 1, "key-crossfade-high": 1})

    def test_crossfade_observation_records_normalized_value_without_rewriting_original(self):
        self.sampler.group[32:34] = b"\xff\xff"
        self.sampler.recalculate_crossfade = True
        rt.settings_roundtrip(1, rt.CAPS, "key-crossfade-low", 1, self.record)
        self.record.assert_any_call("settings-observation", field="key-crossfade-low", offset=32,
                                    before=255, requested=1, readback=255, requested_matched=False)
        self.record.assert_any_call("settings-observation-complete", field="key-crossfade-low",
                                    restored=True, restore_write_needed=False)
        self.assertEqual(sum(c.startswith(b"KSET ") for c in self.sampler.commands), 1)

    def test_crossfade_observation_restores_changed_value_but_rejects_unrelated_diff(self):
        self.sampler.group[33] = 255
        rt.settings_roundtrip(1, rt.CAPS, "key-crossfade-high", 1, self.record)
        self.assertEqual(self.sampler.group[33], 255)
        self.record.assert_any_call("settings-observation-complete", field="key-crossfade-high",
                                    restored=True, restore_write_needed=True)
        self.sampler.recalculate_crossfade = True
        with self.assertRaisesRegex(ValueError, "Unexpected header bytes.*32"):
            rt.settings_roundtrip(1, rt.CAPS, "key-crossfade-high", 1, self.record)

    def test_suite_stops_at_first_sample_error(self):
        self.sampler.nack = True
        with self.assertRaisesRegex(ValueError, "TSET not verified"):
            rt.suite(1, SUITE_CAPS, "ROUNDTRIP", "S3000XL", self.record, None, apply=True)
        self.assertEqual([c.split()[0] for c in self.sampler.commands if b"SET " in c], [b"TSET"])

    def test_sample_phase_preflight_does_not_require_work_program(self):
        rt.suite(1, SUITE_CAPS, "ROUNDTRIP", "S3000XL", self.record, None, apply=False, phase="sample")
        self.assertEqual(self.sampler.commands, [b"STAT", b"SDAT 0000"])

    def test_xset_capability_is_required_before_any_suite_or_provision_work(self):
        with self.assertRaisesRegex(ValueError, "AKAI-SAMPLE-EDIT-1"):
            rt.suite(1, rt.CAPS, "ROUNDTRIP", "CD3000XL", self.record, None, apply=True)
        with self.assertRaisesRegex(ValueError, "AKAI-SAMPLE-EDIT-1"):
            rt.provision(1, {**rt.CAPS, **rt.FIXTURE_CAPS}, None, self.record, None)
        self.assertEqual(self.sampler.commands, [])

    def test_xset_failure_prevents_program_and_zone_writes(self):
        with patch.object(rt, "sample_roundtrip") as sample, patch.object(rt, "xset_suite", side_effect=[None, ValueError("XSET failed")]), \
                patch.object(rt, "assign_zone2") as assign, patch.object(rt, "settings_roundtrip") as settings:
            with self.assertRaisesRegex(ValueError, "XSET failed"):
                rt.suite(1, SUITE_CAPS, "ROUNDTRIP", "CD3000XL", self.record, None, apply=True)
        sample.assert_called_once()
        assign.assert_not_called()
        settings.assert_not_called()

    def test_settings_phase_does_not_require_or_execute_xset(self):
        with patch.object(rt, "sample_roundtrip") as sample, patch.object(rt, "xset_suite") as xset, \
                patch.object(rt, "assign_zone2"), patch.object(rt, "settings_roundtrip") as settings:
            rt.suite(1, rt.CAPS, "ROUNDTRIP", "CD3000XL", self.record, None, apply=True, phase="settings")
        sample.assert_not_called()
        xset.assert_not_called()
        self.assertGreater(settings.call_count, 0)

    def test_settings_phase_preflights_multi_before_writes_and_reports_pass_after_multi(self):
        order = []
        with patch.object(rt, "multi_plan", side_effect=lambda *a, **kw: order.append("plan") or "prepared"), \
                patch.object(rt, "assign_zone2", side_effect=lambda *a, **kw: order.append("zone")), \
                patch.object(rt, "settings_roundtrip", side_effect=lambda *a, **kw: order.append("settings")), \
                patch.object(rt, "run_multi_steps", side_effect=lambda *a, **kw: order.append("multi")) as run:
            rt.suite(1, rt.CAPS, "ROUNDTRIP", "CD3000XL", self.record, None, apply=True, phase="settings", multi_part=2)
        self.assertEqual((order[0], order[-1]), ("plan", "multi"))
        run.assert_called_once_with(1, self.record, "prepared")
        self.assertEqual(self.record.call_args.args, ("suite-pass",))

    def test_sample_sequence_restores_header_and_checks_pcm_chunk_boundary(self):
        original = self.sampler.sample[:]
        with patch.object(rt, "write_line") as send, patch.object(rt, "read_line", return_value=b"ERR invalid-trim-header"):
            rt.sample_roundtrip(1, rt.CAPS, "ROUNDTRIP", "S2000", self.record, b"\x01\x80" * 801)
        commands = self.sampler.commands
        self.assertEqual([c.split()[0] for c in commands if c[:4].endswith(b"SET")],
                         [b"TSET"] * 6 + [b"SSET", b"SSET", b"CSET", b"TSET"])
        self.assertEqual([c for c in commands if c.startswith(b"PCM ")],
                         [b"PCM 00000000000320", b"PCM 00000003200001", b"PCM 00000000000001",
                          b"PCM 00000003200001", b"PCM 000000031f0002",
                          b"PCM 00000000000320", b"PCM 00000003200001"])
        self.assertEqual(send.call_count, 3)
        self.assertEqual(self.sampler.sample, original)

    def test_pcm_windows_cross_boundary_and_reject_an_incorrect_offset(self):
        frames = 802
        full = b"".join(((i * 173) % 65536 - 32768).to_bytes(2, "little", signed=True) for i in range(frames))

        def window(_, command):
            offset, count = int(command[6:14], 16), int(command[14:18], 16)
            return full[offset * 2:(offset + count) * 2]

        with patch.object(rt, "exchange", side_effect=window):
            rt.check_pcm_windows(1, 0, frames, full, self.record)
        self.record.assert_any_call("pcm-window-verified", offset=799, frames=3)
        with patch.object(rt, "exchange", return_value=full[:2]):
            with self.assertRaisesRegex(ValueError, "PCM window mismatch"):
                rt.check_pcm_windows(1, 0, frames, full, self.record)

    def test_scan_reads_all_addressable_objects_without_writes(self):
        rt.scan(1, rt.CAPS, self.record)
        self.assertEqual(self.sampler.commands, [b"PLIST", b"STAT", b"SDAT 0000", b"PDAT 00", b"KDAT 0000", b"PLIST"])
        self.record.assert_called_with("scan-complete", samples_read=1, programs_read=1, keygroups_read=1,
                                       samples_outside_index_limit=0, programs_outside_index_limit=0)

    def test_zone_velocity_start_writes_both_signed_bytes_then_restores(self):
        original = bytes(self.sampler.group)
        rt.settings_roundtrip(1, rt.CAPS, "zone2-velocity-start", -100, self.record)
        changes = [bytes.fromhex(call.kwargs["actual_hex"]) for call in self.record.call_args_list
                   if call.args == ("verified",)]
        self.assertEqual(changes[0], original[:142] + b"\x9c\xff" + original[144:])
        self.assertEqual(changes[1], original)

    def test_trim_rejects_unexpected_inactive_loop_change_on_all_models(self):
        self.sampler.normalize = True
        original = self.sampler.sample[:]
        with patch.object(rt, "write_line"), patch.object(rt, "read_line", return_value=b"ERR invalid-trim-header"):
            for model in rt.MODELS:
                with self.subTest(model=model), self.assertRaisesRegex(ValueError, "TSET not verified"):
                    self.sampler.sample = original[:]
                    rt.sample_roundtrip(1, rt.CAPS, "ROUNDTRIP", model, self.record)

    def test_sset_accepts_unchanged_or_calculated_loop5_words_on_all_models(self):
        self.sampler.sample[26:30] = (3003).to_bytes(4, "little")
        self.sampler.sample[34:38] = (3002).to_bytes(4, "little")
        original = self.sampler.sample[:]
        self.sampler.sset_unused_at = bytes.fromhex("007d6000")
        record = Mock()

        def next_at(event, **fields):
            if event == "unused-loop-at-normalized":
                self.sampler.sset_unused_at = bytes.fromhex("e05d8000")

        record.side_effect = next_at
        with patch.object(rt, "write_line"), patch.object(rt, "read_line", return_value=b"ERR invalid-trim-header"):
            for model in rt.MODELS:
                for recalc in (False, True):
                    with self.subTest(model=model, recalc=recalc):
                        self.sampler.sample = original[:]
                        self.sampler.sset_unused_at = bytes.fromhex("007d6000") if recalc else None
                        record.reset_mock()
                        rt.sample_roundtrip(1, rt.CAPS, "ROUNDTRIP", model, record)
                        if recalc:
                            record.assert_any_call("unused-loop-at-normalized", command="SSET", offset=86,
                                                   requested_hex="007d6000", actual_hex="e05d8000")
                        self.assertEqual(record.call_args.kwargs["restored_diff_offsets"],
                                         [86, 87, 88] if recalc else [])
            for offset in (44, 86, 87, 88, 89, 90, 92, 96):
                with self.subTest(offset=offset):
                    self.sampler.sample = original[:]
                    self.sampler.sset_unused_at = bytes.fromhex("007d6000")
                    self.sampler.sset_other_offset = offset
                    with self.assertRaisesRegex(ValueError, "SSET not verified"):
                        rt.sample_roundtrip(1, rt.CAPS, "ROUNDTRIP", "S3200XL", self.record)

    def test_s3000xl_capture_uses_cset_length_one_and_reports_actual_restore(self):
        self.names.return_value = ["SINE", "SQUARE", "SAWTOOTH", "PULSE", "ROUNDTRIP"]
        self.sampler.sample_index = 4
        for length in (0, 1, 2):
            with self.subTest(length=length), patch.object(rt, "write_line"), \
                    patch.object(rt, "read_line", return_value=b"ERR invalid-trim-header"):
                self.sampler.sample = bytearray(S3000XL_SAMPLE)
                self.sampler.clear_length = length
                if length == 2:
                    with self.assertRaisesRegex(ValueError, "CSET not verified"):
                        rt.sample_roundtrip(1, rt.CAPS, "ROUNDTRIP", "S3000XL", self.record)
                    continue
                rt.sample_roundtrip(1, rt.CAPS, "ROUNDTRIP", "S3000XL", self.record)
                self.record.assert_called_with("sample-pass", frames=22628, pcm_unchanged=True,
                                               pcm_reference_matched=False,
                                               header_restored_exactly=length == 0,
                                               restored_diff_offsets=[44] if length else [],
                                               inactive_loop1_length_before=0, inactive_loop1_length_after=length)
                self.assertIn(b"PCM 040000578000e4", self.sampler.commands)

    def test_sample_rejects_a_stereo_partner_address_before_writes(self):
        self.sampler.sample[136:138] = b"\x01\x02"
        with self.assertRaisesRegex(ValueError, "unpaired"):
            rt.sample_roundtrip(1, rt.CAPS, "ROUNDTRIP", "S3000XL", self.record)
        self.assertFalse(any(b"SET " in c for c in self.sampler.commands))

    def test_clear_only_accepts_panel_at_16_and_preserves_play_mode_and_trim(self):
        self.sampler.sample = bytearray(S3000XL_SAMPLE)
        self.sampler.sample[19], self.sampler.sample[38] = 2, 16
        self.sampler.sample[86:90] = bytes.fromhex("64580004")
        original = bytes(self.sampler.sample)
        digest = hashlib.sha256(b"\x01\x80" * 22628).hexdigest()
        rt.clear_inactive_loop(1, rt.CAPS, "ROUNDTRIP", self.record, digest)
        self.assertEqual(bytes(self.sampler.sample), original[:38] + rt.CLEAR_LOOP + original[50:])
        self.assertEqual([c.split()[0] for c in self.sampler.commands if b"SET " in c], [b"CSET"])
        self.record.assert_called_with("clear-loop-pass", pcm_unchanged=True, previous_pcm_matched=True,
                                       pcm_sha256=digest, inactive_loop1_length=1)

    def test_clear_only_rejects_wrong_hash_or_active_dwell_without_writes(self):
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            rt.clear_inactive_loop(1, rt.CAPS, "ROUNDTRIP", self.record, "0" * 64)
        self.sampler.sample[96] = 1
        with self.assertRaisesRegex(ValueError, "all loop dwells off"):
            rt.clear_inactive_loop(1, rt.CAPS, "ROUNDTRIP", self.record)
        self.assertFalse(any(b"SET " in c for c in self.sampler.commands))

    def test_sample_requires_unique_name_and_pcm_match_before_first_write(self):
        self.names.return_value = ["ROUNDTRIP", "ROUNDTRIP"]
        with self.assertRaisesRegex(ValueError, "exactly one"):
            rt.sample_roundtrip(1, rt.CAPS, "ROUNDTRIP", "S2000", self.record)
        self.names.return_value = ["ROUNDTRIP"]
        with self.assertRaisesRegex(ValueError, "reference WAV"):
            rt.sample_roundtrip(1, rt.CAPS, "ROUNDTRIP", "S2000", self.record, bytes(1602))
        self.assertFalse(any(b"SET " in c for c in self.sampler.commands))

    def test_negative_test_stops_before_loop_if_firmware_accepts_invalid_trim(self):
        with patch.object(rt, "write_line"), patch.object(rt, "read_line", return_value=b"OK f04700164800f7"):
            with self.assertRaisesRegex(ValueError, "unexpected rejection"):
                rt.sample_roundtrip(1, rt.CAPS, "ROUNDTRIP", "S2000", self.record)
        self.assertEqual(sum(b"SET " in c for c in self.sampler.commands), 1)

    def test_group_and_program_edits_restore_only_after_verified_readback(self):
        original = (self.sampler.program[:], self.sampler.group[:])
        for field, value in (("attack", 70), ("zone2-pan", -25), ("lfo1-rate", 30), ("output-raw", 0)):
            rt.settings_roundtrip(1, rt.CAPS, field, value, self.record)
            self.assertEqual((self.sampler.program, self.sampler.group), original)
        self.assertEqual(sum(c.startswith(b"KSET ") for c in self.sampler.commands), 4)
        self.assertEqual(sum(c.startswith(b"PSET ") for c in self.sampler.commands), 4)

    def test_settings_failure_never_sends_restore_or_retry(self):
        for failure in ("nack", "corrupt"):
            with self.subTest(failure=failure):
                self.sampler.commands.clear()
                self.sampler.nack = failure == "nack"
                self.sampler.corrupt = failure == "corrupt"
                with self.assertRaisesRegex(ValueError, "no retry or rollback"):
                    rt.settings_roundtrip(1, rt.CAPS, "attack", 70, self.record)
                self.assertEqual(sum(c.startswith(b"KSET ") for c in self.sampler.commands), 1)

    def test_settings_requires_capability_and_valid_velocity_before_write(self):
        with self.assertRaisesRegex(ValueError, "WRITECAPS requires"):
            rt.settings_roundtrip(1, {"READCAPS": rt.CAPS["READCAPS"]}, "attack", 70, self.record)
        self.sampler.group[0x47] = 60
        with self.assertRaisesRegex(ValueError, "velocity interval"):
            rt.settings_roundtrip(1, rt.CAPS, "zone2-velocity-low", 61, self.record)
        self.assertFalse(any(b"SET " in c for c in self.sampler.commands))

    def test_timeout_after_send_does_not_retry_or_restore(self):
        def timed_out(fd, command):
            reply = self.sampler.exchange(fd, command)
            if command.startswith(b"KSET "):
                raise TimeoutError("missing ACK")
            return reply

        with patch.object(rt, "exchange", side_effect=timed_out):
            with self.assertRaisesRegex(ValueError, "missing ACK.*no retry or rollback"):
                rt.settings_roundtrip(1, rt.CAPS, "attack", 70, self.record)
        self.assertEqual(self.sampler.group[12], 70)
        self.assertEqual(sum(c.startswith(b"KSET ") for c in self.sampler.commands), 1)

    def test_no_apply_is_read_only_even_when_firmware_advertises_all_writes(self):
        args = argparse.Namespace(apply=False, mode="settings", sample="ROUNDTRIP",
                                  program=rt.WORK_NAME, field="attack", keygroup=0)
        with patch.object(rt, "query") as query, patch.object(rt, "write_line"), \
                patch.object(rt, "read_line", side_effect=list(rt.CAPS.values())):
            rt.run(1, args, self.record, None)
        query.assert_called_once_with(1, ping_only=True)
        self.assertEqual(set(self.sampler.commands), {b"STAT", b"PLIST", b"PDAT 00", b"KDAT 0000", b"SDAT 0000"})

    def test_arbitrary_program_and_nonzero_keygroup_writes(self):
        index, kg, name = 130, 1, "OTHER"
        caps = {**rt.CAPS, **dict(rt.EDIT_CAPS.values())}
        program = bytearray(self.sampler.program)
        program[3:15] = name_bytes(name)
        program[19:21] = bytes((70, 90))
        program[42] = 2
        group = bytearray(self.sampler.group)
        sibling = bytes(self.sampler.group)
        writes = []
        reads = []

        def exchange(_, cmd):
            reads.append(cmd)
            if cmd == b"PLIST":
                return sysex(3, b"\x03\x01" + name_bytes("FILLER") * index + name_bytes(name))
            if cmd in (b"PDAT 82", b"KDAT 8200", b"KDAT 8201"):
                is_group = cmd.startswith(b"KDAT")
                raw = (group if cmd.endswith(b"01") else sibling) if is_group else program
                prefix = b"\x02\x08" + (bytes((int(cmd[-2:], 16),)) if is_group else b"")
                return sysex(9 if is_group else 7, prefix + bytes(n for byte in raw for n in (byte & 15, byte >> 4)))
            if cmd == b"STAT" or cmd.startswith(b"SDAT "):
                return self.sampler.exchange(_, cmd)
            op, data = cmd.split()
            raw = bytes.fromhex(data.decode())
            if op == b"KSET":
                self.assertEqual(raw[:3], b"\x02\x01\x01")
                prefix, header = 3, group
            else:
                self.assertEqual(op, b"PSET")
                self.assertEqual(raw[:2], b"\x02\x01")
                prefix, header = 2, program
            header[:] = bytes(lo | hi << 4 for lo, hi in zip(raw[prefix::2], raw[prefix + 1::2]))
            writes.append(op)
            return sysex(0x16, b"\0")

        with patch.object(rt, "exchange", side_effect=exchange):
            with self.assertRaisesRegex(ValueError, "KSETCAPS requires"):
                rt.settings_roundtrip(1, rt.CAPS, "attack", 70, self.record, program_name=name, keygroup=kg)
            with self.assertRaisesRegex(ValueError, "outside the Program"):
                rt.settings_roundtrip(1, caps, "attack", 70, self.record, program_name=name, keygroup=2)
            self.assertEqual(writes, [])
            rt.settings_roundtrip(1, caps, "attack", 70, self.record, program_name=name, keygroup=kg)
            self.assertEqual(group, self.sampler.group)
            reads.clear()
            rt.settings_roundtrip(1, caps, "program-level", 80, self.record, program_name=name, retain=True)
            self.assertFalse(any(cmd.startswith(b"KDAT ") for cmd in reads))
            self.assertEqual((program[25], program[42]), (80, 2))
            self.assertEqual(writes, [b"KSET", b"KSET", b"PSET"])
            baseline = bytes(program)
            writes.clear()
            with self.assertRaisesRegex(ValueError, "PSETCAPS2 requires"):
                rt.suite(1, rt.CAPS, "ROUNDTRIP", "CD3000XL", self.record, None, apply=True,
                         phase="settings", program_name=name, keygroup=kg)
            self.assertFalse(writes)
            rt.suite(1, caps, "ROUNDTRIP", "CD3000XL", self.record, None, apply=False,
                     phase="settings", program_name=name, keygroup=kg)
            self.assertFalse(writes)
            args = argparse.Namespace(mode="suite", phase="settings", sample="ROUNDTRIP", program=name,
                                      keygroup=kg, model="CD3000XL", apply=True)
            with patch.object(rt, "query"), patch.object(rt, "write_line") as send, \
                    patch.object(rt, "read_line", side_effect=list(caps.values())):
                rt.run(1, args, self.record, None)
            self.assertIn(b"PSETCAPS2\n", [call.args[1] for call in send.call_args_list])
            self.assertIn(b"KSETCAPS\n", [call.args[1] for call in send.call_args_list])
            self.assertIn(b"PSET", writes)
            self.assertIn(b"KSET", writes)
            self.assertEqual(bytes(program), baseline)
            self.assertEqual(group[12], sibling[12])
            self.record.assert_any_call("suite-settings-target-verified", program=name, program_index=index,
                                        keygroup=kg, sibling_keygroups_unchanged=[0])


class XsetNormalizationTest(unittest.TestCase):
    def test_xl_loop_coefficients_follow_rom_word_order_and_early_exit(self):
        for length, expected in ((750 << 16, "007d6000"), (751 << 16, "e05d8000"), (5657 << 16, "64580004"),
                                 ((2 << 16) + 32768, "00280100"), (17 << 4, "11000100"),
                                 (0, "00005678"), ((0x3fff0002 << 4), "00005678")):
            with self.subTest(length=length):
                self.assertEqual(rt.xl_loop_coefficients(length, bytes.fromhex("12345678")), bytes.fromhex(expected))

    def test_xset_verifies_each_active_loop_and_preserves_inactive_pairs(self):
        before = bytes(192)
        target = bytearray(before)
        target[19] = 1
        for i in range(4):
            offset = 38 + i * 12
            target[offset + 4:offset + 10] = (((2 + i) << 16) + 32768).to_bytes(6, "little")
            target[offset + 10] = 1
        actual = target[:]
        for i, words in enumerate(("00280100", "00380100", "00480100", "00580100")):
            offset = 86 + i * 12
            actual[offset:offset + 4] = bytes.fromhex(words)
        self.assertEqual(rt.xset_expected(before, target, actual), actual)
        self.assertEqual(rt.xset_expected(before, target, target), target)
        for offset in (86, 99, 112, 125, 132):
            corrupt = actual[:]
            corrupt[offset] ^= 1
            self.assertNotEqual(rt.xset_expected(before, target, corrupt), corrupt)
        restored = actual[:]
        restored[19] = 3
        restored[38:86] = bytes(48)
        self.assertEqual(rt.xset_expected(actual, restored, restored), restored)

    def test_mode_change_with_no_active_loops_does_not_accept_arbitrary_words(self):
        before = bytes(192)
        target = before[:19] + b"\x01" + before[20:]
        actual = bytearray(target)
        for slot in range(86, 134, 12):
            actual[slot+1] = 1
        self.assertEqual(rt.xset_expected(before, target, actual), target)
        self.assertEqual(rt.xset_expected(target, target, actual), target)
        for offset in (38, 43, 96, 104, 136):
            corrupt = actual.copy()
            corrupt[offset] ^= 1
            self.assertNotEqual(rt.xset_expected(before, target, corrupt), corrupt)


class MultiSuiteTest(unittest.TestCase):
    def test_cli_reminds_operator_before_connecting_for_program_assignment(self):
        modes = ((["multi-assignment"], True), (["multi-assignment", "1", "NEW", "--apply"], True),
                 (["suite", "--sample", "ROUNDTRIP", "--phase", "settings", "--multi-part", "1", "--multi-program", "NEW",
                   "--multi-via-scsi", "--apply"], True),
                 (["suite", "--sample", "ROUNDTRIP", "--phase", "settings", "--multi-part", "1"], False), (["baseline"], False))
        for args, expects_notice in modes:
            with self.subTest(args=args), TemporaryDirectory() as directory:
                report = Path(directory) / "report.jsonl"
                argv = ["roundtrip", "/dev/unused", "--model", "S3000XL", "--report", str(report), *args]
                with patch.object(rt.sys, "argv", argv), patch.object(rt.sys, "stderr", new_callable=StringIO) as stderr, \
                        patch.object(rt.sys, "stdout", new_callable=StringIO), patch.object(rt, "run"), \
                        patch("bluescsi_akai_info.read_info", return_value={"os_version": "1.52", "stat_version_raw": [52, 16]}), \
                        patch.object(rt, "serial_port") as serial:
                    def connect(port):
                        self.assertEqual("select Multi mode" in stderr.getvalue(), expects_notice)
                        return serial.return_value

                    serial.side_effect = connect
                    self.assertEqual(rt.main(), 0)
                    serial.assert_called_once_with("/dev/unused")
                events = [json.loads(line) for line in report.read_text().splitlines()]
                self.assertEqual(events[0]["os_version"], "1.52")
                self.assertEqual(events[0]["os_version_source"], "STAT")
                self.assertEqual([event["event"] for event in events],
                                 ["start", "multi-mode-required"] if expects_notice else ["start"])

    def test_failed_assignment_reports_actual_target_and_other_parts_without_retry(self):
        baseline = {i: bytes(192) for i in range(16)}
        baseline[0] = bytes(3) + rt.multi.encode_name("OLD") + b"\0\x01" + bytes(175)
        for outcome in ("unchanged", "wrong-part", "late-match", "read-error"):
            with self.subTest(outcome=outcome):
                record = Mock()
                state = baseline.copy()

                def assign(*args, **kwargs):
                    if outcome in ("wrong-part", "late-match"):
                        i = 1 if outcome == "wrong-part" else 0
                        state[i] = state[i][:3] + rt.multi.encode_name("NEW") + state[i][15:]
                    if outcome == "read-error":
                        state.clear()
                    raise ValueError("multi-assignment-readback-mismatch")

                def read(fd, i):
                    if not state:
                        raise OSError("disconnected")
                    return state[i]

                with patch.object(rt.multi, "assign_program", side_effect=assign) as send, \
                        patch.object(rt.multi, "read_block", side_effect=read), \
                        self.assertRaisesRegex(ValueError, "multi-assignment-readback-mismatch"):
                    rt.run_multi_steps(1, record, (0, baseline, {}, "NEW", "OLD", None, True))
                send.assert_called_once()
                intent, diagnostic = record.call_args_list
                self.assertEqual(intent.kwargs["channel_raw"], 1)
                if outcome == "read-error":
                    self.assertEqual(diagnostic.args[0], "multi-assign-diagnostic-error")
                    self.assertEqual(diagnostic.kwargs["message"], "disconnected")
                else:
                    self.assertEqual(diagnostic.args[0], "multi-assign-diagnostic")
                    self.assertEqual(diagnostic.kwargs["actual_channel_raw"], 1)
                    self.assertEqual(diagnostic.kwargs["actual_program"], "NEW" if outcome == "late-match" else "OLD")
                    self.assertEqual(diagnostic.kwargs["target_assignment_unchanged"], outcome != "late-match")
                    self.assertEqual(diagnostic.kwargs["target_assignment_matches"], outcome == "late-match")
                    self.assertEqual(diagnostic.kwargs["other_parts_changed"], [2] if outcome == "wrong-part" else [])

    def test_provision_assignment_automatically_and_only_delete_after_verified_restore(self):
        for outcome in ("preview", "success", "failed-restore", "failed-change", "empty"):
            with self.subTest(outcome=outcome):
                names = ["TEST PROGRAM"]
                block = bytearray(192)
                block[42] = 4
                parts = {i: bytes(3) + b"\x0a" * 12 + bytes((0, i)) + bytes(175) for i in range(16)}
                parts[rt.multi.HEADER] = bytes(32)
                if outcome != "empty":
                    parts[1] = parts[1][:3] + rt.multi.encode_name(names[0]) + parts[1][15:]
                baseline = parts.copy()
                record = Mock()

                def operation(fd, op, name, template=None, *, apply=False, midi_number=None):
                    self.assertEqual(name, "BS RT 000")
                    if op == "create":
                        self.assertEqual((template, midi_number), ("TEST PROGRAM", 1))
                        if apply:
                            names.insert(0, name)
                    else:
                        self.assertTrue(apply)
                        self.assertEqual(parts, baseline)
                        names.remove(name)

                def assign(fd, index, name, midi_id=None, *, apply, via_scsi):
                    self.assertEqual((index, midi_id, apply, via_scsi), (1, None, True, True))
                    if outcome == "failed-restore" and name == "TEST PROGRAM":
                        raise ValueError("restore failed")
                    if outcome == "failed-change":
                        raise ValueError("change failed")
                    parts[index] = parts[index][:3] + rt.multi.encode_name(name) + parts[index][15:]
                    return {"applied": True}

                with patch.object(rt.multi, "require_cap"), patch.object(rt.multi, "program_list", side_effect=lambda fd: names.copy()), \
                        patch.object(rt.multi, "program_header", return_value=block), \
                        patch.object(rt.multi, "read_block", side_effect=lambda fd, i: parts[i]), \
                        patch.object(rt, "program_operation", side_effect=operation) as ops, \
                        patch.object(rt.multi, "assign_program", side_effect=assign) as assignment:
                    if outcome in ("empty", "failed-restore", "failed-change"):
                        with self.assertRaisesRegex(ValueError, {"empty": "No restorable Part", "failed-restore": "Cleanup not verified",
                                                                "failed-change": "Cleanup verified"}[outcome]):
                            rt.provision_multi_assignment(1, record, apply=True)
                    else:
                        rt.provision_multi_assignment(1, record, apply=outcome == "success")
                        self.assertEqual(parts, baseline)
                    self.assertEqual([call.args[1] for call in ops.call_args_list], {
                        "empty": [], "preview": ["create"], "success": ["create", "create", "delete"],
                        "failed-change": ["create", "create", "delete"],
                        "failed-restore": ["create", "create"]}[outcome])
                    if outcome in ("empty", "preview"):
                        assignment.assert_not_called()
                    if outcome == "success":
                        record.assert_called_with("multi-fixture-pass", part=2, temporary_program="BS RT 000",
                                                  restored=True, temporary_program_removed=True)
                    self.assertEqual("BS RT 000" in names, outcome == "failed-restore")

    def test_assignment_falls_back_to_empty_part_without_overwriting_or_deleting(self):
        for apply in (False, True):
            with self.subTest(apply=apply):
                names = ["ORIGINAL", "DUPLICATE"]
                block = bytearray(192)
                block[42] = 1  # Both resident Programs have Program number 0.
                parts = {i: bytes(3) + b"\x0a" * 12 + bytes((0, i)) + bytes(175) for i in range(16)}
                parts[rt.multi.HEADER] = bytes(32)
                parts[0] = parts[0][:3] + rt.multi.encode_name(names[0]) + parts[0][15:]
                original = parts[0]
                record = Mock()

                def create(fd, operation, name, template, *, apply=False, midi_number=None):
                    self.assertEqual((operation, name, template, midi_number), ("create", "BS RT 000", "ORIGINAL", 1))
                    if apply:
                        names.append(name)

                def assign(fd, index, name, *, via_scsi, apply, empty_only):
                    self.assertEqual((index, name, via_scsi, apply, empty_only), (1, "BS RT 000", True, True, True))
                    parts[index] = parts[index][:3] + rt.multi.encode_name(name) + parts[index][15:]
                    return {"applied": True}

                with patch.object(rt.multi, "require_cap"), patch.object(rt.multi, "program_list", side_effect=lambda fd: names.copy()), \
                        patch.object(rt.multi, "program_header", return_value=block), \
                        patch.object(rt.multi, "read_block", side_effect=lambda fd, i: parts[i]), \
                        patch.object(rt, "program_operation", side_effect=create) as ops, \
                        patch.object(rt.multi, "assign_program", side_effect=assign) as assignment:
                    rt.provision_multi_assignment(1, record, apply=apply, allow_empty=True)
                self.assertEqual(parts[0], original)
                self.assertEqual("BS RT 000" in names, apply)
                self.assertEqual(ops.call_count, 2 if apply else 1)
                self.assertEqual(assignment.call_count, int(apply))
                if apply:
                    record.assert_called_with("multi-fixture-retained", part=2, program="BS RT 000",
                                              restored=False, other_parts_unchanged=True)
                else:
                    self.assertTrue(record.call_args.kwargs["retain_assignment"])

    def test_multi_plan_and_verified_restore_with_independent_readback(self):
        from test_bluescsi_akai_multi import frame

        baseline = {i: bytes(32 if i == rt.multi.HEADER else 192) for i in (rt.multi.HEADER, *range(16))}
        state = baseline.copy()
        record = Mock()

        def write(fd, command):
            args = bytes.fromhex(command[5:].decode())
            target, offset = args[:2]
            self.assertEqual(target, 1)
            self.assertEqual(args[2:-1], state[target])
            state[target] = args[2:2+offset] + args[-1:] + args[3+offset:-1]
            return frame(target, state[target])

        with patch.object(rt.multi, "require_cap") as caps, \
                patch.object(rt.multi, "read_block", side_effect=lambda fd, target: state[target]), \
                patch.object(rt, "exchange", side_effect=write) as exchange:
            preview = rt.multi_plan(1, record, 2, True, False, None, None, apply=False)
            exchange.assert_not_called()
            caps.assert_called_once_with(1, b"MULTICAPS", b"AKAI-MULTI-READ-1")
            self.assertEqual(list(preview[2]), ["transpose", "tune-cents", "output-raw"])
            plan = rt.multi_plan(1, record, 2, True, True, None, None, apply=True)
            caps.assert_called_with(1, b"MROUTCAPS", b"AKAI-MULTI-ROUTING-1")
            rt.run_multi_steps(1, record, plan)
            self.assertEqual(exchange.call_count, 10)
            self.assertEqual(state, baseline)
        record.assert_called_with("multi-suite-pass", part=2, fields=list(plan[2]), program_assignment=False,
                                  restored=True, other_parts_unchanged=True, audio_verified=False)

    def test_multi_assignment_change_and_restore_and_failure_stops(self):
        record = Mock()
        baseline = {1: bytes(192)}
        with patch.object(rt.multi, "read_block", return_value=baseline[1]), \
                patch.object(rt.multi, "assign_program", return_value={"applied": True}) as assign:
            rt.run_multi_steps(1, record, (1, baseline, {}, "NEW", "OLD", 123, False))
            self.assertEqual([c.args[2] for c in assign.call_args_list], ["NEW", "OLD"])
            assign.reset_mock()
            with patch.object(rt, "exchange", return_value=b"bad") as write, self.assertRaises(ValueError):
                rt.run_multi_steps(1, record, (1, baseline, {"transpose": (0x4b, 5)}, "NEW", "OLD", 123, False))
            write.assert_called_once()
            assign.assert_not_called()

    def test_scsi_assignment_only_does_not_use_midi_or_edit_part_fields(self):
        baseline = {i: bytes(32 if i == rt.multi.HEADER else 192) for i in (rt.multi.HEADER, *range(16))}
        baseline[1] = baseline[1][:3] + rt.multi.encode_name("OLD") + baseline[1][15:]
        for outcome in ("preview", "success", "failure", "empty", "same"):
            with self.subTest(outcome=outcome):
                state = baseline.copy()
                if outcome == "empty":
                    state[1] = state[1][:3] + b"\x0a" * 12 + state[1][15:]
                record = Mock()

                def assign(fd, part, name, destination, *, apply=False, via_scsi=False):
                    self.assertEqual((fd, part, destination, via_scsi), (1, 1, None, True))
                    if apply:
                        if outcome == "failure":
                            raise ValueError("assignment failed")
                        state[part] = state[part][:3] + rt.multi.encode_name(name) + state[part][15:]
                    return {"applied": apply}

                with patch.object(rt.multi, "require_cap") as cap, patch.object(rt.multi, "midi") as midi, \
                        patch.object(rt.multi, "read_block", side_effect=lambda fd, target: state[target]), \
                        patch.object(rt.multi, "assign_program", side_effect=assign) as assignment, \
                        patch.object(rt, "exchange") as exchange:
                    if outcome in ("empty", "same"):
                        message = "Part 2 is unassigned" if outcome == "empty" else "Part 2 is already assigned to 'OLD'"
                        with self.assertRaisesRegex(ValueError, message):
                            rt.multi_plan(1, record, 2, False, False, "NEW" if outcome == "empty" else "OLD", None, apply=True,
                                          via_scsi=True, assignment_only=True)
                        assignment.assert_not_called()
                    else:
                        plan = rt.multi_plan(1, record, 2, False, False, "NEW", None, apply=outcome != "preview",
                                             via_scsi=True, assignment_only=True)
                        self.assertFalse(plan[2])
                        if outcome == "success":
                            rt.run_multi_steps(1, record, plan)
                            self.assertEqual(state, baseline)
                        elif outcome == "failure":
                            with self.assertRaisesRegex(ValueError, "assignment failed"):
                                rt.run_multi_steps(1, record, plan)
                        self.assertEqual([c.args[2] for c in assignment.call_args_list if c.kwargs.get("apply")],
                                         {"preview": [], "success": ["NEW", "OLD"], "failure": ["NEW"]}[outcome])
                    self.assertEqual([c.args[1] for c in cap.call_args_list],
                                     [b"MULTICAPS"] + ([] if outcome == "preview" else [b"MASGCAPS"]))
                    midi.assert_not_called()
                    exchange.assert_not_called()


if __name__ == "__main__":
    unittest.main()