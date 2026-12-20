#include <algorithm>
#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <deque>
#include <string>
#include <vector>


enum { BUS_FREE = -1, BUS_BUSY = -2, COMMAND = 2, DATA_IN = 4, DATA_OUT = 0, STATUS = 6, MESSAGE_IN = 7 };
static int g_scsiHostPhyReset, phase = BUS_FREE;
static unsigned now, selections, resets, receivedData, txLimit = 2, writeBytes = 3;
static unsigned rxLimit = 5, extraUs, outSetupUs;
#if defined(SCP1_PIO_OUT_CHAIN) || defined(SCP1_PIO_OUT_4K)
static constexpr unsigned pioChunk = 4096;
#else
static constexpr unsigned pioChunk = 1024;
#endif
static bool connected = true, stopAfterSelection;
static bool dmaActive, dmaDone;
static bool dmaDiscard;
#ifdef SCP1_PCM_STREAM_IN
static bool sawUsbDuringDma, failPcmDecode, pcmStreamFixture;
#endif
#ifdef SCP1_DISCARD_RAW_SLOTS
static std::vector<uint32_t *> rawFrames;
static uint32_t *rawActiveFrame;
#if defined(SCP1_DISCARD_RAW_VERIFY) || defined(SCP1_DISCARD_RAW_PCM)
static unsigned rawChecks;
static bool rejectRaw;
#endif
#ifdef SCP1_DISCARD_RAW_VERIFY
static bool scsiHostPhyVerifyDataIn(const uint32_t *frame, unsigned count)
{
    assert(!dmaActive && frame == rawActiveFrame && count == 2048 && frame[count - 1] == 0x100);
    ++rawChecks;
    extraUs += 5;
    return !rejectRaw;
}
#endif
#ifdef SCP1_DISCARD_RAW_PCM
static std::vector<uint8_t *> pcmFrames;
static uint8_t pcmPattern(unsigned pos) { return uint8_t(pos ^ (pos >> 8)); }
static bool scsiHostPhyDecodeDataIn(const uint32_t *frame, unsigned count, uint8_t *dst)
{
    assert(!dmaActive && frame == rawActiveFrame && count && count <= 2048);
    pcmFrames.push_back(dst);
    ++rawChecks;
    extraUs += 7;
    for (unsigned i = 0; i < count; ++i)
    {
        const uint32_t raw = ~frame[i] & 0x1ff;
        if (__builtin_parity(raw) != 1) return false;
        dst[i] = uint8_t(raw);
    }
    return true;
}
#endif
#endif
static unsigned dmaStarts, dmaCancels, dmaReadSize, dmaReadTotal = 64;
static const uint8_t *outDma;
static unsigned outDmaSize, outDmaAt, outDmaCancels;
static uint8_t commandOpcode;
static std::deque<uint8_t> rx;
static std::vector<uint8_t> tx, scsiOut;
static std::vector<std::string> summaries;

#ifdef SCP1_USB_IN_SLOTS_DIRECT
// Hold the user's pointer until the endpoint completes. A queued CDC prefix,
// its hardware transfer and the body transfer's automatic ZLP are distinct.
static bool usbInMock, usbInFlushBlocked, usbInBusy, usbInZlp, usbInReject;
static uint8_t *usbInBuffer;
static const uint8_t *usbInLease;
static unsigned usbInLeaseBytes;
static unsigned usbInExpectedOffset;
static std::vector<uint8_t> usbInFifo;

static bool scp1UsbInBusy() { return usbInBusy; }
static bool usbInLast;
static bool scp1SubmitUsbIn(uint8_t *p, uint16_t n, bool last)
{
    assert(usbInMock && n == 2048);
    if (usbInBusy || !usbInFifo.empty() || usbInReject) return false;
    assert(tx.size() == 16 + usbInExpectedOffset);
    usbInBuffer = p;
    usbInBusy = true;
    usbInLast = last;
    return true;
}

static void completeUsbInBody(bool discard = false)
{
    assert(usbInBusy && usbInBuffer && !usbInZlp);
    for (unsigned i = 0; i < 2048; ++i)
    {
        const unsigned pos = usbInExpectedOffset + i;
        assert(usbInBuffer[i] == uint8_t(pos ^ (pos >> 8)));
    }
    if (!discard) tx.insert(tx.end(), usbInBuffer, usbInBuffer + 2048);
    usbInExpectedOffset += 2048;
    usbInBuffer = nullptr;
#ifdef SCP1_USB_IN_SLOTS_NO_ZLP
    // Only the final slot keeps TinyUSB's automatic ZLP.
    usbInZlp = usbInLast;
    usbInBusy = usbInLast;
#else
    usbInZlp = true; // TinyUSB keeps the endpoint busy for the ZLP.
#endif
}
#endif

static uint32_t platform_millis() { return now; }
static uint32_t time_us_32() { return now * 1000 + extraUs; }
#ifdef SCP1_USB_RX_TIMING
#define BLUESCSI_CDC_OUT_BYTES 64
#define CFG_TUD_CDC_RX_BUFSIZE 256
#include "BlueSCSI_scsi_usb_rx_timing.h"
static Scp1UsbOutHistory usbHistory;
static bool scp1UsbOutAt(uint32_t pos, Scp1UsbOutSample &sample) { return usbHistory.lookup(pos, sample); }
static void scp1ResetUsbOut() { usbHistory.reset(); }
#endif
static void appendTiming(const char *line)
{
    assert(!connected && !dmaActive);
#ifdef SCP1_USB_IN_SLOTS_DIRECT
    if (usbInLease)
    {
        const auto begin = reinterpret_cast<uintptr_t>(line);
        const auto end = begin + strlen(line) + 1;
        const auto leaseBegin = reinterpret_cast<uintptr_t>(usbInLease);
        assert(end <= leaseBegin || begin >= leaseBegin + usbInLeaseBytes);
    }
#endif
    summaries.emplace_back(line);
}
static bool tud_cdc_connected() { return connected; }
#ifdef SCP1_USB_RX_SKIP_EMPTY_READ
static unsigned tud_cdc_available() { return rx.size(); }
#endif
static unsigned tud_cdc_read(uint8_t *p, unsigned n)
{
#ifdef SCP1_USB_RX_SKIP_EMPTY_READ
    assert(!rx.empty()); // Idle polls must not call the read/rearm path.
#endif
    const unsigned count = std::min({n, unsigned(rx.size()), rxLimit});
#ifdef SCP1_USB_RX_TIMING
    for (unsigned i = 0; i < count; i += 64)
    {
        usbHistory.arm(time_us_32() - 100);
        usbHistory.record(std::min(64u, count - i), time_us_32() - 100);
    }
#endif
    for (unsigned i = 0; i < count; ++i) { p[i] = rx.front(); rx.pop_front(); }
    return count;
}
static unsigned tud_cdc_write(const uint8_t *p, unsigned n)
{
    n = std::min(n, txLimit);
#ifdef SCP1_USB_IN_SLOTS_DIRECT
    if (usbInMock)
    {
        assert(!usbInBuffer && !usbInZlp);
        usbInFifo.insert(usbInFifo.end(), p, p + n);
        return n;
    }
#endif
#ifdef SCP1_PCM_STREAM_IN
    sawUsbDuringDma |= n && dmaActive;
#endif
    tx.insert(tx.end(), p, p + n);
    return n;
}
static void tud_cdc_write_flush()
{
#ifdef SCP1_USB_IN_SLOTS_DIRECT
    if (usbInMock && !usbInFlushBlocked && !usbInBusy && !usbInFifo.empty())
    {
        tx.insert(tx.end(), usbInFifo.begin(), usbInFifo.end());
        usbInFifo.clear();
        usbInBusy = true;
    }
#endif
}
static void tud_cdc_write_clear()
{
#ifdef SCP1_USB_IN_SLOTS_DIRECT
    usbInFifo.clear();
#endif
}
static void tud_cdc_read_flush() { rx.clear(); }
static void scsiHostPhyReset() { assert(!dmaActive && !outDma); ++resets; phase = BUS_FREE; }
static void scsiHostPhyRelease() { assert(phase == BUS_FREE); }
static int scsiHostPhyGetPhase() { return phase; }
static bool scsiHostPhySelect(unsigned target, unsigned initiator)
{
    assert(target == 6 && initiator == 7 && phase == BUS_FREE);
    ++selections;
    phase = stopAfterSelection ? BUS_BUSY : COMMAND;
    return true;
}
static int scsiHostPhyBurst(int ph, uint8_t *p, unsigned n)
{
    assert(ph == phase && n);
    if (ph == COMMAND)
    {
        assert(n == 6);
        commandOpcode = *p;
        receivedData = 0;
        phase = commandOpcode == 0x0e ? DATA_IN : commandOpcode == 0x0c ? DATA_OUT : STATUS;
        return n;
    }
    if (ph == DATA_IN)
    {
        *p = 10 + receivedData++;
        if (receivedData == 3) phase = STATUS;
    }
    if (ph == DATA_OUT)
    {
        scsiOut.push_back(*p);
        if (++receivedData == writeBytes) phase = STATUS;
    }
    if (ph == STATUS) { *p = commandOpcode == 0xff ? 2 : 0; phase = MESSAGE_IN; }
    if (ph == MESSAGE_IN) { *p = 0; phase = BUS_FREE; }
    return 1;
}

static bool scsiHostPhyStartDataIn(uint32_t *scratch, unsigned n, bool discard = false)
{
    assert(phase == DATA_IN && !dmaActive && !(uintptr_t(scratch) & 3));
    dmaReadSize = n;
    dmaDiscard = discard;
#ifdef SCP1_DISCARD_RAW_SLOTS
    rawActiveFrame = scratch;
    if (!discard) rawFrames.push_back(scratch);
#endif
    ++dmaStarts;
    dmaActive = true;
    return true;
}
static bool scsiHostPhyDataInDone() { assert(dmaActive); return dmaDone; }
static int scsiHostPhyFinishDataIn(uint32_t *, uint8_t *dst)
{
    assert(dmaActive);
    dmaActive = false;
    unsigned count = dmaReadSize;
    if (!dst && !dmaDiscard)
    {
#if defined(SCP1_DISCARD_RAW_PCM)
        if (dmaDone && dmaReadSize == 2048)
        {
            count = std::min(count, dmaReadTotal - receivedData);
            for (unsigned i = 0; i < count; ++i)
            {
                const unsigned data = pcmPattern(receivedData + i);
                rawActiveFrame[i] = ~(data | (unsigned(!__builtin_parity(data)) << 8));
            }
            if (rejectRaw && count) rawActiveFrame[count - 1] ^= 0x100;
        }
        else
#elif defined(SCP1_DISCARD_RAW_SLOTS)
        if (!rawFrames.empty() && dmaDone && dmaReadSize == 2048)
            std::fill_n(rawActiveFrame, dmaReadSize, 0x100u);
        else
#endif
        { ++dmaCancels; return 0; }
    }
    assert(dmaDone);
#ifdef SCP1_PCM_STREAM_IN
    if (dst && failPcmDecode && receivedData == 2048) return -1;
#endif
    if (dst) for (unsigned i = 0; i < dmaReadSize; ++i)
    {
        const unsigned pos = receivedData + i;
#ifdef SCP1_PCM_STREAM_IN
        dst[i] = pcmStreamFixture ? pos ^ (pos >> 8) : pos;
#else
        dst[i] = pos;
#endif
    }
    receivedData += count;
    assert(receivedData <= dmaReadTotal);
#ifdef SCP1_PCM_STREAM_IN
    if (dst && pcmStreamFixture) extraUs += 3;
#endif
    if (receivedData == dmaReadTotal) phase = STATUS;
    return count;
}

static bool scsiHostPhyDataOutSupported() { return true; }
[[maybe_unused]] static bool scsiHostPhyStartDataOut(uint16_t *scratch, const uint8_t *p, unsigned count)
{
    assert(phase == DATA_OUT && !outDma && count == pioChunk && !(uintptr_t(scratch) & 1));
    outDma = p;
    outDmaSize = count;
    outDmaAt = now;
    extraUs += outSetupUs;
    return true;
}
#ifdef SCP1_PIO_OUT_CHAIN
#ifdef SCP1_PIO_OUT_HW_PARITY
static const uint8_t *chainData[16];
#else
static const uint16_t *chainData[16];
#endif
static unsigned chainTotal, chainStarts, chainStalls, chainRead, chainCopied;
static unsigned chainSizes[16];
static bool chainDone, chainWaiting;
static uint32_t chainWaitAt;
static unsigned chainPublishUs;

static void scsiHostPhyQueueDataOutChain(uint16_t *words, const uint8_t *bytes, unsigned offset, unsigned count)
{
    const unsigned block = offset / pioChunk;
    assert(offset % pioChunk == 0 && block < 16 && !chainData[block]);
#ifdef SCP1_PIO_OUT_HW_PARITY
    assert(!words);
    for (unsigned i = chainRead; i < block; ++i) assert(chainData[i] != bytes);
    chainData[block] = bytes;
#else
    for (unsigned i = chainRead; i < block; ++i) assert(chainData[i] != words);
    for (unsigned i = 0; i < count; ++i) words[i] = bytes[i];
    chainSizes[block] = count;
    chainData[block] = words;
#endif
    chainSizes[block] = count;
    if (block) extraUs += chainPublishUs;
}

static bool scsiHostPhyStartDataOutChain(uint16_t *words, const uint8_t *bytes, unsigned total)
{
    assert(!outDma && phase == DATA_OUT);
    ++chainStarts;
    outDma = bytes;
    outDmaAt = now;
    chainTotal = total;
    chainRead = chainCopied = 0;
    chainDone = chainWaiting = false;
    std::fill(std::begin(chainData), std::end(chainData), nullptr);
    scsiHostPhyQueueDataOutChain(words, bytes, 0, std::min(total, pioChunk));
    return true;
}

static bool scsiHostPhyServiceDataOutChain(unsigned &recycled, unsigned &restarts,
                                          uint32_t *stoppedAt, uint32_t *resumedAt)
{
    assert(outDma);
    recycled = chainRead;
    if (chainWaiting && chainData[chainRead])
    {
        chainWaiting = false;
        ++restarts;
        if (stoppedAt)
        {
            *stoppedAt = chainWaitAt;
            *resumedAt = time_us_32();
        }
    }
    return true;
}

static bool scsiHostPhyDataOutDone()
{
    assert(outDma);
    if (chainDone || now - outDmaAt < 20) return chainDone;
    if (chainCopied < chainTotal && chainCopied < writeBytes)
    {
        if (!chainData[chainRead])
        {
            if (!chainWaiting)
            {
                ++chainStalls;
                chainWaitAt = time_us_32();
            }
            chainWaiting = true;
            return false;
        }
        const unsigned n = std::min(chainSizes[chainRead], writeBytes - chainCopied);
        for (unsigned i = 0; i < n; ++i) scsiOut.push_back(chainData[chainRead][i]);
        chainCopied += n;
        ++chainRead;
        outDmaAt = now;
    }
    else chainDone = true; // DMA completion is not SCSI completion.
    return chainDone;
}
#else
static bool scsiHostPhyDataOutDone() { assert(outDma); return now - outDmaAt >= 20; }
#endif
static bool scsiHostPhyDataOutTxStalled()
{
    assert(scsiHostPhyDataOutDone());
    return receivedData == 0 || receivedData == pioChunk;
}
static unsigned scsiHostPhyFinishDataOut(bool cancel)
{
    assert(outDma);
#ifdef SCP1_PIO_OUT_CHAIN
    if (cancel) ++outDmaCancels;
    else assert(chainDone);
    outDma = nullptr;
    if (!cancel) phase = STATUS;
    return cancel ? 0 : chainCopied;
#else
    const unsigned n = cancel ? 0 : std::min(outDmaSize, writeBytes - receivedData);
    if (cancel) ++outDmaCancels;
    scsiOut.insert(scsiOut.end(), outDma, outDma + n);
    outDma = nullptr;
    receivedData += n;
    if (receivedData == writeBytes) phase = STATUS;
    return n;
#endif
}

#ifdef SCP1_USB_RX_RING_DMA
enum { DMA_SIZE_32, DREQ_FORCE };
struct DmaConfig {};
static bool ringClaimed, ringPending, ringHold;
static unsigned ringStarts, ringCancels;
static uint8_t *ringDest;
static const uint8_t *ringSrc;
static int dma_claim_unused_channel(bool required) { assert(!required && !ringClaimed); ringClaimed = true; return 1; }
static DmaConfig dma_channel_get_default_config(unsigned ch) { assert(ch == 1 && ringClaimed); return {}; }
static void channel_config_set_transfer_data_size(DmaConfig *, int size) { assert(size == DMA_SIZE_32); }
static void channel_config_set_read_increment(DmaConfig *, bool inc) { assert(inc); }
static void channel_config_set_write_increment(DmaConfig *, bool inc) { assert(inc); }
static void channel_config_set_dreq(DmaConfig *, int dreq) { assert(dreq == DREQ_FORCE); }
static void dma_channel_configure(unsigned ch, const DmaConfig *, uint8_t *dst, const uint8_t *src,
                                  unsigned words, bool start)
{
    assert(ch == 1 && ringClaimed && !ringPending && words == 1024 && start);
    assert(!((uintptr_t(dst) | uintptr_t(src)) & 3));
    ringDest = dst;
    ringSrc = src;
    ringPending = true;
    ++ringStarts;
}
static bool dma_channel_is_busy(unsigned ch)
{
    assert(ch == 1 && ringPending);
    if (ringHold) return true;
    memcpy(ringDest, ringSrc, 4096);
    ringPending = false;
    return false;
}
static void dma_channel_cleanup(unsigned ch) { assert(ch == 1 && ringClaimed); ringCancels += ringPending; ringPending = false; }
static void dma_channel_unclaim(unsigned ch) { assert(ch == 1 && ringClaimed && !ringPending); ringClaimed = false; }
static void dma_channel_wait_for_finish_blocking(unsigned ch) { assert(ch == 1 && ringClaimed && !ringPending); }
#endif
#ifdef SCP1_USB_RX_RING_PIO
static unsigned pioLoopClaims, pioLoopReleases;
class Scp1UsbRingPio
{
    bool claimed = false;
public:
    bool claim() { assert(!claimed); claimed = true; ++pioLoopClaims; return true; }
    void start(unsigned ch, uint8_t *dest, const uint8_t *source, unsigned words)
    {
        assert(claimed);
        dma_channel_configure(ch, nullptr, dest, source, words, true);
    }
    bool done(unsigned ch, bool &txStall, bool &rxStall)
    {
        assert(claimed);
        if (dma_channel_is_busy(ch)) return false;
        txStall = ringStarts % 2 == 0;
        rxStall = false;
        return true;
    }
    void release() { if (claimed) { claimed = false; ++pioLoopReleases; } }
};
#endif
#include "BlueSCSI_scsi_bridge.h"

static void request(uint8_t tag, uint8_t opcode, unsigned in = 0, unsigned out = 0, bool dependent = false,
                    bool bulk = false, unsigned flags = 0)
{
    const uint8_t header[] = {'S','C','P','1',tag,0,0,0,6,6,uint8_t(in),uint8_t(in >> 8),
                              uint8_t(out),uint8_t(out >> 8),uint8_t(flags | unsigned(dependent)),0,
                              opcode,0,0,uint8_t(in >> 8),uint8_t(in),uint8_t(bulk ? 0x80 : 0)};
    rx.insert(rx.end(), header, header + sizeof(header));
    for (unsigned i = 0; i < out; ++i) rx.push_back(1 + i);
}

static void testBulkInTiming()
{
    alignas(4) uint8_t storage[ScsiBridge::bufferSize];
    ScsiBridge bridge(storage, false, appendTiming);
    const auto poll = [&](unsigned n) { for (unsigned i = 0; i < n; ++i) { ++now; bridge.poll(7); } };
    txLimit = 512;
    request(1, 0x0e, 3); // Metadata must not contribute.
    request(2, 0x0e, 3, 0, false, true);
    request(3, 0x0e, 3, 0, true, true);
    poll(50);
    request(4, 0x0e, 3, 0, false, true);
    request(5, 0x0d, 0, 0, false, true); // A control command breaks the sequence.
    request(6, 0x0e, 3, 0, false, true);
    poll(50);
    assert(summaries.empty());
    connected = false;
    poll(1);
    assert(summaries.size() == 2);
    unsigned long inner = 0, boundary = 0;
    assert(sscanf(summaries.back().c_str(),
                  "SCP1 BULK IN commands=4 bytes=12 inner_gaps=1 inner_us=%lu boundary_gaps=1 boundary_us=%lu",
                  &inner, &boundary) == 2);
    assert(inner > 0 && boundary > inner);
    connected = true;
    request(7, 0x0e, 3, 0, false, true);
    poll(50);
    connected = false;
    poll(1);
    assert(summaries.size() == 4);
    assert(summaries.back() == "SCP1 BULK IN commands=1 bytes=3 inner_gaps=0 inner_us=0 boundary_gaps=0 boundary_us=0\n");
    summaries.clear();
    tx.clear();
    now = selections = 0;
    txLimit = 2;
    connected = true;
}

static void testLastTimingSnapshot()
{
    scp1LastTiming = {};
    assert(!scp1LastTiming.valid);
    alignas(4) uint8_t storage[ScsiBridge::bufferSize];
    ScsiBridge timed(storage, false, appendTiming);
    const auto poll = [&](unsigned n) { for (unsigned i = 0; i < n; ++i) { ++now; timed.poll(7); } };
    const unsigned previousRxLimit = rxLimit;
    rxLimit = 4096;
    txLimit = 512;
    request(1, 0x0e, 3);
    request(2, 0x0e, 3, 0, false, true);
    request(3, 0x0e, 3, 0, true, true);
    request(4, 0x0e, 3, 0, false, true);
    poll(60);
    assert(!scp1LastTiming.valid);
    connected = false;
    ++now;
    timed.poll(7);
    assert(scp1LastTiming.valid && scp1LastTiming.commands == 4 && scp1LastTiming.failed == 0);
    assert(scp1LastTiming.interrupted == 0 && scp1LastTiming.inBytes == 12 && scp1LastTiming.outBytes == 0);
    assert(scp1LastTiming.bulkCommands == 3 && scp1LastTiming.bulkBytes == 9);
    assert(scp1LastTiming.innerGaps == 1 && scp1LastTiming.boundaryGaps == 1);
    assert(scp1LastTiming.innerUs > 0 && scp1LastTiming.boundaryUs > 0);

    char line[512], again[512];
    const int length = scp1FormatLastTiming(line, sizeof(line));
    assert(length > 0 && unsigned(length) == strlen(line));
    assert(strstr(line, "SCP1LASTTIMING commands=4 failed=0 interrupted=0 in_bytes=12 out_bytes=0 ") == line);
    for (const char *field : {"chunks=", "boundaries=", "dma_us=", "decode_us=", "rearm_us=",
                              "frame_wait_us=", "frame_wait_count=", "immediate_rearms=",
                              "bulk_commands=3 ", "bulk_bytes=9 ", "inner_gaps=1 ", "inner_us=",
                              "boundary_gaps=1 ", "boundary_us="})
        assert(strstr(line, field));
    assert(scp1FormatLastTiming(again, sizeof(again)) == length && strcmp(line, again) == 0);
    assert(scp1LastTiming.valid && scp1LastTiming.commands == 4);

    // An empty connection and a timing-disabled session must not replace the snapshot.
    connected = true;
    ++now;
    timed.poll(7);
    connected = false;
    ++now;
    timed.poll(7);
    assert(scp1LastTiming.valid && scp1LastTiming.commands == 4 && scp1LastTiming.bulkBytes == 9);
    connected = true;
    ScsiBridge untimed(storage, false);
    tx.clear();
    rx.clear();
    request(5, 0x0e, 3);
    for (unsigned i = 0; i < 40; ++i) { ++now; untimed.poll(7); }
    connected = false;
    ++now;
    untimed.poll(7);
    assert(scp1LastTiming.valid && scp1LastTiming.commands == 4 && scp1LastTiming.bulkBytes == 9);

    // A real interrupted session replaces it with failure and interruption flags.
    connected = true;
    tx.clear();
    rx.clear();
    stopAfterSelection = true;
    request(6, 0);
    for (unsigned i = 0; i < 2; ++i) { ++now; timed.poll(7); }
    connected = false;
    ++now;
    timed.poll(7);
    stopAfterSelection = false;
    assert(scp1LastTiming.valid && scp1LastTiming.commands == 1 && scp1LastTiming.failed == 1);
    assert(scp1LastTiming.interrupted == 1 && scp1LastTiming.inBytes == 0);
    connected = true;
    tx.clear();
    rx.clear();
    summaries.clear();
    now = selections = resets = 0;
    rxLimit = previousRxLimit;
    txLimit = 2;
}

int main()
{
    testBulkInTiming();
    testLastTimingSnapshot();
    for (const unsigned scenario : {0u, 1u, 2u, 3u, 4u})
    {
        alignas(4) uint8_t storage[ScsiBridge::bufferSize];
        ScsiBridge bridge(storage, false);
        static unsigned exits;
        static int exitStatus;
        exits = 0;
        exitStatus = scenario == 1 ? -2 : 0;
        const unsigned beforeSelect = selections, beforeReset = resets;
        writeBytes = 4;
        bridge.beginPreparedWrite(scenario == 2 ? 2 : 4, []() { ++exits; return exitStatus; });
        if (scenario <= 2)
        {
            request(1, 0x0c, 0, writeBytes, false, true);
            rx[19] = 0;
            rx[20] = writeBytes;
            for (unsigned i = 0; i < 128; ++i) bridge.poll(7, true);
            assert(tx.size() == 16 && tx[8] == (scenario == 0 ? 0 : scenario == 1 ? 3 : 2));
        }
        else if (scenario == 3)
        {
            now += 10000;
            bridge.poll(7, true);
        }
        const bool done = bridge.takePreparedWriteDone();
        assert(done == (scenario == 0) && !bridge.takePreparedWriteDone());
        bridge.poll(7, true, true);
        assert(exits == (scenario <= 1 ? 1 : 0) && selections == beforeSelect + (scenario <= 1 ? 1 : 0));
        assert(resets == beforeReset + (scenario == 0 ? 0 : 1));
        tx.clear();
        scsiOut.clear();
    }
    now = selections = resets = 0;
    writeBytes = 3;
    {
        alignas(4) uint8_t storage[ScsiBridge::bufferSize];
        ScsiBridge bridge(storage, false);
        const auto poll = [&] { for (unsigned i = 0; i < 128; ++i) bridge.poll(7, true); };
        const unsigned before = resets;
        request(1, 9);
        rx[18] = 1; // Enter AKAI mode.
        poll();
        assert(tx.size() == 16 && tx[8] == 0 && tx[9] == 0);
        bridge.poll(7, true, true); // Lost DTR even if it is already high again.
        assert(resets == before + 1);
        tx.clear();
        request(2, 9);
        rx[18] = 1;
        request(3, 9); // Successful AKAI mode exit.
        poll();
        assert(tx.size() == 32 && tx[24] == 0 && tx[25] == 0);
        bridge.poll(7, true, true);
        assert(resets == before + 1);
        tx.clear();
        resets = selections = 0;
    }
#ifdef SCP1_PCM_STREAM_IN
    {
        alignas(4) uint8_t storage[ScsiBridge::bufferSize];
        ScsiBridge bridge(storage);
        pcmStreamFixture = true;
        const auto poll = [&](unsigned n) { while (n--) { ++now; bridge.poll(7); } };
        const auto header = [&](const char *magic, unsigned tag, unsigned code, unsigned flags,
                                unsigned size, unsigned offset) {
            const uint8_t bytes[] = {uint8_t(magic[0]), uint8_t(magic[1]), uint8_t(magic[2]), uint8_t(magic[3]),
                uint8_t(tag),0,0,0,uint8_t(code),0,0,uint8_t(flags),uint8_t(size),uint8_t(size >> 8),
                uint8_t(offset),uint8_t(offset >> 8)};
            assert(tx.size() >= 16 && !memcmp(tx.data(), bytes, 9) && !memcmp(tx.data() + 11, bytes + 11, 5));
            tx.erase(tx.begin(), tx.begin() + 16);
        };
        const auto chunk = [&](unsigned tag, unsigned offset) {
            header("SPD1", tag, 0, 0, 2048, offset);
            assert(tx.size() >= 2048);
            for (unsigned i = 0; i < 2048; ++i) assert(tx[i] == uint8_t((offset + i) ^ ((offset + i) >> 8)));
            tx.erase(tx.begin(), tx.begin() + 2048);
        };
        txLimit = 0;
        dmaDone = true;
        dmaReadTotal = 8192;
        request(1, 0x0e, 8192, 0, false, true, 64);
        request(2, 0x0e, 8192, 0, true, true, 64);
        poll(25);
        assert(dmaStarts == 3 && dmaActive && tx.empty());
        txLimit = 31;
        poll(1500);
        assert(sawUsbDuringDma && dmaStarts == 8 && selections == 2);
        for (unsigned tag : {1u, 2u})
        {
            for (unsigned offset = 0; offset < 8192; offset += 2048) chunk(tag, offset);
            assert(tx[9] == 0 && tx[10] == 0);
            header("SPR1", tag, 0, 64, 8192, 0);
        }
        assert(tx.empty());

        // Both READs can complete while USB is blocked, but the first
        // terminal reply must precede the second READ's provisional PCM.
        txLimit = 0;
        dmaReadTotal = 2048;
        request(5, 0x0e, 2048, 0, false, true, 64);
        request(6, 0x0e, 2048, 0, true, true, 64);
        poll(60);
        assert(selections == 4 && dmaStarts == 10 && !dmaActive && phase == BUS_FREE && tx.empty());
        txLimit = 1;
        poll(4200);
        for (unsigned tag : {5u, 6u})
        {
            chunk(tag, 0);
            assert(tx[9] == 0 && tx[10] == 0);
            header("SPR1", tag, 0, 64, 2048, 0);
        }
        assert(tx.empty());

        const uint8_t cp32[] = {'S','C','P','1','C','P','3','2',0,0,0,0,0,0,0,0};
        rx.insert(rx.end(), cp32, cp32 + sizeof(cp32));
        poll(20);
        assert(tx.size() == 16 && !memcmp(tx.data(), "SPR1CP32", 8) && tx[11] == 64 && selections == 4);
        tx.clear();
        txLimit = 127;
        dmaReadTotal = 32768;
        request(7, 0x0e, 32768, 0, false, true, 64);
        request(8, 0x0e, 32768, 0, true, true, 64);
        poll(1000);
        assert(selections == 6 && dmaStarts == 42);
        for (unsigned tag : {7u, 8u})
        {
            for (unsigned offset = 0; offset < 32768; offset += 2048) chunk(tag, offset);
            assert(tx[9] == 0 && tx[10] == 0);
            header("SPR1", tag, 0, 64, 32768, 0);
        }
        assert(tx.empty());

        // Neither a normal 32 KiB request nor one byte over the streaming
        // limit may select the sampler. Reconnect after each invalid header.
        for (const unsigned flags : {0u, 64u})
        {
            request(9, 0x0e, 32768 + (flags != 0), 0, false, true, flags);
            poll(20);
            assert(selections == 6 && tx.empty() && !dmaActive);
            connected = false;
            poll(1);
            connected = true;
        }

        txLimit = 31;
        dmaReadTotal = 8192;
        failPcmDecode = true;
        request(3, 0x0e, 8192, 0, false, true, 64);
        poll(200);
        chunk(3, 0);
        header("SPR1", 3, 3, 64, 2048, 0);
        assert(tx.empty() && !dmaActive && resets == 1);
        connected = false;
        poll(1);
        connected = true;
        failPcmDecode = false;
        txLimit = 0;
        dmaDone = false;
        request(4, 0x0e, 8192, 0, false, true, 64);
        poll(20);
        assert(dmaActive);
        connected = false;
        poll(1);
        assert(!dmaActive && tx.empty() && dmaCancels == 1 && summaries.empty());
        selections = dmaStarts = dmaCancels = now = resets = extraUs = 0;
        dmaReadTotal = 64;
        txLimit = 2;
        pcmStreamFixture = false;
        connected = true;

        // Low-load boundary timing and overlap: decoding the first chunk
        // rearms the next raw DMA in the same poll, before USB work. The raw
        // scratch can then wait for a free PCM frame while USB drains.
        ScsiBridge timed(storage, true, appendTiming);
        pcmStreamFixture = true;
        tx.clear();
        summaries.clear();
        rx.clear();
        txLimit = 0;
        dmaDone = true;
        dmaReadTotal = 6144;
        request(11, 0x0e, 6144, 0, false, true, 64);
        const auto pollTimed = [&](unsigned n) { for (unsigned i = 0; i < n; ++i) { ++now; timed.poll(7); } };
        while (dmaStarts < 1) { ++now; timed.poll(7); assert(tx.empty()); }
        assert(dmaStarts == 1);
        ++now;
        timed.poll(7);
        assert(dmaStarts == 2 && dmaActive && tx.empty());
        txLimit = 16;
        ++now;
        timed.poll(7);
        assert(dmaStarts == 3 && dmaActive && sawUsbDuringDma && tx.size() == 32);
        txLimit = 0;
        pollTimed(5);
        connected = false;
        ++now;
        timed.poll(7);
        assert(summaries.size() == 2);
        assert(summaries[0].find("SCP1 commands=1 failed=1 interrupted=1") == 0);
        unsigned long chunks = 0, boundaries = 0, dmaUs = 0, decodeUs = 0, rearmUs = 0,
                      waitUs = 0, waitCount = 0, immediate = 0;
        assert(sscanf(summaries[1].c_str(),
                      "SCP1 PCM IN chunks=%lu boundaries=%lu dma_us=%lu decode_us=%lu rearm_us=%lu "
                      "frame_wait_us=%lu frame_wait_count=%lu immediate_rearms=%lu",
                      &chunks, &boundaries, &dmaUs, &decodeUs, &rearmUs,
                      &waitUs, &waitCount, &immediate) == 8);
        assert(chunks == 2 && boundaries == 2 && dmaUs > 0 && decodeUs == 6 && rearmUs == 6);
        assert(waitUs > 0 && waitCount == 1 && immediate == 2);
        assert(scp1LastTiming.valid && scp1LastTiming.commands == 1 && scp1LastTiming.failed == 1 &&
               scp1LastTiming.interrupted == 1);
        assert(scp1LastTiming.chunks == chunks && scp1LastTiming.boundaries == boundaries &&
               scp1LastTiming.dmaUs == dmaUs && scp1LastTiming.decodeUs == decodeUs &&
               scp1LastTiming.rearmUs == rearmUs && scp1LastTiming.frameWaitUs == waitUs &&
               scp1LastTiming.frameWaitCount == waitCount && scp1LastTiming.immediateRearms == immediate);
#ifndef SCP1_DISCARD_RAW_SLOTS
        assert(dmaCancels == 1);
#endif
        connected = true;
        tx.clear();
        summaries.clear();
        rx.clear();
        selections = dmaStarts = dmaCancels = now = resets = extraUs = 0;
        dmaReadTotal = 64;
        dmaDone = false;
        txLimit = 2;
        pcmStreamFixture = false;
        phase = BUS_FREE;
    }
#endif
#ifdef SCP1_USB_IN_SLOTS_TEST
    {
        alignas(4) uint8_t storage[ScsiBridge::bufferSize];
        ScsiBridge usbIn(storage, false, appendTiming);
        const auto poll = [&](unsigned n) { for (unsigned i = 0; i < n; ++i) usbIn.poll(7); };
        const auto send = [&](uint8_t flags) {
            const uint8_t frame[] = {'S','C','P','1','U','T','X','1',0,0,0,0,0,0,0,flags};
            rx.insert(rx.end(), frame, frame + sizeof(frame));
        };
        const uint8_t header[] = {'S','P','R','1','U','T','X','1',0,255,255,64,0,0,0,0};
        send(0);
        poll(20);
        assert(tx == std::vector<uint8_t>(header, header + sizeof(header)));
        tx.clear();
        send(0x40);
#ifdef SCP1_USB_IN_SLOTS_DIRECT
        usbInMock = usbInFlushBlocked = true;
        txLimit = 0;
        poll(50);
        assert(tx.empty() && usbInFifo.empty() && !usbInBusy);
        txLimit = 5;
        poll(50);
        assert(tx.empty() && usbInFifo.size() == sizeof(header) && !usbInBusy);
        usbInFlushBlocked = false;
        poll(50);
        assert(tx == std::vector<uint8_t>(header, header + sizeof(header)) && usbInBusy && !usbInBuffer);
        usbInBusy = false;
        usbInReject = true;
        poll(50);
        assert(!usbInBusy && !usbInBuffer);
        usbInReject = false;
        poll(50);
        assert(usbInBusy && usbInBuffer);

        connected = false;
        poll(1);
        connected = true;
        send(0x40);
        const auto *oldBuffer = usbInBuffer;
        poll(50);
        assert(usbInBuffer == oldBuffer && tx.size() == sizeof(header) && rx.size() == 16);
        assert(!usbInLast);
        completeUsbInBody(true);
#ifndef SCP1_USB_IN_SLOTS_NO_ZLP
        poll(50);
        assert(usbInZlp && rx.size() == 16);
#endif
        usbInBusy = usbInZlp = false;
        usbInExpectedOffset = 0;
        tx.clear(); // Discard the disconnected session's bytes.
        txLimit = sizeof(header);
        poll(50);
        assert(tx == std::vector<uint8_t>(header, header + sizeof(header)) && usbInBusy && !usbInBuffer);
        usbInBusy = false;
        send(0); // A following reply must not overtake the final body/ZLP.
        const uint8_t *frames[2] = {};
        for (unsigned i = 0; i < 32; ++i)
        {
            poll(50);
            assert(usbInBusy && usbInBuffer && !usbInZlp);
            if (i < 2) frames[i] = usbInBuffer;
            assert(usbInBuffer == frames[i & 1]);
            assert(usbInBuffer >= storage && usbInBuffer + 2048 <= storage + sizeof(storage));
            if (i == 1) assert(frames[1] == frames[0] + 2048);
            assert(usbInLast == (i == 31));
            completeUsbInBody();
#ifdef SCP1_USB_IN_SLOTS_NO_ZLP
            if (i < 31)
            {
                // No ZLP wait: the next slot is submitted on the next poll.
                assert(!usbInBusy && !usbInZlp && !usbInBuffer);
                continue;
            }
#endif
            poll(50);
            assert(usbInBusy && usbInZlp && !usbInBuffer && rx.size() == 16);
            usbInBusy = usbInZlp = false;
        }
        usbInMock = false;
#else
        poll(50);
        assert(tx.size() > sizeof(header) && tx.size() < 65536);
        connected = false;
        poll(1);
        assert(summaries.empty() && selections == 0 && dmaStarts == 0 && resets == 0);
        tx.clear();
        connected = true;
        send(0x40);
        txLimit = 0;
        poll(50);
        assert(tx.empty());
        txLimit = 63;
        poll(1300);
#endif
        assert(tx.size() == 65536 + sizeof(header));
        assert(std::equal(header, header + sizeof(header), tx.begin()));
        for (unsigned i = 0; i < 65536; ++i)
            assert(tx[sizeof(header) + i] == uint8_t(i ^ (i >> 8)));
        assert(selections == 0 && dmaStarts == 0 && resets == 0);
        tx.clear();
#ifndef SCP1_USB_IN_SLOTS_DIRECT
        send(0);
#endif
        poll(20);
        assert(tx == std::vector<uint8_t>(header, header + sizeof(header)));
        tx.clear();
        txLimit = 2;
    }
#ifdef SCP1_USB_IN_SLOTS_DIRECT
    {
        alignas(4) uint8_t storage[ScsiBridge::bufferSize];
        ScsiBridge usbIn(storage, false, appendTiming);
        const auto poll = [&](unsigned n) { for (unsigned i = 0; i < n; ++i) { ++now; usbIn.poll(7); } };
        const auto send = [&](uint8_t flags) {
            const uint8_t frame[] = {'S','C','P','1','U','T','X','1',0,0,0,0,0,0,0,flags};
            rx.insert(rx.end(), frame, frame + sizeof(frame));
        };
        const uint8_t header[] = {'S','P','R','1','U','T','X','1',0,255,255,64,0,0,0,0};
        summaries.clear();
        tx.clear();
        usbInExpectedOffset = 0;
        txLimit = 64;
        request(1, 0x0e, 3);
        poll(50);
        assert(tx.size() == 16 + 3 && !dmaActive);
        tx.clear();

        // A timing summary written after DTR drops must not overwrite the
        // buffer still owned by a pending direct CDC IN transfer.
        usbInMock = true;
        txLimit = 0;
        send(0x40);
        poll(20);
        assert(tx.empty() && !usbInBusy && !usbInBuffer);
        txLimit = sizeof(header);
        poll(20);
        assert(tx == std::vector<uint8_t>(header, header + sizeof(header)) && usbInBusy && !usbInBuffer);
        usbInBusy = false;
        poll(20);
        assert(usbInBusy && usbInBuffer);
        usbInLease = usbInBuffer;
        usbInLeaseBytes = 2048;
        connected = false;
        poll(1);
        assert(summaries.size() == 1);
        assert(summaries.back().find("SCP1 commands=1 failed=0 interrupted=1 in_bytes=3 out_bytes=0 pio_bytes=0") == 0);
        assert(usbInBuffer == usbInLease);
        completeUsbInBody(true);
        usbInLease = nullptr;
        usbInLeaseBytes = 0;
        usbInBusy = usbInZlp = false;
        usbInExpectedOffset = 0;
        usbInMock = false;
        connected = true;
        tx.clear();
        summaries.clear();
        txLimit = 2;
        selections = dmaStarts = resets = now = 0;
    }
#endif
#endif
#ifdef SCP1_WIDE_DATA_IN
    {
        alignas(4) uint8_t diagnosticStorage[ScsiBridge::bufferSize];
        ScsiBridge diagnostic(diagnosticStorage, true, appendTiming);
        const auto poll = [&](unsigned n) { for (unsigned i = 0; i < n; ++i) { ++now; diagnostic.poll(7); } };
#ifdef SCP1_DISCARD_RAW_SLOTS
        rawFrames.clear();
#endif
        txLimit = 512;
        const uint8_t caps[] = {'S','C','P','1','C','A','P','1',0,0,0,0,0,0,0,0};
        rx.insert(rx.end(), caps, caps + sizeof(caps));
        poll(20);
        assert(tx.size() == 16 && tx[11] == 63);
        tx.clear();
        dmaDone = true;
        dmaReadTotal = 8192;
        request(1, 0x0e, 8192, 0, false, true, 16);
        request(2, 0x0e, 8192, 0, true, true, 48);
        poll(80);
        assert(dmaStarts == 5 && tx.size() == 32 && selections == 2);
#if defined(SCP1_DISCARD_RAW_PCM)
        assert(rawFrames.size() == 4 && std::all_of(rawFrames.begin(), rawFrames.end(),
            [&](const uint32_t *frame) { return frame == rawFrames.front(); }));
        assert(rawChecks == 4 && pcmFrames.size() == 4 && pcmFrames[0] == pcmFrames[2] && pcmFrames[1] == pcmFrames[3]);
        assert(pcmFrames[0] >= reinterpret_cast<uint8_t *>(rawFrames[0] + 2048));
        assert(pcmFrames[1] == pcmFrames[0] + 2048 && pcmFrames[1] + 2048 <= diagnosticStorage + sizeof(diagnosticStorage));
        for (unsigned i = 0; i < 2048; ++i)
        {
            assert(pcmFrames[0][i] == pcmPattern(4096 + i));
            assert(pcmFrames[1][i] == pcmPattern(6144 + i));
        }
#elif defined(SCP1_DISCARD_RAW_SLOTS)
        assert(rawFrames.size() == 4 && rawFrames[0] == rawFrames[2] && rawFrames[1] == rawFrames[3]);
        assert(rawFrames[0] != rawFrames[1]);
#ifdef SCP1_DISCARD_RAW_VERIFY
        assert(rawChecks == 4);
#endif
#endif
        for (unsigned pos : {0u, 16u})
            assert(tx[pos + 8] == 0 && tx[pos + 9] == 0 && tx[pos + 11] == 16 &&
                   tx[pos + 12] == 0 && tx[pos + 13] == 32);
        connected = false;
        poll(1);
#ifdef SCP1_DISCARD_RAW_SLOTS
        assert(summaries.size() == 5);
#if defined(SCP1_DISCARD_RAW_PCM)
        assert(summaries[4] == "SCP1 DISCARD RAW mode=pcm runs=4 bytes=8192 dma_us=4000 convert_us=28 failed=0 interrupted=0\n");
#elif defined(SCP1_DISCARD_RAW_VERIFY)
        assert(summaries[4] == "SCP1 DISCARD RAW mode=verify runs=4 bytes=8192 dma_us=4000 verify_us=20 failed=0 interrupted=0\n");
#else
        assert(summaries[4] == "SCP1 DISCARD RAW mode=store runs=4 bytes=8192 dma_us=4000 verify_us=0 failed=0 interrupted=0\n");
#endif
#else
        assert(summaries.size() == 4);
#endif
        assert(summaries[2].find("SCP1 DISCARD IN commands=2 bytes=16384 dma_runs=5 ") == 0);
        assert(summaries[2].find("failed=0 interrupted=0") != std::string::npos);
        assert(summaries[3] == "SCP1 DISCARD PHASES commands=1 select_us=0 command_wait_us=0 command_us=0 "
                               "data_wait_us=1000 status_us=1000 message_us=1000 bus_free_us=1000\n");
        connected = true;
        request(3, 0x0e, 8192, 0, false, true, 48);
        poll(80);
        connected = false;
        poll(1);
#ifdef SCP1_DISCARD_RAW_SLOTS
        assert(summaries.size() == 9 && summaries[8] == summaries[3]);
#else
        assert(summaries.size() == 8 && summaries[7] == summaries[3]);
#endif
#if defined(SCP1_DISCARD_RAW_VERIFY) || defined(SCP1_DISCARD_RAW_PCM)
        tx.clear();
        connected = true;
        rejectRaw = true;
        request(4, 0x0e, 8192, 0, false, true, 16);
        poll(80);
        assert(tx.size() == 16 && tx[8] == 3); // PHY error; no payload returned.
        connected = false;
        poll(1);
#ifdef SCP1_DISCARD_RAW_PCM
        assert(summaries.back() == "SCP1 DISCARD RAW mode=pcm runs=1 bytes=0 dma_us=1000 convert_us=7 failed=1 interrupted=1\n");
#else
        assert(summaries.back() == "SCP1 DISCARD RAW mode=verify runs=1 bytes=0 dma_us=1000 verify_us=5 failed=1 interrupted=1\n");
#endif
        rejectRaw = false;
        resets = 0;
#endif
#ifdef SCP1_DISCARD_RAW_PCM
        tx.clear();
        connected = true;
        dmaReadTotal = 2048 + 17;
        std::fill_n(pcmFrames[1], 2048, uint8_t(0x5a));
        request(5, 0x0e, 8192, 0, false, true, 16);
        poll(80);
        assert(tx.size() == 16 && tx[9] == 0 && tx[12] == 17 && tx[13] == 8);
        assert(pcmFrames.back() == pcmFrames[1]);
        for (unsigned i = 0; i < 17; ++i) assert(pcmFrames[1][i] == pcmPattern(2048 + i));
        assert(pcmFrames[1][17] == 0x5a);
        connected = false;
        poll(1);
        assert(summaries.back() == "SCP1 DISCARD RAW mode=pcm runs=2 bytes=2065 dma_us=2000 convert_us=14 failed=1 interrupted=0\n");

        tx.clear();
        connected = true;
        dmaDone = false;
        dmaReadTotal = 8192;
        const unsigned checksBeforeCancel = rawChecks;
        const unsigned cancelsBefore = dmaCancels;
        request(6, 0x0e, 8192, 0, false, true, 16);
        poll(20);
        assert(dmaActive && tx.empty());
        connected = false;
        poll(1);
        assert(!dmaActive && rawChecks == checksBeforeCancel && dmaCancels == cancelsBefore + 1);
        assert(summaries.back() == "SCP1 DISCARD RAW mode=pcm runs=1 bytes=0 dma_us=0 convert_us=0 failed=1 interrupted=1\n");
        dmaCancels = cancelsBefore;
        resets = 0;

        // With general timing off, normal I/O and capability probes must not
        // write timing summaries. Only a chunked PCM command emits one line.
        summaries.clear();
        ScsiBridge pcmOnly(diagnosticStorage, true, nullptr, appendTiming);
        const auto pollPcm = [&](unsigned n) { for (unsigned i = 0; i < n; ++i) { ++now; pcmOnly.poll(7); } };
        tx.clear();
        connected = true;
        rx.insert(rx.end(), caps, caps + sizeof(caps));
        pollPcm(20);
        assert(tx.size() == 16 && tx[11] == 63);
        tx.clear();
        dmaDone = true;
        dmaReadTotal = 64;
        request(7, 0x0e, 64);
        pollPcm(40);
        assert(tx.size() == 80 && tx[8] == 0 && tx[12] == 64);
        connected = false;
        pollPcm(1);
        assert(summaries.empty());

        tx.clear();
        connected = true;
        dmaReadTotal = 8192;
        request(8, 0x0e, 8192, 0, false, true, 16);
        pollPcm(80);
        assert(tx.size() == 16 && tx[8] == 0 && tx[9] == 0 && tx[12] == 0 && tx[13] == 32);
        assert(summaries.empty());
        connected = false;
        pollPcm(2);
        assert(summaries.size() == 1 && summaries[0] ==
            "SCP1 DISCARD RAW mode=pcm runs=4 bytes=8192 dma_us=4000 convert_us=28 failed=0 interrupted=0\n");
#endif
#ifdef SCP1_DISCARD_RAW_SLOTS
        rawFrames.clear();
        extraUs = 0;
#endif
        tx.clear();
        summaries.clear();
        selections = dmaStarts = now = 0;
        dmaReadTotal = 64;
        dmaDone = false;
        txLimit = 2;
        connected = true;
    }
#endif
    alignas(4) uint8_t storage[ScsiBridge::bufferSize];
    ScsiBridge bridge(storage);
    const auto poll = [&](unsigned n) { for (unsigned i = 0; i < n; ++i) { ++now; bridge.poll(7); } };

    // USB backpressure does not prevent a second command from running.
    txLimit = 0;
    request(1, 0x0e, 3);
    request(2, 0x0c, 0, 3, true);
    poll(50);
    assert(selections == 2 && tx.empty() && phase == BUS_FREE);
    assert((scsiOut == std::vector<uint8_t>{1, 2, 3}));
    txLimit = 2;
    poll(50);
    assert(tx.size() == 35 && tx[4] == 1 && tx[8] == 0 && tx[9] == 0 && tx[10] == 0 && tx[12] == 3);
    assert(tx[16] == 10 && tx[17] == 11 && tx[18] == 12 && tx[23] == 2 && tx[33] == 3);

    tx.clear();
    request(3, 0xff);
    request(4, 0x0c, 0, 3, true);
    poll(50);
    assert(tx.size() == 32 && tx[8] == 0 && tx[9] == 2 && tx[24] == 5 && selections == 3);

    tx.clear();
    request(5, 0x0e, 4); // Short DATA IN is legal, but not a complete dependency.
    request(6, 0x0c, 0, 3, true);
    poll(50);
    assert(tx.size() == 35 && tx[8] == 0 && tx[12] == 3 && tx[27] == 5 && selections == 4);

    tx.clear();
    stopAfterSelection = true;
    request(7, 0);
    request(8, 0);
    poll(2100);
    assert(tx.size() == 32 && tx[8] == 4 && tx[24] == 5 && resets == 1 && selections == 5);

    tx.clear();
    connected = false;
    poll(1);
    connected = true;
    request(9, 0);
    poll(20);
    assert(phase == BUS_BUSY);
    connected = false;
    poll(1);
    assert(resets == 2 && phase == BUS_FREE && tx.empty());
    connected = true;
    stopAfterSelection = false;
    request(10, 0);
    poll(50);
    assert(tx.size() == 16 && tx[4] == 10 && tx[8] == 0);

    // A preceding USB reply can drain while DMA is still handling DATA IN.
    tx.clear();
    txLimit = 0;
    request(11, 0);
    request(12, 0x0e, 64, 0, true);
    poll(30);
    assert(dmaStarts == 1 && dmaActive && tx.empty());
    txLimit = 2;
    poll(30);
    assert(dmaActive && tx.size() == 16 && tx[4] == 11);
    dmaDone = true;
    poll(60);
    assert(!dmaActive && tx.size() == 96 && tx[20] == 12 && tx[28] == 64 && tx[95] == 63);

    dmaDone = false;
    request(13, 0x0e, 64);
    poll(30);
    assert(dmaActive);
    connected = false;
    poll(1);
    assert(!dmaActive && dmaCancels == 1 && resets == 3);

    // Four concatenated headers traverse two slots in order. When both
    // slots are full, the following headers stay in the USB receive queue.
    connected = true;
    tx.clear();
    txLimit = 0;
    const unsigned before = selections;
    for (unsigned tag = 14; tag <= 17; ++tag) request(tag, 0x0e, 3, 0, tag != 14);
    poll(50);
    assert(selections == before + 2 && rx.size() == 44 && tx.empty());
    txLimit = 2;
    poll(100);
    assert(selections == before + 4 && rx.empty() && tx.size() == 4 * 19);
    for (unsigned i = 0; i < 4; ++i)
        assert(tx[i * 19 + 4] == 14 + i && tx[i * 19 + 8] == 0 && tx[i * 19 + 18] == 12);

    tx.clear();
    scsiOut.clear();
    txLimit = 0;
    const unsigned beforeWrites = selections;
    for (unsigned i = 0; i < 8; ++i)
    {
        request(30 + i, 0x0c, 0, 3, i != 0);
        rx.back() = 40 + i;
    }
    poll(50);
    assert(selections == beforeWrites + 2 && rx.size() == 6 * 25 && tx.empty());
    txLimit = 2;
    poll(150);
    assert(selections == beforeWrites + 8 && rx.empty() && tx.size() == 8 * 16 && scsiOut.size() == 24);
    for (unsigned i = 0; i < 8; ++i)
    {
        assert(tx[i * 16 + 4] == 30 + i && tx[i * 16 + 8] == 0 && tx[i * 16 + 14] == 3);
        assert(scsiOut[i * 3] == 1 && scsiOut[i * 3 + 1] == 2 && scsiOut[i * 3 + 2] == 40 + i);
    }

    tx.clear();
    ScsiBridge timed(storage, true, appendTiming);
    request(18, 0x0e, 64);
    for (unsigned i = 0; i < 20; ++i) { ++now; timed.poll(7); }
    assert(dmaActive && summaries.empty());
    dmaDone = true;
    for (unsigned i = 0; i < 60; ++i) { ++now; timed.poll(7); }
    assert(!dmaActive && summaries.empty() && tx.size() == 80);
    connected = false;
    timed.poll(7);
    timed.poll(7);
    assert(summaries.size() == 1);
    assert(summaries[0].find("commands=1 failed=0 interrupted=0 in_bytes=64 out_bytes=0 pio_bytes=64") != std::string::npos);
    assert(summaries[0].find("usb_queued_bytes=80") != std::string::npos);

    connected = true;
    timed.poll(7);
    connected = false;
    timed.poll(7);
    assert(summaries.size() == 1);

    connected = true;
    tx.clear();
    const uint8_t probe[] = {'S','C','P','1','C','A','P','1',0,0,0,0,0,0,0,0};
    rx.insert(rx.end(), probe, probe + sizeof(probe));
    const unsigned probeSelects = selections;
    poll(30);
#ifdef SCP1_WIDE_DATA_IN
    assert(tx.size() == 16 && tx[11] == 31 && selections == probeSelects);
    for (unsigned length : {8192u, 16384u})
    {
        tx.clear();
        dmaDone = true;
        dmaReadTotal = length;
        const auto starts = dmaStarts;
        txLimit = 65536;
        request(14, 0x0e, length, 0, false, true);
        poll(30);
        assert(tx.size() == 16 + length && tx[8] == 0 && dmaReadSize == 2048);
        assert(dmaStarts - starts == length / 2048);
        for (unsigned i = 0; i < length; ++i) assert(tx[16 + i] == uint8_t(i));
    }
    txLimit = 2;
    dmaReadTotal = 64;
#else
    assert(tx.size() == 16 && tx[11] == 15 && selections == probeSelects);
#endif

    tx.clear();
    scsiOut.clear();
    writeBytes = 8192;
    request(50, 0x0c, 0, writeBytes);
    request(51, 0x0c, 0, writeBytes, true);
    poll(22000);
    assert(tx.size() == 32 && tx[8] == 0 && tx[24] == 0 && tx[15] == 32 && tx[31] == 32);
    assert(scsiOut.size() == 2 * writeBytes);
    for (unsigned i = 0; i < scsiOut.size(); ++i) assert(scsiOut[i] == uint8_t(1 + i));

    // Large writes take over the shared scratch, but only after the preceding
    // reply leaves its slot. A following request must not overwrite the PCM.
    tx.clear();
    scsiOut.clear();
    txLimit = 0;
    writeBytes = 65536;
    request(52, 0);
    const auto offset = rx.size();
    request(53, 0x0c, 0, writeBytes);
    rx[offset + 14] = 2;
    request(54, 0x0e, 3);
    poll(50);
    assert(tx.empty() && scsiOut.empty());
    txLimit = 2;
    poll(82000);
    assert(rx.empty() && tx.size() == 51 && tx[20] == 53 && tx[24] == 0);
    assert(tx[27] == 2 && tx[30] == 0 && tx[31] == 0 && tx[36] == 54 && tx[44] == 3);
    assert(scsiOut.size() == writeBytes);
    for (unsigned i = 0; i < scsiOut.size(); ++i) assert(scsiOut[i] == uint8_t(1 + i));

    auto streamPrefix = [&](uint8_t tag, unsigned prefill = 1024) {
        request(tag, 0x0c, 0, 65536);
        rx[14] = 6;
        rx.resize(22 + prefill);
    };
    tx.clear();
    scsiOut.clear();
    streamPrefix(55);
    poll(1500);
    assert(phase == DATA_OUT && scsiOut.size() == 1024 && tx.empty());
    for (unsigned i = 1024; i < 65536; ++i) rx.push_back(uint8_t(1 + i));
    poll(66000);
    assert(scsiOut.size() == 65536 && tx.size() == 16 && tx[8] == 0 && tx[11] == 2);
    for (unsigned i = 0; i < scsiOut.size(); ++i) assert(scsiOut[i] == uint8_t(1 + i));

    tx.clear();
    scsiOut.clear();
    streamPrefix(56);
    poll(3500);
    assert(scsiOut.size() == 1024 && tx.size() == 16 && tx[8] == 4 && tx[15] == 4);

    connected = false;
    poll(1);
    connected = true;
    tx.clear();
    scsiOut.clear();
    writeBytes = 100;
    streamPrefix(57);
    poll(1500);
    assert(scsiOut.size() == 100 && tx.size() == 16 && tx[8] == 2 && tx[14] == 100);

    connected = false;
    poll(1);
    connected = true;
    tx.clear();
    scsiOut.clear();
    writeBytes = 65536;
    request(58, 0x0c, 0, writeBytes);
    rx[14] = 14;
    for (unsigned i = 0; i < 1000 && !outDma; ++i) poll(1);
    assert(outDma);
    const auto beforeDmaRx = rx.size();
    poll(5);
    assert(outDma && scsiOut.empty() && rx.size() < beforeDmaRx);
    poll(15000);
    assert(!outDma && scsiOut.size() == 65536 && tx.size() == 16 && tx[8] == 0 && tx[11] == 2);
    for (unsigned i = 0; i < scsiOut.size(); ++i) assert(scsiOut[i] == uint8_t(1 + i));

    tx.clear();
    scsiOut.clear();
    streamPrefix(59, pioChunk);
    rx[14] = 14;
    for (unsigned i = 0; i < 1000 && !outDma; ++i) poll(1);
    assert(outDma);
    connected = false;
    poll(1);
    assert(!outDma && outDmaCancels == 1 && tx.empty() && scsiOut.empty());

    connected = true;
    writeBytes = 100;
    streamPrefix(60, pioChunk);
    rx[14] = 14;
    poll(900);
    // Early phase change must not replay the unsent part of the chunk.
    assert(!outDma && scsiOut.size() == 100 && tx.size() == 16 && tx[8] == 2 && tx[14] == 100);

#ifdef SCP1_PIO_OUT_CHAIN
    // Stall at the second descriptor, then refill and complete using the same SM.
    connected = false;
    poll(1);
    connected = true;
    tx.clear();
    scsiOut.clear();
#ifdef SCP1_USB_RX_TIMING
    rxLimit = 256; // Match the real CDC FIFO for the packet history model.
#else
    rxLimit = 4096;
#endif
    writeBytes = 65536;
    ScsiBridge timedChain(storage, true, appendTiming);
#ifdef SCP1_USB_RX_TIMING
    scp1ResetUsbOut();
    // Cover overwrite, packet boundaries and modulo-32-bit byte offsets.
    Scp1UsbOutHistory history;
    history.record(UINT32_MAX - 63, 10);
    for (unsigned i = 0; i < 8; ++i) history.record(64, 20 + i);
    Scp1UsbOutSample at;
    assert(!history.lookup(UINT32_MAX - 63, at));
    assert(history.lookup(0, at) && at.at == 20);
    assert(history.lookup(1, at) && at.at == 21);
    assert(!history.lookup(449, at));
#endif
    const auto pollChain = [&](unsigned n) { while (n--) { ++now; timedChain.poll(7); } };
    const auto starts = chainStarts, stalls = chainStalls;
    streamPrefix(61, pioChunk);
    rx[14] = 14;
    pollChain(80);
    assert(outDma && tx.empty() && chainStarts == starts + 1 && chainStalls == stalls + 1 && scsiOut.size() == pioChunk);
    for (unsigned i = pioChunk; i < writeBytes; ++i) rx.push_back(uint8_t(1 + i));
    chainPublishUs = 7;
    pollChain(600);
    assert(!outDma && rx.empty() && scsiOut.size() == writeBytes && tx.size() == 16 && tx[8] == 0);
    assert(chainStarts == starts + 1 && chainStalls == stalls + 1);
    for (unsigned i = 0; i < scsiOut.size(); ++i) assert(scsiOut[i] == uint8_t(1 + i));
    connected = false;
    pollChain(1);
#ifdef SCP1_USB_RX_TIMING
    assert(summaries.back().find("SCP1 USB RX tag=0000003d bytes=65536 valid=1 missing=0 interrupted=0 ") == 0);
    assert(summaries.back().find("ring_lag_max_us=100 ") != std::string::npos);
    summaries.pop_back();
#endif
    assert(summaries.back().find("pio_out_chunks=1 pio_out_gaps=0 ") != std::string::npos);
    assert(summaries.back().find("pio_out_chain_blocks=16 pio_out_chain_restarts=1 ") != std::string::npos);
#ifdef SCP1_USB_RX_TIMING
    assert(summaries.back().find("pio_out_chain_gap_us=38007 pio_out_chain_rx_wait_us=38000 "
                                 "pio_out_chain_ready_wait_us=7 ") != std::string::npos);
#else
    assert(summaries.back().find("pio_out_chain_gap_us=37007 pio_out_chain_rx_wait_us=37000 "
                                 "pio_out_chain_ready_wait_us=7 ") != std::string::npos);
#endif
#else
    // Force a USB shortage at the first boundary, then feed faster than DMA.
    // The first prefill and the tail after the last DMA are not boundary gaps.
    connected = false;
    poll(1);
    connected = true;
    tx.clear();
    scsiOut.clear();
    rxLimit = 4096;
    outSetupUs = 7;
    writeBytes = 65536;
    ScsiBridge timedOut(storage, true, appendTiming);
    const auto pollOut = [&](unsigned n) { for (unsigned i = 0; i < n; ++i) { ++now; timedOut.poll(7); } };
    streamPrefix(61, pioChunk);
    rx[14] = 14;
    pollOut(1);
    assert(!outDma && scsiOut.empty());
    for (unsigned i = 0; i < 30 && scsiOut.empty(); ++i) pollOut(1);
    assert(!outDma && scsiOut.size() == pioChunk);
    pollOut(5);
    assert(!outDma && scsiOut.size() == pioChunk);
    for (unsigned i = pioChunk; i < writeBytes; ++i) rx.push_back(uint8_t(1 + i));
    pollOut(1500);
    assert(rx.empty() && scsiOut.size() == writeBytes && tx.size() == 16 && tx[8] == 0);
    for (unsigned i = 0; i < scsiOut.size(); ++i) assert(scsiOut[i] == uint8_t(1 + i));
    assert(summaries.size() == 1);
    connected = false;
    pollOut(1);
    assert(summaries.size() == 2);
    assert(summaries.back().find("commands=1 failed=0 interrupted=0") != std::string::npos);
    const unsigned chunks = writeBytes / pioChunk;
    const auto field = [&](const char *name, unsigned expected) {
        assert(summaries.back().find(std::string(" ") + name + "=" + std::to_string(expected) + " ") != std::string::npos);
    };
    field("pio_out_chunks", chunks);
    field("pio_out_gaps", chunks - 1);
    field("pio_out_gap_us", (chunks - 1) * 1000 + 5000);
    field("pio_out_gap_max_us", 6000);
    field("pio_out_wait_us", 5000);
    field("pio_out_setup_us", chunks * outSetupUs);
    // Each simulated chunk polls busy at 19 ms and done at 20 ms after
    // launch; the separate 7 us of setup is excluded from both totals.
    field("pio_out_active_lo_us", chunks * 19000);
    field("pio_out_active_hi_us", chunks * 20000);
    field("pio_out_done_window_max_us", 1000);
    field("pio_out_tx_stall_chunks", 2);
    field("pio_out_chunk_bytes", pioChunk);

    // Disconnect during a boundary wait: do not record an unfinished gap.
    connected = true;
    tx.clear();
    scsiOut.clear();
    streamPrefix(62, pioChunk);
    rx[14] = 14;
    pollOut(30);
    assert(!outDma && scsiOut.size() == pioChunk);
    connected = false;
    pollOut(1);
    assert(summaries.size() == 3);
    assert(summaries.back().find("commands=1 failed=1 interrupted=1") != std::string::npos);
    assert(summaries.back().find("pio_out_chunks=1 pio_out_gaps=0 pio_out_gap_us=0 pio_out_gap_max_us=0 "
                                 "pio_out_wait_us=0 pio_out_setup_us=7 ") != std::string::npos);
    assert(summaries.back().find("pio_out_active_lo_us=19000 pio_out_active_hi_us=20000 "
                                 "pio_out_done_window_max_us=1000 pio_out_tx_stall_chunks=1 ") != std::string::npos);

    // When the first poll already sees done, the lower bound is the launch
    // timestamp itself: the entire elapsed time is the observation window.
    connected = true;
    tx.clear();
    scsiOut.clear();
    streamPrefix(63, pioChunk);
    rx[14] = 14;
    for (unsigned i = 0; i < 10 && !outDma; ++i) pollOut(1);
    assert(outDma);
    now += 30;
    timedOut.poll(7);
    assert(!outDma && scsiOut.size() == pioChunk);
    connected = false;
    pollOut(1);
    assert(summaries.size() == 4);
    assert(summaries.back().find("pio_out_active_lo_us=0 pio_out_active_hi_us=30000 "
                                 "pio_out_done_window_max_us=30000 pio_out_tx_stall_chunks=1 ") != std::string::npos);
    // USB overlap observation and the retire path both check completion.
    assert(summaries.back().find("pio_out_done_polls=2\n") != std::string::npos);
#endif
#ifdef SCP1_USB_RX_TIMING
    Scp1UsbOutHistory timeline;
    timeline.record(64, UINT32_MAX - 9);
    timeline.arm(2);
    timeline.record(0, 12);
    timeline.arm(17);
    timeline.record(63, 29);
    timeline.record(64, 40);
    Scp1UsbOutSample sample;
    assert(timeline.lookup(127, sample) && sample.rearmUs == 17 && sample.armedUs == 22 &&
           sample.pairs == 2 && sample.unpaired == 0 && sample.full == 1 &&
           sample.shortPacket == 1 && sample.zero == 1);
    assert(timeline.lookup(128, sample) && sample.unpaired == 1 && sample.full == 2);
    Scp1UsbOutHistory batched(256);
    batched.record(256, 10);
    batched.arm(12);
    batched.record(64, 20);
    assert(batched.lookup(320, sample) && sample.full == 1 && sample.shortPacket == 1 && sample.zero == 0);
#ifdef SCP1_USB_RX_STAGING_STATS
    Scp1UsbOutHistory staged(1024);
    staged.setStaged(true);
    staged.arm(1);
    staged.record(16, 2);
    Scp1UsbOutSample first;
    assert(staged.lookup(1, first) && first.stagedRequests == 1 && first.stagedBytes == 16);
    staged.setStaged(true);
    staged.arm(3);
    staged.record(0, 4);
    staged.setStaged(false);
    staged.arm(5);
    staged.record(1024, 6);
    staged.setStaged(true);
    staged.arm(7);
    staged.record(64, 8);
    assert(staged.lookup(1104, sample) && sample.stagedRequests - first.stagedRequests == 2 &&
           sample.stagedBytes - first.stagedBytes == 64);
    staged.setStaged(true);
    staged.reset();
    staged.arm(9);
    staged.record(64, 10);
    assert(staged.lookup(64, sample) && sample.stagedRequests == 0 && sample.stagedBytes == 0);
#endif
#ifdef SCP1_USB_RX_FIFO_WAIT
    Scp1UsbOutHistory fifoWait(1024);
    assert(!fifoWait.canMarkFifoBlocked());
    fifoWait.record(1024, UINT32_MAX - 9);
    assert(fifoWait.canMarkFifoBlocked());
    fifoWait.markFifoBlocked(UINT32_MAX - 4);
    assert(!fifoWait.canMarkFifoBlocked());
    fifoWait.arm(3);
    fifoWait.record(1024, 20);
    fifoWait.arm(25);
    assert(!fifoWait.canMarkFifoBlocked());
    fifoWait.record(1024, 40);
    assert(fifoWait.lookup(3072, sample) && sample.fifoBlocked == 1 && sample.fifoWaitUs == 8 && sample.rearmUs == 18);
    fifoWait.reset();
    assert(!fifoWait.canMarkFifoBlocked() && !fifoWait.lookup(3072, sample));
#endif
    connected = true;
    rx.clear();
    tx.clear();
    rxLimit = 256;
    const auto previousSelections = selections, previousResets = resets;
    const auto previousSummaries = summaries.size();
    const uint8_t sinkHeader[16] = {'S','C','P','1','U','R','X','1',0,0,0,0,0,0,0,0};
    ScsiBridge usbOnly(storage, true, appendTiming);
    rx.insert(rx.end(), sinkHeader, sinkHeader + sizeof(sinkHeader));
    const auto pollUsb = [&](unsigned n) { while (n--) { ++now; usbOnly.poll(7); } };
    pollUsb(64);
    assert(tx.size() == 16 && tx[8] == 0 && tx[11] == 0x80);
    tx.clear();
    rx.insert(rx.end(), sinkHeader, sinkHeader + sizeof(sinkHeader));
    rx[15] = 0x80;
    for (unsigned i = 0; i < 65535; ++i) rx.push_back(uint8_t(i));
    pollUsb(300);
    assert(rx.empty() && tx.empty());
    rx.push_back(255);
    pollUsb(64);
    assert(tx.size() == 16 && tx[8] == 0 && tx[11] == 2);
    connected = false;
    pollUsb(1);
    assert(selections == previousSelections && resets == previousResets);
    assert(summaries.size() == previousSummaries + 1);
    assert(summaries.back().find("tag=31585255 bytes=65536 valid=1 missing=0 interrupted=0 ") != std::string::npos);
    assert(summaries.back().find("usb_pairs=1024 usb_unpaired=0 usb_out_req_bytes=64 usb_rx_fifo_bytes=256 usb_out_full=1022 usb_out_short=2 usb_out_zero=0") != std::string::npos);
#ifdef SCP1_USB_RX_FIFO_WAIT
    assert(summaries.back().find("usb_fifo_blocked=0 usb_fifo_wait_us=0") != std::string::npos);
#endif
#ifdef SCP1_USB_RX_STAGING_STATS
    assert(summaries.back().find("usb_staging_reqs=0 usb_staging_bytes=0\n") != std::string::npos);
#endif

    const uint8_t ringHeader[16] = {'S','C','P','1','U','R','G','1',0,0,0,0,0,0,0,0};
    connected = true;
    tx.clear();
    rx.insert(rx.end(), ringHeader, ringHeader + sizeof(ringHeader));
    pollUsb(64);
    assert(tx.size() == 16 && tx[8] == 0);
#ifdef SCP1_USB_RX_RING_TEST
    assert(tx[11] == 0x40);
    // Verify the second lap uses the same ring, not the second half of the scratch area.
    std::fill(storage + 32768, storage + 65536, 0xa5);
    const auto ringSummaries = summaries.size();
    const auto pushRing = [&](unsigned begin, unsigned end, bool corrupt) {
        for (unsigned i = begin; i < end; ++i)
            rx.push_back(uint8_t(i ^ (i >> 8) ^ unsigned(corrupt && i == 32768)));
    };
    const auto beginRing = [&] {
        tx.clear();
        rx.insert(rx.end(), ringHeader, ringHeader + sizeof(ringHeader));
        rx.back() = 0x40;
    };
    beginRing();
    pushRing(0, 65535, false);
    pollUsb(300);
    assert(rx.empty() && tx.empty());
    pushRing(65535, 65536, false);
    pollUsb(64);
    assert(tx.size() == 16 && tx[8] == 0 && tx[11] == 2);
    for (unsigned i = 0; i < 32768; ++i)
    {
        const unsigned pos = i + 32768;
        assert(storage[i] == uint8_t(pos ^ (pos >> 8)));
        assert(storage[pos] == 0xa5);
    }
    connected = false;
    pollUsb(1);
    assert(summaries.size() == ringSummaries + 2);
    assert(summaries[ringSummaries].find("SCP1 USB RX tag=31475255 bytes=65536 valid=1 missing=0 interrupted=0 ") == 0);
    assert(summaries.back().find("SCP1 USB RING tag=31475255 bytes=65536 blocks=16 mismatches=0 interrupted=0 ") == 0);
    assert(summaries.back().find("ring_high_water=4096 ring_full_waits=0 ring_full_wait_us=0 ") != std::string::npos);

    // A disconnect mid-transfer must neither acknowledge nor leave state for the next run.
    connected = true;
    beginRing();
    pushRing(0, 5000, false);
    pollUsb(50);
    connected = false;
    pollUsb(1);
    assert(tx.empty() && summaries.size() == ringSummaries + 2);

    connected = true;
    beginRing();
    pushRing(0, 65536, true);
    pollUsb(350);
    assert(tx.size() == 16 && tx[8] == 6);
    connected = false;
    pollUsb(1);
    assert(summaries.size() == ringSummaries + 4);
    assert(summaries.back().find("bytes=65536 blocks=16 mismatches=1 ") != std::string::npos);
    assert(selections == previousSelections && resets == previousResets && !dmaActive && !outDma);
#ifdef SCP1_USB_RX_RING_DMA
    connected = true;
    tx.clear();
    rx.insert(rx.end(), ringHeader, ringHeader + sizeof(ringHeader));
    rx[6] = 'D';
    pollUsb(64);
    assert(tx.size() == 16 && tx[8] == 0 && tx[11] == 0x20);
    const auto beginDma = [&] {
        beginRing();
        rx[6] = 'D';
        rx[15] = 0x20;
    };
    beginDma();
    ringHold = true;
    pushRing(0, 65536, false);
    pollUsb(150);
    assert(tx.empty() && ringPending && ringStarts == 1 && rx.size() == 32768);
    ringHold = false;
    pollUsb(250);
    assert(tx.size() == 16 && tx[8] == 0 && tx[11] == 2 && !ringClaimed && ringStarts == 16);
    for (unsigned i = 0; i < 4096; ++i)
    {
        const unsigned pos = 65536 - 4096 + i;
        assert(storage[32768 + i] == uint8_t(pos ^ (pos >> 8)));
    }
    connected = false;
    pollUsb(1);
    assert(summaries[ringSummaries + 4].find("SCP1 USB RX tag=31445255 bytes=65536 valid=1 ") == 0);
    assert(summaries.back().find("SCP1 USB RING tag=31445255 bytes=65536 blocks=16 mismatches=0 interrupted=0 ") == 0);
    assert(summaries.back().find("ring_high_water=32768 ring_full_waits=1 ") != std::string::npos);
    assert(summaries.back().find(" dma_blocks=16 dma_rx_wait_us=") != std::string::npos);

    connected = true;
    beginDma();
    ringHold = true;
    pushRing(0, 5000, false);
    pollUsb(50);
    assert(ringPending);
    connected = false;
    pollUsb(1);
    assert(tx.empty() && !ringClaimed && ringCancels == 1);

    connected = true;
    beginDma();
    ringHold = false;
    pushRing(0, 65536, true);
    pollUsb(350);
    assert(tx.size() == 16 && tx[8] == 6 && !ringClaimed);
    connected = false;
    pollUsb(1);
    assert(summaries.back().find("blocks=16 mismatches=1 ") != std::string::npos);
    assert(selections == previousSelections && resets == previousResets && !dmaActive && !outDma);
#ifdef SCP1_USB_RX_RING_PIO
    connected = true;
    tx.clear();
    rx.insert(rx.end(), ringHeader, ringHeader + sizeof(ringHeader));
    rx[6] = 'P';
    pollUsb(64);
    assert(tx.size() == 16 && tx[8] == 0 && tx[11] == 0x10);
    const auto beginPio = [&] { beginDma(); rx[6] = 'P'; rx[15] = 0x10; };
    beginPio();
    pushRing(0, 65535, false);
    pollUsb(300);
    assert(tx.empty() && ringClaimed && pioLoopClaims == 1);
    pushRing(65535, 65536, false);
    pollUsb(64);
    assert(tx.size() == 16 && tx[8] == 0 && !ringClaimed && pioLoopReleases == 1);
    connected = false;
    pollUsb(1);
    assert(summaries.back().find("SCP1 USB RING tag=31505255 bytes=65536 blocks=16 mismatches=0 interrupted=0 ") == 0);
    assert(summaries.back().find("pio_tx_stall_blocks=8 pio_rx_stall_blocks=0") != std::string::npos);
    connected = true;
    beginPio();
    ringHold = true;
    pushRing(0, 5000, false);
    pollUsb(50);
    assert(ringPending && pioLoopClaims == 2);
    connected = false;
    pollUsb(1);
    assert(tx.empty() && !ringClaimed && pioLoopReleases == 2);
    assert(selections == previousSelections && resets == previousResets && !dmaActive && !outDma);
#endif
#endif
#else
    assert(tx[11] == 0); // Firmware without the diagnostic must not advertise it.
#endif
#endif
}