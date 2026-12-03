#include <assert.h>
#include "BlueSCSI_cdc_rx_slots.h"

int main(void)
{
    scp1_cdc_rx_slots_t slots = {0};
    enum { slot_bytes = BLUESCSI_CDC_OUT_BYTES, published = slot_bytes + 16 };
    uint8_t storage[2 * slot_bytes], output[2 * slot_bytes];
    uint8_t* first = scp1_cdc_slots_tail(&slots, storage);
    assert(first == storage);
    memset(first, 0x12, 16);
    assert(!scp1_cdc_slots_available(&slots));
    scp1_cdc_slots_commit(&slots, 16);
    uint8_t* next = scp1_cdc_slots_tail(&slots, storage);
    assert(next == storage + slot_bytes);
    scp1_cdc_slots_commit(&slots, 0);
    assert(scp1_cdc_slots_tail(&slots, storage) == next);
    memset(next, 0x34, slot_bytes);
    scp1_cdc_slots_commit(&slots, slot_bytes);
    assert(slots.count == 2 && scp1_cdc_slots_available(&slots) == published);
    assert(scp1_cdc_slots_read(&slots, storage, output, 10) == 10);
    assert(slots.count == 2 && scp1_cdc_slots_available(&slots) == published - 10);
    assert(scp1_cdc_slots_read(&slots, storage, output + 10, published - 10) == published - 10);
    for (unsigned i = 0; i < published; ++i) assert(output[i] == (i < 16 ? 0x12 : 0x34));
    assert(!slots.count && scp1_cdc_slots_tail(&slots, storage) == first);

    scp1_cdc_slots_commit(&slots, 16);
    assert(scp1_cdc_slots_read(&slots, storage, output, 1) == 1);
    next = scp1_cdc_slots_tail(&slots, storage);
    scp1_cdc_slots_flush(&slots);
    assert(!scp1_cdc_slots_available(&slots) && scp1_cdc_slots_tail(&slots, storage) == next);
    scp1_cdc_slots_commit(&slots, 2);
    assert(scp1_cdc_slots_read(&slots, storage, output, sizeof output) == 2);
    assert(output[0] == 0x34 && output[1] == 0x34);

    // A completion during the copy can publish the other slot. Merging
    // the reader's progress must preserve that new completion.
    scp1_cdc_slots_commit(&slots, 16);
    scp1_cdc_rx_slots_t snapshot = slots;
    next = scp1_cdc_slots_tail(&slots, storage);
    memset(next, 0x56, 8);
    scp1_cdc_slots_commit(&slots, 8);
    assert(scp1_cdc_slots_read(&snapshot, storage, output, 16) == 16);
    slots.head = snapshot.head;
    slots.offset = snapshot.offset;
    slots.count -= 1 - snapshot.count;
    assert(scp1_cdc_slots_read(&slots, storage, output, sizeof output) == 8);
    for (unsigned i = 0; i < 8; ++i) assert(output[i] == 0x56);
}