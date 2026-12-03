#include <assert.h>

#include "BlueSCSI_usb_rx_irq_timing.h"

int main(void)
{
    Scp1UsbIrqTiming t = {0};
    scp1_usb_irq_add_interval(20, 23, &t.rearm_us, &t.rearm_max_us);
    scp1_usb_irq_add_interval(30, 31, &t.rearm_us, &t.rearm_max_us);
    assert(t.rearm_us == 4 && t.rearm_max_us == 3);
    scp1_usb_irq_add_interval(UINT32_MAX - 3, 2, &t.rearm_us, &t.rearm_max_us);
    assert(t.rearm_us == 10 && t.rearm_max_us == 6);
    assert(t.short_abort_us == 0 && t.short_abort_max_us == 0);
    return 0;
}