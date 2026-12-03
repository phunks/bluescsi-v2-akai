/* USB-only SCP1 check. Never sends a SCSI CDB. */
#include <libusb.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

enum { CDC_CONTROL = 0, CDC_DATA = 1, EP_OUT = 0x02, EP_IN = 0x82,
       PAYLOAD = 65536,
       HEADER = 16, TIMEOUT = 8000 };

static double seconds(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec / 1e9;
}

static int set_dtr(libusb_device_handle *dev, int on)
{
    return libusb_control_transfer(dev, 0x21, 0x22, on, CDC_CONTROL, NULL, 0, TIMEOUT);
}

static int exchange(libusb_device_handle *dev, unsigned char *request, int length,
                    unsigned char flag)
{
    unsigned char reply[HEADER];
    unsigned char expected[HEADER] = {'S','P','R','1',0,0,0,0,0,0xff,0xff,flag};
    memcpy(expected + 4, request + 4, 4);
    int n = 0;
    const double start = seconds();
    int rc = libusb_bulk_transfer(dev, EP_OUT, request, length, &n, TIMEOUT);
    const double bulk_time = seconds() - start;
    if (rc || n != length)
    {
        fprintf(stderr, "bulk OUT: %s (%d/%d bytes)\n", libusb_error_name(rc), n, length);
        return 1;
    }
    for (int offset = 0; offset < HEADER; offset += n)
    {
        rc = libusb_bulk_transfer(dev, EP_IN, reply + offset, HEADER - offset, &n, TIMEOUT);
        if (rc || n <= 0)
        {
            fprintf(stderr, "bulk IN: %s (%d bytes)\n", libusb_error_name(rc), n);
            return 1;
        }
    }
    if (memcmp(reply, expected, HEADER))
    {
        if (!memcmp(reply, expected, 8) && length > HEADER && reply[8])
            fprintf(stderr, "SCP1 USB diagnostic failed (result=%u); no SCSI command was sent.\n", reply[8]);
        else
            fputs("Unexpected SCP1 USB-only reply; no SCSI command was sent.\n", stderr);
        return 1;
    }
    if (length > HEADER)
        printf("direct bulk: Pico %s %d bytes; host OUT %.3f ms, OUT through ACK %.3f ms\n",
               request[6] == '8' ? "acknowledged without verification" :
               request[6] != 'X' ? "verified" : "acknowledged", length - HEADER,
               bulk_time * 1000, (seconds() - start) * 1000);
    return 0;
}

int main(int argc, char **argv)
{
    static unsigned char request[HEADER + PAYLOAD] = {'S','C','P','1','U','R','X','1'};
    const int discard = argc == 2 && !strcmp(argv[1], "--discard");
    const int ring = argc == 2 && !strcmp(argv[1], "--ring");
    const int ring_dma = argc == 2 && !strcmp(argv[1], "--ring-dma");
    const int ring_pio = argc == 2 && !strcmp(argv[1], "--ring-pio");
    if (argc != 1 && !discard && !ring && !ring_dma && !ring_pio)
    {
        fprintf(stderr, "Usage: %s [--discard | --ring | --ring-dma | --ring-pio]\n", argv[0]);
        return 1;
    }
    libusb_context *ctx;
    int rc = libusb_init(&ctx);
    if (rc)
    {
        fprintf(stderr, "libusb init: %s\n", libusb_error_name(rc));
        return 1;
    }
    libusb_device_handle *dev = libusb_open_device_with_vid_pid(ctx, 0x1209, 0x2023);
    int failed = 1;
    if (!dev)
    {
        fputs("BlueSCSI 1209:2023 not available\n", stderr);
        goto done;
    }
    rc = libusb_claim_interface(dev, CDC_DATA);
    if (rc)
    {
        fprintf(stderr, "claim CDC data interface: %s\n", libusb_error_name(rc));
        goto close;
    }
    rc = set_dtr(dev, 1);
    if (rc)
    {
        fprintf(stderr, "set CDC DTR: %s\n", libusb_error_name(rc));
        goto release;
    }

    const unsigned char mode = ring_pio ? 0x10 : ring_dma ? 0x20 : ring ? 0x40 : 0x80;
    if (ring_pio || ring_dma || ring)
        request[6] = ring_pio ? 'P' : ring_dma ? 'D' : 'G';
    if (discard || !exchange(dev, request, HEADER, mode))
    {
        request[15] = mode; // Diagnostic flag, little endian; target and CDB length are zero.
        for (int i = 0; i < PAYLOAD; ++i)
            request[HEADER + i] = (unsigned char)(mode != 0x80 ? i ^ (i >> 8) : i);
        if (!discard) failed = exchange(dev, request, HEADER + PAYLOAD, 2);
        else
        {
            int n = 0;
            const double start = seconds();
            rc = libusb_bulk_transfer(dev, EP_OUT, request, HEADER + PAYLOAD, &n, TIMEOUT);
            failed = rc || n != HEADER + PAYLOAD;
            if (failed) fprintf(stderr, "bulk OUT: %s (%d/%d bytes)\n", libusb_error_name(rc), n, HEADER + PAYLOAD);
            else printf("discard bulk OUT: %d bytes in %.3f ms (no reply; verify SD byte count)\n",
                        n, (seconds() - start) * 1000);
            // Let the Pico drain its final FIFO bytes before dropping DTR.
            nanosleep(&(struct timespec){.tv_nsec = 200000000}, NULL);
        }
    }
    rc = set_dtr(dev, 0);
    if (rc)
    {
        fprintf(stderr, "clear CDC DTR: %s (SD log may not be written)\n", libusb_error_name(rc));
        failed = 1;
    }
release:
    libusb_release_interface(dev, CDC_DATA);
close:
    libusb_close(dev);
done:
    libusb_exit(ctx);
    return failed;
}