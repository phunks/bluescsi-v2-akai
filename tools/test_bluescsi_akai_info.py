import unittest
from unittest.mock import patch

from bluescsi_akai_info import (compare_stereo_addresses, parse_global, parse_sample, parse_status, read_firmware_version,
                               read_append_candidate, read_global, read_hardware, read_info, read_stereo_snapshot,
                               report_os_version)
from test_bluescsi_akai_program import header, name_bytes, sysex


class AkaiInfoTest(unittest.TestCase):
    def test_firmware_version_reads_cdc_without_sampler_status(self):
        good = b'OK {"firmware_version":"2026.08.18-dev","akai_api_version":1,"bulk_timing":true}'
        patch_id = "0123456789abcdef0123456789abcdef01234567"
        updated = good[:-1] + f',"akai_firmware_version":"0.1.1","akai_patch_id":"{patch_id}"}}'.encode()
        with (patch("bluescsi_akai_info.query") as query, patch("bluescsi_akai_info.write_line") as send,
              patch("bluescsi_akai_info.read_line", side_effect=[good, updated, updated.replace(patch_id.encode(), b"bad"),
                                                               b"ERR invalid-command", b"OK {}"])):
            self.assertEqual(read_firmware_version(42), {"firmware_version": "2026.08.18-dev",
                                                        "akai_api_version": 1, "bulk_timing": True})
            query.assert_called_once_with(42, ping_only=True)
            send.assert_called_once_with(42, b"FWVER\n", 2)
            version = read_firmware_version(42)
            self.assertEqual((version["akai_firmware_version"], version["akai_patch_id"]), ("0.1.1", patch_id))
            with self.assertRaisesRegex(ValueError, "Invalid FWVER report"):
                read_firmware_version(42)
            with self.assertRaisesRegex(ValueError, "does not support FWVER"):
                read_firmware_version(42)
            with self.assertRaisesRegex(ValueError, "Invalid FWVER report"):
                read_firmware_version(42)

    def test_report_os_version_is_best_effort_and_override_skips_stat(self):
        with patch("bluescsi_akai_info.read_info") as read:
            self.assertEqual(report_os_version(42, "1.02"),
                             {"os_version": "1.02", "os_version_source": "operator"})
            read.assert_not_called()
            read.return_value = {"os_version": "2.00", "stat_version_raw": [0, 17]}
            self.assertEqual(report_os_version(42),
                             {"os_version": "2.00", "os_version_source": "STAT", "stat_version_raw": [0, 17]})
            read.return_value = {"os_version": None, "stat_version_raw": None}
            self.assertIsNone(report_os_version(42)["os_version"])
            read.side_effect = TimeoutError("STAT timed out")
            self.assertEqual(report_os_version(42), {"os_version": None, "os_version_source": "unavailable",
                                                     "os_version_error": "STAT timed out"})

    def test_hardware_requires_capability_and_keeps_unknown_distinct_from_error(self):
        report = b'OK {"sample_ram_total_bytes":25165824,"stat_version_raw":[0,17],"boards":{"eb16":"unknown"}}'
        with (patch("bluescsi_akai_info.query"), patch("bluescsi_akai_info.write_line") as send,
              patch("bluescsi_akai_info.read_line", side_effect=[b"ERR invalid-command", b"AKAI-HARDWARE-1", report,
                    b"AKAI-HARDWARE-1", b"ERR unsupported-stat-layout"])):
            with self.assertRaisesRegex(ValueError, "AKAI-HARDWARE-1"):
                read_hardware(42)
            send.assert_called_once_with(42, b"HWCAPS\n", 2)
            data = read_hardware(42)
            send.assert_called_with(42, b"HWSTAT\n", 2)
            self.assertEqual(data["sample_ram_total_bytes"], 25165824)
            self.assertEqual(data["boards"]["eb16"], "unknown")
            self.assertEqual((data["stat_version_raw"], data["os_version"]), ([0, 17], "2.00"))
            with self.assertRaisesRegex(ValueError, "unsupported-stat-layout"):
                read_hardware(42)

    def test_global_decodes_misc_block_and_preserves_out_of_range_values_as_raw(self):
        data = bytearray(48)
        data[:9] = bytes((5, 0, 1, 0, 0, 0, 75, 215, 12))
        result = parse_global(header(0x11, b"", data))
        self.assertEqual((result["program_change_channel"], result["master_tune_semitones"],
                          result["master_tune_cents"], result["output_level_raw"]), (6, -50, 25, 12))
        data[:3] = bytes((255, 1, 1))
        self.assertEqual(parse_global(header(0x11, b"", data))["program_change_channel"], "omni")
        data[2], data[6] = 0, 101
        result = parse_global(header(0x11, b"", data))
        self.assertEqual(result["program_change_channel"], "off")
        self.assertIsNone(result["master_tune_cents"])
        self.assertEqual(result["misc_header_hex"], data.hex())

    def test_global_rejects_wrong_opcode_length_and_nibbles(self):
        frame = header(0x11, b"", bytes(48))
        for bad in (header(0x10, b"", bytes(48)), header(0x11, b"", bytes(47)),
                    frame[:5] + b"\x10" + frame[6:], frame[:-1]):
            with self.assertRaises(ValueError):
                parse_global(bad)

    def test_global_requires_capability_before_sending_read(self):
        with (patch("bluescsi_akai_info.query"), patch("bluescsi_akai_info.write_line") as send,
              patch("bluescsi_akai_info.read_line", side_effect=[b"ERR invalid-command", b"AKAI-GLOBAL-READ-1"]),
              patch("bluescsi_akai_info.exchange", return_value=header(0x11, b"", bytes(48))) as exchange):
            with self.assertRaisesRegex(ValueError, "AKAI-GLOBAL-READ-1"):
                read_global(42)
            exchange.assert_not_called()
            self.assertEqual(read_global(42)["program_change_channel"], "off")
        send.assert_called_with(42, b"GDATCAPS\n", 2)
        exchange.assert_called_once_with(42, b"GDAT")

    def setUp(self):
        data = bytearray(150)
        data[:3] = bytes((3, 1, 60))
        data[3:15] = name_bytes("SINE")
        data[15:17] = b"\x80\x01"
        for offset, size, value in ((26, 4, 70000), (30, 4, 100), (34, 4, 69000),
                                    (38, 4, 45000), (42, 6, 0x123456789abc),
                                    (48, 2, 9999), (138, 2, 44100)):
            data[offset:offset+size] = value.to_bytes(size, "little")
        self.data = data
        self.reply = header(0x0b, b"\x02\x09", data)  # index 146, not a septet pair

    def test_append_candidate_requires_exact_no_header_reply(self):
        occupied = header(0x0b, b"\x00\x00", self.data)
        for reply, expected in ((sysex(0x16, b"\x01"), True), (occupied, False), (sysex(0x16, b"\x02"), False)):
            with (self.subTest(reply=reply), patch("bluescsi_akai_info.read_info", return_value={"free_ram_bytes": 100}),
                  patch("bluescsi_akai_info.list_samples", return_value=["SINE"]),
                  patch("bluescsi_akai_info.exchange", side_effect=[occupied, reply]) as exchange):
                if expected:
                    self.assertEqual(read_append_candidate(42)["append_candidate"], 1)
                else:
                    with self.assertRaisesRegex(ValueError, "no-header reply"):
                        read_append_candidate(42)
                self.assertEqual(exchange.call_args.args, (42, b"SDAT 0001"))

    def test_sample_reads_exact_frame_and_loop_fields(self):
        sample = parse_sample(self.reply, 146)
        self.assertEqual((sample["name"], sample["root_note"], sample["sample_rate_hz"]), ("SINE", 60, 44100))
        self.assertEqual((sample["frames"], sample["play_start_raw"], sample["play_end_raw"]), (70000, 100, 69000))
        self.assertEqual(sample["loops"][0], {"slot": 1, "point_raw": 45000,
                                             "length_raw": 0x123456789abc, "length_frames": 0x12345678,
                                             "length_fraction_raw": 0x9abc, "dwell_raw": 9999})
        self.assertEqual(parse_sample(header(0x0b, b"\x12\x01", self.data), 146), sample)

    def test_status_decodes_7_bit_words_and_converts_to_bytes(self):
        reply = sysex(1, bytes.fromhex("12 01 60 03 2c 01 00 00 00 08 45 46 07 02 00"))
        status = parse_status(reply)
        self.assertEqual((status["total_header_blocks"], status["free_header_blocks"]), (480, 172))
        self.assertEqual(status["total_sample_words"], 0x1000000)
        self.assertEqual(status["free_sample_words"], 0x41e345)
        self.assertEqual(status["free_ram_bytes"], 0x83c68a)
        self.assertIsNone(parse_status(reply[:11] + bytes(4) + reply[15:])["free_ram_bytes"])

    def test_invalid_sample_replies(self):
        for reply, index in ((self.reply, 145), (self.reply[:-1], 146),
                             (header(0x0b, b"\x02\x09", self.data[:85]), 146)):
            with self.assertRaises(ValueError):
                parse_sample(reply, index)

    def test_reads_native_xl_stereo_header_with_tag_83(self):
        raw = bytearray(self.data + bytes(42))
        raw[0] = 0x83
        raw[3:15] = bytes.fromhex("00 00 00 00 00 00 09 0a 0a 02 27 16")
        raw[136:138] = b"\x9c\x90"
        reply = header(11, b"\x0a\x00", raw)
        info = parse_sample(reply, 10)
        self.assertEqual(info["name"], "0000009  2-L")
        self.assertEqual(info["stereo_partner_address_raw"], 0x909c)
        for invalid in (raw[:150], b"\x82" + raw[1:], raw[:15] + b"\0" + raw[16:]):
            with self.assertRaisesRegex(ValueError, "Invalid AKAI sample header"):
                parse_sample(header(11, b"\x0a\x00", invalid), 10)

    def test_status_does_not_guess_free_ram(self):
        reply = sysex(1, b"\x04\x01")
        with (patch("bluescsi_akai_info.query"), patch("bluescsi_akai_info.write_line"),
              patch("bluescsi_akai_info.read_line", return_value=b"AKAI-INFO-1"),
              patch("bluescsi_akai_info.exchange", return_value=reply) as exchange):
            self.assertEqual(read_info(42), {"status_sysex_hex": reply.hex(" "), "free_ram_bytes": None,
                                              "stat_version_raw": None, "os_version": None})
        exchange.assert_called_once_with(42, b"STAT")

    def test_status_decodes_plain_and_biased_os_versions(self):
        tail = bytes.fromhex("6e 07 68 07 00 00 00 08 00 76 7b 07 00")
        for raw, expected in ((b"\x02\x10", "1.02"), (b"\x1e\x10", "1.30"), (b"\x00\x11", "2.00"),
                              (b"\x1e\x01", "1.30"), (b"\x00\x02", "2.00"), (b"\x64\x11", None)):
            with self.subTest(raw=raw):
                status = parse_status(sysex(1, raw + tail))
                self.assertEqual(status["stat_version_raw"], list(raw))
                self.assertEqual(status["os_version"], expected)

    def test_status_from_cd3000xl(self):
        reply = bytes.fromhex("f0 47 00 01 48 34 10 6e 07 68 07 00 00 00 06 00 78 77 05 00 f7")
        status = parse_status(reply)
        self.assertEqual(status["os_version"], "1.52")
        self.assertEqual(status["total_sample_words"], 12582912)
        self.assertEqual(status["free_sample_words"], 12450816)
        self.assertEqual(status["free_ram_bytes"], 24901632)
        self.assertEqual(status["free_header_blocks"], 1000)

        after = parse_status(bytes.fromhex("f0 47 00 01 48 34 10 6e 07 67 07 00 00 00 06 10 6e 76 05 00 f7"))
        self.assertEqual(status["free_sample_words"] - after["free_sample_words"], 17648)
        self.assertEqual(status["free_ram_bytes"] - after["free_ram_bytes"], 35296)
        self.assertEqual(status["free_header_blocks"] - after["free_header_blocks"], 1)

    def test_sample_requires_list_name_match(self):
        with (patch("bluescsi_akai_info.query"), patch("bluescsi_akai_info.write_line"),
              patch("bluescsi_akai_info.read_line", return_value=b"AKAI-INFO-1"),
              patch("bluescsi_akai_info.list_samples", return_value=["PULSE"] * 146 + ["SINE"]),
              patch("bluescsi_akai_info.exchange", return_value=self.reply) as exchange):
            self.assertEqual(read_info(42, 146)["name"], "SINE")
            with patch("bluescsi_akai_info.list_samples", return_value=["PULSE"] * 147):
                with self.assertRaisesRegex(ValueError, "name changed"):
                    read_info(42, 146)
        self.assertEqual(exchange.call_args_list[0].args, (42, b"SDAT 0092"))

    def test_stereo_snapshot_reads_exact_names_and_preserves_raw_addresses(self):
        names = ["TEST-R", "OTHER", "TEST-L"]
        left = self.data[:3] + name_bytes("TEST-L") + self.data[15:136] + b"\x34\x12" + self.data[138:]
        right = self.data[:3] + name_bytes("TEST-R") + self.data[15:136] + b"\xff\xff" + self.data[138:]
        with (patch("bluescsi_akai_info.require_info") as require,
              patch("bluescsi_akai_info.list_samples", return_value=names) as listing,
              patch("bluescsi_akai_info.exchange", side_effect=[header(11, b"\x02\x00", left),
                                                               header(11, b"\x00\x00", right)]) as exchange):
            result = read_stereo_snapshot(42, "TEST-L", "TEST-R")
        require.assert_called_once_with(42)
        self.assertEqual(listing.call_count, 2)
        self.assertEqual([call.args for call in exchange.call_args_list], [(42, b"SDAT 0002"), (42, b"SDAT 0000")])
        self.assertEqual(result["left"], {"name": "TEST-L", "index": 2, "frames": 70000,
                                          "sample_rate_hz": 44100, "stereo_partner_address_raw": 0x1234,
                                          "header_hex": left.hex()})
        self.assertEqual(result["right"]["stereo_partner_address_raw"], 0xffff)
        self.assertEqual(result["right"]["header_hex"], right.hex())

    def test_stereo_snapshot_rejects_ambiguous_samples_and_out_of_range_index(self):
        for names in (["SINE"], ["SINE", "OTHER", "OTHER"], ["SINE"] + ["FILLER"] * 255 + ["OTHER"]):
            with (self.subTest(count=len(names)), patch("bluescsi_akai_info.require_info"),
                  patch("bluescsi_akai_info.list_samples", return_value=names),
                  patch("bluescsi_akai_info.exchange") as exchange):
                with self.assertRaises(ValueError):
                    read_stereo_snapshot(42, "SINE", "OTHER")
                exchange.assert_not_called()

    def test_stereo_snapshot_rejects_list_drift_and_mismatched_header(self):
        names = ["SINE", "PULSE"]
        sine = header(11, b"\x00\x00", self.data)
        pulse_data = self.data[:3] + name_bytes("PULSE") + self.data[15:]
        pulse = header(11, b"\x01\x00", pulse_data)
        wrong_name = header(11, b"\x00\x00", pulse_data)
        with (patch("bluescsi_akai_info.require_info"),
              patch("bluescsi_akai_info.list_samples", side_effect=[names, names[::-1], names]),
              patch("bluescsi_akai_info.exchange", side_effect=[sine, pulse, wrong_name])):
            with self.assertRaisesRegex(ValueError, "list changed"):
                read_stereo_snapshot(42, *names)
            with self.assertRaisesRegex(ValueError, "name changed"):
                read_stereo_snapshot(42, *names)

    def test_stereo_snapshot_reads_one_keygroup_and_matches_reciprocal_addresses(self):
        def sample(name, partner):
            return self.data[:3] + name_bytes(name) + self.data[15:136] + partner.to_bytes(2, "little") + self.data[138:]

        p = bytearray(192)
        p[0], p[0x2a] = 1, 3
        p[3:15] = name_bytes("TEST PROGRAM")
        kg = bytearray(192)
        kg[0] = 2
        for i, (name, address) in enumerate((("TEST-R", 0x9020), ("", 0xffff), ("TEST-L", 0x9018), ("", 0xffff))):
            start = 34 + i * 24
            kg[start:start+12] = name_bytes(name)
            kg[start+22:start+24] = address.to_bytes(2, "little")
        plist = sysex(3, b"\x01\x00" + name_bytes("TEST PROGRAM"))
        with (patch("bluescsi_akai_info.require_info"),
              patch("bluescsi_akai_info.list_samples", return_value=["TEST-L", "TEST-R"]),
              patch("bluescsi_akai_info.exchange", side_effect=[header(11, b"\x00\x00", sample("TEST-L", 0x9020)),
                                                               header(11, b"\x01\x00", sample("TEST-R", 0x9018))]),
              patch("bluescsi_akai_program.require_program_reads"),
              patch("bluescsi_akai_program.exchange", side_effect=[plist, header(7, b"\x00\x00", p),
                                                                    header(9, b"\x00\x00\x01", kg), plist]) as program):
            comparison = read_stereo_snapshot(42, "TEST-L", "TEST-R", (0, 1))["keygroup_comparison"]
        self.assertEqual([call.args[1] for call in program.call_args_list], [b"PLIST", b"PDAT 00", b"KDAT 0001", b"PLIST"])
        self.assertEqual((comparison["left_sbadd"], comparison["right_sbadd"]), (0x9018, 0x9020))
        self.assertTrue(comparison["reciprocal_address_match"])

    def test_stereo_address_comparison_does_not_guess_missing_or_ambiguous_addresses(self):
        def zone(index, name, address):
            return {"zone": index, "sample": name, "sample_block_address_raw": address}

        snapshot = {"left": {"name": "L", "stereo_partner_address_raw": 0xffff},
                    "right": {"name": "R", "stereo_partner_address_raw": 11}}
        program = {"index": 0, "name": "TEST"}
        group = {"index": 0, "zones": [zone(1, "L", 11)]}
        for extra in ([], [zone(2, "R", 0)], [zone(2, "R", 0xffff)], [zone(2, "R", 11)],
                      [zone(2, "R", 12), zone(3, "R", 13)]):
            with self.subTest(extra=extra):
                comparison = compare_stereo_addresses(snapshot, program, {**group, "zones": group["zones"] + extra})
                self.assertIsNone(comparison["right_sbadd"])
                self.assertIsNone(comparison["reciprocal_address_match"])
        group["zones"].extend([zone(2, "R", 12), zone(3, "R", 12)])
        comparison = compare_stereo_addresses(snapshot, program, group)
        self.assertFalse(comparison["left_sspair_matches_right_sbadd"])
        self.assertTrue(comparison["right_sspair_matches_left_sbadd"])
        self.assertFalse(comparison["reciprocal_address_match"])