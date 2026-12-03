#include <assert.h>
#include <string.h>

#include "BlueSCSI_usb_rx_word_copy.h"

int main(void)
{
    _Alignas(4) uint8_t src[72], dst[72];
    uint8_t expected[sizeof dst];
    for (size_t i = 0; i < sizeof src; ++i)
        src[i] = (uint8_t)(i * 37u);

    for (size_t in = 0; in < 4; ++in)
        for (size_t out = 4; out < 8; ++out)
            for (size_t n = 0; n <= 64; ++n)
            {
                memset(expected, 0xa5, sizeof expected);
                memcpy(expected + out, src + in, n);
                memset(dst, 0xa5, sizeof dst);
                scp1_usb_rx_word_copy(dst + out, src + in, n);
                assert(memcmp(expected, dst, sizeof dst) == 0);
            }

    scp1_usb_rx_word_copy(NULL, src, 0);
    return 0;
}