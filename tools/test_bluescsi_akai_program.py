import socket
import unittest
from unittest.mock import patch

from bluescsi_akai_list import ALPHABET
from bluescsi_akai_program import parse_keygroup, parse_program, parse_program_list, read_programs


def name_bytes(name):
    return bytes(ALPHABET.index(ch) for ch in name.ljust(12))


def sysex(opcode, data):
    return bytes((0xf0, 0x47, 0, opcode, 0x48)) + data + b"\xf7"


def header(opcode, prefix, data):
    return sysex(opcode, prefix + bytes(nibble for b in data for nibble in (b & 15, b >> 4)))


class AkaiProgramTest(unittest.TestCase):
    def setUp(self):
        self.listing = sysex(3, b"\x17\x00" + name_bytes("OTHER") * 22 + name_bytes("STAB"))
        program = bytearray(192)
        program[0] = 1
        program[3:15] = name_bytes("STAB")
        program[15] = 10
        program[42] = 1
        self.program = header(7, b"\x06\x01", program)  # Index 22, distinct from MIDI number.
        kg = bytearray(192)
        kg[0] = 2
        kg[3:5] = b"\x24\x24"
        for zone, (name, pan) in enumerate((("STAB L", -50), ("STAB R", 50), ("", 0), ("", 0))):
            start = 34 + 24 * zone
            kg[start:start+12] = name_bytes(name)
            kg[start+12:start+14] = b"\x01\x7f"
            kg[start+18] = pan & 0xff
        self.keygroup = header(9, b"\x06\x01\x00", kg)

    def test_read_one_program_and_its_stereo_mapping(self):
        def ok(reply):
            return b"OK " + reply.hex().encode() + b"\n"

        client, device = socket.socketpair()
        with client, device:
            device.sendall(b"AKAI-LIST-1\n")
            with patch("bluescsi_akai_program.read_line", side_effect=[
                    b"AKAI-PROGRAM-1", ok(self.listing).rstrip(),
                    ok(self.program).rstrip(), ok(self.keygroup).rstrip()]):
                result = read_programs(client.fileno(), 22)
            device.settimeout(1)
            with device.makefile("rb") as stream:
                self.assertEqual([stream.readline() for _ in range(5)],
                                 [b"PING\n", b"READCAPS\n", b"PLIST\n", b"PDAT 16\n", b"KDAT 1600\n"])
        self.assertEqual(result["midi_program_raw"], 10)
        kg, = result["keygroups"]
        self.assertEqual(kg["notes"], [36, 36])
        self.assertEqual([(z["sample"], z["pan_offset"]) for z in kg["zones"]],
                         [("STAB L", -50), ("STAB R", 50), ("", 0), ("", 0)])
        self.assertEqual(kg["zones"][0]["velocity"], [1, 127])

    def test_rejects_malformed_or_unrelated_replies(self):
        for reply in (self.listing[:-2] + b"\xf7", self.program):
            with self.assertRaises(ValueError):
                parse_program_list(reply)
        with self.assertRaisesRegex(ValueError, "header index"):
            parse_program(self.program, 23)
        with self.assertRaisesRegex(ValueError, "nibbles"):
            parse_program(self.program[:-2] + b"\x10\xf7", 22)
        with self.assertRaisesRegex(ValueError, "header index"):
            parse_keygroup(self.keygroup, 22, 1)
        with self.assertRaisesRegex(ValueError, "Invalid AKAI keygroup"):
            parse_keygroup(self.keygroup[:120] + b"\xf7", 22, 0)

    def test_reads_extended_program_and_keygroup_parameters(self):
        program = bytearray(192)
        program[0] = 1
        program[22], program[26], program[70], program[75] = 4, 0xfb, 80, 0xf4
        program[29:32], program[33:36] = bytes((10, 20, 30)), bytes((40, 50, 60))
        program[65:67], program[97:99] = b"\x11\x22", b"\x01\x02"
        p = parse_program(header(7, b"\0\0", program), 0)
        self.assertEqual(p["lfo1"], {"rate_raw": 40, "depth_raw": 50, "delay_raw": 60, "waveform_raw": 1})
        self.assertEqual(p["lfo2"], {"rate_raw": 10, "depth_raw": 20, "delay_raw": 30, "waveform_raw": 2})
        self.assertEqual((p["individual_output_raw"], p["individual_output_level_raw"]), (4, 80))
        self.assertEqual((p["velocity_to_loudness_raw"], p["tuning_raw_bytes"], p["transpose_raw"]), (-5, [17, 34], -12))

        group = bytearray(192)
        group[0] = 2
        group[5:10] = bytes((0xa0, 0xb0, 75, 0xfd, 20))
        group[12:18] = bytes((33, 50, 99, 45, 0xfb, 7))
        group[30] = 1
        group[72:78] = bytes((1, 2, 0xf6, 10, 0x32, 3))
        group[80:82] = b"\x18\x90"
        group[137], group[149], group[150] = 3, 14, 0xec
        kg = parse_keygroup(header(9, b"\0\0\0", group), 0, 0)
        self.assertEqual(kg["amp_envelope"], {"attack_raw": 33, "decay_raw": 50,
                                             "sustain_raw": 99, "release_raw": 45,
                                             "velocity_to_attack_raw": -5, "velocity_to_release_raw": 7})
        self.assertEqual(kg["filter"], {"cutoff_raw": 75, "resonance_raw": 14,
                                        "key_tracking_raw": -3, "velocity_to_cutoff_raw": 20})
        self.assertEqual((kg["tuning_raw_bytes"], kg["lfo1_to_pitch_raw"], kg["velocity_crossfade_raw"]),
                         ([160, 176], -20, 1))
        z = kg["zones"][1]
        self.assertEqual(z["sample_block_address_raw"], 0x9018)
        self.assertEqual((z["tuning_raw_bytes"], z["loudness_offset_raw"], z["filter_offset_raw"],
                          z["pan_offset"], z["playback_mode_raw"], z["individual_output_offset_raw"]),
                         ([1, 2], -10, 10, 50, 3, 3))
        short = parse_keygroup(header(9, b"\0\0\0", group[:125]), 0, 0)
        self.assertIsNone(short["filter"]["resonance_raw"])
        self.assertIsNone(short["zones"][3]["playback_mode_raw"])
        self.assertIsNone(short["zones"][3]["sample_block_address_raw"])

    def test_reads_pitch_bend_and_portamento_from_program_header(self):
        program = bytearray(192)
        program[0] = 1
        program[39] = 2
        program[73:75] = bytes((12, 1))
        program[110:113] = bytes((40, 0, 1))
        p = parse_program(header(7, b"\0\0", program), 0)
        self.assertEqual(p["pitch_bend"], {"up_raw": 2, "down_raw": 12, "mode_raw": 1})
        self.assertEqual(p["portamento"], {"time_raw": 40, "type_raw": 0, "enabled_raw": 1})

        short = parse_program(header(7, b"\0\0", program[:74]), 0)
        self.assertEqual(short["pitch_bend"], {"up_raw": 2, "down_raw": 12, "mode_raw": None})
        self.assertEqual(short["portamento"], {"time_raw": None, "type_raw": None, "enabled_raw": None})

    def test_old_firmware_stops_before_scsi_commands(self):
        with (patch("bluescsi_akai_program.query"),
              patch("bluescsi_akai_program.write_line") as send,
              patch("bluescsi_akai_program.read_line", return_value=b"ERR invalid-command")):
            with self.assertRaisesRegex(ValueError, "AKAI-PROGRAM-1 UF2"):
                read_programs(42, 0)
        send.assert_called_once_with(42, b"READCAPS\n", 2)

    def test_rejects_200_byte_prefix_without_sysex_end(self):
        with self.assertRaisesRegex(ValueError, "200 bytes, missing F7"):
            parse_program(self.program[:200], 22)
        with self.assertRaisesRegex(ValueError, "200 bytes, missing F7"):
            parse_keygroup(self.keygroup[:200], 22, 0)

    def test_absent_program_stops_after_listing(self):
        with (patch("bluescsi_akai_program.query"), patch("bluescsi_akai_program.write_line"),
              patch("bluescsi_akai_program.read_line", return_value=b"AKAI-PROGRAM-1"),
              patch("bluescsi_akai_program.exchange", return_value=self.listing) as send):
            with self.assertRaisesRegex(ValueError, "outside the available range"):
                read_programs(42, 23)
        send.assert_called_once_with(42, b"PLIST")