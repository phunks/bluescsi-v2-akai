#include <array>
#include <cassert>
#include <cstdio>

#include "BlueSCSI_akai_global.h"

int main()
{
    using Block = std::array<uint8_t, akaiGlobalBytes>;
    const Block before = {5, 0, 1, 0xaa, 0, 0, 50, 9, 12};
    Block wanted = before;
    for (size_t i = 0; i < wanted.size(); ++i)
    {
        wanted = before;
        wanted[i] ^= 1;
        const bool writable = i <= 2 || i == 6 || i == 7;
        assert((akaiGlobalValidate(before.data(), wanted.data()) == nullptr) == writable);
    }
    for (unsigned i = 0; i < 256; ++i)
    {
        wanted = before;
        wanted[6] = i;
        assert((akaiGlobalValidate(before.data(), wanted.data()) == nullptr) == (i <= 100));
        wanted = before;
        wanted[7] = i;
        assert((akaiGlobalValidate(before.data(), wanted.data()) == nullptr) == (i <= 59 || i >= 215));
        wanted = before;
        wanted[0] = i;
        assert((akaiGlobalValidate(before.data(), wanted.data()) == nullptr) == (i <= 15));
    }
    Block inactive = before;
    inactive[0] = 255;
    inactive[2] = 0;
    wanted = inactive;
    wanted[1] = wanted[2] = 1;
    assert(!akaiGlobalValidate(inactive.data(), wanted.data()));
    wanted[1] = 0;
    assert(akaiGlobalValidate(inactive.data(), wanted.data()));

    enum Case { Read, Noop, Write, Off, Omni, Invalid, Stale, BadFrame, WrongDevice, BadSize,
                ReadTimeout, Disconnect, BadAck, WriteTimeout, NoEffect, Collateral, VerifyTimeout, VerifyDisconnect };
    for (Case scenario : {Read, Noop, Write, Off, Omni, Invalid, Stale, BadFrame, WrongDevice, BadSize,
                          ReadTimeout, Disconnect, BadAck, WriteTimeout, NoEffect, Collateral, VerifyTimeout, VerifyDisconnect})
    {
        wanted = before;
        if (scenario != Noop && scenario != Read)
        {
            wanted[0] = scenario == Off || scenario == Omni ? before[0] : 15;
            wanted[1] = scenario == Omni;
            wanted[2] = scenario != Off;
            wanted[6] = 0;
            wanted[7] = 215;
        }
        if (scenario == Invalid) wanted[8]++;
        Block live = before;
        if (scenario == Stale) live[47]++;
        uint8_t reply[akaiGlobalFrameBytes];
        size_t size = 0;
        unsigned reads = 0, writes = 0, delays = 0;
        auto exchange = [&](const uint8_t *request, size_t bytes) -> int {
            if (request[3] == 0x10)
            {
                const uint8_t expected[] = {0xf0, 0x47, 0, 0x10, 0x48, 0xf7};
                assert(bytes == sizeof(expected) && !memcmp(request, expected, bytes));
                ++reads;
                if (scenario == ReadTimeout || (scenario == VerifyTimeout && reads == 2)) return -5;
                memcpy(reply, "\xf0\x47\x00\x11\x48", 5);
                for (size_t i = 0; i < live.size(); ++i)
                {
                    reply[5 + 2*i] = live[i] & 15;
                    reply[6 + 2*i] = live[i] >> 4;
                }
                size = sizeof(reply);
                reply[size - 1] = 0xf7;
                if (scenario == BadFrame) reply[6] = 16;
                if (scenario == WrongDevice) reply[2] = 1;
                if (scenario == BadSize) --size;
            }
            else
            {
                assert(++writes == 1 && reads == 1);
                Block decoded;
                assert(akaiGlobalDecode(request, bytes, decoded.data()) && decoded == wanted);
                if (scenario != NoEffect) live = decoded;
                if (scenario == Collateral) ++live[47];
                if (scenario == WriteTimeout) return -5;
                const uint8_t ack[] = {0xf0, 0x47, 0, 0x16, 0x48, uint8_t(scenario == BadAck), 0xf7};
                memcpy(reply, ack, size = sizeof(ack));
            }
            return 0;
        };
        const char *error = nullptr;
        const int status = akaiGlobalAccess(scenario == Read ? nullptr : before.data(), wanted.data(), reply, size, error,
                                           exchange, [&] { return !(scenario == Disconnect && reads) &&
                                                                  !(scenario == VerifyDisconnect && delays); }, [&] { ++delays; });
        const bool success = scenario == Read || scenario == Noop || scenario == Write || scenario == Off || scenario == Omni;
        assert((status == 0 && !error) == success);
        assert(status == (scenario == ReadTimeout ? -5 : 0));
        assert(writes == unsigned(scenario == Write || scenario == Off || scenario == Omni || scenario >= BadAck));
        assert(delays == unsigned(writes && scenario != BadAck && scenario != WriteTimeout));
        assert(reads == unsigned(scenario != Invalid) + unsigned(delays && scenario != VerifyDisconnect));
        if (success)
        {
            Block decoded;
            assert(akaiGlobalDecode(reply, size, decoded.data()) && decoded == wanted);
        }
    }
    puts("Akai Global framing, field guards and verified-write cases passed");
}