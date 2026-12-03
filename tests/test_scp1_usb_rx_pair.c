#include <assert.h>

#include "BlueSCSI_usb_rx_pair.h"

int main(void)
{
    // Two pairs in a 256-byte CDC request, including a full first packet
    // followed by a short packet or a ZLP in the second slot.
    for (uint16_t pair = 0; pair < 256; pair += 128)
    {
        assert(scp1_usb_rx_pair_buffer(pair) == 0);
        assert(scp1_usb_rx_pair_buffer(pair + 64) == 1);
    }

    for (uint16_t len = 0; len <= 64; ++len)
        for (uint16_t pid = 0; pid <= 0x2000; pid += 0x2000)
        {
            assert(scp1_usb_rx_pair_second_ready(0x8000u | pid | len));
            assert(!scp1_usb_rx_pair_second_ready(0x0400u | pid | len));
            assert(!scp1_usb_rx_pair_second_ready(0x8400u | pid | len));
            assert(!scp1_usb_rx_pair_second_ready(pid | len));
        }
    return 0;
}