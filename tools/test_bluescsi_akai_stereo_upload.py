from pathlib import Path
import struct
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
import wave

import bluescsi_akai_stereo_upload as stereo


class StereoUploadTest(unittest.TestCase):
    def test_short_riff_size_only_recovers_complete_data_chunk(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "loop.wav"
            pcm = bytes(range(64))
            with wave.open(str(path), "wb") as wav:
                wav.setparams((1, 2, 44100, 0, "NONE", "not compressed"))
                wav.writeframes(pcm)
            raw = bytearray(path.read_bytes())
            struct.pack_into("<I", raw, 4, len(raw) - 12)
            path.write_bytes(raw)
            self.assertEqual(stereo.read_wav(path, 1), (44100, 32, pcm))
            self.assertEqual(path.read_bytes(), raw)
            for broken in (raw[:-4], raw[:-1], raw + b"extra"):
                path.write_bytes(broken)
                with self.assertRaisesRegex(ValueError, "Truncated WAV"):
                    stereo.read_wav(path, 1)

    def setUp(self):
        self.names = stereo.stereo_names(Path("pair.wav"))
        self.channels = (b"\x01\x80\x02\x00", b"\xff\x7f\xff\xff")
        self.left, self.right = (name for name, _ in self.names)

    def test_split_preserves_channel_order_and_signed_pcm(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "pair.wav"
            with wave.open(str(path), "wb") as wav:
                wav.setparams((2, 2, 44100, 0, "NONE", "not compressed"))
                wav.writeframes(struct.pack("<hhhh", -32767, 32767, 2, -1))
            self.assertEqual(stereo.load_stereo(path), (44100, self.channels))
            with wave.open(str(path), "wb") as wav:
                wav.setparams((1, 2, 44100, 0, "NONE", "not compressed"))
                wav.writeframes(self.channels[0])
            with self.assertRaisesRegex(ValueError, "stereo 16-bit"):
                stereo.load_stereo(path)
        self.assertEqual((self.left, self.right), ("PAIR-L", "PAIR-R"))
        self.assertEqual(self.names[0][1][4], 0x27)
        for invalid in ("PAIR.WAV", "ELEVENCHARS", "", " LEAD", "A/B", "pair"):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                stereo.stereo_names(Path("pair.wav"), invalid)

    def test_preview_and_collision_never_upload(self):
        with (patch.object(stereo, "require_info"), patch.object(stereo, "require_cap"),
              patch.object(stereo, "list_samples", side_effect=[[], [], ["pair-r"]]),
              patch.object(stereo, "exchange", return_value=stereo.NO_HEADER) as exchange,
              patch.object(stereo, "parse_status", return_value={"free_header_blocks": 2, "free_ram_bytes": 8}),
              patch.object(stereo, "bulk_upload_fixture") as upload):
            preview = stereo.upload_stereo(1, self.names, 44100, self.channels)
            self.assertFalse(preview["applied"])
            self.assertEqual([x["index"] for x in preview["samples"]], [0, 1])
            with self.assertRaisesRegex(ValueError, "already exists"):
                stereo.upload_stereo(1, self.names, 44100, self.channels, apply=True)
        self.assertEqual([call.args[1] for call in exchange.call_args_list], [b"STAT", b"SDAT 0000"])
        upload.assert_not_called()

    def test_reads_extensionless_mono_files_without_resampling(self):
        with TemporaryDirectory() as directory:
            paths = [Path(directory) / label for label in ("TEST-L", "TEST-R")]

            def write(path, data, rate=44100):
                with wave.open(str(path), "wb") as wav:
                    wav.setparams((1, 2, rate, 0, "NONE", "not compressed"))
                    wav.writeframes(data)

            for path, data in zip(paths, self.channels):
                write(path, data)
            self.assertEqual(stereo.load_stereo(*paths), (44100, self.channels))
            write(paths[1], self.channels[1], 22050)
            with self.assertRaisesRegex(ValueError, "same rate and frame count"):
                stereo.load_stereo(*paths)

    def test_upload_checks_each_slot_and_stops_on_mismatch(self):
        def snapshot(i, names):
            header = bytes(3) + self.names[i][1] + bytes(177)
            return names, i + 1, header, {"frames": 2, "sample_rate_hz": 44100}

        before = ["EXISTING"]
        after_left = before + [self.left]
        for fail in (None, "left-pcm", "right-slot"):
            with (self.subTest(fail=fail), patch.object(stereo, "require_info"), patch.object(stereo, "require_cap"),
                  patch.object(stereo, "list_samples", side_effect=[before, before, after_left]),
                  patch.object(stereo, "exchange", side_effect=[b"status", stereo.NO_HEADER,
                               b"occupied" if fail == "right-slot" else stereo.NO_HEADER]) as exchange,
                  patch.object(stereo, "parse_status", return_value={"free_header_blocks": 2, "free_ram_bytes": 8}),
                  patch.object(stereo, "bulk_upload_fixture") as upload,
                  patch.object(stereo, "sample_snapshot", side_effect=[snapshot(0, after_left),
                               snapshot(1, after_left + [self.right])]),
                  patch.object(stereo, "pcm", side_effect=[b"bad", b""] if fail == "left-pcm" else self.channels)):
                if fail is None:
                    result = stereo.upload_stereo(1, self.names, 44100, self.channels, apply=True, verify_pcm=True)
                    self.assertTrue(result["applied"] and result["pcm_verified"])
                else:
                    with self.assertRaisesRegex(ValueError, "no automatic retry or deletion"):
                        stereo.upload_stereo(1, self.names, 44100, self.channels, apply=True, verify_pcm=True)
                count = 1 if fail else 2
                self.assertEqual([call.args[1:5] for call in upload.call_args_list],
                                 [(i + 1, self.names[i][1], 44100, self.channels[i]) for i in range(count)])
                probes = [call.args[1] for call in exchange.call_args_list]
                self.assertEqual(probes, [b"STAT", b"SDAT 0001"] + ([] if fail == "left-pcm" else [b"SDAT 0002"]))
