#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <initializer_list>
#include <vector>

using Bytes = std::vector<uint8_t>;
static std::vector<Bytes> replies;
static size_t nextReply;
static unsigned now, pcmWrites, disables;
static bool headerSent;
static Bytes sentHeader;
static constexpr uint8_t akaiPoll[6] = {0x0d};
static constexpr uint8_t akaiDisable[6] = {0x09, 0, 1, 0};

static bool tud_cdc_connected() { return true; }
static uint32_t platform_millis() { return now; }
static uint32_t time_us_32() { return now * 1000; }
template<typename... Args>
static void logmsg(Args...) {}
static void platform_delay_ms_with_usb(unsigned ms) { now += ms; }
static void platform_reset_watchdog() {}
static bool akaiDecode(const char *input, uint8_t *out, size_t size)
{
    const char *digits = "0123456789abcdef";
    for (size_t i = 0; i < size; ++i)
    {
        const char *hi = strchr(digits, input[2*i]);
        const char *lo = strchr(digits, input[2*i + 1]);
        if (!hi || !lo || !*hi || !*lo) return false;
        out[i] = uint8_t((hi - digits) * 16 + (lo - digits));
    }
    return true;
}

static int akaiCommand(const uint8_t *cmd, uint8_t *in = nullptr, size_t inBytes = 0,
                       const uint8_t *out = nullptr, size_t outBytes = 0)
{
    if (cmd == akaiPoll)
    {
        assert(inBytes == 3);
        const size_t pending = headerSent && nextReply < replies.size() ? replies[nextReply].size() : 0;
        assert(pending < 256);
        in[0] = in[1] = 0;
        in[2] = static_cast<uint8_t>(pending);
    }
    else if (cmd[0] == 0x0e)
    {
        assert(nextReply < replies.size() && inBytes == replies[nextReply].size());
        memcpy(in, replies[nextReply++].data(), inBytes);
    }
    else if (cmd[0] == 0x0c && cmd[5] == 0x80)
    {
        assert(outBytes == 2 && nextReply == replies.size());
        ++pcmWrites;
    }
    else if (cmd[0] == 0x0c)
    {
        assert(!headerSent && outBytes == 392);
        sentHeader.assign(out, out + outBytes);
        headerSent = true;
    }
    else if (cmd == akaiDisable)
        ++disables;
    else
        assert(cmd[0] == 0x09 && cmd[3] == 1);
    return 0;
}

#include "BlueSCSI_akai_bulk_probe.h"

static void check(std::initializer_list<Bytes> chunks, const char *expected, unsigned writes)
{
    replies = chunks;
    nextReply = now = pcmWrites = disables = 0;
    headerSent = false;
    uint8_t pcm[2] = {};
    char response[256] = {};
    akaiBulkStart(4, 1, 44100, false, pcm, sizeof(pcm), response, sizeof(response));
    assert(strstr(response, expected));
    assert(headerSent && pcmWrites == writes && disables == 1);
}

int main()
{
    const Bytes wait00 = {0xf0, 0x7e, 0, 0x7c, 0, 0xf7};
    const Bytes wait06 = {0xf0, 0x7e, 0, 0x7c, 0x06, 0xf7};
    const Bytes wait12 = {0xf0, 0x7e, 0, 0x7c, 0x12, 0xf7};
    const Bytes waitFf = {0xf0, 0x7e, 0, 0x7c, 0xff, 0xf7};
    const Bytes ack = {0xf0, 0x7e, 0, 0x7f, 0, 0xf7};
    check({wait00, ack}, "DONE", 1);
    check({wait06, wait12, ack}, "DONE", 1);
    check({{0xf0, 0x7e, 0, 0x7c, 0x12}, {0xf7, 0xf0, 0x7e, 0, 0x7f, 0, 0xf7}}, "DONE", 1);
    check({wait12}, "ERR bulk-header-ack -5; disable 0; pending=6 waits=1", 0);
    assert(now == 5000);
    check({wait06, {0xf0, 0x7e, 0, 0x7f, 0x06, 0xf7}}, "ERR bulk-header-ack -6", 0);
    check({{0xf0, 0x7e, 1, 0x7c, 0x12, 0xf7}, ack}, "ERR bulk-header-ack -6", 0);
    check({{0xf0, 0x7e, 0, 0x7c, 0x12, 0x00}, ack}, "ERR bulk-header-ack -6", 0);
    check({waitFf, ack}, "DONE", 1);
    check({{0xf0, 0x7e, 0, 0x7c, 0xff}, {0xf7, 0xf0, 0x7e, 0, 0x7f, 0, 0xf7}}, "DONE", 1);
    check({waitFf}, "ERR bulk-header-ack -5; disable 0; pending=6 waits=1", 0);
    assert(now == 5000);
    check({waitFf, {0xf0, 0x7e, 0, 0x7f, 0xff, 0xf7}}, "ERR bulk-header-ack -6", 0);
    check({{0xf0, 0x7e, 0, 0x7c, 0xfe, 0xf7}}, "ERR bulk-header-ack -6", 0);
    puts("12 bulk header WAIT cases passed");

    AkaiBulkUpload upload;
    replies = {ack};
    nextReply = now = pcmWrites = disables = 0;
    headerSent = false;
    char response[256] = {};
    const char *input = "0501000044ac27130a0a0a0a0a0a0a0a0a0a0000";
    upload.receive(true, true, input, strlen(input), 0, response, sizeof(response));
    assert(strcmp(response, "DONE\n") == 0 && pcmWrites == 1);
    assert(sentHeader[5] == 5 && sentHeader[13] == 7 && sentHeader[14] == 2);
    headerSent = false;
    const char *invalid = "0501000044ac29130a0a0a0a0a0a0a0a0a0a0000";
    upload.receive(true, true, invalid, strlen(invalid), 0, response, sizeof(response));
    assert(strstr(response, "ERR bulk-input") && !headerSent && pcmWrites == 1);
    puts("2 named Bulk header cases passed");
}