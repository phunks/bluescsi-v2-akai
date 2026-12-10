import asyncio
from contextlib import asynccontextmanager, redirect_stdout
from io import StringIO
import unittest
from unittest.mock import AsyncMock, call, patch

from bluescsi_akai_xl152_mode_probe import main, probe


READS = [call(bytes.fromhex(frame)) for frame in (
    "f0470033484b000100000100f7", "f0470033485b000100000100f7", "f0470033480f000200000200f7",
)]
SINGLE = [bytes.fromhex(frame) for frame in (
    "f0470034484b0001000001000000f7", "f0470034485b0001000001000000f7", "f0470034480f00020000020000000000f7",
)]
MULTI = [bytes.fromhex(frame) for frame in (
    "f0470034484b0001000001000100f7", "f0470034485b0001000001000200f7", "f0470034480f00020000020002000000f7",
)]


class Sampler:
    def __init__(self, replies):
        self.send = AsyncMock()
        self.receive = AsyncMock(side_effect=replies)

    @asynccontextmanager
    async def mode(self):
        yield


class Xl152ModeProbeTests(unittest.TestCase):
    def test_dry_run_never_opens_port(self):
        with patch("bluescsi_akai_xl152_mode_probe.serial_port") as serial, redirect_stdout(StringIO()) as output:
            self.assertEqual(main(["multi", "--port", "unused"]), 0)
        serial.assert_not_called()
        self.assertIn("f0 47 00 20 48 04 00 f7", output.getvalue())
        self.assertIn("f0 47 00 20 48 04 01 f7", output.getvalue())

    def test_each_direction_uses_press_and_release_without_waiting_for_sysex_ack(self):
        for mode, key, before, after in (("single", 0, MULTI, SINGLE), ("multi", 4, SINGLE, MULTI)):
            with self.subTest(mode=mode), redirect_stdout(StringIO()):
                sampler = Sampler(before + after)
                with patch("bluescsi_akai_xl152_mode_probe.asyncio.sleep", new_callable=AsyncMock):
                    asyncio.run(probe(sampler, mode))
                self.assertEqual(sampler.send.await_args_list, READS + [
                    call(bytes((0xf0, 0x47, 0, 0x20, 0x48, key, released, 0xf7))) for released in (0, 1)
                ] + READS)
                self.assertEqual(sampler.receive.await_count, 6)

    def test_wrong_source_page_never_sends_key(self):
        sampler = Sampler(SINGLE)
        with redirect_stdout(StringIO()), self.assertRaisesRegex(ValueError, "physical MULTI"):
            asyncio.run(probe(sampler, "single"))
        self.assertEqual(sampler.send.await_args_list, READS)

    def test_failed_press_still_attempts_release(self):
        sampler = Sampler(MULTI)
        sampler.send.side_effect = [None, None, None, ValueError("press failed"), None]
        with redirect_stdout(StringIO()), self.assertRaisesRegex(ValueError, "press failed"):
            asyncio.run(probe(sampler, "single"))
        self.assertEqual(sampler.send.await_args_list[-1], call(bytes.fromhex("f0470020480001f7")))


if __name__ == "__main__":
    unittest.main()