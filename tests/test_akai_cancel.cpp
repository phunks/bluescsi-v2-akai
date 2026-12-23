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
static unsigned scsiCommands;
static bool bulkWait;
static unsigned failBulkBlock;
static std::string bulkPayload;
static unsigned streamBytes, streamReads, streamRequests, failStreamRequest;
static unsigned failAfterBlocks;
static bool earlyOverlap;
static bool streamOverlap, bulkReadMode;
static bool modernInquiry;
static const uint8_t legacyInquiry[11] = {0xc7, 0, 0, 0, 6, 1, 0x48, 0x10, 0x34, 0x0d, 7};
static const uint8_t standardInquiry[36] = {
    0x03, 0x00, 0x01, 0x01, 0x20, 0x00, 0x00, 0x00, 0x41, 0x4b, 0x41, 0x49, 0x20, 0x45, 0x4d, 0x49,
    0x43, 0x44, 0x33, 0x30, 0x30, 0x30, 0x58, 0x4c, 0x20, 0x53, 0x41, 0x4d, 0x50, 0x4c, 0x45, 0x52,
    0x32, 0x2e, 0x30, 0x30};

#define BLUE_FW_VERSION "2026.08.18-dev"
#define AKAI_PATCH_ID "0123456789abcdef0123456789abcdef01234567"
#define CFG_TUD_CDC_EP_BUFSIZE 64
static bool connected = true;
static bool tud_cdc_connected() { return connected; }
static void tud_cdc_read_flush() { input.clear(); }
static void tud_cdc_write_clear() {}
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
static size_t tud_cdc_read(void *data, size_t size)
{
    if (size > 64) size = 64;
    if (size > input.size()) size = input.size();
    memcpy(data, input.data(), size);
    input.erase(0, size);
    return size;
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
                                  const uint8_t *out, size_t outLen, bool, int, bool strict, uint32_t *,
                                  void (*service)(void *), void *context)
{
    assert(target == 6 && cdbSize == 6 && strict);
    ++scsiCommands;
    if (service) service(context);
    if (cdb[0] == 0x12)
    {
        constexpr uint8_t read11[6] = {0x12, 0, 0, 0, 0x0b, 0};
        constexpr uint8_t read36[6] = {0x12, 0, 0, 0, 0x24, 0};
        if (cdb[4] == 0x24)
        {
            assert(!memcmp(cdb, read36, 6) && inLen == 36 && modernInquiry);
            memcpy(in, standardInquiry, 36);
            return 0;
        }
        assert(!memcmp(cdb, read11, 6) && inLen == 11);
        memcpy(in, modernInquiry ? standardInquiry : legacyInquiry, 11);
        return 0;
    }
    if (cdb[0] == 9)
    {
        if (cdb[2])
        {
            bulkReadMode = cdb[3] == 1;
            return 0;
        }
        bulkReadMode = false;
        ++disables;
        samplerReplySize = 0;
        return disableStatus;
    }
    if (cdb[0] == 0x0d)
    {
        assert(inLen == 3);
        if (cdb[5] == 0x80)
        {
            in[0] = 0;
            in[1] = streamBytes >> 8;
            in[2] = streamBytes;
            return 0;
        }
        in[0] = in[1] = 0;
        in[2] = samplerReplySize;
        return 0;
    }
    if (cdb[0] == 0x0e)
    {
        if (cdb[5] == 0x80)
        {
            assert(inLen && inLen <= 4096 && inLen <= streamBytes && inLen == ((size_t(cdb[3]) << 8) | cdb[4]));
            assert(reinterpret_cast<uintptr_t>(in) % 4 == 0);
            if (streamRequests > 1 && !output.empty() && output.size() < 8195) streamOverlap = true;
            if (streamRequests == 1 && streamReads == 1 && !output.empty()) earlyOverlap = true;
            if (streamRequests == failStreamRequest || (failAfterBlocks && streamReads == failAfterBlocks)) return -2;
            memset(in, ++streamReads, inLen);
            streamBytes -= inLen;
            return 0;
        }
        assert(inLen == samplerReplySize && samplerReplySize);
        memcpy(in, samplerReply, inLen);
        if (bulkWait && inLen == 6 && in[3] == 0x7c)
        {
            samplerReply = "\xf0\x47\x00\x16\x48\x00\xf7";
            samplerReplySize = 7;
        }
        else
        {
            if (bulkWait) assert(input.empty()); // Look-ahead drained during the WAIT delay, before ACK.
            samplerReplySize = 0;
        }
        return 0;
    }
    assert(cdb[0] == 0x0c);
    if (cdb[5] == 0x80)
    {
        assert(outLen == 4096 || outLen == 2);
        ++bulkBlocks;
        bulkPayload.append(reinterpret_cast<const char *>(out), outLen);
        return failBulkBlock == bulkBlocks ? 2 : 0;
    }
    if (outLen == 21 || outLen == 127 || outLen == 392)
    {
        samplerReply = outLen == 392 ? "\xf0\x47\x00\x16\x48\x00\xf7" : "\xf0\x7e\x00\x7f\x00\xf7";
        samplerReplySize = outLen == 392 ? 7 : 6;
        if (outLen == 392 && bulkWait)
        {
            samplerReply = "\xf0\x7e\x00\x7c\x00\xf7";
            samplerReplySize = 6;
        }
    }
    else if (outLen == 18 && out[3] == 0x0c)
    {
        if (bulkReadMode)
        {
            ++streamRequests;
            streamBytes = 2u * (out[11] | (unsigned(out[12]) << 7));
            return 0;
        }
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

static std::string run(const std::string &lines, int id = 7, bool wideAvailable = true,
                       bool *switchToScp1 = nullptr, unsigned *preparedPcm = nullptr, uint32_t *pcmUs = nullptr)
{
    static char scratch[2 * akaiWideWindowBytes];
    assert(input.empty());
    input = lines;
    output.clear();
    for (unsigned i = 0; i < 400; ++i)
        akaiSerialPoll(id, true, false, false, false, false, false, true, false, false,
                       true, false, false, false, false, false, false, false, false, false,
                       wideAvailable ? scratch : nullptr, switchToScp1, false, preparedPcm, pcmUs);
    assert(input.empty());
    return output;
}

int main()
{
    bool scp1 = false;
    unsigned prepared = 0;
    uint32_t pcmUs = 12345;
    assert(run("SCP1PCMTIME\n", 7, true, &scp1, &prepared, &pcmUs) == "PCM_US 12345\n");
    assert(run("SCP1PCMTIME\n", 7, true, &scp1, &prepared, &pcmUs) == "ERR no-pcm-time\n");
    assert(run("SCP1WRITECAPS\n", 7, true, &scp1, &prepared) == "SCP1WRITE-1\n" && !scp1);
    const unsigned beforePrepare = scsiCommands;
    const std::string prepare = "SCP1WRITE 0501000044ac27130a0a0a0a0a0a0a0a0a0a\n";
    assert(run(prepare, 6, true, &scp1, &prepared) == "ERR scp1-write\n" && !scp1);
    assert(scsiCommands == beforePrepare && !prepared);
    assert(run(prepare, 7, true, &scp1, &prepared) == "OK SCP1WRITE-1\n" && scp1 && prepared == 2);
    assert(bulkBlocks == 0);
    connected = false;
    assert(run("", 7, true, &scp1, &prepared).empty() && !prepared && disables == 1);
    disables = 0;
    connected = true;
    scp1 = false;
    scsiCommands = 0;
    assert(run("SCP1BEGIN\n") == "ERR invalid-command\n");
    assert(run("SCP1BEGIN extra\n", 7, true, &scp1) == "ERR invalid-command\n" && !scp1);
    const unsigned beforeSwitch = scsiCommands;
    assert(run("SCP1BE", 7, true, &scp1).empty() && !scp1);
    assert(run("GIN\n", 7, true, &scp1) == "OK SCP1-1\n" && scp1);
    assert(scsiCommands == beforeSwitch);
    connected = false;
    assert(run("stale input", 7, true, &scp1).empty());
    connected = true;
    scp1 = false;
    assert(run("PING\n", 7, true, &scp1) == "AKAI-LIST-1\n" && !scp1);

    // The release version changes independently of the FWVER response schema.
    const std::string expectedVersion = std::string("OK {\"firmware_version\":\"" BLUE_FW_VERSION "\","
           "\"akai_firmware_version\":\"") + akaiFirmwareVersion +
           "\",\"akai_patch_id\":\"" AKAI_PATCH_ID "\","
           "\"akai_api_version\":1,\"bulk_timing\":false}\nAKAI-LIST-1\n";
    assert(run("FWVER\nPING\n", 6) == expectedVersion);
    assert(run("FWVER extra\n") == "ERR invalid-command\n");
    assert(scsiCommands == 0);
    assert(run("CANCELCAPS\nCANCEL\n") == "AKAI-TRANSFER-CANCEL-1\nOK IDLE\n");
    assert(run("CANCEL\n", 6) == "ERR initiator-id-must-be-7\n");
    assert(!disables && !cancels);
    assert(run("INQUIRY\n") == "OK c700000006014810340d07\n");
    modernInquiry = true;
    assert(run("INQUIRY\n") == "OK 0300010120000000414b414920454d49434433303030584c2053414d504c4552322e3030\n");
    const unsigned beforeInquiryReject = scsiCommands;
    assert(run("INQUIRY\n", 6) == "ERR initiator-id-must-be-7\n");
    assert(scsiCommands == beforeInquiryReject);
    modernInquiry = false;
    scsiCommands = requests = acks = cancels = disables = bulkBlocks = 0;

    const std::string header = "HDR f07e00010000101331010001000000000000007ff7\n"; // 128 frames at 44.1 kHz.
    const std::string data = "DAT f07e000200" + std::string(240, '0') + "7cf7\n";
    assert(run(header) == "ACK\n");
    assert(run(data) == "ACK\n");
    const unsigned beforeVersion = scsiCommands;
    assert(run("FWVER\n") == "ERR transfer-active\n");
    assert(run("INQUIRY\n") == "ERR transfer-active\n");
    assert(run("SCP1BEGIN\n", 7, true, &scp1) == "ERR transfer-active\n" && !scp1);
    assert(scsiCommands == beforeVersion);
    expectedCancelSequence = 1;
    assert(run("CANCEL\nCANCEL\n") == "OK CANCELLED\nOK IDLE\n");
    expectedCancelSequence = 0;
    assert(cancels == 1 && disables == 1);
    assert(run(data) == "ERR sds-header -6\n");
    assert(run("BHDR 0001080044ac" + std::string(8192, '0') + "\nINQUIRY\nCANCEL\n")
           == "ACK\nERR transfer-active\nOK CANCELLED\n"); // 2049 frames; INQUIRY rejected before queued cancel.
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
    assert(run("BULKQCAPS\n") == "AKAI-BULK-QUEUE-1\n");
    const std::string encodedName = "0b0b0b0b0b0b0b0b0b0b0b0b";
    const std::string queued = "BQHD 0001080044ac" + encodedName + std::string(8192, '0') + "\n";
    bulkWait = true;
    delayedInput = "BQNX 000010000000\n";
    assert(run(queued) == "DONE; received=4098 scsi_done=4098\n");
    bulkWait = false;
    assert(run(queued + "BQNX 000020000000\n") == "ERR bulk-queue-lookahead; disable 0; received=4096 scsi_done=4096\n");
    failBulkBlock = bulkBlocks + 2;
    assert(run(queued + "BQNX 000010000000\n") == "ERR bulk-pcm 2; disable 0; received=4098 scsi_done=4096\n");
    const std::string large = "BQHD 0001100044ac" + encodedName + std::string(8192, '0') + "\n";
    assert(run(large + "BQNX 00001000" + std::string(8192, '0') + "\n") == "ACK; received=8192 scsi_done=8192\n");
    assert(run("BQDT 000020000000\n") == "DONE; received=8194 scsi_done=8194\n");
    assert(run("BULKBCAPS\n") == "AKAI-BULK-BINARY-1\n");
    const std::string raw = std::string(4094, char(0xff)) + std::string("\0\n", 2);
    bulkPayload.clear();
    assert(run("BBHD 0001100044ac" + encodedName + "\n" + raw + raw) == "ACK; received=8192 scsi_done=8192\n");
    assert(run("BBDT 00002000\n\n\xff") == "DONE; received=8194 scsi_done=8194\n");
    assert(bulkPayload == raw + raw + "\n\xff");
    assert(run("BPSRCAPS\n") == "AKAI-BULK-STREAM-1\n");
    std::string firstWindow = "OK\n";
    for (unsigned i = 1; i <= 4; ++i) firstWindow += std::string(2048, char(i));
    assert(run("BPSR 00000000001001\n") == firstWindow + "OK\n\x05\x05" "DONE\n");
    assert(streamOverlap && streamRequests == 2 && streamReads == 5);
    streamRequests = streamReads = 0;
    failStreamRequest = 2;
    assert(run("BPSR 00000000001001\n") == firstWindow + "ERR bulk-read-data -2; bytes 2/2; disable 0\n");
    assert(run("BPSR4CAPS\n") == "AKAI-BULK-STREAM-4K-1\n");
    assert(run("BPSR4CAPS\nBPSR4 00000000001001\n", 6) == "ERR bulk-read-disabled\nERR bulk-read-disabled\n");
    assert(run("BPSR4 0000000000100g\n") == "ERR invalid-command\n");
    const std::string first4kWindow = "OK\n" + std::string(4096, '\x01') + std::string(4096, '\x02');
    streamRequests = streamReads = failStreamRequest = 0;
    streamOverlap = false;
    assert(run("BPSR4 00000000001001\n") == first4kWindow + "OK\n\x03\x03" "DONE\n");
    assert(streamOverlap && streamRequests == 2 && streamReads == 3);
    streamRequests = streamReads = 0;
    failStreamRequest = 2;
    assert(run("BPSR4 00000000001001\n") == first4kWindow + "ERR bulk-read-data -2; bytes 2/2; disable 0\n");
    assert(streamRequests == 2 && streamReads == 2);
    assert(run("BPSRWCAPS\n") == "AKAI-BULK-STREAM-WIDE-1\n");
    assert(run("BPSRWCAPS\n", 6) == "ERR bulk-read-disabled\n");
    assert(run("BPSRWCAPS\nBPSRW 00000000002001\n", 7, false) ==
           "ERR wide-stream-unavailable\nERR wide-stream-unavailable\n");
    std::string wideWindow = "OK\n";
    for (unsigned i = 1; i <= 4; ++i) wideWindow += std::string(4096, char(i));
    streamRequests = streamReads = failStreamRequest = 0;
    assert(run("BPSRW 00000000002001\n") == wideWindow + "OK\n\x05\x05" "DONE\n");
    assert(streamRequests == 2 && streamReads == 5);
    streamRequests = streamReads = 0;
    assert(run("BPSRTCAPS\n") == "AKAI-BULK-STREAM-TIMED-1\n");
    assert(run("BPSRT 00000000002001\n") == wideWindow + "OK\n\x05\x05" "DONE PCM_US 0\n");
    assert(streamRequests == 2 && streamReads == 5);
    streamRequests = streamReads = 0;
    failStreamRequest = 1;
    assert(run("BPSRW 00000000002001\n") == "ERR bulk-read-data -2; bytes 16384/16384; disable 0\n");
    assert(streamRequests == 1 && streamReads == 0);
    assert(run("BPSRECAPS\n") == "AKAI-BULK-STREAM-EARLY-1\n");
    assert(run("BPSRECAPS\n", 7, false) == "ERR wide-stream-unavailable\n");
    std::string earlyReply;
    for (unsigned i = 1; i <= 4; ++i) earlyReply += "OK\n" + std::string(4096, char(i));
    streamRequests = streamReads = failStreamRequest = 0;
    assert(run("BPSRE 00000000002001\n") == earlyReply + "OK\n\x05\x05" "DONE\n");
    assert(earlyOverlap && streamRequests == 2 && streamReads == 5);
    // The small CDC mock forces queue backpressure across multiple wide windows.
    std::string fullEarlyReply;
    for (unsigned i = 1; i <= 16; ++i) fullEarlyReply += "OK\n" + std::string(4096, char(i));
    streamRequests = streamReads = 0;
    assert(run("BPSRE 00000000008000\n") == fullEarlyReply + "DONE\n");
    assert(streamRequests == 4 && streamReads == 16);
    streamRequests = streamReads = 0;
    failAfterBlocks = 1;
    assert(run("BPSRE 00000000002001\n") == earlyReply.substr(0, 4099) +
           "ERR bulk-read-data -2; bytes 16384/16384; disable 0\n");
    assert(streamRequests == 1 && streamReads == 1);
    // The bridge checks the operation but does not impose a sampler window size.
    assert(run("CDB 090001010000\nCDB 0c0000001200f047000d48000000000000014000000100f7\n"
               "CDB 0c0000001200f047000c48000000000000014000000100f7\nCDB 090000000000\n") ==
           "OK\nERR cdb-request\nOK\nOK\n");
    assert(streamRequests == 2);
    streamRequests = streamReads = failAfterBlocks = 0;
    disableStatus = 2;
    assert(run("BPSRE 00000000000001\n") == "OK\n\x01\x01" "ERR bulk-read-disable 2; bytes 2/2; disable 2\n");
    disableStatus = 0;
    assert(run("CDBCAPS\n") == "AKAI-READ-CDB-1\n");
    assert(run("CDBCAPS\n", 6) == "ERR cdb-disabled\n");
    const unsigned beforeCdb = scsiCommands;
    assert(run("CDB 0d0000000080\n") == "ERR cdb-session\n");
    assert(scsiCommands == beforeCdb);
    assert(run("CDB 090001010000\nPING\nCDB 0e0000100280\nCDB 2a0000000000\n") ==
           "OK\nERR transfer-active\nERR cdb-length\nERR cdb-not-allowed\n");
    assert(scsiCommands == beforeCdb + 1);
    streamRequests = streamReads = failStreamRequest = 0;
    const std::string cdbReply = "OK\nOK\n" + std::string("\0\0\x02", 3) + "OK\n\x01\x01" "OK\n";
    assert(run("CDB 0c0000001200f047000c48000000000000010000000100f7\nCDB 0d0000000080\n"
               "CDB 0e0000000280\nCDB 090000000000\n") == cdbReply);
    assert(streamRequests == 1 && streamReads == 1);
    assert(run("PING\n") == "AKAI-LIST-1\n");
    assert(run("BBHD 0001080044ac" + encodedName + "\n" + raw + "\n") ==
           "ERR bulk-queue-lookahead; disable 0; received=4096 scsi_done=4096\n");
    assert(run("PING\n").empty()); // A truncated binary window requires reconnect.
    puts("Akai CDC transfer cancellation cases passed");
}