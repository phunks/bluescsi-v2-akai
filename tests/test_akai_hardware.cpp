#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>

#include "BlueSCSI_akai_hardware.h"

int main()
{
    // Captured read-only STAT from the connected sampler; 24 MiB of addressable sample RAM.
    uint8_t reply[] = {0xf0, 0x47, 0, 1, 0x48, 0x34, 0x10, 0x6e, 7, 0x68, 7,
                       0, 0, 0, 6, 0, 0x78, 0x77, 5, 0, 0xf7};
    char output[256];
    auto expect = [&](size_t size, const char *expected) {
        assert(akaiHardwareReport(reply, size, output, sizeof(output)) == strlen(expected));
        assert(!strcmp(output, expected));
    };
    expect(sizeof(reply), "OK {\"sample_ram_total_bytes\":25165824,\"sample_ram_free_bytes\":24901632,"
                         "\"stat_version_raw\":[52,16],\"boards\":{\"eb16\":\"unknown\",\"ib304f\":\"unknown\","
                         "\"ibm208p\":\"unknown\",\"simm\":\"unknown\",\"flash_rom\":\"unknown\"}}\n");
    assert(!akaiHardwareReport(reply, sizeof(reply), output, 16));
    expect(0, "ERR invalid-stat-reply\n");
    expect(sizeof(reply) - 1, "ERR invalid-stat-reply\n");
    reply[19] = 0xf7;
    expect(sizeof(reply) - 1, "ERR unsupported-stat-layout\n");
    reply[19] = 0;
    reply[3] = 2;
    expect(sizeof(reply), "ERR invalid-stat-reply\n");
    reply[3] = 1;
    reply[18] = 0x80;
    expect(sizeof(reply), "ERR invalid-stat-reply\n");
    reply[18] = 7;
    expect(sizeof(reply), "ERR invalid-stat-counters\n");
    reply[18] = 5;
    reply[9] = 0x7f;
    expect(sizeof(reply), "ERR invalid-stat-counters\n");
    puts("Akai hardware report, STAT framing and RAM counter checks passed");
}