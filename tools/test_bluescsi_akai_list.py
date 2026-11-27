import socket
import threading
import unittest

from bluescsi_akai_list import ALPHABET, encode_name, parse_list, query


NAMES = ["SINE", "SQUARE", "SAWTOOTH", "PULSE"]
REPLY = (bytes.fromhex("f0470005480400")
         + bytes(ALPHABET.index(ch) for name in NAMES for ch in name.ljust(12))
         + b"\xf7")


class AkaiListTest(unittest.TestCase):
    def test_name_character_table(self):
        self.assertEqual(encode_name("0 A#+-.Z"), bytes.fromhex("00 0a 0b 25 26 27 28 24 0a 0a 0a 0a"))
        reply = bytes.fromhex("f0 47 00 05 48 01 00 0b 27 0c 29 41 0a 0a 0a 0a 0a 0a 0a f7")
        self.assertEqual(parse_list(reply), ["A-B??"])
        for name in ("a", "My-KIT", "É", "?", "", " ", "A ", "A" * 13):
            with self.subTest(name=name), self.assertRaises(ValueError):
                encode_name(name)

    def test_list_parser(self):
        self.assertEqual(len(REPLY), 56)
        self.assertEqual(parse_list(REPLY), NAMES)
        self.assertEqual(parse_list(bytes.fromhex("f0470005480000f7")), [])
        for invalid in (REPLY[:-1], REPLY[:-2] + b"\xf7", b"\x00" + REPLY):
            with self.assertRaises(ValueError):
                parse_list(invalid)

    def exchange(self, steps, ping_only=False):
        received = []
        client, device = socket.socketpair()
        with client, device:
            def fake_device():
                with device.makefile("rb") as stream:
                    device.settimeout(2)
                    for response in steps:
                        received.append(stream.readline())
                        for part in response:
                            device.sendall(part)

            worker = threading.Thread(target=fake_device)
            worker.start()
            try:
                return query(client.fileno(), ping_only), received
            finally:
                worker.join()

    def test_fragmented_listing(self):
        line = b"OK " + REPLY.hex().encode() + b"\n"
        result, received = self.exchange([(b"AKAI-", b"LIST-1\n"), (line[:15], line[15:])])
        self.assertEqual(received, [b"PING\n", b"LIST\n"])
        self.assertEqual(result, NAMES)

    def test_ping_only(self):
        result, received = self.exchange([(b"AKAI-LIST-1\n",)], ping_only=True)
        self.assertIsNone(result)
        self.assertEqual(received, [b"PING\n"])

    def test_declines_wrong_firmware(self):
        with self.assertRaisesRegex(ValueError, "Wrong firmware"):
            self.exchange([(b"BlueSCSI console\n",)])

    def test_reports_device_error(self):
        with self.assertRaisesRegex(ValueError, "ERR poll -4"):
            self.exchange([(b"AKAI-LIST-1\n",), (b"ERR poll -4\n",)])

    def test_reports_msc_console_instead_of_generic_framing_error(self):
        with self.assertRaisesRegex(ValueError, "running USB MSC"):
            self.exchange([(b"[101859ms] DBG -- MSC Test Unit Ready\r\n[102864ms] DBG -- ",)])