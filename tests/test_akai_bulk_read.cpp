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
static unsigned now, polls, reads, advertised;
static bool connected;
enum class Fault { None, Stale, Timeout, Read, Disable, Disconnect, Enable, Send, Poll };
static Fault fault;

static bool tud_cdc_connected() { return connected; }
static uint32_t platform_millis() { return now; }
static void platform_delay_ms_with_usb(unsigned ms) { now += ms; }
static void platform_reset_watchdog() {}

static int akaiCommand(const uint8_t (&cmd)[6], uint8_t *in = nullptr, size_t inLen = 0,
                       const uint8_t *out = nullptr, size_t outLen = 0)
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
        assert(Bytes(out, out + outLen) == request);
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
        ++reads;
        const unsigned bytes = reads == 1 ? 2048 : 2;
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

#include "BlueSCSI_akai_bulk_read.h"

static std::string run(Fault failure, unsigned available = 2050)
{
    now = polls = reads = 0;
    connected = true;
    commands.clear();
    fault = failure;
    advertised = available;
    const uint8_t args[7] = {130, 0, 0, 1, 128, 4, 1};
    char response[8196];
    const size_t size = akaiBulkRead(args, response, sizeof(response));
    assert(commands.back() == Bytes({9, 0, 0, 0, 0, 0}));
    return std::string(response, size);
}

int main()
{
    auto reply = run(Fault::None);
    assert(reads == 2 && polls == 2 && commands.size() == 8 && reply.size() == 4104);
    assert(reply.substr(0, 3) == "OK " && reply.substr(reply.size() - 5) == "3412\n");
    for (size_t i = 3; i < 4099; i += 4) assert(reply.compare(i, 4, "f0f7") == 0);
    assert(run(Fault::Stale).find("ERR bulk-read-initial-poll") == 0 && commands.size() == 3);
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
    assert(akaiBulkRead(tooSmall, response, sizeof(response)) && commands.empty());
    puts("Akai Bulk receive CDB, segmentation, length validation, and cleanup cases passed");
}