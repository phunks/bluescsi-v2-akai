#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

using Bytes = std::vector<uint8_t>;
static constexpr uint8_t akaiEnable[6] = {9, 0, 1};
static constexpr uint8_t akaiDisable[6] = {9};
static constexpr uint8_t akaiPoll[6] = {0x0d};
static std::vector<Bytes> chunks;
static size_t nextChunk;
static unsigned now, requests, acks, cancels, disables;
static bool tud_cdc_connected() { return true; }
static uint32_t platform_millis() { return now; }
static void platform_delay_ms_with_usb(unsigned ms) { now += ms; }
static void platform_reset_watchdog() {}

static int akaiCommand(const uint8_t (&cmd)[6], uint8_t *in = nullptr, size_t inLen = 0,
                       const uint8_t *out = nullptr, size_t outLen = 0)
{
    if (&cmd == &akaiEnable) return 0;
    if (&cmd == &akaiDisable) ++disables;
    else if (&cmd == &akaiPoll)
    {
        assert(inLen == 3);
        in[0] = in[1] = 0;
        in[2] = requests && nextChunk < chunks.size() ? chunks[nextChunk].size() : 0;
    }
    else if (cmd[0] == 0x0e)
    {
        const auto &chunk = chunks.at(nextChunk++);
        assert(inLen == chunk.size());
        memcpy(in, chunk.data(), inLen);
    }
    else
    {
        assert(cmd[0] == 0x0c && cmd[5] == 0 && outLen == cmd[4]);
        if (outLen == 18)
        {
            assert(Bytes(out, out + outLen) == Bytes({0xf0, 0x47, 0, 0x0c, 0x48,
                   2, 1, 0, 3, 0, 0, 3, 0, 0, 0, 1, 0, 0xf7})); // slot 130, offset 384
            ++requests;
        }
        else
        {
            assert(outLen == 6 && out[0] == 0xf0 && out[1] == 0x7e && out[2] == 0 && out[5] == 0xf7);
            if (out[3] == 0x7f) { assert(out[4] == 0); ++acks; }
            else { assert(out[3] == 0x7d && out[4] == 0); ++cancels; }
        }
    }
    return 0;
}

#include "BlueSCSI_akai_pcm.h"

static std::string read(std::vector<Bytes> reply)
{
    chunks = reply;
    nextChunk = now = requests = acks = cancels = disables = 0;
    const uint8_t args[7] = {130, 0, 0, 1, 128, 0, 3};
    char response[256];
    const size_t size = akaiPcmRead(args, response, sizeof(response), [] { return false; });
    assert(requests == 1 && disables == 1);
    return std::string(response, size);
}

int main()
{
    Bytes packet(127, 0);
    const Bytes start = {0xf0, 0x7e, 0, 2, 0, 0, 0, 0, 64, 0, 0, 127, 127, 96};
    memcpy(packet.data(), start.data(), start.size());
    for (size_t i = 1; i < 125; ++i) packet[125] ^= packet[i];
    packet[126] = 0xf7;
    const Bytes header = {0xf0, 0x7e, 0, 1, 2, 1, 16, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0x7f, 0xf7};
    assert(read({packet}) == "OK 00800000ff7f\n" && acks == 1 && cancels == 0);
    assert(read({header, Bytes(packet.begin(), packet.begin()+64), Bytes(packet.begin()+64, packet.end())})
           == "OK 00800000ff7f\n" && acks == 2 && cancels == 0);
    packet[125] ^= 1;
    assert(read({packet}).find("ERR pcm-packet -7") == 0 && acks == 0 && cancels == 1);
    assert(read({}).find("ERR pcm-packet -5") == 0 && acks == 0 && cancels == 1);
    puts("4 Akai PCM read cases passed");
}