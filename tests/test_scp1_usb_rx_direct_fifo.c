#include <assert.h>
#include <string.h>

#include "BlueSCSI_cdc_rx_direct_fifo.h"

int main(void)
{
    uint8_t storage[1024], staging[BLUESCSI_CDC_OUT_BYTES], readback[1024], expected[1024];
    tu_fifo_t fifo = {0};
    for (unsigned i = 0; i < sizeof expected; ++i)
        expected[i] = (uint8_t)(i ^ (i >> 8));

    assert(tu_fifo_config(&fifo, storage, sizeof storage, 1, false));
    for (unsigned i = 0; i < sizeof storage; i += sizeof staging)
    {
        uint8_t* dest = scp1_cdc_rx_destination(&fifo, staging);
        assert(dest == storage + i);
        memcpy(dest, expected + i, sizeof staging);
        assert(tu_fifo_count(&fifo) == i); // Reserved data is still invisible.
        scp1_cdc_rx_commit(&fifo, staging, dest, sizeof staging);
    }
    assert(tu_fifo_remaining(&fifo) == 0); // Driver must not arm here.
    assert(tu_fifo_read_n(&fifo, readback, sizeof readback) == sizeof storage);
    assert(!memcmp(readback, expected, sizeof storage));

    // Short OUT completions move the write position off the request grid.
    assert(tu_fifo_write_n(&fifo, expected, 900) == 900);
    assert(tu_fifo_read_n(&fifo, readback, 800) == 800);
    assert(scp1_cdc_rx_destination(&fifo, staging) == staging);
    // A full-FIFO request cannot be armed with unread data. Once drained,
    // an off-grid write position still uses staging for the next request.
    const unsigned unread = sizeof staging == sizeof storage ? 0 : 100;
    if (!unread)
    {
        assert(tu_fifo_remaining(&fifo) < sizeof staging);
        assert(scp1_cdc_rx_skip(&fifo, 256) == 100);
        assert(tu_fifo_remaining(&fifo) == sizeof staging);
        assert(scp1_cdc_rx_destination(&fifo, staging) == staging);
    }
    memcpy(staging, expected, sizeof staging);
    scp1_cdc_rx_commit(&fifo, staging, staging, sizeof staging);
    assert(tu_fifo_read_n(&fifo, readback, sizeof readback) == unread + sizeof staging);
    assert(!memcmp(readback, expected + 800, unread));
    assert(!memcmp(readback + unread, expected, sizeof staging));

    assert(tu_fifo_write_n(&fifo, expected, 64) == 64);
    uint8_t* dest = scp1_cdc_rx_destination(&fifo, staging);
    assert((dest == staging) == (sizeof staging == sizeof storage));
    // Flush during an OUT must preserve the write position it reserved.
    memcpy(dest, expected + 64, 17);
    scp1_cdc_rx_flush(&fifo);
    assert(tu_fifo_empty(&fifo));
    scp1_cdc_rx_commit(&fifo, staging, dest, 17);
    assert(tu_fifo_read_n(&fifo, readback, sizeof readback) == 17);
    assert(!memcmp(readback, expected + 64, 17));

    dest = scp1_cdc_rx_destination(&fifo, staging);
    scp1_cdc_rx_commit(&fifo, staging, dest, 0); // ZLP
    assert(tu_fifo_empty(&fifo));
    assert(scp1_cdc_rx_destination(&fifo, staging) == dest);

    // Skip a range that crosses the ring end, then verify the remainder.
    assert(tu_fifo_config(&fifo, storage, sizeof storage, 1, false));
    assert(scp1_cdc_rx_skip(&fifo, 256) == 0);
    assert(tu_fifo_write_n(&fifo, expected, 1000) == 1000);
    assert(scp1_cdc_rx_skip(&fifo, 990) == 990);
    assert(tu_fifo_write_n(&fifo, expected, 80) == 80);
    assert(scp1_cdc_rx_skip(&fifo, 50) == 50);
    assert(tu_fifo_read_n(&fifo, readback, sizeof readback) == 40);
    assert(!memcmp(readback, expected + 40, 40));

    dest = scp1_cdc_rx_destination(&fifo, staging);
    assert((dest == staging) == (sizeof staging == sizeof storage));
    memcpy(dest, expected, 17);
    assert(scp1_cdc_rx_skip(&fifo, 256) == 0); // Not committed yet.
    scp1_cdc_rx_commit(&fifo, staging, dest, 17);
    assert(scp1_cdc_rx_skip(&fifo, 0) == 0);
    assert(scp1_cdc_rx_skip(&fifo, 256) == 17);
    assert(tu_fifo_empty(&fifo));

    // A FIFO twice the request size can post the second request before
    // the consumer drains the first one. The first request stays intact.
    uint8_t paired[2 * BLUESCSI_CDC_OUT_BYTES];
    assert(tu_fifo_config(&fifo, paired, sizeof paired, 1, false));
    dest = scp1_cdc_rx_destination(&fifo, staging);
    assert(dest == paired);
    memcpy(dest, expected, sizeof staging);
    scp1_cdc_rx_commit(&fifo, staging, dest, sizeof staging);
    assert(tu_fifo_remaining(&fifo) == sizeof staging);
    dest = scp1_cdc_rx_destination(&fifo, staging);
    assert(dest == paired + sizeof staging);
    memset(dest, 0xa5, sizeof staging);
    assert(tu_fifo_count(&fifo) == sizeof staging);
    assert(tu_fifo_read_n(&fifo, readback, sizeof staging) == sizeof staging);
    assert(!memcmp(readback, expected, sizeof staging));
    scp1_cdc_rx_commit(&fifo, staging, dest, sizeof staging);
    assert(tu_fifo_count(&fifo) == sizeof staging);
    return 0;
}