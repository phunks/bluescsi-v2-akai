# BlueSCSI v2 AKAI Firmware
[View source on GitHub](https://github.com/phunks/bluescsi-v2-akai)

This experimental firmware turns a BlueSCSI v2 into a SCSI initiator for an AKAI sampler. A host sends commands over USB CDC; the firmware translates them into AKAI SysEx exchanges over SCSI and returns the results to the host. It is distributed as a patch against a pinned upstream BlueSCSI revision, not as a fork containing the full source tree.

## Build and install

1. Use a BlueSCSI v2 Desktop 50-pin board with an Initiator jumper and an original Raspberry Pi Pico (RP2040). Pico 2 and other board variants are outside this guide's scope.
2. Install Git, `just`, CMake, and an `arm-none-eabi` toolchain. From the repository root, run `just build-pico`. On first use this fetches the pinned BlueSCSI and Pico SDK revisions, applies the AKAI patch, and builds `BlueSCSI_Pico.uf2`. The recipe prints the output path. No VST or host-side tools are required for this build.
3. Back up the sampler's data. Power down before cabling or changing jumpers. Set the board to Initiator mode and follow the [BlueSCSI Initiator guide](https://bluescsi.com/docs/Initiator-Mode) for termination. Set the sampler's **LOCAL SCSI ID** to **6** and remove other initiators from the bus.
4. Write the UF2 to the Pico using BOOTSEL. On the SD card, add or update the following keys in `bluescsi.ini` without duplicating the `[SCSI]` section. Do not enable the optional write flags for the first test; the repository's example INI enables several of them.

```ini
[SCSI]
InitiatorMode=true
InitiatorID=7
InitiatorIdentify=false
InitiatorMSC=false
EnableUSBMassStorage=false
InitiatorAkaiSerial=true
```

### Optional: internal SCSI on the AKAI S2000

The S2000 mainboard has an unpopulated footprint for an internal 50-pin SCSI connector. You can solder a 50-pin header to the board and connect a BlueSCSI v2 Desktop with a 50-pin ribbon cable. See the [AKAI S2000 internal SCSI mod](https://amazingdiy.wordpress.com/2013/01/20/akai-s2000-internal-scsi-mod/) for an example of fitting the header. The article describes the sampler-side modification, not validation of this firmware in an internal installation.

Unplug the sampler before opening it. Before powering on, check pin 1 orientation, the BlueSCSI power supply, and termination for the complete SCSI bus, including any devices connected externally.

## Confirm the connection

After reboot, open the BlueSCSI USB CDC port and send `PING` with an LF terminator. The firmware should answer `AKAI-LIST-1`. This checks the USB endpoint, not the SCSI bus. Then send `LIST` to fetch the sampler's RAM sample list. See the [USB CDC protocol reference](cdc-protocol.md) for framing, capability checks, and feature flags.

The patch was developed for the CD3000XL. The repository also records individual checks on S3000XL OS 1.52 and uses S2000 for comparison; this is not a compatibility guarantee. Treat bulk PCM readback, Sample header editing, and the newer Program lifecycle commands as hardware-unverified. Use disposable RAM data for write tests, avoid concurrent edits from the front panel or other clients, and read the data back after writing.

## Implementation map

| Source file | Responsibility |
| --- | --- |
| `BlueSCSI_initiator.cpp` | Loads the `[SCSI]` flags, claims the CDC endpoint, and calls the AKAI dispatcher from the outer initiator loop. |
| `BlueSCSI_akai_serial.h` | Parses LF-terminated commands, dispatches capability checks and SCSI requests, and manages SDS upload and response buffering. Start at `akaiSerialPoll`. |
| `BlueSCSI_akai_pcm.h` | Reads PCM via SDS, validating packet framing and handshakes. |
| `BlueSCSI_akai_bulk_probe.h` / `BlueSCSI_akai_bulk_read.h` | Implements bulk probe and upload, and the separate bulk read path. |
| `BlueSCSI_akai_loop_clear.h` / `BlueSCSI_akai_sample_edit.h` | Validates loop clearing and applies guarded Sample header edits. |
| `BlueSCSI_akai_program_ops.h` | Validates Program identities and headers and guards Program/Keygroup updates. |
| `BlueSCSI_akai_multi.h` | Reads Multi/Part blocks and guards and verifies partial field writes. |
| `BlueSCSI_akai_global.h` | Validates Global Misc framing, preserves protected bytes, and compares, writes and verifies the 48-byte block. |
| `BlueSCSI_akai_stereo.h` | Resolves sample addresses and verifies updates to stereo partner pointers. |
| `BlueSCSI_platform.h` (RP2MCU) | Declares `platform_usb_reserve_cdc`, which switches CDC ownership between the console and the AKAI dispatcher. |

The AKAI headers are internal implementation files, not a public C++ API. The RP2040 platform patch reserves CDC for protocol traffic so the USB console does not consume commands or interleave log messages with responses. Browse the patched initiator and AKAI headers under **Files** in the generated HTML.

## Generate and test

- `just docs` generates the English HTML in `build/docs/html/index.html`. It requires Doxygen, Git, and `just`, but not the Pico SDK, Graphviz, LaTeX, or sampler hardware. The first run may need network access to fetch BlueSCSI. It uses the same pinned and patched checkout as the firmware build.
- `just test-akai` runs the C++17 host-side protocol tests against the patched source. They exercise packet validation, handshakes and timeouts, and edit guards without hardware. They do not establish sampler or OS compatibility.