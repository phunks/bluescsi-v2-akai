#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>

static std::string input, output, delayedInput;
static unsigned now, requests, acks, cancels, disables, bulkBlocks;
static uint8_t expectedCancelSequence;
static int cancelStatus, disableStatus;
static bool pcmReady;
static const char *samplerReply;
static size_t samplerReplySize;

#define CFG_TUD_CDC_EP_BUFSIZE 64
static bool tud_cdc_connected() { return true; }
static bool tud_cdc_peek(uint8_t *byte)
{
    if (input.empty()) return false;
    *byte = input.front();
    return true;
}
static int tud_cdc_read_char()
{
    uint8_t ch;
    if (!tud_cdc_peek(&ch)) return -1;
    input.erase(0, 1);
    return ch;
}
static size_t tud_cdc_write_available() { return 9; } // Force partial CDC responses.
static size_t tud_cdc_write(const char *data, size_t size) { output.append(data, size); return size; }
static void tud_cdc_write_flush() {}
static uint32_t platform_millis() { return now; }
static uint32_t time_us_32() { return now * 1000; }
static void platform_delay_ms_with_usb(unsigned ms)
{
    now += ms;
    input += delayedInput;
    delayedInput.clear();
}
static void platform_reset_watchdog() {}
template <typename... Args> static void logmsg(Args...) {}

static int scsiInitiatorRunCommand(int target, const uint8_t *cdb, size_t cdbSize, uint8_t *in, size_t inLen,
                                  const uint8_t *out, size_t outLen, bool, int, bool strict)
{
    assert(target == 6 && cdbSize == 6 && strict);
    if (cdb[0] == 9)
    {
        if (cdb[2]) return 0;
        ++disables;
        samplerReplySize = 0;
        return disableStatus;
    }
    if (cdb[0] == 0x0d)
    {
        assert(inLen == 3);
        in[0] = in[1] = 0;
        in[2] = samplerReplySize;
        return 0;
    }
    if (cdb[0] == 0x0e)
    {
        assert(inLen == samplerReplySize && samplerReplySize);
        memcpy(in, samplerReply, inLen);
        samplerReplySize = 0;
        return 0;
    }
    assert(cdb[0] == 0x0c);
    if (cdb[5] == 0x80)
    {
        assert(outLen == 4096);
        ++bulkBlocks;
        return 0;
    }
    if (outLen == 21 || outLen == 127 || outLen == 392)
    {
        samplerReply = outLen == 392 ? "\xf0\x47\x00\x16\x48\x00\xf7" : "\xf0\x7e\x00\x7f\x00\xf7";
        samplerReplySize = outLen == 392 ? 7 : 6;
    }
    else if (outLen == 18 && out[3] == 0x0c)
    {
        ++requests;
        if (pcmReady)
        {
            static uint8_t packet[127] = {0xf0, 0x7e, 0, 2};
            packet[125] = 0x7e ^ 2;
            packet[126] = 0xf7;
            samplerReply = reinterpret_cast<const char *>(packet);
            samplerReplySize = sizeof(packet);
        }
    }
    else
    {
        assert(outLen == 6 && out[0] == 0xf0 && out[1] == 0x7e && out[2] == 0 && out[5] == 0xf7);
        if (out[3] == 0x7f) ++acks;
        else
        {
            assert(out[3] == 0x7d && out[4] == expectedCancelSequence);
            ++cancels;
            return cancelStatus;
        }
    }
    return 0;
}

#include "BlueSCSI_akai_serial.h"

static std::string run(const std::string &lines, int id = 7)
{
    assert(input.empty());
    input = lines;
    output.clear();
    for (unsigned i = 0; i < 400; ++i)
        akaiSerialPoll(id, true, false, false, false, false, false, true, false, false,
                       false, false, false, false, false, false, false, false, false, false);
    assert(input.empty());
    return output;
}

int main()
{
    assert(run("CANCELCAPS\nCANCEL\n") == "AKAI-TRANSFER-CANCEL-1\nOK IDLE\n");
    assert(run("CANCEL\n", 6) == "ERR initiator-id-must-be-7\n");
    assert(!disables && !cancels);

    const std::string header = "HDR f07e00010000101331010001000000000000007ff7\n"; // 128 frames at 44.1 kHz.
    const std::string data = "DAT f07e000200" + std::string(240, '0') + "7cf7\n";
    assert(run(header) == "ACK\n");
    assert(run(data) == "ACK\n");
    expectedCancelSequence = 1;
    assert(run("CANCEL\nCANCEL\n") == "OK CANCELLED\nOK IDLE\n");
    expectedCancelSequence = 0;
    assert(cancels == 1 && disables == 1);
    assert(run(data) == "ERR sds-header -6\n");
    assert(run("BHDR 0001080044ac" + std::string(8192, '0') + "\nCANCEL\n")
           == "ACK\nOK CANCELLED\n"); // 2049 frames; cancel queued before the ACK is read.
    assert(bulkBlocks == 1 && cancels == 1 && disables == 2);
    assert(run("BDAT 0000\n") == "ERR bulk-input; disable 0\n");

    const std::string pcm = "PCM 00000000000001\n";
    assert(run(pcm + "CANCEL\n") == "ERR transfer-cancelled\nOK CANCELLED\n");
    assert(requests == 0 && acks == 0 && cancels == 1 && disables == 3);
    delayedInput = "CEL\nPING\n";
    assert(run(pcm + "CAN") == "ERR transfer-cancelled\nOK CANCELLED\nAKAI-LIST-1\n");
    assert(requests == 1 && acks == 0 && cancels == 2 && disables == 4);
    cancelStatus = 1;
    disableStatus = 2;
    delayedInput = "CANCEL\n";
    assert(run(pcm) == "ERR transfer-cancelled\nERR cancel-cleanup; sds 1; disable 2\n");
    assert(cancels == 3 && disables == 5);
    cancelStatus = disableStatus = 0;

    pcmReady = true;
    assert(run(pcm + "CANCELCAPS\n") == "OK 0080\nAKAI-TRANSFER-CANCEL-1\n");
    assert(acks == 1 && cancels == 3 && disables == 6);
    assert(run(pcm + "CAN") == "OK 0080\n");
    assert(run("CEL\n") == "OK IDLE\n");
    assert(acks == 2 && cancels == 3 && disables == 7);
    assert(run(header) == "ACK\n");
    now += 10000;
    assert(run("CANCEL\n") == "OK IDLE\n");
    assert(cancels == 3 && disables == 8);
    puts("Akai CDC transfer cancellation cases passed");
}