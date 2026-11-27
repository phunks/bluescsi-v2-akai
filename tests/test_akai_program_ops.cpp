#include <array>
#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <vector>

#include "BlueSCSI_akai_program_ops.h"

static void testSettingsWrites()
{
    std::array<uint8_t, 192> program{}, group{};
    program[0] = 1;
    program[1] = 99;
    program[3] = 34; // Not VST WORK.
    program[19] = 70; // Does not include middle C.
    program[20] = 90;
    program[42] = 3;
    group[0] = 2;
    group[2] = 17;

    auto encode = [](uint8_t *to, const auto &header) {
        for (size_t i = 0; i < header.size(); ++i)
        {
            to[i*2] = header[i] & 15;
            to[i*2 + 1] = header[i] >> 4;
        }
    };
    uint8_t body[3 + 384] = {2, 1, 2}; // Program 130, Keygroup 2.
    uint8_t reply[3 + 384 + 6];
    size_t size = 0;
    unsigned programReads = 0, groupReads = 0;
    bool wrongReply = false;
    auto exchange = [&](const uint8_t *request, size_t length) {
        assert(request[5] == 2 && request[6] == 1 && request[length - 1] == 0xf7);
        const bool kg = request[3] == 0x08;
        assert(kg ? length == 9 && request[7] == 2 : length == 8 && request[3] == 0x06);
        if (kg) ++groupReads;
        else ++programReads;
        const uint8_t prefix[] = {0xf0, 0x47, 0, uint8_t(kg ? 9 : 7), 0x48, 2, 8, uint8_t(wrongReply ? 1 : 2)};
        const size_t offset = kg ? 8 : 7;
        memcpy(reply, prefix, offset);
        encode(reply + offset, kg ? group : program);
        size = offset + 384 + 1;
        reply[size - 1] = 0xf7;
        return 0;
    };
    auto guard = [&](bool kg) {
        const char *error = nullptr;
        assert(akaiGuardSettingsWrite(body, kg, reply, size, error, exchange) == 0);
        return error;
    };
    encode(body + 3, group);
    body[3 + 2 * 7] = 5;
    assert(akaiValidSettingsPayload(body, true) && !guard(true));
    assert(programReads == 1 && groupReads == 1);
    body[3 + 2 * 34] = 7;
    body[3 + 2 * 34 + 1] = 2; // 0x27: hyphen.
    assert(!guard(true));
    body[3 + 2 * 34] = 9; // 0x29: first unsupported code.
    assert(strcmp(guard(true), "invalid-keygroup-sample-name") == 0);
    for (size_t i = 34; i < 46; ++i)
    {
        body[3 + 2 * i] = 10; // Clearing a zone is allowed.
        body[3 + 2 * i + 1] = 0;
    }
    assert(!guard(true));
    body[2] = 3;
    assert(strcmp(guard(true), "keygroup-out-of-range") == 0 && groupReads == 4);
    body[2] = 2;
    wrongReply = true;
    assert(strcmp(guard(true), "invalid-current-keygroup-header") == 0);
    wrongReply = false;
    body[7] ^= 1;
    assert(strcmp(guard(true), "keygroup-link-change") == 0);
    body[2] = 128;
    assert(!akaiValidSettingsPayload(body, true));

    encode(body + 2, program);
    body[2 + 2 * 25] = 7;
    assert(akaiValidSettingsPayload(body, false) && !guard(false));
    body[2 + 2 * 42] = 2;
    assert(strcmp(guard(false), "keygroup-count-change") == 0);
    body[2 + 2 * 42] = 3;
    body[2 + 2 * 3] ^= 1;
    assert(strcmp(guard(false), "program-name-change") == 0);
    body[0] = 125;
    assert(akaiValidSettingsPayload(body, false));
    body[0] = 126;
    assert(!akaiValidSettingsPayload(body, false));
    body[0] = 2;
    body[2 + 2 * 191] = 16;
    assert(!akaiValidSettingsPayload(body, false));
}

static void testKeygroupAppend()
{
    enum Case { Normal, AutoCount, StaleCount, NoSpace, Reject, BrokenLink, BadCount, Disconnect, BadTail };
    for (Case scenario : {Normal, AutoCount, StaleCount, NoSpace, Reject, BrokenLink, BadCount, Disconnect, BadTail})
    {
        uint8_t identity[14] = {0, 1, 11, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10};
        std::array<uint8_t, 192> program{}, tail{}, added{};
        program[0] = 1;
        program[1] = 50;
        program[42] = scenario == StaleCount ? 2 : 1;
        memcpy(program.data() + 3, identity + 2, 12);
        tail[0] = 2;
        tail[1] = tail[2] = 0xff;
        tail[34] = 33;
        uint8_t reply[393];
        size_t size = 0;
        unsigned kdata = 0, pdata = 0;
        auto exchange = [&](const uint8_t *request, size_t length) {
            const uint8_t op = request[3];
            assert(request[length - 1] == 0xf7);
            memcpy(reply, request, 5);
            switch (op)
            {
                case 0x02:
                    reply[3] = 3;
                    reply[5] = 1;
                    reply[6] = 0;
                    memcpy(reply + 7, identity + 2, 12);
                    size = 20;
                    break;
                case 0x00:
                    reply[3] = 1;
                    memset(reply + 5, 0, 15);
                    reply[7] = 4;
                    reply[9] = scenario == NoSpace ? 0 : 1;
                    size = 21;
                    break;
                case 0x06:
                case 0x08:
                {
                    const bool kg = op == 8;
                    const size_t offset = kg ? 8 : 7;
                    assert(request[5] == 0 && request[6] == 0 && length == offset + 1);
                    const auto &raw = !kg ? program : request[7] == 0 ? tail : added;
                    memcpy(reply, request, offset);
                    reply[3] = op + 1;
                    for (size_t i = 0; i < raw.size(); ++i)
                    {
                        reply[offset + 2*i] = raw[i] & 15;
                        reply[offset + 2*i + 1] = raw[i] >> 4;
                    }
                    size = offset + 385;
                    break;
                }
                case 0x09:
                    assert(++kdata == 1 && !pdata && request[7] == 1 && length == 393);
                    for (size_t i = 0; i < added.size(); ++i)
                        added[i] = request[8 + 2*i] | (request[9 + 2*i] << 4);
                    assert(added[1] == 0xff && added[2] == 0xff);
                    for (unsigned z = 0; z < 4; ++z)
                        for (unsigned i = 0; i < 12; ++i) assert(added[34 + 24*z + i] == 10);
                    if (scenario != BrokenLink && scenario != Reject) tail[1] = 51, tail[2] = 0;
                    if (scenario == AutoCount) program[42] = 2;
                    if (scenario == BadTail) added[34] = 11;
                    memcpy(reply, akaiProgramAck, size = sizeof(akaiProgramAck));
                    if (scenario == Reject) reply[5] = 1;
                    break;
                case 0x07:
                    assert(++pdata == 1 && kdata == 1 && length == 392);
                    for (size_t i = 0; i < program.size(); ++i)
                        assert((request[7 + 2*i] | (request[8 + 2*i] << 4)) == (i == 42 ? 2 : program[i]));
                    if (scenario != BadCount) program[42] = 2;
                    memcpy(reply, akaiProgramAck, size = sizeof(akaiProgramAck));
                    break;
                default: assert(false);
            }
            reply[size - 1] = 0xf7;
            return 0;
        };
        const char *error = nullptr;
        assert(akaiAppendKeygroup(identity, reply, size, error, exchange,
                                  [&]() { return scenario != Disconnect || kdata == 0; }) == 0);
        assert(kdata == unsigned(scenario != StaleCount && scenario != NoSpace));
        assert(pdata == unsigned(scenario == Normal || scenario == BadCount || scenario == BadTail));
        assert((error == nullptr) == (scenario == Normal || scenario == AutoCount));
        if (!error) assert(size == sizeof(akaiProgramAck) && !memcmp(reply, akaiProgramAck, size));
    }
}

static void testKeygroupDelete()
{
    enum Case { First, Middle, Last, LastRemaining, StaleAddress, S1000, NoAck, StaleCount, BadLink, BadSuccessor, Disconnect };
    for (Case scenario : {First, Middle, Last, LastRemaining, StaleAddress, S1000, NoAck, StaleCount, BadLink, BadSuccessor, Disconnect})
    {
        const uint8_t selector = scenario == First ? 0 : scenario == Last ? 2 : 1;
        uint8_t identity[17] = {0, 3, selector, uint8_t(50 + selector), 0,
                                11, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10};
        if (scenario == LastRemaining) identity[1] = 1;
        if (scenario == StaleAddress) ++identity[3];
        std::array<uint8_t, 192> program{}, groups[3]{};
        program[0] = 1;
        program[1] = 50;
        program[42] = 3;
        memcpy(program.data() + 3, identity + 5, 12);
        for (unsigned i = 0; i < 3; ++i)
        {
            groups[i][0] = 2;
            groups[i][1] = i == 2 ? 0xff : 51 + i;
            groups[i][2] = i == 2 ? 0xff : 0;
            groups[i][34] = 12 + i;
        }
        unsigned writes = 0;
        bool deleted = false;
        uint8_t reply[393];
        size_t size = 0;
        auto exchange = [&](const uint8_t *request, size_t length) {
            assert(request[length - 1] == 0xf7);
            const uint8_t op = request[3];
            if (op == 2)
            {
                constexpr uint8_t prefix[] = {0xf0, 0x47, 0, 3, 0x48, 1, 0};
                memcpy(reply, prefix, sizeof(prefix));
                memcpy(reply + 7, identity + 5, 12);
                size = 20;
            }
            else if (op == 0x13)
            {
                assert(++writes == 1 && length == 9 && request[5] == 0 && request[6] == 0 && request[7] == selector);
                if (scenario == NoAck) return -5;
                deleted = true;
                if (scenario != StaleCount) program[42] = 2;
                if (selector == 0) program[1] = 51;
                else if (scenario != BadLink)
                    memcpy(groups[selector - 1].data() + 1, groups[selector].data() + 1, 2);
                if (scenario == BadSuccessor) ++groups[selector + 1][34];
                memcpy(reply, akaiProgramAck, size = sizeof(akaiProgramAck));
            }
            else
            {
                assert(op == 6 || op == 8);
                const size_t offset = op == 6 ? 7 : 8;
                assert(length == offset + 1);
                const auto &raw = op == 6 ? program : groups[request[7] + (deleted && request[7] >= selector)];
                memcpy(reply, request, offset);
                reply[3] = op + 1;
                const size_t bytes = scenario == S1000 ? 150 : raw.size();
                for (size_t i = 0; i < bytes; ++i)
                {
                    reply[offset + 2*i] = raw[i] & 15;
                    reply[offset + 2*i + 1] = raw[i] >> 4;
                }
                size = offset + 2 * bytes + 1;
            }
            reply[size - 1] = 0xf7;
            return 0;
        };
        const char *error = nullptr;
        assert(akaiDeleteKeygroup(identity, reply, size, error, exchange, [&]() { return scenario != Disconnect; }) == 0);
        assert(writes == unsigned(scenario != LastRemaining && scenario != StaleAddress && scenario != S1000 && scenario != Disconnect));
        assert((error == nullptr) == (scenario == First || scenario == Middle || scenario == Last));
        if (!error) assert(size == sizeof(akaiProgramAck) && !memcmp(reply, akaiProgramAck, size));
    }
}

int main()
{
    testSettingsWrites();
    testKeygroupAppend();
    testKeygroupDelete();
    std::array<uint8_t, 12> oldName, newName, occupied;
    oldName.fill(10);
    newName.fill(10);
    occupied.fill(10);
    assert(!akaiValidName(oldName.data()) && akaiValidName(oldName.data(), true));
    oldName[0] = 11;
    occupied[0] = 12;
    for (unsigned code = 0; code < 256; ++code)
    {
        newName[0] = code;
        assert(akaiValidName(newName.data()) == (code <= 40 && code != 10));
    }
    newName[0] = 40;

    auto listing = [&](unsigned count) {
        std::vector<uint8_t> data = {0xf0, 0x47, 0, 3, 0x48, uint8_t(count & 127), uint8_t(count >> 7)};
        for (unsigned i = 0; i < count; ++i)
        {
            auto &name = i == 0 ? oldName : occupied;
            data.insert(data.end(), name.begin(), name.end());
        }
        data.push_back(0xf7);
        return data;
    };
    auto check = [](const auto &data, const uint8_t *wanted, const uint8_t *current, unsigned index, bool deleting) {
        return akaiCheckProgramList(data.data(), data.size(), wanted, current, index, deleting);
    };
    auto two = listing(2);
    assert(!check(two, newName.data(), nullptr, 0, false));
    assert(!check(two, newName.data(), oldName.data(), 0, false));
    assert(!check(two, nullptr, oldName.data(), 0, true));
    assert(strcmp(check(two, occupied.data(), nullptr, 0, false), "program-name-exists") == 0);
    assert(strcmp(check(two, occupied.data(), oldName.data(), 0, false), "program-name-exists") == 0);
    assert(strcmp(check(two, nullptr, oldName.data(), 1, true), "program-identity-mismatch") == 0);
    assert(strcmp(check(listing(3), nullptr, occupied.data(), 1, true), "program-identity-mismatch") == 0);
    assert(strcmp(check(listing(1), nullptr, oldName.data(), 0, true), "last-program") == 0);
    assert(strcmp(check(listing(254), newName.data(), nullptr, 0, false), "program-create-index-limit") == 0);
    auto invalidNameList = two;
    invalidNameList[7 + 12] = 41;
    assert(strcmp(check(invalidNameList, newName.data(), nullptr, 0, false), "invalid-program-list") == 0);
    two[5] = 1;
    assert(strcmp(check(two, newName.data(), nullptr, 0, false), "invalid-program-list") == 0);

    uint8_t body[31];
    assert(akaiProgramEditPayload(body, 130, newName.data()) == sizeof(body));
    constexpr uint8_t prefix[] = {2, 1, 0, 3, 0, 12, 0, 8, 2};
    assert(memcmp(body, prefix, sizeof(prefix)) == 0);
    for (size_t i = sizeof(prefix); i < sizeof(body); i += 2)
        assert(body[i] == 10 && body[i + 1] == 0);
    assert(akaiProgramEditPayload(body, 255, nullptr) == 2 && body[0] == 127 && body[1] == 1);
    puts("Akai Program identity, settings guards, KADD/KDEL and rename/delete payload cases passed");
}