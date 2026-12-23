import asyncio
from contextlib import nullcontext, redirect_stderr, redirect_stdout
from io import StringIO
import json
import socket
import sys
import time
from types import SimpleNamespace
import unittest
from unittest.mock import AsyncMock, MagicMock, call, patch

from bluescsi_akai_passthrough import Akai, NO_SAMPLE_HEADER, main, operate, run, sample_sysex, septets, split_upload, transfer_cdb
from bluescsi_akai_info import parse_sample
from bluescsi_akai_list import encode_name
from bluescsi_scsi_bridge import (CAPS_TAG, FULL_IN_FLAG, MAX_PCM_64_DATA_IN, MAX_PCM_DATA_IN, PCM_64_FLAGS,
                                 PCM_64_READ_CDB, PCM_IN_32_TAG, PCM_IN_64_TAG, PCM_IN_FLAG, PCM_IN_TAG,
                                 USB_IN_FLAG, USB_IN_REPLY_FLAG, USB_IN_TAG,
                                 BridgeError, Command, REPLY, REQUEST, Reply, ScsiBridge)


def sample_header_reply(index, name, *, tag=3, sspair=0xffff):
    raw = bytearray(192)
    raw[:3] = bytes((3, 1, 60))
    raw[0] = tag
    raw[3:15] = encode_name(name)
    raw[15], raw[19] = 0x80, 3
    raw[136:138] = sspair.to_bytes(2, "little")
    nibbles = bytearray(2 * len(raw))
    nibbles[::2] = bytes(byte & 15 for byte in raw)
    nibbles[1::2] = bytes(byte >> 4 for byte in raw)
    return bytes.fromhex("f047000b48") + septets(index, 2) + nibbles + b"\xf7"


class UploadCliTests(unittest.TestCase):
    def test_empty_port_is_rejected_before_opening_device(self):
        with patch.object(sys, "argv", ["cli", "", "list"]), \
                patch("bluescsi_akai_passthrough.serial_port") as port, \
                redirect_stderr(StringIO()) as errors:
            self.assertEqual(main(), 1)
            port.assert_not_called()
            self.assertIn("Port must not be empty", errors.getvalue())
            self.assertNotIn("No such file or directory", errors.getvalue())

    def test_fast_read_preset_sets_exact_download_and_benchmark_options(self):
        from bluescsi_akai_passthrough import FAST_READ_BLOCK, FAST_READ_PIPELINE, FAST_READ_WINDOW
        import bluescsi_akai_passthrough as passthrough
        for action, tail in (("download", ["0", "out.wav"]), ("benchmark", ["0", "ref.wav"])):
            with self.subTest(action=action):
                seen = []

                async def capture(args):
                    seen.append(args)

                with patch.object(sys, "argv", ["cli", "port", "--hybrid", action, *tail, "--fast-read"]), \
                        patch.object(passthrough, "run", side_effect=capture), \
                        redirect_stdout(StringIO()):
                    self.assertEqual(main(), 0)
                args = seen[0]
                self.assertEqual((args.window_bytes, args.block_bytes, args.pipeline, args.pcm_in),
                                 (FAST_READ_WINDOW, FAST_READ_BLOCK, FAST_READ_PIPELINE, True))
                self.assertEqual((args.window_bytes, args.block_bytes, args.pipeline),
                                 (512 * 1024, 32 * 1024, 2))
        for action, tail, flag in (
            ("download", ["0", "out.wav"], ["--fast-read", "--block-bytes", "16384"]),
            ("download", ["0", "out.wav"], ["--fast-read", "--window-bytes", "65536"]),
            ("download", ["0", "out.wav"], ["--fast-read", "--pipeline", "4"]),
            ("benchmark", ["0", "ref.wav"], ["--fast-read", "--discard", "chunked"]),
        ):
            with self.subTest(flag=flag), patch.object(sys, "argv", ["cli", "port", action, *tail, *flag]), \
                    redirect_stderr(StringIO()):
                with self.assertRaises(SystemExit) as raised:
                    main()
                self.assertEqual(raised.exception.code, 2)

    def test_explicit_64k_options_are_accepted_and_fast_read_stays_32k(self):
        import bluescsi_akai_passthrough as passthrough
        for action, tail in (("download", ["0", "out.wav"]), ("benchmark", ["0", "ref.wav"])):
            seen = []

            async def capture(args):
                seen.append(args)

            with self.subTest(action=action), \
                    patch.object(sys, "argv", ["cli", "port", "--hybrid", action, *tail, "--pcm-in",
                                               "--block-bytes", "65536", "--window-bytes", "524288",
                                               "--pipeline", "2"]), \
                    patch.object(passthrough, "run", side_effect=capture), \
                    redirect_stdout(StringIO()):
                self.assertEqual(main(), 0)
            args = seen[0]
            self.assertEqual((args.window_bytes, args.block_bytes, args.pipeline, args.pcm_in),
                             (524288, 65536, 2, True))
        with patch.object(sys, "argv", ["cli", "port", "--hybrid", "download", "0", "out.wav",
                                        "--fast-read", "--block-bytes", "65536"]), \
                redirect_stderr(StringIO()):
            with self.assertRaises(SystemExit) as raised:
                main()
            self.assertEqual(raised.exception.code, 2)

    def test_experimental_window_bytes_accepted_only_with_pcm_in(self):
        import bluescsi_akai_passthrough as passthrough
        for action, tail in (("download", ["0", "out.wav"]), ("benchmark", ["0", "ref.wav"])):
            for window in (1024 * 1024, 2 * 1024 * 1024):
                with self.subTest(action=action, window=window):
                    seen = []

                    async def capture(args):
                        seen.append(args)

                    with patch.object(sys, "argv", ["cli", "port", "--hybrid", action, *tail,
                                                   "--pcm-in", "--window-bytes", str(window)]), \
                            patch.object(passthrough, "run", side_effect=capture), \
                            redirect_stdout(StringIO()):
                        self.assertEqual(main(), 0)
                    self.assertEqual((seen[0].window_bytes, seen[0].pcm_in), (window, True))

    def test_experimental_windows_and_readback_limits_rejected_before_connecting(self):
        cases = (
            ("download", ["0", "out.wav"], ["--window-bytes", "1048576"], "requires --pcm-in"),
            ("download", ["0", "out.wav"], ["--window-bytes", "2097152"], "requires --pcm-in"),
            ("benchmark", ["0", "ref.wav"], ["--window-bytes", "1048576"], "requires --pcm-in"),
            ("benchmark", ["0", "ref.wav"], ["--window-bytes", "2097152"], "requires --pcm-in"),
            ("benchmark", ["0", "ref.wav"], ["--window-bytes", "2097152", "--discard", "full"],
             "requires --pcm-in"),
            ("download", ["0", "out.wav"], ["--fast-read", "--window-bytes", "1048576"],
             "--fast-read requires"),
            ("download", ["0", "out.wav"], ["--window-bytes", "4194304"], None),
            ("benchmark", ["0", "ref.wav"], ["--window-bytes", "4194304"], None),
            ("upload", ["TEST", "test.wav", "--apply"], ["--readback-window-bytes", "1048576"], None),
            ("upload", ["TEST", "test.wav", "--apply"], ["--readback-window-bytes", "2097152"], None),
            ("upload", ["TEST", "test.wav", "--apply"], ["--readback-window-bytes", "4194304"], None),
        )
        for action, tail, flags, message in cases:
            with self.subTest(action=action, flags=flags), \
                    patch.object(sys, "argv", ["cli", "port", "--hybrid", action, *tail, *flags]), \
                    patch("bluescsi_akai_passthrough.serial_port") as port, \
                    redirect_stderr(StringIO()) as errors:
                with self.assertRaises(SystemExit) as raised:
                    main()
                self.assertEqual(raised.exception.code, 2)
                port.assert_not_called()
                if message is not None:
                    self.assertIn(message, errors.getvalue())

    def test_operate_rejects_experimental_window_without_pcm_in_before_probe(self):
        bridge = AsyncMock()
        args = SimpleNamespace(action="benchmark", target=6, index=0, reference="ref.wav", runs=1,
                               pipeline=2, window_bytes=2 * 1024 * 1024, block_bytes=65536,
                               timing=False, discard=None, pcm_in=False)
        with self.assertRaisesRegex(ValueError, "requires --pcm-in"):
            asyncio.run(operate(args, bridge, None))
        bridge.probe.assert_not_awaited()
        bridge.probe_pcm_in.assert_not_awaited()

    def test_cp64_preflight_rejects_missing_cp64_before_sampler_access(self):
        bridge = AsyncMock()
        bridge.probe_pcm_in.return_value = False
        args = SimpleNamespace(action="download", target=6, index=0, wav="out.wav", pipeline=2,
                               window_bytes=512 * 1024, block_bytes=65536, pcm_in=True)
        with self.assertRaisesRegex(ValueError, "65536-byte streaming PCM READ requires compatible firmware and PIO"):
            asyncio.run(operate(args, bridge, None))
        bridge.probe.assert_awaited_once()
        bridge.probe_pcm_in.assert_awaited_once_with(full=True)
        bridge.batch.assert_not_awaited()

    def test_fast_read_preflight_rejects_missing_32k_pcm_in_before_sampler_access(self):
        bridge = AsyncMock()
        bridge.probe_pcm_in.return_value = False
        args = SimpleNamespace(action="download", target=6, index=0, wav="out.wav", pipeline=2,
                               window_bytes=512 * 1024, block_bytes=32768, pcm_in=True)
        with self.assertRaisesRegex(ValueError, "32768-byte streaming PCM READ requires compatible firmware and PIO"):
            asyncio.run(operate(args, bridge, None))
        bridge.probe.assert_awaited_once()
        bridge.probe_pcm_in.assert_awaited_once_with(extended=True)
        bridge.batch.assert_not_awaited()

    def test_bad_wav_does_not_open_port_or_warn_about_partial_write(self):
        command = ["cli", "port", "--hybrid", "upload", "TEST", "bad.wav", "--apply"]
        with patch.object(sys, "argv", command), patch("bluescsi_akai_passthrough.serial_port") as port, \
                patch("bluescsi_akai_passthrough.read_wav", side_effect=ValueError("Truncated WAV")), \
                redirect_stderr(StringIO()) as errors:
            self.assertEqual(main(), 1)
            port.assert_not_called()
            self.assertEqual(errors.getvalue(), "Error: Truncated WAV\n")

    def test_readback_comparison_stays_in_text_and_checks_tail(self):
        pcm = bytes(range(251)) * 262
        frames = len(pcm) // 2
        header = dict(name="TEST", frames=frames, sample_rate_hz=44100, stereo_partner_address_raw=0xffff)
        command = ["cli", "port", "--hybrid", "benchmark-readback", "0", "ref.wav", "--runs", "2"]
        for corrupt, flags in ((False, []), (True, []), (False, ["--request-kib", "64"])):
            with self.subTest(corrupt=corrupt, flags=flags), patch.object(sys, "argv", command + flags), \
                    patch("bluescsi_akai_passthrough.serial_port", return_value=nullcontext(12)), \
                    patch("bluescsi_akai_passthrough.fcntl.ioctl"), \
                    patch("bluescsi_akai_passthrough.read_wav", return_value=(44100, frames, pcm)), \
                    patch("bluescsi_akai_passthrough.write_line") as write, \
                    patch("bluescsi_akai_passthrough.read_line", return_value=b"AKAI-BULK-STREAM-TIMED-1"), \
                    patch("bluescsi_akai_passthrough.exchange") as exchange, \
                    patch("bluescsi_akai_passthrough.parse_sample", return_value=header), \
                    patch("bluescsi_akai_passthrough.read_binary_stream") as read, \
                    redirect_stderr(StringIO()) as errors, redirect_stdout(StringIO()) as output:
                def payload(fd, slot, offset, count, *, wide, pcm_times):
                    self.assertTrue(wide)
                    pcm_times.append(50)
                    data = pcm[2 * offset:2 * (offset + count)]
                    if corrupt and offset == 32768:
                        return data[:3] + bytes([data[3] ^ 4]) + data[4:]
                    return data

                read.side_effect = payload
                self.assertEqual(main(), int(corrupt))
                write.assert_called_once_with(12, b"BPSRTCAPS\n", 2)
                exchange.assert_called_once_with(12, b"SDAT 0000")
                if corrupt:
                    self.assertIn("trial 1, 16 KiB, slot 0: PCM mismatch", errors.getvalue())
                    self.assertIn("first frame 32769, absolute byte 65539", errors.getvalue())
                    self.assertIn("XOR 0x04, 1 differing bytes (1 bits)", errors.getvalue())
                    self.assertEqual(read.call_count, 5)
                elif flags:
                    self.assertEqual([c.args[3] for c in read.call_args_list], [32768, frames - 32768] * 2)
                    self.assertNotIn("time saved", output.getvalue())
                else:
                    self.assertEqual([c.args[3] for c in read.call_args_list if not c.args[2]],
                                     [8192, 16384, 32768, 16384, 32768, 8192])
                    self.assertEqual(output.getvalue().count("median"), 3)

    def test_upload_defaults_to_split_and_requires_explicit_legacy_switch(self):
        command = ["cli", "test-port", "--hybrid", "upload", "TEST", "test.wav", "--apply"]
        fixture = (44100, 1, b"\0\0")
        for flags in ([], ["--split-control"], ["--legacy-direct"]):
            with self.subTest(flags=flags), patch.object(sys, "argv", command + flags), \
                    patch("bluescsi_akai_passthrough.read_wav", return_value=fixture), \
                    patch("bluescsi_akai_passthrough.serial_port", return_value=nullcontext(12)), \
                    patch("bluescsi_akai_passthrough.fcntl.ioctl"), \
                    patch("bluescsi_akai_passthrough.split_upload", new_callable=AsyncMock) as split, \
                    patch("bluescsi_akai_passthrough.operate", new_callable=AsyncMock) as direct, \
                    patch("bluescsi_akai_passthrough.write_line") as write, \
                    patch("bluescsi_akai_passthrough.read_line", return_value=b"OK SCP1-1"), \
                    redirect_stderr(StringIO()) as errors:
                self.assertEqual(main(), 0)
                if flags == ["--legacy-direct"]:
                    split.assert_not_awaited()
                    direct.assert_awaited_once()
                    write.assert_called_once_with(12, b"SCP1BEGIN\n", 2)
                    self.assertIn("deprecated", errors.getvalue())
                else:
                    split.assert_awaited_once()
                    direct.assert_not_awaited()
                    write.assert_not_called()
                    args, fd, pcm = split.await_args.args
                    self.assertEqual((fd, pcm), (12, fixture))
                    self.assertEqual((args.pipeline, args.block_bytes), (1, 65536))
                    self.assertTrue(args.stream_data_out and args.pio_data_out)


class LastTimingCliTests(unittest.TestCase):
    FIELDS = (
        "commands", "failed", "interrupted", "in_bytes", "out_bytes", "chunks",
        "boundaries", "dma_us", "decode_us", "rearm_us", "frame_wait_us",
        "frame_wait_count", "immediate_rearms", "bulk_commands", "bulk_bytes",
        "inner_gaps", "inner_us", "boundary_gaps", "boundary_us",
    )

    def line(self, **overrides):
        values = {name: index for index, name in enumerate(self.FIELDS, 1)}
        values.update(overrides)
        return b"SCP1LASTTIMING " + b" ".join(f"{k}={v}".encode() for k, v in values.items())

    def test_requires_hybrid_before_opening_port(self):
        with patch.object(sys, "argv", ["cli", "port", "last-timing"]), \
                patch("bluescsi_akai_passthrough.serial_port") as port, \
                redirect_stderr(StringIO()) as errors:
            with self.assertRaises(SystemExit) as raised:
                main()
        self.assertEqual(raised.exception.code, 2)
        port.assert_not_called()
        self.assertIn("last-timing requires --hybrid", errors.getvalue())

    def test_reads_only_last_timing_line_without_scp1_switch_or_probe(self):
        reply = self.line()
        command = ["cli", "port", "--hybrid", "last-timing"]
        with patch.object(sys, "argv", command), \
                patch("bluescsi_akai_passthrough.serial_port", return_value=nullcontext(12)), \
                patch("bluescsi_akai_passthrough.fcntl.ioctl"), \
                patch("bluescsi_akai_passthrough.write_line") as write, \
                patch("bluescsi_akai_passthrough.read_line", return_value=reply) as read, \
                patch("bluescsi_akai_passthrough.ScsiBridge") as bridge, \
                patch("bluescsi_akai_passthrough.operate", new_callable=AsyncMock) as operate_mock, \
                redirect_stdout(StringIO()) as output:
            self.assertEqual(main(), 0)
        self.assertEqual(output.getvalue(), reply.decode() + "\n")
        write.assert_called_once_with(12, b"SCP1LASTTIMING\n", 2)
        read.assert_called_once_with(12, 2)
        bridge.assert_not_called()
        operate_mock.assert_not_awaited()

    def test_json_accepts_reordered_fields_and_extras(self):
        fields = [(name, index) for index, name in enumerate(reversed(self.FIELDS), 1)]
        fields.append(("extra_metric", 0))
        reply = b"SCP1LASTTIMING " + b" ".join(f"{k}={v}".encode() for k, v in fields)
        command = ["cli", "port", "--hybrid", "last-timing", "--json"]
        with patch.object(sys, "argv", command), \
                patch("bluescsi_akai_passthrough.serial_port", return_value=nullcontext(12)), \
                patch("bluescsi_akai_passthrough.fcntl.ioctl"), \
                patch("bluescsi_akai_passthrough.write_line"), \
                patch("bluescsi_akai_passthrough.read_line", return_value=reply), \
                redirect_stdout(StringIO()) as output:
            self.assertEqual(main(), 0)
        result = json.loads(output.getvalue())
        self.assertEqual(result, {**dict(fields)})
        self.assertTrue(all(type(value) is int and value >= 0 for value in result.values()))

    def test_firmware_errors_and_malformed_replies_fail(self):
        cases = (
            b"ERR no-timing",
            b"ERR timing-disabled",
            b"ERR unknown-command",
            b"UNKNOWN",
            b"SCP1LASTTIMING " + b" ".join(f"{name}=-1".encode() for name in self.FIELDS),
            b"SCP1LASTTIMING commands=one",
            b"SCP1LASTTIMING commands=1 failed=1",
            b"SCP1LASTTIMING " + b" ".join(f"{name}=1".encode() for name in self.FIELDS[:-1]),
            b"SCP1LASTTIMING " + b" ".join(f"{name}=1".encode() for name in self.FIELDS)
            + b" commands=2",
        )
        for reply in cases:
            with self.subTest(reply=reply[:80]), \
                    patch.object(sys, "argv", ["cli", "port", "--hybrid", "last-timing"]), \
                    patch("bluescsi_akai_passthrough.serial_port", return_value=nullcontext(12)), \
                    patch("bluescsi_akai_passthrough.fcntl.ioctl"), \
                    patch("bluescsi_akai_passthrough.write_line"), \
                    patch("bluescsi_akai_passthrough.read_line", return_value=reply), \
                    redirect_stdout(StringIO()) as output, redirect_stderr(StringIO()) as errors:
                self.assertEqual(main(), 1)
                self.assertEqual(output.getvalue(), "")
                self.assertTrue(errors.getvalue().startswith("Error: "))
            if reply.startswith(b"ERR "):
                self.assertIn(reply.decode(), errors.getvalue())

    def test_timeout_is_reported_without_scp1_operations(self):
        with patch.object(sys, "argv", ["cli", "port", "--hybrid", "last-timing"]), \
                patch("bluescsi_akai_passthrough.serial_port", return_value=nullcontext(12)), \
                patch("bluescsi_akai_passthrough.fcntl.ioctl"), \
                patch("bluescsi_akai_passthrough.write_line") as write, \
                patch("bluescsi_akai_passthrough.read_line", side_effect=TimeoutError("No complete reply from BlueSCSI")), \
                redirect_stdout(StringIO()) as output, redirect_stderr(StringIO()) as errors:
            self.assertEqual(main(), 1)
        self.assertEqual(output.getvalue(), "")
        self.assertIn("No complete reply from BlueSCSI", errors.getvalue())
        write.assert_called_once_with(12, b"SCP1LASTTIMING\n", 2)


class HybridTests(unittest.IsolatedAsyncioTestCase):
    async def test_split_upload_prepares_then_sends_only_pcm_and_checks_cdc_readback(self):
        args = SimpleNamespace(hybrid=True, target=6, pipeline=1, block_bytes=65536, stream_data_out=True,
                               pio_data_out=True, readback_window_bytes=16384, name="TEST", timing=True)
        args.roundtrip_timing = True
        pcm = bytes(65538)
        header = {"name": "TEST", "frames": 32769, "sample_rate_hz": 22050}
        for ready in (b"OK SCP1WRITE-1", b"ERR bulk-header-ack"):
            with self.subTest(ready=ready), \
                    patch("bluescsi_akai_passthrough.list_samples", side_effect=[[], [], ["TEST"]]), \
                    patch("bluescsi_akai_passthrough.exchange", side_effect=[NO_SAMPLE_HEADER, b"status", b"header"]), \
                    patch("bluescsi_akai_passthrough.parse_status", return_value={"free_ram_bytes": 999999, "free_header_blocks": 1}), \
                    patch("bluescsi_akai_passthrough.parse_sample", return_value=header), \
                    patch("bluescsi_akai_passthrough.write_line") as write, \
                    patch("bluescsi_akai_passthrough.read_line", side_effect=[b"SCP1WRITE-1", b"AKAI-BULK-STREAM-TIMED-1", ready, b"PCM_US 12345"]), \
                    patch("bluescsi_akai_passthrough.ScsiBridge", return_value=AsyncMock()) as bridge, \
                    patch("bluescsi_akai_passthrough.read_binary_stream") as readback, redirect_stdout(StringIO()) as output:
                async def send(command):
                    self.assertEqual(write.call_count, 3)
                    self.assertTrue(write.call_args.args[1].startswith(b"SCP1WRITE "))
                    readback.assert_not_called()
                    return Reply(0, 0, 0, b"", len(command.data_out))

                bridge.return_value.run.side_effect = send
                def read_pcm(fd, slot, off, count, *, wide, pcm_times):
                    pcm_times.append(1000)
                    return pcm[2 * off:2 * (off + count)]

                readback.side_effect = read_pcm
                if ready.startswith(b"ERR"):
                    with self.assertRaisesRegex(ValueError, "preparation failed"):
                        await split_upload(args, 12, (22050, 32769, pcm))
                    bridge.return_value.run.assert_not_called()
                    bridge.return_value.probe.assert_not_awaited()
                    readback.assert_not_called()
                else:
                    await split_upload(args, 12, (22050, 32769, pcm))
                    bridge.return_value.probe.assert_not_awaited()
                    self.assertEqual(bridge.return_value.max_data_out, 65536)
                    cmds = [c.args[0] for c in bridge.return_value.run.await_args_list]
                    self.assertEqual([(c.cdb, c.pio_data_out) for c in cmds],
                                     [(transfer_cdb(0x0c, size, True), size == 65536) for size in (65536, 2)])
                    self.assertEqual(readback.call_count, 5)
                    for label in ("upload_ms:", "upload_pcm_ms: 12.345 ms", "read_ms:", "read_pcm_ms: 5.000 ms", "elapsed_ms:"):
                        self.assertIn(label, output.getvalue())
                if ready.startswith(b"ERR"):
                    self.assertNotIn("elapsed_ms:", output.getvalue())

    async def test_split_scp1_readback_text_checks_pcmtime_then_begin_before_scp1_verify(self):
        args = SimpleNamespace(hybrid=True, target=6, pipeline=1, block_bytes=65536, stream_data_out=True,
                               pio_data_out=True, readback_window_bytes=32768, name="TEST", timing=True,
                               scp1_readback=True, roundtrip_timing=True)
        pcm = bytes(65538)
        header = {"name": "TEST", "frames": 32769, "sample_rate_hz": 22050}
        for corrupt in (False, True):
            with self.subTest(corrupt=corrupt), \
                    patch("bluescsi_akai_passthrough.list_samples", side_effect=[[], [], ["TEST"]]) as lists, \
                    patch("bluescsi_akai_passthrough.exchange",
                          side_effect=[NO_SAMPLE_HEADER, b"status", b"header"]) as exchange, \
                    patch("bluescsi_akai_passthrough.parse_status",
                          return_value={"free_ram_bytes": 999999, "free_header_blocks": 1}), \
                    patch("bluescsi_akai_passthrough.parse_sample", return_value=header), \
                    patch("bluescsi_akai_passthrough.write_line") as write, \
                    patch("bluescsi_akai_passthrough.read_line",
                          side_effect=[b"SCP1WRITE-1", b"AKAI-BULK-STREAM-TIMED-1", b"OK SCP1WRITE-1",
                                       b"PCM_US 12345", b"OK SCP1-1"]) as read, \
                    patch("bluescsi_akai_passthrough.ScsiBridge", return_value=AsyncMock()) as bridge_type, \
                    patch.object(Akai, "download", new_callable=AsyncMock) as download, \
                    redirect_stdout(StringIO()) as output:
                bridge = bridge_type.return_value

                async def send(command):
                    # Capability preflight and SCP1WRITE precede PCM.
                    self.assertEqual(write.call_count, 3)
                    self.assertTrue(write.call_args_list[-1].args[1].startswith(b"SCP1WRITE "))
                    return Reply(0, 0, 0, b"", len(command.data_out))

                bridge.run.side_effect = send
                download.return_value = (pcm[:-2] + b"\x01\x02") if corrupt else pcm
                if corrupt:
                    with self.assertRaisesRegex(ValueError, "Uploaded PCM differs on readback"):
                        await split_upload(args, 12, (22050, 32769, pcm))
                else:
                    await split_upload(args, 12, (22050, 32769, pcm))
                written = [c.args[1] for c in write.call_args_list]
                self.assertEqual((written[0], written[1], written[3], written[4]),
                                 (b"SCP1WRITECAPS\n", b"BPSRTCAPS\n", b"SCP1PCMTIME\n", b"SCP1BEGIN\n"))
                self.assertTrue(written[2].startswith(b"SCP1WRITE "))
                self.assertEqual(exchange.call_args_list, [call(12, b"SDAT 0000"), call(12, b"STAT"),
                                                           call(12, b"SDAT 0000")])
                self.assertGreaterEqual(lists.call_count, 3)
                self.assertEqual(read.call_args_list, [call(12, 2), call(12, 2), call(12, 15),
                                                       call(12, 2), call(12, 2)])
                bridge.probe.assert_awaited_once()
                bridge.probe_pcm_in.assert_awaited_once_with(extended=True)
                download.assert_awaited_once_with(0, 32769, window_bytes=32768, pipeline=2,
                                                 block_bytes=32768, pcm_in=True)
                if corrupt:
                    self.assertNotIn("elapsed_ms:", output.getvalue())
                else:
                    self.assertIn("upload_pcm_ms: 12.345 ms", output.getvalue())
                    self.assertIn("read_ms:", output.getvalue())
                    self.assertNotIn("read_pcm_ms:", output.getvalue())
                    record = json.loads(next(line for line in output.getvalue().splitlines() if line.startswith("{")))
                    self.assertAlmostEqual(record["elapsed_ms"], record["upload_ms"] + record["read_ms"], places=3)

    async def test_split_scp1_readback_excludes_pcmtime_query_from_read_and_elapsed(self):
        args = SimpleNamespace(hybrid=True, target=6, pipeline=1, block_bytes=65536, stream_data_out=True,
                               pio_data_out=True, readback_window_bytes=16384, name="TEST", timing=True,
                               scp1_readback=True, roundtrip_timing=True)
        pcm = bytes(65538)
        header = {"name": "TEST", "frames": 32769, "sample_rate_hz": 22050}
        with patch("bluescsi_akai_passthrough.list_samples", side_effect=[[], [], ["TEST"]]), \
                patch("bluescsi_akai_passthrough.exchange",
                      side_effect=[NO_SAMPLE_HEADER, b"status", b"header"]), \
                patch("bluescsi_akai_passthrough.parse_status",
                      return_value={"free_ram_bytes": 999999, "free_header_blocks": 1}), \
                patch("bluescsi_akai_passthrough.parse_sample", return_value=header), \
                patch("bluescsi_akai_passthrough.write_line"), \
                patch("bluescsi_akai_passthrough.read_line",
                      side_effect=[b"SCP1WRITE-1", b"AKAI-BULK-STREAM-TIMED-1", b"OK SCP1WRITE-1",
                                   b"PCM_US 12345", b"OK SCP1-1"]), \
                patch("bluescsi_akai_passthrough.ScsiBridge", return_value=AsyncMock()) as bridge_type, \
                patch.object(Akai, "download", new_callable=AsyncMock, return_value=pcm), \
                patch("bluescsi_akai_passthrough.time") as clock, \
                redirect_stdout(StringIO()) as output:
            async def send(command):
                return Reply(0, 0, 0, b"", len(command.data_out))

            bridge_type.return_value.run.side_effect = send
            # started, prepare_at, pcm_at, verify_at, PCMTIME start, PCMTIME end, ended.
            clock.perf_counter.side_effect = (0, 1, 2, 10, 11, 13, 20)
            await split_upload(args, 12, (22050, 32769, pcm))
            lines = output.getvalue().splitlines()
        values = dict(line.split(": ")[0:2] for line in lines if " ms" in line and not line.startswith("{"))
        self.assertEqual(values["upload_ms"], "10000.000 ms")
        self.assertEqual(values["read_ms"], "8000.000 ms")
        self.assertEqual(values["elapsed_ms"], "18000.000 ms")
        record = json.loads(next(line for line in lines if line.startswith("{")))
        self.assertEqual(record["preflight_ms"], 1000)
        self.assertEqual(record["prepare_ms"], 1000)
        self.assertEqual(record["pcm_and_exit_ms"], 8000)
        self.assertEqual(record["readback_ms"], 8000)
        self.assertEqual(record["elapsed_ms"], 18000)

    async def test_split_scp1_readback_rejected_switch_does_not_probe_or_retry(self):
        args = SimpleNamespace(hybrid=True, target=6, pipeline=1, block_bytes=65536, stream_data_out=True,
                               pio_data_out=True, readback_window_bytes=16384, name="TEST", timing=False,
                               scp1_readback=True)
        pcm = bytes(65538)
        header = {"name": "TEST", "frames": 32769, "sample_rate_hz": 22050}
        with patch("bluescsi_akai_passthrough.list_samples", side_effect=[[], [], ["TEST"]]), \
                patch("bluescsi_akai_passthrough.exchange",
                      side_effect=[NO_SAMPLE_HEADER, b"status", b"header"]), \
                patch("bluescsi_akai_passthrough.parse_status",
                      return_value={"free_ram_bytes": 999999, "free_header_blocks": 1}), \
                patch("bluescsi_akai_passthrough.parse_sample", return_value=header), \
                patch("bluescsi_akai_passthrough.write_line") as write, \
                patch("bluescsi_akai_passthrough.read_line",
                      side_effect=[b"SCP1WRITE-1", b"AKAI-BULK-STREAM-WIDE-1", b"OK SCP1WRITE-1",
                                   b"ERR transfer-active"]) as read, \
                patch("bluescsi_akai_passthrough.ScsiBridge", return_value=AsyncMock()) as bridge_type, \
                patch.object(Akai, "download", new_callable=AsyncMock) as download:
            async def send(command):
                return Reply(0, 0, 0, b"", len(command.data_out))

            bridge_type.return_value.run.side_effect = send
            with self.assertRaisesRegex(ValueError, "SCP1 switch rejected"):
                await split_upload(args, 12, (22050, 32769, pcm))
            written = [c.args[1] for c in write.call_args_list]
            self.assertEqual((written[0], written[1], written[2], written[-1]),
                             (b"SCP1WRITECAPS\n", b"BPSRWCAPS\n", written[2], b"SCP1BEGIN\n"))
            self.assertTrue(written[2].startswith(b"SCP1WRITE "))
            self.assertNotIn(b"SCP1PCMTIME\n", written)
            self.assertEqual(len(read.call_args_list), 4)
            bridge_type.return_value.probe.assert_not_awaited()
            download.assert_not_awaited()

    async def test_split_upload_rejects_non_tail_header_mismatch_tag_or_sspair_before_write(self):
        args = SimpleNamespace(hybrid=True, target=6, pipeline=1, block_bytes=65536, stream_data_out=True,
                               pio_data_out=True, readback_window_bytes=16384, name="NEW", timing=False)
        cases = (
            ("tag-83", [sample_header_reply(0, "FIRST", tag=0x83), sample_header_reply(1, "LAST")],
             "0x83-tagged"),
            ("sspair", [sample_header_reply(0, "FIRST", sspair=0x1234), sample_header_reply(1, "LAST")],
             "stereo-paired"),
            ("name", [sample_header_reply(0, "OTHER"), sample_header_reply(1, "LAST")],
             "does not match LIST"),
        )
        for label, replies, message in cases:
            with self.subTest(case=label), \
                    patch("bluescsi_akai_passthrough.list_samples", return_value=["FIRST", "LAST"]) as lists, \
                    patch("bluescsi_akai_passthrough.exchange", side_effect=replies) as exchange, \
                    patch("bluescsi_akai_passthrough.parse_status") as status, \
                    patch("bluescsi_akai_passthrough.write_line") as write, \
                    patch("bluescsi_akai_passthrough.read_line",
                          side_effect=[b"SCP1WRITE-1", b"AKAI-BULK-STREAM-WIDE-1"]), \
                    patch("bluescsi_akai_passthrough.ScsiBridge") as bridge:
                with self.assertRaisesRegex(ValueError, message) as raised:
                    await split_upload(args, 12, (22050, 1, b"\0\0"))
                if label == "tag-83":
                    self.assertNotIn("stereo", str(raised.exception))
            written = [c.args[1] for c in write.call_args_list]
            self.assertEqual(written, [b"SCP1WRITECAPS\n", b"BPSRWCAPS\n"])
            self.assertFalse(any(line.startswith(b"SCP1WRITE ") for line in written))
            lists.assert_called_once_with(12)
            exchange.assert_called_once_with(12, b"SDAT 0000")
            status.assert_not_called()
            bridge.assert_not_called()

    async def test_split_upload_rejects_duplicate_and_pair_conflicts_before_sdat(self):
        cases = (
            ("target-duplicate", "DUP", ["OTHER", "DUP"], "unique sample name"),
            ("list-duplicates", "NEW", ["DUP", "DUP"], "Duplicate sample name in LIST"),
            ("left-opposite", "ABCDEFGHIJ-L", ["ABCDEFGHIJ-R"], "opposite -L/-R"),
            ("right-opposite", "ABCDEFGHIJ-R", ["ABCDEFGHIJ-L"], "opposite -L/-R"),
        )
        for label, name, names, message in cases:
            with self.subTest(case=label):
                args = SimpleNamespace(hybrid=True, target=6, pipeline=1, block_bytes=65536,
                                       stream_data_out=True, pio_data_out=True,
                                       readback_window_bytes=16384, name=name, timing=False)
                with patch("bluescsi_akai_passthrough.list_samples", return_value=names) as lists, \
                        patch("bluescsi_akai_passthrough.exchange") as exchange, \
                        patch("bluescsi_akai_passthrough.write_line") as write, \
                        patch("bluescsi_akai_passthrough.read_line",
                              side_effect=[b"SCP1WRITE-1", b"AKAI-BULK-STREAM-WIDE-1"]), \
                        patch("bluescsi_akai_passthrough.ScsiBridge") as bridge:
                    with self.assertRaisesRegex(ValueError, message):
                        await split_upload(args, 12, (22050, 1, b"\0\0"))
                written = [c.args[1] for c in write.call_args_list]
                self.assertEqual(written, [b"SCP1WRITECAPS\n", b"BPSRWCAPS\n"])
                lists.assert_called_once_with(12)
                exchange.assert_not_called()
                bridge.assert_not_called()

    async def test_split_upload_pair_guard_uses_fixed_12_byte_name(self):
        for name, existing in (("TEST-L", "TEST-R"), ("LIFE ST-L", "LIFE ST-R")):
            with self.subTest(name=name):
                args = SimpleNamespace(hybrid=True, target=6, pipeline=1, block_bytes=65536,
                                       stream_data_out=True, pio_data_out=True,
                                       readback_window_bytes=16384, name=name, timing=False)
                with patch("bluescsi_akai_passthrough.list_samples", return_value=[existing]), \
                        patch("bluescsi_akai_passthrough.exchange",
                              side_effect=[sample_header_reply(0, existing), b"not-no-header"]) as exchange, \
                        patch("bluescsi_akai_passthrough.write_line") as write, \
                        patch("bluescsi_akai_passthrough.read_line",
                              side_effect=[b"SCP1WRITE-1", b"AKAI-BULK-STREAM-WIDE-1"]), \
                        patch("bluescsi_akai_passthrough.ScsiBridge") as bridge:
                    with self.assertRaisesRegex(ValueError, "Append candidate"):
                        await split_upload(args, 12, (22050, 1, b"\0\0"))
                self.assertEqual(exchange.call_count, 2)
                self.assertEqual([c.args[1] for c in write.call_args_list],
                                 [b"SCP1WRITECAPS\n", b"BPSRWCAPS\n"])
                bridge.assert_not_called()

    async def test_split_upload_rejects_255_entries_before_write(self):
        args = SimpleNamespace(hybrid=True, target=6, pipeline=1, block_bytes=65536, stream_data_out=True,
                               pio_data_out=True, readback_window_bytes=16384, name="NEW", timing=False)
        names = [f"S{index:03d}" for index in range(255)]
        with patch("bluescsi_akai_passthrough.list_samples", return_value=names), \
                patch("bluescsi_akai_passthrough.exchange") as exchange, \
                patch("bluescsi_akai_passthrough.write_line") as write, \
                patch("bluescsi_akai_passthrough.read_line",
                      side_effect=[b"SCP1WRITE-1", b"AKAI-BULK-STREAM-WIDE-1"]), \
                patch("bluescsi_akai_passthrough.ScsiBridge") as bridge:
            with self.assertRaisesRegex(ValueError, "available slot"):
                await split_upload(args, 12, (22050, 1, b"\0\0"))
        written = [c.args[1] for c in write.call_args_list]
        self.assertEqual(written, [b"SCP1WRITECAPS\n", b"BPSRWCAPS\n"])
        exchange.assert_not_called()
        bridge.assert_not_called()

    async def test_list_stays_in_akai_cdc(self):
        args = SimpleNamespace(action="list", port="test", hybrid=True, target=6)
        with patch("bluescsi_akai_passthrough.serial_port", return_value=nullcontext(12)), \
                patch("bluescsi_akai_passthrough.list_samples", return_value=["TEST"]) as names, \
                patch("bluescsi_akai_passthrough.write_line") as write, \
                patch("bluescsi_akai_passthrough.ScsiBridge") as bridge, \
                patch("bluescsi_akai_passthrough.fcntl.ioctl") as ioctl, redirect_stdout(StringIO()) as out:
            await run(args)
        names.assert_called_once_with(12)
        write.assert_not_called()
        bridge.assert_not_called()
        ioctl.assert_called_once()
        self.assertEqual(out.getvalue(), "  0  TEST\n")

    async def test_benchmark_gets_metadata_before_switch_and_never_via_scp1(self):
        args = SimpleNamespace(action="benchmark", port="test", hybrid=True, target=6, index=1,
                               reference="ref.wav", runs=1, pipeline=1, window_bytes=65536,
                               block_bytes=4096, timing=False, discard=None)
        header = {"frames": 1, "sample_rate_hz": 22050, "stereo_partner_address_raw": 0xffff, "name": "TEST"}
        with patch("bluescsi_akai_passthrough.serial_port", return_value=nullcontext(12)), \
                patch("bluescsi_akai_passthrough.exchange", return_value=b"metadata") as exchange, \
                patch("bluescsi_akai_passthrough.parse_sample", return_value=header), \
                patch("bluescsi_akai_passthrough.parse_status", return_value={"os_version": "1.02"}), \
                patch("bluescsi_akai_passthrough.write_line") as write, \
                patch("bluescsi_akai_passthrough.read_line", return_value=b"OK SCP1-1"), \
                patch("bluescsi_akai_passthrough.ScsiBridge", return_value=AsyncMock()) as bridge, \
                patch("bluescsi_akai_passthrough.Akai", return_value=MagicMock(spec=Akai)) as akai, \
                patch("bluescsi_akai_passthrough.read_wav", return_value=(22050, 1, b"\0\0")), \
                patch("bluescsi_akai_passthrough.fcntl.ioctl"), redirect_stdout(StringIO()):
            akai.return_value.download.return_value = b"\0\0"

            def switch(*_):
                self.assertEqual(exchange.call_args_list, [call(12, b"SDAT 0001"), call(12, b"STAT")])
                bridge.assert_not_called()

            write.side_effect = switch
            await run(args)
        write.assert_called_once_with(12, b"SCP1BEGIN\n", 2)
        akai.return_value.sample.assert_not_called()
        akai.return_value.metadata.assert_not_called()
        akai.return_value.download.assert_awaited_once()

    async def test_missing_cdc_sample_does_not_enter_scp1(self):
        args = SimpleNamespace(action="benchmark", port="test", hybrid=True, target=6, index=1)
        with patch("bluescsi_akai_passthrough.serial_port", return_value=nullcontext(12)), \
                patch("bluescsi_akai_passthrough.exchange", return_value=bytes.fromhex("f04700164801f7")) as exchange, \
                patch("bluescsi_akai_passthrough.write_line") as write, \
                patch("bluescsi_akai_passthrough.fcntl.ioctl") as ioctl:
            with self.assertRaisesRegex(ValueError, "No sample in slot 1"):
                await run(args)
        exchange.assert_called_once_with(12, b"SDAT 0001")
        write.assert_not_called()
        ioctl.assert_called_once()

    async def test_switch_requires_exact_ack_and_drops_dtr(self):
        args = SimpleNamespace(action="probe", port="test", hybrid=True)
        for reply in (b"OK SCP1-1", b"ERR transfer-active"):
            with self.subTest(reply=reply), \
                    patch("bluescsi_akai_passthrough.serial_port", return_value=nullcontext(12)), \
                    patch("bluescsi_akai_passthrough.write_line") as write, \
                    patch("bluescsi_akai_passthrough.read_line", return_value=reply) as read, \
                    patch("bluescsi_akai_passthrough.operate", new_callable=AsyncMock) as operate_mock, \
                    patch("bluescsi_akai_passthrough.fcntl.ioctl") as ioctl:
                if reply.startswith(b"OK"):
                    await run(args)
                    operate_mock.assert_awaited_once()
                else:
                    with self.assertRaisesRegex(ValueError, "SCP1 switch rejected"):
                        await run(args)
                    operate_mock.assert_not_awaited()
                write.assert_called_once_with(12, b"SCP1BEGIN\n", 2)
                read.assert_called_once_with(12, 2)
                ioctl.assert_called_once()


class BridgeTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.pc, self.pico = socket.socketpair()
        self.addCleanup(self.pc.close)
        self.addCleanup(self.pico.close)
        self.pc.setblocking(False)
        self.pico.setblocking(False)
        self.bridge = ScsiBridge(self.pc.fileno(), timeout=0.5)

    async def receive(self, size):
        data = bytearray()
        loop = asyncio.get_running_loop()
        while len(data) < size:
            part = await loop.sock_recv(self.pico, size - len(data))
            self.assertTrue(part)
            data.extend(part)
        return data

    async def test_pipelined_bidirectional_and_fragmented_replies(self):
        incoming = Command(6, bytes.fromhex("0e0000000380"), data_in=3)
        outgoing = Command(6, bytes.fromhex("0c0000000380"), data_out=b"OUT", after_good=True)
        frames = incoming.encode(0) + outgoing.encode(1)

        async def device():
            self.assertEqual(await self.receive(len(frames)), frames)
            header = REPLY.pack(b"SPR1", 0, 0, 0, 0, 0, 3, 0)
            loop = asyncio.get_running_loop()
            await loop.sock_sendall(self.pico, header[:4])
            await asyncio.sleep(0.01)
            await loop.sock_sendall(self.pico, header[4:] + b"IN!" + REPLY.pack(b"SPR1", 1, 0, 0, 0, 0, 0, 3))

        _, replies = await asyncio.gather(device(), self.bridge.batch((incoming, outgoing)))
        self.assertEqual(replies, [Reply(0, 0, 0, b"IN!", 0), Reply(0, 0, 0, b"", 3)])

    async def test_timeout_poisoning(self):
        self.bridge.timeout = 0.01
        with self.assertRaises(TimeoutError):
            await self.bridge.probe()
        with self.assertRaises(BridgeError):
            await self.bridge.probe()

    async def pcm_in_device(self, outcome):
        loop = asyncio.get_running_loop()
        self.assertEqual(await self.receive(16), REQUEST.pack(b"SCP1", PCM_IN_TAG, 0, 0, 0, 0, 0))
        await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", PCM_IN_TAG, 0, 255, 255,
                                                    0 if outcome == "unsupported" else PCM_IN_FLAG, 0, 0))
        if outcome == "unsupported":
            return
        command = Command(6, transfer_cdb(0x0e, 6, True), 6, pcm_in=True)
        self.assertEqual(await self.receive(22), command.encode(0))
        chunk = REPLY.pack(b"SPD1", outcome == "tag", 0, 0, 0, 0, 3, 0) + b"PCM"
        await loop.sock_sendall(self.pico, chunk[:5])
        await asyncio.sleep(0)
        if outcome == "disconnect":
            await loop.sock_sendall(self.pico, chunk[5:-1])
            self.pico.shutdown(socket.SHUT_WR)
            return
        rest = chunk[5:]
        if outcome != "short":
            rest += REPLY.pack(b"SPD1", 0, 0, 0, 0, 0, 3, 0 if outcome == "order" else 3) + b"IN!"
        rest += REPLY.pack(b"SPR1", 0, 3 if outcome == "phy" else 0, 2 if outcome == "status" else 0,
                           0, PCM_IN_FLAG, 3 if outcome in ("short", "length") else 6, 0)
        await loop.sock_sendall(self.pico, rest)

    async def pcm_in_run(self):
        if await self.bridge.probe_pcm_in():
            return await self.bridge.run(Command(6, transfer_cdb(0x0e, 6, True), 6, pcm_in=True))

    async def test_pcm_in_verified_payload(self):
        _, reply = await asyncio.gather(self.pcm_in_device("good"), self.pcm_in_run())
        self.assertEqual(reply, Reply(0, 0, 0, b"PCMIN!", 0))

    async def test_pcm_in_unsupported(self):
        _, reply = await asyncio.gather(self.pcm_in_device("unsupported"), self.pcm_in_run())
        self.assertIsNone(reply)
        with self.assertRaises(BlockingIOError):
            self.pico.recv(1)

    async def test_pcm_in_32k_capability_and_payload(self):
        size = MAX_PCM_DATA_IN
        command = Command(6, transfer_cdb(0x0e, size, True), size, pcm_in=True)
        payload = bytes((i ^ (i >> 8)) & 255 for i in range(size))

        async def device():
            loop = asyncio.get_running_loop()
            for tag, flags in ((PCM_IN_TAG, PCM_IN_FLAG), (PCM_IN_32_TAG, 0), (PCM_IN_32_TAG, PCM_IN_FLAG)):
                self.assertEqual(await self.receive(16), REQUEST.pack(b"SCP1", tag, 0, 0, 0, 0, 0))
                await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", tag, 0, 255, 255, flags, 0, 0))
            self.assertEqual(await self.receive(22), command.encode(0))
            for offset in range(0, size, 2048):
                await loop.sock_sendall(self.pico, REPLY.pack(b"SPD1", 0, 0, 0, 0, 0, 2048, offset) +
                                        payload[offset:offset + 2048])
            await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", 0, 0, 0, 0, PCM_IN_FLAG, size, 0))

        async def client():
            self.assertTrue(await self.bridge.probe_pcm_in())
            with self.assertRaisesRegex(ValueError, "at most 16384 streaming PCM bytes"):
                await self.bridge.run(command)
            self.assertFalse(await self.bridge.probe_pcm_in(extended=True))
            with self.assertRaisesRegex(ValueError, "compatible firmware"):
                await self.bridge.run(command)
            self.assertTrue(await self.bridge.probe_pcm_in(extended=True))
            self.assertEqual(self.bridge.max_data_in, 4096)
            with self.assertRaisesRegex(ValueError, "--pcm-in"):
                Akai(self.bridge, 6).check_read_block(size)
            return await self.bridge.run(command)

        _, reply = await asyncio.gather(device(), client())
        self.assertEqual(reply.data, payload)

    async def test_pcm_in_invalid_or_uncommitted_payload(self):
        for outcome in ("tag", "order", "short", "length", "phy", "status", "disconnect"):
            with self.subTest(outcome=outcome):
                self.setUp()
                device = asyncio.create_task(self.pcm_in_device(outcome))
                with self.assertRaises(BridgeError):
                    await self.pcm_in_run()
                await device
                with self.assertRaisesRegex(BridgeError, "session failed"):
                    await self.bridge.probe()

    def test_cp64_command_encoding_is_exact(self):
        for after_good, flags in ((False, PCM_64_FLAGS), (True, PCM_64_FLAGS | 1)):
            with self.subTest(after_good=after_good):
                command = Command(6, PCM_64_READ_CDB, MAX_PCM_64_DATA_IN,
                                  after_good=after_good, pcm_in=True)
                frame = command.encode(7)
                self.assertEqual(REQUEST.unpack(frame[:16]), (b"SCP1", 7, 6, 6, 0, 0, flags))
                self.assertEqual(frame[16:], PCM_64_READ_CDB)
        self.assertEqual(PCM_64_READ_CDB, bytes.fromhex("0e0001000080"))
        bad = (
            Command(6, transfer_cdb(0x0e, 65536, False), MAX_PCM_64_DATA_IN, pcm_in=True),
            Command(6, PCM_64_READ_CDB + b"\0", MAX_PCM_64_DATA_IN, pcm_in=True),
            Command(6, PCM_64_READ_CDB, MAX_PCM_64_DATA_IN, data_out=b"\0", pcm_in=True),
            Command(6, transfer_cdb(0x0e, 32769, True), 32769, pcm_in=True),
            Command(6, transfer_cdb(0x0e, 65535, True), 65535, pcm_in=True),
            Command(6, transfer_cdb(0x0e, 0, True), 0, pcm_in=True),
            Command(6, PCM_64_READ_CDB, MAX_PCM_64_DATA_IN),
        )
        for command in bad:
            with self.subTest(command=command), self.assertRaises(ValueError):
                command.encode(0)
        normal = Command(6, transfer_cdb(0x0e, MAX_PCM_DATA_IN, True), MAX_PCM_DATA_IN, pcm_in=True)
        self.assertEqual(REQUEST.unpack(normal.encode(0)[:16])[4:7], (MAX_PCM_DATA_IN, 0, PCM_IN_FLAG))
        follow = Command(6, transfer_cdb(0x0e, 1, True), 1, after_good=True, pcm_in=True)
        self.assertEqual(REQUEST.unpack(follow.encode(0)[:16])[4:7], (1, 0, PCM_IN_FLAG | 1))

    async def cp64_probe_device(self, flags):
        loop = asyncio.get_running_loop()
        self.assertEqual(await self.receive(16), REQUEST.pack(b"SCP1", PCM_IN_64_TAG, 0, 0, 0, 0, 0))
        await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", PCM_IN_64_TAG, 0, 255, 255, flags, 0, 0))

    async def test_cp64_probe_requires_exact_c0_and_never_reads_when_rejected(self):
        device = asyncio.create_task(self.cp64_probe_device(PCM_64_FLAGS))
        self.assertTrue(await self.bridge.probe_pcm_in(full=True))
        await device
        self.assertEqual(self.bridge.max_pcm_data_in, MAX_PCM_64_DATA_IN)
        self.assertTrue(self.bridge.supports_pcm_64)
        with self.assertRaises(BlockingIOError):
            self.pico.recv(1)

        device = asyncio.create_task(self.cp64_probe_device(0))
        self.assertFalse(await self.bridge.probe_pcm_in(full=True))
        await device
        self.assertEqual(self.bridge.max_pcm_data_in, 0)
        with self.assertRaises(BlockingIOError):
            self.pico.recv(1)

        for flags in (PCM_IN_FLAG, FULL_IN_FLAG, PCM_IN_FLAG | FULL_IN_FLAG | 1, 0xff):
            with self.subTest(flags=flags):
                self.setUp()
                device = asyncio.create_task(self.cp64_probe_device(flags))
                with self.assertRaisesRegex(BridgeError, "Invalid SCP1 response"):
                    await self.bridge.probe_pcm_in(full=True)
                await device
                with self.assertRaises(BlockingIOError):
                    self.pico.recv(1)

    async def test_cp64_full_read_verifies_all_chunks_and_final_header(self):
        size = MAX_PCM_64_DATA_IN
        payload = bytes((i ^ (i >> 8)) & 255 for i in range(size))
        command = Command(6, PCM_64_READ_CDB, size, pcm_in=True)

        async def device():
            loop = asyncio.get_running_loop()
            self.assertEqual(await self.receive(16), REQUEST.pack(b"SCP1", PCM_IN_64_TAG, 0, 0, 0, 0, 0))
            await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", PCM_IN_64_TAG, 0, 255, 255, PCM_64_FLAGS, 0, 0))
            self.assertEqual(await self.receive(len(command.encode(0))), command.encode(0))
            for offset in range(0, size, 2048):
                await loop.sock_sendall(self.pico, REPLY.pack(b"SPD1", 0, 0, 0, 0, 0, 2048, offset) +
                                        payload[offset:offset + 2048])
            await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", 0, 0, 0, 0, PCM_64_FLAGS, 0, 0))

        async def client():
            self.assertTrue(await self.bridge.probe_pcm_in(full=True))
            return await self.bridge.run(command)

        _, reply = await asyncio.gather(device(), client())
        self.assertEqual(reply, Reply(0, 0, 0, payload, 0))

    async def test_cp64_short_or_inconsistent_replies_fail_and_poison_session(self):
        size = MAX_PCM_64_DATA_IN
        complete_payload = bytes((i ^ (i >> 8)) & 255 for i in range(size))
        for outcome in ("short-40", "short-c0", "bad-size", "bad-status", "bad-chunk-tag"):
            with self.subTest(outcome=outcome):
                self.setUp()
                bridge = self.bridge
                command = Command(6, PCM_64_READ_CDB, size, pcm_in=True)

                async def device():
                    loop = asyncio.get_running_loop()
                    await self.receive(16)
                    await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", PCM_IN_64_TAG, 0, 255, 255,
                                                                 PCM_64_FLAGS, 0, 0))
                    await self.receive(len(command.encode(0)))
                    payload = complete_payload if outcome in ("bad-size", "bad-status") else complete_payload[:2048]
                    for offset in range(0, len(payload), 2048):
                        tag = 1 if outcome == "bad-chunk-tag" and offset == 0 else 0
                        await loop.sock_sendall(self.pico, REPLY.pack(b"SPD1", tag, 0, 0, 0, 0, 2048, offset) +
                                                payload[offset:offset + 2048])
                    if outcome == "short-40":
                        header = REPLY.pack(b"SPR1", 0, 0, 0, 0, PCM_IN_FLAG, len(payload), 0)
                    elif outcome == "short-c0":
                        header = REPLY.pack(b"SPR1", 0, 0, 0, 0, PCM_64_FLAGS, 0, 0)
                    elif outcome == "bad-size":
                        header = REPLY.pack(b"SPR1", 0, 0, 0, 0, PCM_64_FLAGS, 1, 0)
                    elif outcome == "bad-status":
                        header = REPLY.pack(b"SPR1", 0, 0, 3, 0, PCM_64_FLAGS, 0, 0)
                    else:
                        header = REPLY.pack(b"SPR1", 0, 0, 0, 0, PCM_IN_FLAG, 0, 0)
                    await loop.sock_sendall(self.pico, header)

                async def client():
                    self.assertTrue(await bridge.probe_pcm_in(full=True))
                    return await bridge.run(command)

                device_task = asyncio.create_task(device())
                with self.assertRaises(BridgeError):
                    await client()
                await device_task
                with self.assertRaisesRegex(BridgeError, "session failed"):
                    await bridge.probe()
    async def usb_in_device(self, payload=None, supported=True, disconnect=False, block_size=None):
        loop = asyncio.get_running_loop()
        header = REPLY.pack(b"SPR1", USB_IN_TAG, 0, 255, 255, USB_IN_REPLY_FLAG if supported else 0, 0, 0)
        self.assertEqual(await self.receive(REQUEST.size), REQUEST.pack(b"SCP1", USB_IN_TAG, 0, 0, 0, 0, 0))
        await loop.sock_sendall(self.pico, header)
        if not supported:
            return
        self.assertEqual(await self.receive(REQUEST.size), REQUEST.pack(b"SCP1", USB_IN_TAG, 0, 0, 0, 0, USB_IN_FLAG))
        await loop.sock_sendall(self.pico, header[:5])
        await asyncio.sleep(0)
        if block_size is None:
            await loop.sock_sendall(self.pico, header[5:] + payload)
        else:
            await loop.sock_sendall(self.pico, header[5:])
            for offset in range(0, len(payload), block_size):
                await asyncio.sleep(0)
                await loop.sock_sendall(self.pico, payload[offset:offset + block_size])
        if disconnect:
            self.pico.shutdown(socket.SHUT_WR)

    async def test_usb_in_verified_payload(self):
        payload = bytes((i ^ (i >> 8)) & 255 for i in range(65536))
        _, seconds = await asyncio.gather(self.usb_in_device(payload), self.bridge.measure_usb_in())
        self.assertGreater(seconds, 0)

    async def test_usb_in_verified_payload_from_direct_slots(self):
        payload = bytes((i ^ (i >> 8)) & 255 for i in range(65536))
        for _ in range(2):
            _, seconds = await asyncio.gather(self.usb_in_device(payload, block_size=2048),
                                              self.bridge.measure_usb_in())
            self.assertGreater(seconds, 0)

    async def test_usb_in_unsupported(self):
        device = asyncio.create_task(self.usb_in_device(supported=False))
        with self.assertRaisesRegex(BridgeError, "unavailable"):
            await self.bridge.measure_usb_in()
        await device
        with self.assertRaises(BlockingIOError):
            self.pico.recv(1)

    async def test_usb_in_corrupt_payload(self):
        device = asyncio.create_task(self.usb_in_device(bytes(65536)))
        with self.assertRaisesRegex(BridgeError, "payload mismatch"):
            await self.bridge.measure_usb_in()
        await device
        with self.assertRaisesRegex(BridgeError, "session failed"):
            await self.bridge.measure_usb_in()

    async def test_usb_in_disconnect_mid_payload(self):
        device = asyncio.create_task(self.usb_in_device(b"short", disconnect=True))
        with self.assertRaisesRegex(BridgeError, "disconnected"):
            await self.bridge.measure_usb_in()
        await device

    async def test_write_stream_requires_dependent_followups(self):
        cdb = bytes.fromhex("0c0000000380")
        first = Command(6, cdb, data_out=b"PCM")
        with self.assertRaises(ValueError):
            await self.bridge.stream_writes([first, first])
        commands = [first] + [Command(6, cdb, data_out=b"PCM", after_good=True)] * 15
        with self.assertRaises(ValueError):
            await self.bridge.stream_writes(commands + commands[1:2])
        frames = b"".join(c.encode(i) for i, c in enumerate(commands))

        async def device():
            self.assertEqual(await self.receive(len(frames)), frames)
            rows = [(0, 0, 0, 3), (0, 0, 0, 3), (0, 2, 0, 1)] + [(5, 255, 255, 0)] * 13
            await asyncio.get_running_loop().sock_sendall(self.pico, b"".join(
                REPLY.pack(b"SPR1", i, result, status, message, 0, 0, written)
                for i, (result, status, message, written) in enumerate(rows)))

        _, replies = await asyncio.gather(device(), self.bridge.stream_writes(commands))
        self.assertEqual([(r.result, r.status, r.written) for r in replies],
                         [(0, 0, 3), (0, 0, 3), (0, 2, 1)] + [(5, 255, 0)] * 13)

    async def test_read_stream_submits_all_sixteen_headers_before_first_reply(self):
        commands = [Command(6, bytes.fromhex("0e0000000380"), data_in=3, after_good=i > 0) for i in range(16)]
        with self.assertRaisesRegex(ValueError, "dependent follow-up"):
            await self.bridge.stream_reads(commands[:5] + commands[:1])
        with self.assertRaisesRegex(ValueError, "1–16 commands"):
            await self.bridge.stream_reads(commands + commands[1:2])
        frames = b"".join(command.encode(i) for i, command in enumerate(commands))

        async def device():
            self.assertEqual(await self.receive(len(frames)), frames)
            response = b"".join(REPLY.pack(b"SPR1", i, 0, 0, 0, 0, 3, 0) + bytes((i,)) * 3 for i in range(16))
            await asyncio.get_running_loop().sock_sendall(self.pico, response)

        _, replies = await asyncio.gather(device(), self.bridge.stream_reads(commands))
        self.assertEqual([reply.data for reply in replies], [bytes((i,)) * 3 for i in range(16)])

    async def test_invalid_tag_rejected(self):
        async def device():
            await self.receive(REQUEST.size)
            await asyncio.get_running_loop().sock_sendall(self.pico, REPLY.pack(b"SPR1", 1, 0, 255, 255, 0, 0, 0))

        with self.assertRaisesRegex(BridgeError, "Invalid SCP1 response"):
            await asyncio.gather(device(), self.bridge.probe())

    async def test_discard_replies_carry_counts_but_no_payload(self):
        commands = [Command(6, transfer_cdb(0x0e, 4096, True), 4096, after_good=i > 0,
                            discard_in=True, full_discard=True) for i in range(2)]
        with self.assertRaisesRegex(ValueError, "requires diagnostic firmware"):
            await self.bridge.batch(commands)

        async def device():
            loop = asyncio.get_running_loop()
            self.assertEqual(await self.receive(REQUEST.size), Command(0, b"").encode(CAPS_TAG))
            await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", CAPS_TAG, 0, 255, 255, 63, 0, 0))
            frames = b"".join(c.encode(i) for i, c in enumerate(commands))
            self.assertEqual(await self.receive(len(frames)), frames)
            await loop.sock_sendall(self.pico, b"".join(
                REPLY.pack(b"SPR1", i, 0, 0, 0, 16, n, 0) for i, n in enumerate((4096, 4094))))

        async def host():
            await self.bridge.probe()
            self.assertTrue(self.bridge.supports_discard_in)
            with self.assertRaisesRegex(ValueError, "in=4094/4096"):
                await Akai(self.bridge, 6).batch(commands)

        await asyncio.gather(device(), host())

    async def test_wide_read_requires_capability_before_transmission(self):
        cmd = Command(6, transfer_cdb(0x0e, 16384, True), data_in=16384)
        with self.assertRaisesRegex(ValueError, "at most 4096 DATA IN"):
            await self.bridge.run(cmd)
        with self.assertRaises(BlockingIOError):
            self.pico.recv(1)

        async def device():
            loop = asyncio.get_running_loop()
            self.assertEqual(await self.receive(REQUEST.size), Command(0, b"").encode(CAPS_TAG))
            await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", CAPS_TAG, 0, 255, 255, 31, 0, 0))
            self.assertEqual(await self.receive(len(cmd.encode(0))), cmd.encode(0))
            await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", 0, 0, 0, 0, 0, 16384, 0) + bytes(16384))

        async def read():
            await self.bridge.probe()
            self.assertEqual(self.bridge.max_data_in, 16384)
            return await self.bridge.run(cmd)

        _, reply = await asyncio.gather(device(), read())
        self.assertEqual(reply.data, bytes(16384))

    async def test_probe_negotiates_8k_and_legacy_rejects_before_transmission(self):
        cmd = Command(6, transfer_cdb(0x0c, 8192, True), data_out=bytes(8192))
        loop = asyncio.get_running_loop()
        for flags in (0, 1):
            async def device():
                self.assertEqual(await self.receive(REQUEST.size), Command(0, b"").encode(CAPS_TAG))
                await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", CAPS_TAG, 0, 255, 255, flags, 0, 0))

            await asyncio.gather(device(), self.bridge.probe())
            if not flags:
                with self.assertRaisesRegex(ValueError, "at most 4096"):
                    await self.bridge.run(cmd)
                with self.assertRaises(BlockingIOError):
                    self.pico.recv(1)

        async def wide_write():
            frame = cmd.encode(0)
            self.assertEqual(await self.receive(len(frame)), frame)
            await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", 0, 0, 0, 0, 0, 0, 8192))

        _, reply = await asyncio.gather(wide_write(), self.bridge.run(cmd))
        self.assertEqual(reply.written, 8192)

    async def test_invalid_direction_and_dependency_are_rejected(self):
        with self.assertRaises(ValueError):
            await self.bridge.run(Command(6, bytes(6), 1, b"x"))
        with self.assertRaises(ValueError):
            await self.bridge.run(Command(6, bytes(6), after_good=True))

    async def test_large_single_write_and_full_count_marker(self):
        loop = asyncio.get_running_loop()
        cmd = Command(6, transfer_cdb(0x0c, 65536, True), data_out=b"\x01\x02" * 32768,
                      stream_data_out=True, pio_data_out=True)

        async def device():
            await self.receive(REQUEST.size)
            await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", CAPS_TAG, 0, 255, 255, 15, 0, 0))
            frame = await self.receive(REQUEST.size + 6 + 65536)
            self.assertEqual(REQUEST.unpack(frame[:16]), (b"SCP1", 0, 6, 6, 0, 0, 14))
            self.assertEqual(frame[16:22], bytes.fromhex("0c0001000080"))
            self.assertEqual(frame[22:], cmd.data_out)
            await loop.sock_sendall(self.pico, REPLY.pack(b"SPR1", 0, 0, 0, 0, 2, 0, 0))

        async def host():
            self.bridge.max_data_out = 65536
            with self.assertRaisesRegex(ValueError, "does not support streaming"):
                await self.bridge.run(cmd)
            self.bridge.supports_stream_write = True
            with self.assertRaisesRegex(ValueError, "does not support PIO"):
                await self.bridge.run(cmd)
            await self.bridge.probe()
            self.assertEqual(self.bridge.max_data_out, 65536)
            with self.assertRaisesRegex(ValueError, "one command at a time"):
                await self.bridge.batch((cmd, cmd))
            return await self.bridge.run(cmd)

        _, result = await asyncio.gather(device(), host())
        self.assertEqual(result.written, 65536)

    async def test_transport_failure_does_not_wait_for_unaccepted_second_frame(self):
        command = Command(6, bytes(6))

        async def device():
            await self.receive(len(command.encode(0)))
            await asyncio.get_running_loop().sock_sendall(self.pico, REPLY.pack(b"SPR1", 0, 1, 255, 255, 0, 0, 0))

        with self.assertRaisesRegex(BridgeError, "selection failed"):
            await asyncio.gather(device(), self.bridge.batch((command, command)))
        with self.assertRaisesRegex(BridgeError, "session failed"):
            await self.bridge.probe()


class AkaiTests(unittest.IsolatedAsyncioTestCase):
    async def test_append_rejects_legacy_before_any_sampler_access(self):
        bridge = AsyncMock()
        bridge.max_data_out = 4096
        akai = Akai(bridge, 6)
        akai.names = AsyncMock()
        with self.assertRaisesRegex(ValueError, "nothing sent to the sampler"):
            await akai.append("WIDE TEST", 22050, 4096, bytes(8192), block_bytes=8192)
        akai.names.assert_not_awaited()

    async def test_header_wait_trace_distinguishes_empty_poll_and_wait(self):
        akai = Akai(AsyncMock(), 6)
        akai.pending = AsyncMock(side_effect=(0, 6, 6))
        akai.command = AsyncMock(side_effect=(bytes.fromhex("f07e007c00f7"), bytes.fromhex("f07e007f00f7")))
        trace = []
        self.assertEqual(await akai.receive(5, accept_wait=True, trace=trace), bytes.fromhex("f07e007f00f7"))
        self.assertEqual([(row["pending_bytes"], row["waits"]) for row in trace], [(0, 0), (6, 1), (6, 0)])

    async def test_full_window_uses_one_read_stream(self):
        async def device(commands):
            return [Reply(0, 0, 0, (16384).to_bytes(3, "big") if c.cdb == transfer_cdb(13, 0, True)
                          else bytes(c.data_in), len(c.data_out)) for c in commands]

        bridge = AsyncMock()
        bridge.batch.side_effect = bridge.stream_reads.side_effect = device
        self.assertEqual(await Akai(bridge, 6).download(0, 8192), bytes(16384))
        bridge.stream_reads.assert_awaited_once_with([
            Command(6, transfer_cdb(0x0e, 4096, True), 4096, after_good=i != 0) for i in range(4)])

    async def test_depth_sixteen_reads_64k_in_one_dependent_stream(self):
        bridge = AsyncMock()

        async def device(commands):
            return [Reply(0, 0, 0, b"\x01\x00\x00" if c.cdb == transfer_cdb(0x0d, 0, True)
                          else bytes((i,)) * c.data_in, len(c.data_out)) for i, c in enumerate(commands)]

        bridge.batch.side_effect = bridge.stream_reads.side_effect = device
        self.assertEqual(await Akai(bridge, 6).download(0, 32768, pipeline=16, window_bytes=65536),
                         b"".join(bytes((i,)) * 4096 for i in range(16)))
        bridge.stream_reads.assert_awaited_once_with([
            Command(6, transfer_cdb(0x0e, 4096, True), 4096, after_good=i != 0) for i in range(16)])

    async def test_wide_pcm_read_cdbs_and_short_tail(self):
        bridge = AsyncMock()
        bridge.max_data_in = 4096
        akai = Akai(bridge, 6)
        with self.assertRaisesRegex(ValueError, "nothing sent to the sampler"):
            await akai.download(0, 16385, block_bytes=16384)
        bridge.batch.assert_not_awaited()
        bridge.max_data_in = 16384
        akai.pending = AsyncMock(side_effect=(0, 32770))

        async def device(commands):
            return [Reply(0, 0, 0, bytes(c.data_in), len(c.data_out)) for c in commands]

        bridge.batch.side_effect = bridge.stream_reads.side_effect = device
        timing = []
        self.assertEqual(await akai.download(0, 16385, window_bytes=65536, block_bytes=16384, timing=timing),
                         bytes(32770))
        bridge.stream_reads.assert_awaited_once_with([
            Command(6, transfer_cdb(0x0e, size, True), size, after_good=i > 0)
            for i, size in enumerate((16384, 16384, 2))])
        self.assertEqual(timing[0]["pcm_cdbs"], 3)

    async def test_download_window_sizes_change_requests_not_pcm_cdbs(self):
        full_batch = [Command(6, transfer_cdb(0x0e, 4096, True), 4096, after_good=i != 0) for i in range(4)]
        pcm = b"".join(bytes((i,)) * 4096 for i in range(16))
        for options, requests in (
            ({}, ("0000000000400000", "0040000000400000", "0000010000400000", "0040010000400000")),
            ({"window_bytes": 32768}, ("0000000000000100", "0000010000000100")),
            ({"window_bytes": 65536}, ("0000000000000200",)),
        ):
            with self.subTest(options=options):
                bridge = AsyncMock()
                akai = Akai(bridge, 6)
                per_request = len(pcm) // len(requests)
                akai.pending = AsyncMock(side_effect=[0, per_request] * len(requests))
                bridge.batch.side_effect = lambda commands: [Reply(0, 0, 0, b"", len(c.data_out)) for c in commands]
                bridge.stream_reads.side_effect = [
                    [Reply(0, 0, 0, pcm[offset:offset + 4096], 0) for offset in range(start, start + 16384, 4096)]
                    for start in range(0, len(pcm), 16384)]

                self.assertEqual(await akai.download(0, 32768, **options), pcm)
                self.assertEqual(bridge.stream_reads.await_count, 4)
                self.assertEqual([call.args[0] for call in bridge.stream_reads.await_args_list], [full_batch] * 4)
                self.assertEqual([call.kwargs for call in akai.pending.await_args_list], [{}, {"bulk": True}] * len(requests))
                expected = []
                for request in requests:
                    message = bytes.fromhex(f"f047000c480000{request}0100f7")
                    expected.extend([
                        Command(6, bytes.fromhex("090001010000")),
                        Command(6, transfer_cdb(0x0c, len(message)), data_out=message),
                        Command(6, bytes.fromhex("090000000000")),
                    ])
                self.assertEqual([c for call in bridge.batch.await_args_list for c in call.args[0]], expected)

    async def test_wide_download_uses_short_final_window_at_next_offset(self):
        bridge = AsyncMock()
        akai = Akai(bridge, 6)
        akai.pending = AsyncMock(side_effect=(0, 65536, 0, 6))

        async def device(commands):
            return [Reply(0, 0, 0, bytes((c.data_in == 6,)) * c.data_in, len(c.data_out)) for c in commands]

        bridge.batch.side_effect = bridge.stream_reads.side_effect = device
        self.assertEqual(await akai.download(129, 32771, window_bytes=65536), bytes(65536) + b"\x01" * 6)
        commands = [c for call in bridge.batch.await_args_list for c in call.args[0]]
        self.assertEqual([c.data_out for c in commands if c.data_out], [
            bytes.fromhex("f047000c48010100000000000002000100f7"),
            bytes.fromhex("f047000c48010100000200030000000100f7"),
        ])
        self.assertEqual([c for c in commands if c.data_in], [Command(6, transfer_cdb(0x0e, 6, True), 6)])

    async def test_large_window_uses_full_three_byte_notification_and_4k_cdbs(self):
        for window_bytes, count, notice in ((131072, "00000400", "020000"), (262144, "00000800", "040000"),
                                            (524288, "00001000", "080000")):
            with self.subTest(window_bytes=window_bytes):
                bridge = AsyncMock()

                async def device(commands):
                    return [Reply(0, 0, 0, bytes.fromhex(notice) if c.cdb == transfer_cdb(0x0d, 0, True)
                                  else bytes(c.data_in), len(c.data_out)) for c in commands]

                bridge.batch.side_effect = bridge.stream_reads.side_effect = device
                self.assertEqual(await Akai(bridge, 6).download(0, window_bytes // 2, window_bytes=window_bytes),
                                 bytes(window_bytes))
                control = [c for call in bridge.batch.await_args_list for c in call.args[0]]
                self.assertEqual([c.cdb[0] for c in control], [9, 13, 12, 13, 9])
                self.assertEqual(control[2].data_out, bytes.fromhex(f"f047000c48000000000000{count}0100f7"))
                expected = [Command(6, transfer_cdb(0x0e, 4096, True), 4096, after_good=i != 0) for i in range(4)]
                self.assertEqual([call.args[0] for call in bridge.stream_reads.await_args_list],
                                 [expected] * (window_bytes // (4 * 4096)))

    async def test_cp64_download_uses_full_cdb_and_rebatches_split_tail(self):
        full = Command(6, transfer_cdb(0x0e, 65536, True), 65536, pcm_in=True)
        split_32k = Command(6, transfer_cdb(0x0e, 32768, True), 32768, pcm_in=True)
        split_16k = Command(6, transfer_cdb(0x0e, 16384, True), 16384, pcm_in=True)
        cases = (
            (1, [
                [full],
                [split_32k],
                [split_16k],
            ], [
                (0, 65536, 1),
                (65536, 32768, 1),
                (98304, 16384, 1),
            ]),
            (2, [
                [full, Command(6, transfer_cdb(0x0e, 32768, True), 32768, after_good=True, pcm_in=True)],
                [split_16k],
            ], [
                (0, 98304, 2),
                (98304, 16384, 1),
            ]),
        )
        for pipeline, expected_batches, expected_timing in cases:
            with self.subTest(pipeline=pipeline):
                bridge = AsyncMock()
                bridge.max_data_in = 4096
                bridge.max_pcm_data_in = MAX_PCM_64_DATA_IN
                bridge.supports_pcm_in = True
                akai = Akai(bridge, 6)
                akai.pending = AsyncMock(side_effect=(0, 114688))
                read_batches = []

                async def device(commands):
                    if any(c.cdb and c.cdb[0] == 0x0e and c.cdb[5] == 0x80 for c in commands):
                        read_batches.append(commands)
                    return [Reply(0, 0, 0, bytes(c.data_in), len(c.data_out)) for c in commands]

                bridge.batch.side_effect = device
                bridge.stream_reads.side_effect = device
                timing = []
                pcm = await akai.download(0, 57344, pipeline=pipeline, window_bytes=524288,
                                          block_bytes=MAX_PCM_64_DATA_IN, timing=timing, pcm_in=True)
                self.assertEqual(pcm, bytes(114688))
                self.assertEqual(read_batches, expected_batches)
                self.assertEqual(timing[0]["pcm_cdbs"], 3)
                self.assertEqual([(batch["offset_bytes"], batch["pcm_bytes"], batch["cdbs"])
                                  for batch in timing[0]["batches"]], expected_timing)
                for batch in read_batches:
                    for index, command in enumerate(batch):
                        header = REQUEST.unpack(command.encode(index)[:16])
                        expected_flags = PCM_IN_FLAG | int(command.after_good)
                        if command.data_in == MAX_PCM_64_DATA_IN:
                            self.assertEqual(header[4:7], (0, 0, expected_flags | FULL_IN_FLAG))
                        else:
                            self.assertEqual(header[4:7], (command.data_in, 0, expected_flags))

    async def test_experimental_windows_split_1119344_byte_cp64_download(self):
        total = 1119344
        cases = (
            (1024 * 1024, ((0, 1048576), (1048576, 70768))),
            (2 * 1024 * 1024, ((0, 1119344),)),
        )
        for window, windows in cases:
            with self.subTest(window=window):
                bridge = AsyncMock()
                bridge.max_data_in = 4096
                bridge.max_pcm_data_in = MAX_PCM_64_DATA_IN
                bridge.supports_pcm_in = True
                akai = Akai(bridge, 6)
                akai.pending = AsyncMock(side_effect=[value for _, size in windows for value in (0, size)])
                requests, reads = [], []

                async def device(commands):
                    for command in commands:
                        if command.data_out.startswith(bytes.fromhex("f047000c48")):
                            requests.append(command.data_out)
                        elif command.cdb and command.cdb[0] == 0x0e and command.cdb[5] == 0x80:
                            reads.append(command.data_in)
                    return [Reply(0, 0, 0, bytes(c.data_in), len(c.data_out)) for c in commands]

                bridge.batch.side_effect = device
                bridge.stream_reads.side_effect = device
                timing = []
                pcm = await akai.download(0, total // 2, window_bytes=window,
                                          block_bytes=MAX_PCM_64_DATA_IN, timing=timing, pcm_in=True)
                self.assertEqual(pcm, bytes(total))
                self.assertEqual([(row["start_frame"] * 2, row["advertised_bytes"]) for row in timing],
                                 list(windows))
                self.assertEqual(requests, [
                    bytes.fromhex("f047000c48") + b"\0\0" + septets(start // 2, 4)
                    + septets(size // 2, 4) + bytes.fromhex("0100f7")
                    for start, size in windows])
                self.assertEqual(reads, [MAX_PCM_64_DATA_IN] * 17 + [5232])

    async def test_experimental_window_small_sample_uses_remaining_bytes(self):
        for window in (1024 * 1024, 2 * 1024 * 1024):
            with self.subTest(window=window):
                bridge = AsyncMock()
                bridge.max_data_in = 4096
                bridge.max_pcm_data_in = MAX_PCM_64_DATA_IN
                bridge.supports_pcm_in = True
                akai = Akai(bridge, 6)
                akai.pending = AsyncMock(side_effect=(0, 4098))
                requests, reads = [], []

                async def device(commands):
                    for command in commands:
                        if command.data_out.startswith(bytes.fromhex("f047000c48")):
                            requests.append(command.data_out)
                        elif command.cdb and command.cdb[0] == 0x0e and command.cdb[5] == 0x80:
                            reads.append(command.data_in)
                    return [Reply(0, 0, 0, bytes(c.data_in), len(c.data_out)) for c in commands]

                bridge.batch.side_effect = device
                bridge.stream_reads.side_effect = device
                pcm = await akai.download(0, 2049, window_bytes=window,
                                          block_bytes=MAX_PCM_64_DATA_IN, pcm_in=True)
                self.assertEqual(pcm, bytes(4098))
                self.assertEqual(requests, [
                    bytes.fromhex("f047000c48") + b"\0\0" + septets(0, 4)
                    + septets(2049, 4) + bytes.fromhex("0100f7")])
                self.assertEqual(reads, [4098])

    async def test_download_rejects_experimental_window_without_pcm_or_over_limit(self):
        bridge = AsyncMock()
        akai = Akai(bridge, 6)
        for window in (1024 * 1024, 2 * 1024 * 1024):
            with self.subTest(window=window), \
                    self.assertRaisesRegex(ValueError, "requires --pcm-in"):
                await akai.download(0, 32768, window_bytes=window)
        with self.assertRaisesRegex(ValueError, "Invalid SCP1 read window size"):
            await akai.download(0, 32768, window_bytes=4 * 1024 * 1024, pcm_in=True)
        with self.assertRaisesRegex(ValueError, "Invalid SCP1 readback window size"):
            await akai.append("TEST", 22050, 1, bytes(2), readback_window_bytes=1024 * 1024)
        bridge.batch.assert_not_awaited()
        bridge.stream_reads.assert_not_awaited()

    async def test_benchmark_displays_actual_max_request_when_window_exceeds_sample(self):
        pcm = bytes(1119344)
        for window, message in ((1024 * 1024, None), (2 * 1024 * 1024, "actual max 1119344 bytes")):
            with self.subTest(window=window):
                args = SimpleNamespace(action="benchmark", target=6, index=1, reference="ref.wav",
                                       runs=1, pipeline=4, window_bytes=window,
                                       block_bytes=MAX_PCM_64_DATA_IN, timing=False, discard=None, pcm_in=True)
                bridge = AsyncMock()
                bridge.probe_pcm_in.return_value = True
                output = StringIO()
                with patch("bluescsi_akai_passthrough.Akai") as akai_type, \
                        patch("bluescsi_akai_passthrough.read_wav",
                              return_value=(22050, len(pcm) // 2, pcm)), \
                        patch("bluescsi_akai_passthrough.parse_status", return_value={"os_version": "1.02"}), \
                        redirect_stdout(output):
                    akai = akai_type.return_value
                    akai.sample = AsyncMock(return_value={"frames": len(pcm) // 2, "sample_rate_hz": 22050,
                                                         "stereo_partner_address_raw": 0xffff, "name": "TEST"})
                    akai.metadata = AsyncMock()
                    akai.download = AsyncMock(return_value=pcm)
                    await operate(args, bridge, None)
                self.assertIn(f"{window} bytes/request", output.getvalue())
                if message:
                    self.assertIn(message, output.getvalue())
                else:
                    self.assertNotIn("actual max", output.getvalue())

    async def test_download_rejects_cp64_without_pcm_or_capability(self):
        bridge = AsyncMock()
        bridge.max_data_in = 4096
        bridge.max_pcm_data_in = MAX_PCM_DATA_IN
        akai = Akai(bridge, 6)
        with self.assertRaisesRegex(ValueError, "64 KiB READ requires --pcm-in"):
            akai.check_read_block(MAX_PCM_64_DATA_IN)
        with self.assertRaisesRegex(ValueError, "Firmware does not support 65536 DATA IN bytes"):
            akai.check_read_block(MAX_PCM_64_DATA_IN, pcm_in=True)
        with self.assertRaisesRegex(ValueError, "Invalid SCP1 read CDB size"):
            akai.check_read_block(32769, pcm_in=True)
        bridge.batch.assert_not_awaited()
        bridge.stream_reads.assert_not_awaited()

    async def test_wide_download_rejects_mismatched_size_without_pcm_or_retry(self):
        bridge = AsyncMock()

        async def device(commands):
            return [Reply(0, 0, 0, b"\x00\x40\x00" if c.cdb == transfer_cdb(0x0d, 0, True)
                          else bytes(c.data_in), len(c.data_out)) for c in commands]

        bridge.batch.side_effect = device
        with self.assertRaisesRegex(ValueError, "Sampler advertised 16384 PCM bytes, expected 65536"):
            await Akai(bridge, 6).download(0, 32768, window_bytes=65536)
        bridge.stream_reads.assert_not_awaited()
        self.assertEqual([c.cdb[0] for call in bridge.batch.await_args_list for c in call.args[0]], [9, 13, 12, 13, 9])

    async def test_download_rejects_invalid_window_before_sampler_access(self):
        bridge = AsyncMock()
        with self.assertRaisesRegex(ValueError, "Invalid SCP1 read window size"):
            await Akai(bridge, 6).download(0, 32768, window_bytes=65535)
        bridge.batch.assert_not_awaited()
        bridge.stream_reads.assert_not_awaited()

    async def test_benchmark_can_compare_all_depths_or_hold_depth_fixed(self):
        pcm = bytes(65536)
        for pipeline, depths, timing in ((None, (1, 2, 4), False), (4, (4,), True)):
            with self.subTest(pipeline=pipeline):
                args = SimpleNamespace(action="benchmark", target=6, index=1, reference="ref.wav",
                                       runs=1, pipeline=pipeline, window_bytes=65536, block_bytes=4096, timing=timing,
                                       discard=None)
                bridge = AsyncMock()
                output = StringIO()
                with patch("bluescsi_akai_passthrough.Akai") as akai_type, \
                        patch("bluescsi_akai_passthrough.read_wav", return_value=(22050, 32768, pcm)), \
                        patch("bluescsi_akai_passthrough.parse_status", return_value={"os_version": "1.02"}), \
                        redirect_stdout(output):
                    akai = akai_type.return_value
                    akai.sample = AsyncMock(return_value={"frames": 32768, "sample_rate_hz": 22050,
                                                         "stereo_partner_address_raw": 0xffff, "name": "TEST"})
                    akai.metadata = AsyncMock()
                    akai.download = AsyncMock(return_value=pcm)
                    await operate(args, bridge, None)

                self.assertEqual(akai.download.await_args_list,
                                 [call(1, 32768, pipeline=depth, window_bytes=65536,
                                       block_bytes=4096, timing=[] if timing else None, discard=None,
                                       pcm_in=False) for depth in depths])
                self.assertIn("65536 bytes/request", output.getvalue())
                self.assertIn("pipeline 4: median", output.getvalue())
                rows = [json.loads(line) for line in output.getvalue().splitlines() if line.startswith("{")]
                self.assertEqual([(row["trial"], row["slot"], row["pipeline"], row["window_bytes"], row["windows"])
                                  for row in rows], [(1, 1, 4, 65536, [])] if timing else [])

    async def test_download_timing_tracks_polls_and_short_tail_per_window(self):
        bridge = AsyncMock()

        async def device(commands):
            return [Reply(0, 0, 0, bytes(c.data_in), len(c.data_out)) for c in commands]

        bridge.batch.side_effect = bridge.stream_reads.side_effect = device
        akai = Akai(bridge, 6)
        akai.pending = AsyncMock(side_effect=(0, 0, 16384, 0, 2))
        windows = []
        with patch("bluescsi_akai_passthrough.time", wraps=time) as clock:
            clock.perf_counter.side_effect = range(18)
            self.assertEqual(await akai.download(0, 8193, pipeline=2, timing=windows), bytes(16386))
        self.assertEqual(windows, [
            dict(start_frame=start, frames=frames, advertised_bytes=2 * frames, ready_polls=polls, pcm_cdbs=cdbs,
                 bulk_enter_ms=1000, request_ms=1000, ready_ms=1000, pcm_ms=5000 if start == 0 else 3000,
                 bulk_exit_ms=1000, batches=[
                     dict(offset_bytes=offset, pcm_bytes=size, cdbs=count, exchange_ms=1000, host_gap_ms=gap)
                     for offset, size, count, gap in ([(0, 8192, 2, None), (8192, 8192, 2, 1000)] if start == 0
                                                       else [(0, 2, 1, None)])
                 ])
            for start, frames, polls, cdbs in ((0, 8192, 2, 4), (8192, 1, 1, 1))
        ])

    async def test_missing_sample_header_points_to_zero_based_list(self):
        akai = Akai(AsyncMock(), 6)
        akai.metadata = AsyncMock(return_value=bytes.fromhex("f04700164801f7"))
        with self.assertRaisesRegex(ValueError, r"No sample in slot 1; run 'list'.*numbered from 0"):
            await akai.sample(1)
        akai.metadata.assert_awaited_once_with(0x0a, b"\x01\x00")

    async def test_bulk_download_keeps_advertised_count_and_batches_cdbs(self):
        async def device(commands):
            calls.append(commands)
            replies = []
            for command in commands:
                cdb = command.cdb
                data = bytes(command.data_in)
                if cdb == transfer_cdb(0x0d, 0, True):
                    data = (4100).to_bytes(3, "big")
                replies.append(Reply(0, 0, 0, data, len(command.data_out)))
            return replies

        calls = []
        bridge = AsyncMock()
        bridge.batch.side_effect = device
        self.assertEqual(await Akai(bridge, 6).download(129, 2050), bytes(4100))
        self.assertEqual(calls[2][0].data_out[:7], bytes.fromhex("f047000c480101"))
        self.assertEqual(calls[-2], [Command(6, transfer_cdb(0x0e, 4096, True), 4096),
                                     Command(6, transfer_cdb(0x0e, 4, True), 4, after_good=True)])
        self.assertEqual(calls[-1][0].cdb, bytes.fromhex("090000000000"))

    async def test_pcm_header(self):
        header = parse_sample(sample_sysex(130, "BRIDGE TEST", 2301, 22050), 130)
        self.assertEqual((header["name"], header["frames"], header["play_end_raw"],
                          header["sample_rate_hz"], header["stereo_partner_address_raw"]),
                         ("BRIDGE TEST", 2301, 2300, 22050, 65535))
        self.assertEqual(parse_sample(sample_sysex(0, "LOW RATE", 256, 11025), 0)["sample_rate_hz"], 11025)

    async def test_append_waits_for_header_ack_before_queuing_pcm(self):
        pcm = b"\x01\x02" * 2050
        calls = []

        async def device(commands):
            calls.extend(commands)
            return [Reply(0, 0, 0, bytes(c.data_in), len(c.data_out)) for c in commands]

        bridge = AsyncMock()
        bridge.batch.side_effect = device
        akai = Akai(bridge, 6)
        akai.names = AsyncMock(return_value=[])
        # STAT: version 1.02, two total/free blocks, 4096 total/free words.
        stat = bytes.fromhex("f047000148021002000200002000000020000000f7")
        akai.metadata = AsyncMock(side_effect=[bytes.fromhex("f04700164801f7"), stat])
        akai.sample = AsyncMock(return_value={"name": "BRIDGE TEST", "frames": 2050, "sample_rate_hz": 22050})
        akai.receive = AsyncMock(return_value=bytes.fromhex("f04700164800f7"))
        akai.download = AsyncMock(return_value=pcm)
        self.assertEqual(await akai.append("BRIDGE TEST", 22050, 2050, pcm), 0)
        akai.receive.assert_awaited_once_with(5, accept_wait=True)
        self.assertEqual(calls[2].data_out, sample_sysex(0, "BRIDGE TEST", 2050, 22050))
        self.assertEqual(calls[3:5], [Command(6, transfer_cdb(0x0c, 4096, True), data_out=pcm[:4096]),
                                      Command(6, transfer_cdb(0x0c, 4, True), data_out=pcm[4096:], after_good=True)])
        self.assertEqual(calls[5].cdb, bytes.fromhex("090000000000"))
        akai.download.assert_awaited_once_with(0, 2050, window_bytes=16384)

    async def test_bulk_roundtrip_uses_large_readback_window_and_checks_pcm(self):
        pcm = b"\x01\x02" * (262144 + 1)
        for corrupt in (False, True):
            with self.subTest(corrupt=corrupt):
                bridge = AsyncMock()
                written = bytearray()
                requests, reads = [], []
                notices = iter((524288, 2))

                async def device(commands):
                    replies = []
                    for c in commands:
                        data = bytes(c.data_in)
                        if c.cdb[0] == 0x0c and c.cdb[-1] == 0x80:
                            written.extend(c.data_out)
                        elif c.data_out.startswith(bytes.fromhex("f047000c48")):
                            requests.append(c.data_out)
                        elif c.cdb == transfer_cdb(0x0d, 0, True):
                            data = next(notices).to_bytes(3, "big")
                        elif c.cdb[0] == 0x0e and c.cdb[-1] == 0x80:
                            data = b"\x01\x02" * (c.data_in // 2)
                            if corrupt and c.data_in == 2:
                                data = b"\x02\x01"
                            reads.append(c.data_in)
                        replies.append(Reply(0, 0, 0, data, len(c.data_out)))
                    return replies

                bridge.batch.side_effect = bridge.stream_reads.side_effect = device
                akai = Akai(bridge, 6)
                akai.names = AsyncMock(return_value=[])
                akai.metadata = AsyncMock(side_effect=[bytes.fromhex("f04700164801f7"), b"STAT"])
                akai.sample = AsyncMock(return_value={"name": "BULK RT", "frames": 262145, "sample_rate_hz": 22050})
                akai.receive = AsyncMock(return_value=bytes.fromhex("f04700164800f7"))
                timing = {}
                roundtrip = {}
                with patch("bluescsi_akai_passthrough.parse_status",
                           return_value={"free_ram_bytes": len(pcm), "free_header_blocks": 1}):
                    append = akai.append("BULK RT", 22050, 262145, pcm, timing=timing,
                                         readback_window_bytes=524288, roundtrip=roundtrip)
                    if corrupt:
                        with self.assertRaisesRegex(ValueError, "Uploaded PCM differs"):
                            await append
                        self.assertFalse(roundtrip)
                    else:
                        self.assertEqual(await append, 0)
                        self.assertEqual(timing["readback_window_bytes"], 524288)
                        self.assertLessEqual(roundtrip["pcm_started"], roundtrip["verify_started"])
                        self.assertLessEqual(roundtrip["verify_started"], roundtrip["ended"])
                self.assertEqual(written, pcm)
                self.assertEqual(requests, [bytes.fromhex("f047000c48000000000000000010000100f7"),
                                            bytes.fromhex("f047000c48000000001000010000000100f7")])
                self.assertEqual(reads, [4096] * 128 + [2])

    async def test_append_rejects_invalid_readback_window_before_sampler_access(self):
        bridge = AsyncMock()
        with self.assertRaisesRegex(ValueError, "Invalid SCP1 readback window size"):
            await Akai(bridge, 6).append("BULK RT", 22050, 1, bytes(2), readback_window_bytes=4096)
        bridge.batch.assert_not_awaited()
