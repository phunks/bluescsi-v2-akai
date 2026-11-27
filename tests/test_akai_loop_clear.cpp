#include <array>
#include <cassert>
#include <cstdint>
#include <cstdio>

#include "BlueSCSI_akai_loop_clear.h"

int main()
{
    // The observed 256-frame SINE after clearing loop 1, with Trim preserved.
    std::array<uint8_t, 192> header{};
    header[0] = 3;
    header[15] = 0x80;
    header[19] = 2;
    header[27] = 1;
    header[30] = 22;
    header[34] = 245;
    header[44] = 1;

    auto valid = [](const auto &h) {
        auto byte = [&h](unsigned i) -> uint32_t { return h.at(i); };
        auto le32 = [&byte](unsigned i) {
            return byte(i) | (byte(i + 1) << 8) | (byte(i + 2) << 16) | (byte(i + 3) << 24);
        };
        return akaiValidLoopClear(byte, le32);
    };
    assert(valid(header));
    header[19] = 3;
    assert(valid(header));
    header[0] = 0x83;
    assert(valid(header));
    header[0] = 3;
    auto rejects = [&](unsigned i, uint8_t value) {
        auto candidate = header;
        candidate.at(i) = value;
        assert(!valid(candidate));
    };
    rejects(0, 2);
    rejects(15, 0);
    rejects(16, 1);
    rejects(19, 1);
    rejects(19, 4);
    rejects(30, 246);
    rejects(35, 1);
    rejects(38, 192);
    rejects(43, 1);
    rejects(44, 2);
    for (unsigned off = 48; off < 134; off += 12)
    {
        rejects(off, 1);
        rejects(off + 1, 1);
    }
    std::puts("Akai loop clear validation passed");
}