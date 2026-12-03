#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

using Bytes = std::vector<uint8_t>;
static const uint8_t akaiPoll[6] = {0x0d};
static const uint8_t akaiDisable[6] = {0x09};
static const Bytes request = {0xf0, 0x47, 0, 0x0c, 0x48, 2, 1, 0, 3, 0, 0, 1, 8, 0, 0, 1, 0, 0xf7};
static std::vector<Bytes> commands;
static unsigned now, polls, reads, advertised, requestedBytes, blockBytes;
static std::vector<int> timing;
static bool connected;
enum class Fault { None, Stale, Timeout, Read, Disable, Disconnect, Enable, Send, Poll };
static Fault fault;

static bool tud_cdc_connected() { return connected; }
static uint32_t platform_millis() { return now; }
static uint32_t time_us_32() { return now * 1000; }
static void logmsg(const char *, int status, const char *, int cleanup, const char *, int bytes,
                   const char *, int pollCount, const char *, int empty, const char *, int ready,
                   const char *, int data, const char *, int command, const char *, int hex, const char *, int total)
{
    timing = {status, cleanup, bytes, pollCount, empty, ready, data, command, hex, total};
}
static void platform_delay_ms_with_usb(unsigned ms) { now += ms; }
static void platform_reset_watchdog() {}

static int akaiCommand(const uint8_t (&cmd)[6], uint8_t *in = nullptr, size_t inLen = 0,
                       const uint8_t *out = nullptr, size_t outLen = 0, uint32_t *dataUs = nullptr)
{
    commands.emplace_back(cmd, cmd + 6);
    if (&cmd == &akaiDisable) return fault == Fault::Disable ? 2 : 0;
    if (&cmd == &akaiPoll)
    {
        assert(inLen == 3);
        in[0] = in[1] = 0;
        in[2] = fault == Fault::Stale ? 7 : 0;
    }
    else if (cmd[0] == 0x09)
    {
        assert(commands.back() == Bytes({9, 0, 1, 1, 0, 0}));
        if (fault == Fault::Enable) return -1;
    }
    else if (cmd[0] == 0x0c)
    {
        assert(commands.back() == Bytes({12, 0, 0, 0, 18, 0}));
        auto expected = request;
        for (unsigned i = 0; i < 4; ++i) expected[11 + i] = (requestedBytes / 2 >> (7 * i)) & 127;
        assert(Bytes(out, out + outLen) == expected);
        if (fault == Fault::Send) return 2;
    }
    else if (cmd[0] == 0x0d)
    {
        assert(commands.back() == Bytes({13, 0, 0, 0, 0, 0x80}) && inLen == 3);
        if (fault == Fault::Poll) return 2;
        const unsigned pending = ++polls > 1 && fault != Fault::Timeout ? advertised : 0;
        in[0] = pending >> 16;
        in[1] = pending >> 8;
        in[2] = pending;
    }
    else
    {
        assert(dataUs);
        *dataUs += 1000;
        now += 2;
        ++reads;
        const unsigned left = requestedBytes - (reads - 1) * blockBytes;
        const unsigned bytes = left < blockBytes ? left : blockBytes;
        assert(inLen == bytes && commands.back() == Bytes({14, 0, 0, uint8_t(bytes >> 8), uint8_t(bytes), 0x80}));
        for (size_t i = 0; i < bytes; i += 2)
        {
            in[i] = reads == 1 ? 0xf0 : 0x34;
            in[i + 1] = reads == 1 ? 0xf7 : 0x12;
        }
        if (reads == 2 && fault == Fault::Read) return -2;
        if (fault == Fault::Disconnect) connected = false;
    }
    return 0;
}

#define AKAI_BULK_TIMING
#include "BlueSCSI_akai_bulk_read.h"

static std::string run(Fault failure, unsigned available = 2050, bool binary = false, unsigned frames = 1025,
                       bool experimental = false, AkaiBulkReadTiming *summary = nullptr)
{
    now = polls = reads = 0;
    connected = true;
    commands.clear();
    fault = failure;
    advertised = available;
    requestedBytes = frames * 2;
    blockBytes = binary && experimental ? 4096 : 2048;
    const uint8_t args[7] = {130, 0, 0, 1, 128, uint8_t(frames >> 8), uint8_t(frames)};
    char response[8196];
    const size_t size = akaiBulkRead(args, response, sizeof(response), binary, experimental, false, nullptr, summary);
    assert(commands.back() == Bytes({9, 0, 0, 0, 0, 0}));
    return std::string(response, size);
}

int main()
{
    auto reply = run(Fault::None);
    assert(reads == 2 && polls == 2 && commands.size() == 8 && reply.size() == 4104);
    assert(timing == std::vector<int>({0, 0, 2050, 2, 1, 10000, 2000, 4000, 0, 14000}));
    assert(reply.substr(0, 3) == "OK " && reply.substr(reply.size() - 5) == "3412\n");
    for (size_t i = 3; i < 4099; i += 4) assert(reply.compare(i, 4, "f0f7") == 0);
    assert(run(Fault::Stale).find("ERR bulk-read-initial-poll") == 0 && commands.size() == 3);
    reply = run(Fault::None, 2050, true);
    assert(reply.size() == 2053 && reply.substr(0, 5) == "OK\n\xf0\xf7" && reply.substr(2051) == "\x34\x12");
    assert(run(Fault::Read, 2050, true).find("ERR bulk-read-data -2") == 0);
    reply = run(Fault::None, 8192, true, 4096);
    assert(reads == 4 && commands.size() == 10 && reply.size() == 8195 && reply.compare(0, 3, "OK\n") == 0);
    for (size_t i = 3; i < reply.size(); i += 2)
        assert(reply.compare(i, 2, i < 2051 ? "\xf0\xf7" : "\x34\x12") == 0);
    assert(run(Fault::None, 4096, true, 4096).find("bytes 4096/8192") != std::string::npos && reads == 0);
    assert(run(Fault::Read, 8192, true, 4096).find("ERR bulk-read-data -2") == 0 && reads == 2);
    AkaiBulkReadTiming summary;
    const auto previousTiming = timing;
    reply = run(Fault::None, 8192, true, 4096, true, &summary);
    assert(reads == 2 && commands.size() == 8 && reply.size() == 8195 && reply.compare(0, 3, "OK\n") == 0);
    for (size_t i = 3; i < reply.size(); i += 2)
        assert(reply.compare(i, 2, i < 4099 ? "\xf0\xf7" : "\x34\x12") == 0);
    assert(timing == previousTiming && summary.commands == 2 && summary.completedBytes == 8192);
    assert(summary.totalUs == 14000 && summary.dataUs == 2000 && summary.commandUs == 4000);
    reply = run(Fault::None, 4098, true, 2049, true);
    assert(reads == 2 && reply.size() == 4101 && reply.substr(4099) == "\x34\x12");
    assert(run(Fault::None, 8190, true, 4096, true).find("ERR bulk-read-length") == 0 && reads == 0);
    summary = {};
    assert(run(Fault::Read, 8192, true, 4096, true, &summary).find("ERR bulk-read-data -2") == 0 && reads == 2);
    assert(summary.commands == 2 && summary.completedBytes == 4096 && summary.status == -2 && summary.cleanup == 0);
    assert(run(Fault::Enable).find("ERR bulk-read-enable") == 0 && commands.size() == 2);
    assert(run(Fault::Send).find("ERR bulk-read-request") == 0 && reads == 0);
    assert(run(Fault::Poll).find("ERR bulk-read-ready") == 0 && reads == 0);
    assert(run(Fault::Timeout).find("ERR bulk-read-ready -5") == 0 && now == 2000 && reads == 0);
    assert(run(Fault::None, 0x10102).find("bytes 65794/2050") != std::string::npos && reads == 0);
    assert(run(Fault::None, 2048).find("ERR bulk-read-length") == 0 && reads == 0);
    assert(run(Fault::Read).find("ERR bulk-read-data -2") == 0 && reads == 2);
    assert(run(Fault::Disconnect).find("ERR bulk-read-data -5") == 0 && reads == 1);
    assert(run(Fault::Disable).find("ERR bulk-read-disable 2") == 0 && reads == 2);
    commands.clear();
    char response[64];
    const uint8_t invalid[7] = {0, 0, 0, 0, 0, 8, 1};
    const uint8_t tooSmall[7] = {0, 0, 0, 0, 0, 0, 16};
    assert(akaiBulkRead(invalid, response, sizeof(response)) && commands.empty());
    char fullResponse[8196];
    assert(akaiBulkRead(invalid, fullResponse, sizeof(fullResponse), false) && commands.empty());
    const uint8_t overBinary[7] = {0, 0, 0, 0, 0, 16, 1};
    assert(akaiBulkRead(overBinary, fullResponse, sizeof(fullResponse), true) && commands.empty());
    assert(akaiBulkRead(tooSmall, response, sizeof(response)) && commands.empty());
    puts("Akai Bulk receive CDB, segmentation, length validation, and cleanup cases passed");
}