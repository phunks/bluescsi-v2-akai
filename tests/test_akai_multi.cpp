#include <array>
#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>

#include "BlueSCSI_akai_multi.h"

static void testAssignment()
{
    enum Case { Success, Noop, Invalid, Stale, Shared, Omni, ReadError, SendError, Unchanged, Collateral, Disconnect };
    for (Case scenario : {Success, Noop, Invalid, Stale, Shared, Omni, ReadError, SendError, Unchanged, Collateral, Disconnect})
    {
        uint8_t args[akaiMultiAssignBytes] = {2, 2, 37};
        memset(args + 3, 10, 2 * akaiNameBytes);
        args[3] = 11;
        args[3 + akaiNameBytes] = scenario == Noop ? 11 : 12;
        if (scenario == Invalid) args[2] = 128;
        uint8_t reply[397];
        size_t size = 0;
        unsigned reads = 0, sends = 0, delays = 0;
        auto exchange = [&](const uint8_t *request, size_t bytes) {
            assert(bytes == 13 && request[3] == 0x41 && request[12] == 0xf7);
            const uint8_t part = request[5];
            assert(part == reads++ % 16);
            if (scenario == ReadError) return -1;
            uint8_t raw[192] = {};
            memset(raw + 3, 10, akaiNameBytes);
            raw[3] = (part == 2 && scenario == Stale) ? 13 : 11;
            if (sends && ((part == 2 && scenario != Unchanged) || (part == 3 && scenario == Collateral))) raw[3] = 12;
            raw[0x10] = part == 4 && scenario == Shared ? 2 : part == 4 && scenario == Omni ? 255 : part;
            akaiMultiRequest(reply, 0x42, part, 0, sizeof(raw));
            for (size_t i = 0; i < sizeof(raw); ++i)
            {
                reply[12 + 2*i] = raw[i] & 15;
                reply[13 + 2*i] = raw[i] >> 4;
            }
            reply[sizeof(reply) - 1] = 0xf7;
            size = sizeof(reply);
            return 0;
        };
        auto send = [&](const uint8_t (&cdb)[6], const uint8_t *midi, size_t bytes) {
            const uint8_t expected[] = {0x0c, 0, 0, 0, 2, 0};
            assert(!memcmp(cdb, expected, sizeof(expected)) && bytes == 2 && midi[0] == 0xc2 && midi[1] == 37);
            assert(++sends == 1 && reads == 16);
            return scenario == SendError ? -1 : 0;
        };
        const char *error = akaiMultiAssign(args, reply, size, exchange, send,
                                            [&] { return scenario != Disconnect || !delays; }, [&] { ++delays; });
        assert((error == nullptr) == (scenario == Success || scenario == Noop));
        assert(sends == unsigned(scenario == Success || scenario >= SendError));
        assert(delays == unsigned(sends && scenario != SendError));
        if (scenario == Success) assert(reads == 32);
        if (scenario == Unchanged || scenario == Collateral)
            assert(error && !strcmp(error, "multi-assignment-readback-mismatch"));
    }
}

static void testS3000XLRoundTrip()
{
    // S3000XL OS 1.52, Multi Part 1 on CH1: TEST PROGRAM -> BS RT 000 -> TEST PROGRAM.
    const uint8_t names[2][akaiNameBytes] = {
        {30, 15, 29, 30, 10, 26, 28, 25, 17, 28, 11, 23},
        {12, 29, 10, 28, 30, 10, 0, 0, 0, 10, 10, 10},
    };
    uint8_t reply[397];
    size_t size = 0;
    uint8_t active = 0;
    const uint8_t cdbExpected[] = {0x0c, 0, 0, 0, 2, 0};
    for (uint8_t wanted : {1, 0})
    {
        uint8_t args[akaiMultiAssignBytes] = {0, 0, wanted};
        memcpy(args + 3, names[active], akaiNameBytes);
        memcpy(args + 3 + akaiNameBytes, names[wanted], akaiNameBytes);
        unsigned reads = 0, sends = 0, delays = 0;
        auto exchange = [&](const uint8_t *request, size_t bytes) {
            const uint8_t part = reads % 16;
            const uint8_t expected[] = {0xf0, 0x47, 0, 0x41, 0x48, part, 0, 1, 0, 0, 64, 1, 0xf7};
            assert(bytes == sizeof(expected) && !memcmp(request, expected, sizeof(expected)));
            assert(delays == unsigned(reads >= 16));
            ++reads;
            uint8_t raw[akaiMultiPartBytes] = {};
            raw[0x10] = part;
            memset(raw + 3, 10, akaiNameBytes);
            if (!part) memcpy(raw + 3, names[active], akaiNameBytes);
            memcpy(reply, request, 12);
            reply[3] = 0x42;
            for (size_t i = 0; i < sizeof(raw); ++i)
            {
                reply[12 + 2*i] = raw[i] & 15;
                reply[13 + 2*i] = raw[i] >> 4;
            }
            size = sizeof(reply);
            reply[size - 1] = 0xf7;
            return 0;
        };
        auto send = [&](const uint8_t (&cdb)[6], const uint8_t *midi, size_t bytes) {
            assert(reads == 16 && ++sends == 1);
            assert(!memcmp(cdb, cdbExpected, sizeof(cdbExpected)) && bytes == 2);
            assert(midi[0] == 0xc0 && midi[1] == wanted);
            active = midi[1];
            return 0;
        };
        const char *error = akaiMultiAssign(args, reply, size, exchange, send, [] { return true; }, [&] { ++delays; });
        assert(!error && active == wanted && sends == 1 && reads == 32 && delays == 1);
    }
    assert(active == 0);
}

int main()
{
    testAssignment();
    testS3000XLRoundTrip();
    uint8_t frame[12];
    akaiMultiRequest(frame, 0x41, 0xff, 0, 32);
    const uint8_t headerRead[] = {0xf0, 0x47, 0, 0x41, 0x48, 0, 0, 0, 0, 0, 32, 0};
    assert(!memcmp(frame, headerRead, sizeof(frame)));
    akaiMultiRequest(frame, 0x41, 15, 0, 192);
    const uint8_t partRead[] = {0xf0, 0x47, 0, 0x41, 0x48, 15, 0, 1, 0, 0, 64, 1};
    assert(!memcmp(frame, partRead, sizeof(frame)));
    assert(!akaiMultiTarget(16) && !akaiMultiTarget(254));
    std::array<uint8_t, 12> name;
    name.fill(10);
    assert(!akaiMultiField(0xff, 3, name.size(), name.data()));
    name[0] = 40;
    assert(akaiMultiField(0xff, 3, name.size(), name.data()));
    name[0] = 41;
    assert(!akaiMultiField(0xff, 3, name.size(), name.data()));
    uint8_t value = 1;
    assert(!akaiMultiField(0, 0x16, 1, &value)); // OUTPUT
    assert(!akaiMultiField(0, 0x72, 1, &value)); // FX send
    assert(!akaiMultiField(0xff, 16, 1, &value)); // FX1
    for (unsigned i = 0; i < 256; ++i)
    {
        value = i;
        assert(akaiMultiField(0, 0x16, 1, &value, true) == (i <= 7 || i == 255));
        assert(akaiMultiField(0, 0x71, 1, &value, true) == (i <= 4));
        assert(akaiMultiField(0, 0x72, 1, &value, true) == (i <= 99));
        assert(!akaiMultiField(0, 0x16, 1, &value) && !akaiMultiField(0, 0x71, 1, &value) && !akaiMultiField(0, 0x72, 1, &value));
        for (uint8_t offset : {0x10, 0x11, 0x12, 0x13})
        {
            assert(akaiMultiField(0xff, offset, 1, &value, true) == (i <= 204));
            assert(!akaiMultiField(0xff, offset, 1, &value));
            assert(!akaiMultiField(0xff, offset, 2, &value, true));
        }
    }
    assert(!akaiMultiField(0xff, 0x0f, 1, &value, true));
    assert(!akaiMultiField(0xff, 0x14, 1, &value, true)); // FX filename (not FX4)
    std::array<uint8_t, 195> payload{};
    payload[0] = 0xff;
    payload[1] = 3;
    assert(akaiMultiWriteSize(payload.data(), 46));
    assert(!akaiMultiWriteSize(payload.data(), 35));
    payload[1] = 0x13;
    assert(akaiMultiWriteSize(payload.data(), 35));
    for (size_t size : {0, 1, 34, 36, 46, 195}) assert(!akaiMultiWriteSize(payload.data(), size));
    payload[0] = 15;
    assert(akaiMultiWriteSize(payload.data(), 195));
    assert(!akaiMultiWriteSize(payload.data(), 35));
    payload[0] = 16;
    assert(!akaiMultiWriteSize(payload.data(), 195));
    for (uint8_t offset : {0x4b, 0x73})
    {
        for (unsigned i = 0; i < 256; ++i)
        {
            value = i;
            assert(akaiMultiField(15, offset, 1, &value) == (i <= 50 || i >= 206));
            assert(!akaiMultiField(0xff, offset, 1, &value));
        }
    }
    enum Case { Read, Write, Name, Stale, WrongSelector, BadNibble, InvalidRange, Rejected, NoEffect, Transpose, Tune,
                FxWrite, FxNoop, FxDisabled, FxInvalid, FxStale, FxCollateral };
    for (Case scenario : {Read, Write, Name, Stale, WrongSelector, BadNibble, InvalidRange, Rejected, NoEffect, Transpose, Tune,
                          FxWrite, FxNoop, FxDisabled, FxInvalid, FxStale, FxCollateral})
    {
        const bool fx = scenario >= FxWrite;
        const uint8_t target = scenario == Name || fx ? 255 : 15;
        const uint8_t offset = scenario == Name ? 3 : fx || scenario == InvalidRange ? 0x13 :
                               scenario == Transpose ? 0x4b : scenario == Tune ? 0x73 : 0x17;
        const size_t count = target == 255 ? 32 : 192, field = scenario == Name ? 12 : 1;
        std::array<uint8_t, 195> args{};
        args[0] = target;
        args[1] = offset;
        args[2 + 0x14] = 80;
        std::array<uint8_t, 192> raw{};
        memcpy(raw.data(), args.data() + 2, count);
        raw[0x6d] = 55;
        if (scenario == Stale || scenario == FxStale) raw[3] = 1;
        memset(args.data() + 2 + count, fx ? (scenario == FxInvalid ? 205 : scenario == FxNoop ? 0 : 204) :
               scenario == Name ? 11 : scenario == Transpose ? 206 : scenario == Tune ? 50 : 90, field);
        uint8_t reply[397];
        size_t size = 0;
        unsigned reads = 0, writes = 0, delays = 0;
        auto exchange = [&](const uint8_t *request, size_t bytes) {
            assert(request[bytes - 1] == 0xf7);
            if (request[3] == 0x41)
            {
                ++reads;
                assert(bytes == 13);
                memcpy(reply, request, 12);
                reply[3] = 0x42;
                if (scenario == WrongSelector) reply[7] ^= 1;
                for (size_t i = 0; i < count; ++i)
                {
                    reply[12 + 2*i] = raw[i] & 15;
                    reply[13 + 2*i] = raw[i] >> 4;
                }
                if (scenario == BadNibble) reply[12] = 16;
                size = 13 + 2 * count;
                reply[size - 1] = 0xf7;
            }
            else
            {
                assert(request[3] == 0x42 && request[8] == offset && request[10] == field && bytes == 13 + 2 * field);
                if (fx) assert(request[5] == 0 && request[7] == 0 && request[12] == 12 && request[13] == 12);
                assert(++writes == 1);
                for (size_t i = 0; i < field; ++i)
                {
                    const uint8_t actual = request[12 + 2*i] | (request[13 + 2*i] << 4);
                    assert(actual == args[2 + count + i]);
                    if (scenario != NoEffect) raw[offset + i] = actual;
                }
                if (scenario == FxCollateral) raw[0x10] = 1;
                const uint8_t ack[] = {0xf0, 0x47, 0, 0x16, 0x48, uint8_t(scenario == Rejected), 0xf7};
                memcpy(reply, ack, size = sizeof(ack));
            }
            return 0;
        };
        const char *error = nullptr;
        assert(!akaiMultiAccess(args.data(), scenario != Read, reply, size, error, exchange, [] { return true; },
                                [&] { ++delays; }, fx && scenario != FxDisabled));
        const bool changed = scenario == Write || scenario == Name || scenario == Transpose || scenario == Tune || scenario == FxWrite;
        assert((error == nullptr) == (scenario == Read || scenario == FxNoop || changed));
        assert(writes == unsigned(changed || scenario == Rejected || scenario == NoEffect || scenario == FxCollateral));
        assert(delays == unsigned(writes && scenario != Rejected));
        if (fx) assert(reads == unsigned(scenario != FxDisabled && scenario != FxInvalid) + delays);
        if (scenario == FxCollateral) assert(!strcmp(error, "multi-write-readback-mismatch"));
    }
    puts("Akai Multi request framing, field guards and verified-write cases passed");
}