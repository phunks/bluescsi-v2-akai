#include <cassert>
#include <cstdio>

#include "BlueSCSI_akai_panel.h"

int main()
{
    uint8_t page[] = {0xf0, 0x47, 0, 0x34, 0x48, 15, 0, 2, 0, 0, 2, 0, 2, 0, 5, 0, 0xf7};
    assert(akaiPanelPageRead[3] == 0x33 && akaiPanelPageValid(page, sizeof(page)));
    assert(!akaiPanelPageValid(page, sizeof(page) - 1));
    page[14] = 16;
    assert(!akaiPanelPageValid(page, sizeof(page)));
    page[14] = 5;
    page[7] = 1;
    assert(!akaiPanelPageValid(page, sizeof(page)));

    enum Scenario { Read, BadReply, Timeout, Disconnect };
    const Scenario scenarios[] = {Read, BadReply, Timeout, Disconnect};
    for (const auto scenario : scenarios)
    {
        uint8_t reply[15] = {};
        size_t count = 0;
        const char *error = nullptr;
        unsigned requests = 0;
        auto exchange = [&](const uint8_t *request, size_t length) {
            ++requests;
            assert(length == sizeof(akaiPanelRead) && !memcmp(request, akaiPanelRead, length));
            if (scenario == Timeout) return -5;
            memcpy(reply, akaiPanelReply, sizeof(akaiPanelReply));
            reply[12] = 2;
            reply[14] = scenario == BadReply ? 0 : 0xf7;
            count = sizeof(reply);
            return 0;
        };
        const int status = akaiReadPanelMode(reply, count, error, exchange, [&] { return scenario != Disconnect; });
        assert(status == (scenario == Timeout ? -5 : 0));
        assert(requests == unsigned(scenario != Disconnect));
        if (scenario == BadReply) assert(error && !strcmp(error, "invalid-panel-mode-reply"));
        else if (scenario == Disconnect) assert(error && !strcmp(error, "disconnected"));
        else assert(!error);
        if (scenario == Read)
        {
            uint8_t mode;
            assert(akaiPanelDecode(reply, count, mode) && mode == 2);
        }
    }
    std::puts("AKAI panel reads passed");
}