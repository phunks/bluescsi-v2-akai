#include <array>
#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <vector>

#include "BlueSCSI_akai_sample_edit.h"
#include "BlueSCSI_akai_program_ops.h"
#include "BlueSCSI_akai_stereo.h"

using Header = std::array<uint8_t, 192>;
using Bytes = std::vector<uint8_t>;

static void testStereoPointers()
{
    for (int scenario = 0; scenario < 8; ++scenario)
    {
        const bool clear = scenario == 1, stale = scenario == 2, ignored = scenario == 3, missing = scenario == 4;
        const bool upgrade = scenario == 5, mismatched = scenario == 6, ignoredTag = scenario == 7;
        uint8_t args[388] = {0, uint8_t(clear ? 128 : 0), 0, 1};
        Header samples[2]{}, program{}, kg{};
        program[0] = 1; program[42] = 1; kg[0] = 2;
        for (unsigned i = 0; i < 2; ++i)
        {
            auto &h = samples[i];
            h[0] = clear || (mismatched && i == 1) ? 0x83 : 3; h[15] = 128; h[26] = 50; h[138] = 1;
            memset(h.data() + 3, 10, 12); h[3] = 11 + i;
            h[136] = clear || upgrade ? 20 - i : 255; h[137] = clear || upgrade ? 0 : 255;
            memcpy(args + 4 + 192*i, h.data(), 192);
            memcpy(kg.data() + 34 + 24*i, h.data() + 3, 12);
            kg[56 + 24*i] = 19 + i;
        }
        if (missing) kg[80] = 0;
        if (stale) ++samples[1][26];
        uint8_t reply[400]; size_t size = 0; unsigned writes = 0;
        auto exchange = [&](const uint8_t *request, size_t n) {
            const unsigned op = request[3];
            if (op == 4)
            {
                const uint8_t prefix[] = {0xf0, 0x47, 0, 5, 0x48, 2, 0};
                memcpy(reply, prefix, 7);
                for (unsigned i = 0; i < 2; ++i) memcpy(reply + 7 + 12*i, samples[i].data() + 3, 12);
                size = 32;
            }
            else if (op == 0x2c)
            {
                const unsigned i = writes % 2;
                const bool tag = upgrade || (clear ? writes < 2 : writes >= 2);
                ++writes;
                assert(request[5] == i && request[8] == (tag ? 0 : 8) && request[9] == (tag ? 0 : 1));
                assert(n == (tag ? 15 : 17) && request[10] == (tag ? 1 : 2));
                if (!ignored && !(tag && ignoredTag))
                {
                    if (tag) samples[i][0] = request[12] | (request[13] << 4);
                    else {
                        samples[i][136] = request[12] | (request[13] << 4);
                        samples[i][137] = request[14] | (request[15] << 4);
                    }
                }
                memcpy(reply, akaiSampleEditAck, size = sizeof(akaiSampleEditAck));
            }
            else
            {
                const unsigned start = (op == 8 ? 8 : 7);
                const Header &h = op == 6 ? program : op == 8 ? kg : samples[request[5]];
                assert(op == 6 || op == 8 || op == 10);
                memcpy(reply, request, start); reply[3] = op + 1;
                for (unsigned i = 0; i < h.size(); ++i)
                {
                    reply[start + 2*i] = h[i] & 15;
                    reply[start + 2*i + 1] = h[i] >> 4;
                }
                size = start + 2 * h.size() + 1;
            }
            reply[size - 1] = 0xf7;
            return 0;
        };
        const char *error = nullptr;
        assert(akaiStereoPointers(args, reply, size, error, exchange, [] { return true; }) == 0);
        assert(bool(error) == (scenario >= 2 && !upgrade));
        assert(writes == (ignored ? 1u : ignoredTag ? 3u : upgrade ? 2u : scenario < 2 ? 4u : 0u));
        if (!error)
            for (unsigned i = 0; i < 2; ++i)
                assert(samples[i][0] == (clear ? 3 : 0x83) && akaiSampleLe16(samples[i].data() + 136) == (clear ? 65535 : 20-i));
    }
}

static void testSampleRename()
{
    enum Case { Rename, Collision, Duplicate, Stale, NoAck, NoEffect, ChangedHeader, Paired };
    for (Case scenario : {Rename, Collision, Duplicate, Stale, NoAck, NoEffect, ChangedHeader, Paired})
    {
        std::array<uint8_t, 12> old, name, other;
        old.fill(10); name.fill(10); other.fill(10);
        old[0] = 11; name[0] = 39; other[0] = 13; // Rename to a name containing a hyphen.
        Header before{}, stored{};
        before[0] = 3; before[15] = 128; before[26] = 50;
        memcpy(before.data() + 3, old.data(), old.size());
        if (scenario == Paired) before[136] = 1;
        stored = before;
        if (scenario == Stale) ++stored[26];
        bool renamed = false;
        unsigned writes = 0;
        uint8_t reply[392];
        size_t size = 0;
        auto exchange = [&](const uint8_t *request, size_t length) {
            assert(request[length - 1] == 0xf7);
            if (request[3] == 4)
            {
                constexpr uint8_t prefix[] = {0xf0, 0x47, 0, 5, 0x48, 2, 0};
                memcpy(reply, prefix, sizeof(prefix));
                const auto &first = renamed ? other : old;
                const auto &second = renamed || scenario == Collision ? name : scenario == Duplicate ? old : other;
                memcpy(reply + 7, first.data(), 12);
                memcpy(reply + 19, second.data(), 12);
                size = 32;
            }
            else if (request[3] == 0x0a)
            {
                assert(length == 8 && request[5] == unsigned(renamed) && request[6] == 0);
                memcpy(reply, request, 7);
                reply[3] = 0x0b;
                for (size_t i = 0; i < stored.size(); ++i)
                {
                    reply[7 + 2*i] = stored[i] & 15;
                    reply[8 + 2*i] = stored[i] >> 4;
                }
                size = sizeof(reply);
            }
            else
            {
                constexpr uint8_t prefix[] = {0xf0, 0x47, 0, 0x2c, 0x48, 0, 0, 0, 3, 0, 12, 0};
                assert(++writes == 1 && length == 37 && !memcmp(request, prefix, sizeof(prefix)));
                for (size_t i = 0; i < name.size(); ++i)
                    assert((request[12 + 2*i] | (request[13 + 2*i] << 4)) == name[i]);
                if (scenario == NoAck) return -5;
                if (scenario != NoEffect)
                {
                    renamed = true;
                    memcpy(stored.data() + 3, name.data(), name.size());
                    if (scenario == ChangedHeader) ++stored[26];
                }
                memcpy(reply, akaiSampleEditAck, size = sizeof(akaiSampleEditAck));
            }
            reply[size - 1] = 0xf7;
            return 0;
        };
        const char *error = nullptr;
        assert(akaiRenameSample(0, before.data(), name.data(), reply, size, error, exchange, [] { return true; }) == 0);
        assert((error == nullptr) == (scenario == Rename));
        assert(writes == unsigned(scenario == Rename || scenario == NoAck || scenario == NoEffect || scenario == ChangedHeader));
        if (scenario == Rename)
        {
            name[0] = 41;
            auto unexpectedExchange = [](const uint8_t *, size_t) { assert(false); return -1; };
            assert(akaiRenameSample(0, before.data(), name.data(), reply, size, error,
                                    unexpectedExchange, [] { return true; }) == 0);
            assert(strcmp(error, "invalid-sample-rename-name") == 0);
        }
    }
}

int main()
{
    testStereoPointers();
    testSampleRename();
    Header before{};
    before[0] = 3;
    before[15] = 128;
    before[19] = 2;
    before[26] = 250;
    before[30] = 10;
    before[34] = 220;
    Header target = before;
    target[2] = 60;
    target[19] = 0;
    target[38] = 120;
    target[43] = 128; // fraction = 0.5 frame
    target[44] = 40;
    target[48] = 217;
    target[50] = 200;
    target[56] = 30;
    target[60] = 0x0f;
    target[61] = 0x27; // HOLD
    assert(!akaiValidateSampleEdit(before.data(), target.data()));
    Header normalized = target;
    for (size_t slot = 86; slot < 134; slot += 12) normalized[slot+1] = 1;
    assert(akaiVerifySampleEdit(before.data(), target.data(), normalized.data()));
    assert(!akaiVerifySampleEdit(target.data(), target.data(), normalized.data()));
    for (size_t offset : {38, 43, 96, 104, 136})
    {
        Header corrupt = normalized;
        corrupt[offset] ^= 1;
        assert(!akaiVerifySampleEdit(before.data(), target.data(), corrupt.data()));
    }
    auto reject = [&](size_t at, uint8_t value, const char *error) {
        Header invalid = target;
        invalid[at] = value;
        assert(strcmp(akaiValidateSampleEdit(before.data(), invalid.data()), error) == 0);
    };
    reject(22, 1, "protected-sample-field");
    reject(136, 1, "protected-sample-field");
    reject(16, 1, "protected-sample-field");
    reject(2, 20, "invalid-sample-setting");
    reject(38, 50, "invalid-sample-loop"); // 40.5 > AT - start = 40
    reject(50, 221, "invalid-sample-loop");
    reject(60, 0x10, "invalid-sample-loop");
    Header unlooped = before;
    unlooped[19] = 0;
    assert(strcmp(akaiValidateSampleEdit(before.data(), unlooped.data()), "sample-loop-mode-without-loop") == 0);

    for (unsigned failure = 0; failure < 6; ++failure)
    {
        uint8_t reply[392];
        size_t replySize = 0;
        const char *error = nullptr;
        std::vector<Bytes> sent;
        unsigned reads = 0, writes = 0;
        auto exchange = [&](const uint8_t *data, size_t size) {
            sent.emplace_back(data, data + size);
            if (data[3] == 0x0a)
            {
                Header header = ++reads == 1 ? before : target;
                if (reads == 2) header[16] = 2; // calculated by sampler
                if ((failure == 1 && reads == 1) || (failure == 4 && reads == 2)) ++header[22];
                const uint8_t prefix[] = {0xf0, 0x47, 0, 0x0b, 0x48, 2, 8}; // index 130, nibble encoding
                memcpy(reply, prefix, sizeof(prefix));
                for (size_t i = 0; i < header.size(); ++i)
                {
                    reply[7 + 2*i] = header[i] & 15;
                    reply[8 + 2*i] = header[i] >> 4;
                }
                reply[391] = 0xf7;
                replySize = 392;
                if (failure == 5) reply[7] = 16;
            }
            else
            {
                ++writes;
                assert(data[3] == 0x2c);
                memcpy(reply, akaiSampleEditAck, sizeof(akaiSampleEditAck));
                replySize = sizeof(akaiSampleEditAck);
                if (failure == 2 && writes == 2) reply[5] = 1;
                if (failure == 3 && writes == 1) return -5;
            }
            return 0;
        };
        const int status = akaiApplySampleEdit(130, before.data(), target.data(), reply, replySize, error, exchange, [] { return true; });
        if (failure == 0)
        {
            assert(!status && !error && reads == 2 && writes == 3);
            assert(sent[0] == Bytes({0xf0, 0x47, 0, 0x0a, 0x48, 2, 1, 0xf7}));
            assert(sent[1] == Bytes({0xf0, 0x47, 0, 0x2c, 0x48, 2, 1, 0, 2, 0, 1, 0, 12, 3, 0xf7}));
            assert(sent[2][8] == 38 && sent[2][10] == 48 && sent[2].size() == 109 && sent[2][23] == 8);
            assert(sent[3][8] == 19); // Enable looping only after writing the slots.
        }
        if (failure == 1 || failure == 5) assert(error && !status && writes == 0);
        if (failure == 2) assert(error && !status && writes == 2 && reads == 1);
        if (failure == 3) assert(!error && status == -5 && writes == 1 && reads == 1);
        if (failure == 4) assert(error && !status && writes == 3 && reads == 2);
    }
    puts("Akai sample edit validation, partial-header requests, and verified-write cases passed");
}