# BlueSCSI v2 AKAI Firmware
[View source on GitHub](https://github.com/phunks/bluescsi-v2-akai)

[Rust client API reference](https://phunks.github.io/bluescsi-v2-akai/rust/bluescsi_akai_client/)

This experimental firmware turns a BlueSCSI v2 into a SCSI initiator for an AKAI sampler. It is distributed as a patch against a pinned upstream BlueSCSI revision, not as a fork containing the full source tree.

## USB serial is the connection; SCP1 is a protocol

```text
Host <── USB CDC (one serial port) ──> BlueSCSI <── physical SCSI ──> AKAI sampler
```

- **SCP1:** The host builds the SCSI commands. Both commands and raw PCM travel in binary SCP1 frames over USB serial; BlueSCSI executes the commands on the physical SCSI bus. PCM is not hex encoded.
- **AKAI text commands:** The host sends commands such as `LIST` on that same serial port. BlueSCSI handles the AKAI SysEx exchanges on the host's behalf.
- **Hybrid:** The serial port starts in AKAI text mode. Use `SCP1BEGIN` for a normal SCP1 session, or `SCP1WRITE` for a temporary handoff that sends only the upload's PCM over SCP1. Both use the same port.

**`InitiatorAkaiCdcText` enables the AKAI text-command handler, not the USB serial port.** With `InitiatorScsiBridge=true`, setting `InitiatorAkaiCdcText=false` still leaves the serial port available and makes it accept binary SCP1 immediately.

The former `InitiatorAkaiSerial` key is still accepted when `InitiatorAkaiCdcText` is absent. If both are present, the new key takes precedence. Use the former key if you are keeping an older UF2 that predates the rename.

## Build and install

1. Use a BlueSCSI v2 Desktop 50-pin board with an Initiator jumper and an original Raspberry Pi Pico (RP2040). Pico 2 and other board variants are outside this guide's scope.
2. Install Git, `just`, CMake, and an `arm-none-eabi` toolchain. Run `just build-pico-release`; the release recipe enables SCP1 streaming reads without extra flags. On first use it fetches the pinned BlueSCSI and Pico SDK revisions, applies the AKAI patch, and builds `BlueSCSI_Pico.uf2`. The recipe prints the output path. No VST or host-side tools are required for this build. When using a tagged release UF2, start with the Rust client and tools from the same repository tag.
3. Back up the sampler's data. Power down before cabling or changing jumpers. Set the board to Initiator mode and follow the [BlueSCSI Initiator guide](https://bluescsi.com/docs/Initiator-Mode) for termination. Set the sampler's **LOCAL SCSI ID** to **6** and remove other initiators from the bus.
4. Write the UF2 to the Pico using BOOTSEL. On the SD card, add or update the keys below in `bluescsi.ini` without duplicating the `[SCSI]` section, then reboot the BlueSCSI.

```sh
just build-pico-release
```

### AKP import wait profiling (original Pico)

`just build-pico-import-profile` builds a separate UF2 with the release settings
and the diagnostic overlay. It leaves the normal UF2 and checkout untouched.
The overlay does not change polling intervals, timeouts, or write ordering.
Use the usual Hybrid INI settings. Keep the previous UF2 for rollback.

While idle in CDC text mode, `AKPROF START` clears counters and begins a
measurement; it replies `OK AKPROF-1`. `AKPROF` stops counting and returns
one line without issuing any SCSI command. The matching Akai Loop Sampler
automatically adds the profile to the successful AKP import log. Older firmware
without the command still uses the regular import path.

Each `AKPROF-1 us` row (`setup`, `kadd`, `kset`, `pdat`, `kdat`, `xset`) has
`commands,exchanges,polls,chunks,total,send,first,tail,delay`. Times are cumulative
microseconds. `first` is the wait until the first nonempty poll (or until the
wait ends if there is no reply); `tail` runs from that poll through the end of
the reply. `delay` measures the existing sleep calls and is already included in
the wait times. Internal reads by a guarded write are charged to that write's
row, not to the standalone `pdat`/`kdat` rows. The first-reply time includes SCSI
and polling latency; it is not a direct measurement of sampler CPU time.

Start with this **Hybrid** configuration from
[`bluescsi-akai.example.ini`](https://github.com/phunks/bluescsi-v2-akai/blob/main/bluescsi-akai.example.ini). It provides both
AKAI text features and SCP1 on one USB port. For clients that expect binary
SCP1 immediately, use [`bluescsi-passthrough.example.ini`](https://github.com/phunks/bluescsi-v2-akai/blob/main/bluescsi-passthrough.example.ini) instead. The release ZIP also includes both INI files.

```ini
[SCSI]
InitiatorMode=true
InitiatorID=7
InitiatorIdentify=false
InitiatorMSC=false
EnableUSBMassStorage=false
InitiatorScsiBridge=true
InitiatorScsiBridgePIO=true
InitiatorAkaiCdcText=true
Debug=false
```

| Connection mode | `InitiatorScsiBridge` | `InitiatorAkaiCdcText` | How to connect |
| --- | --- | --- | --- |
| SCP1 only | `true` | `false` | `Scp1Client::connect`; for the VST client, `AKAI_SCP1_TARGET=6` without `AKAI_SCP1_HYBRID=1` |
| Hybrid | `true` | `true` | Starts in AKAI text mode. For a normal SCP1 session, `Scp1Client::connect_hybrid` sends `SCP1BEGIN` before binary probes; for the VST client, set `AKAI_SCP1_TARGET=6 AKAI_SCP1_HYBRID=1` or enable **Hybrid** in the standalone settings |
| AKAI CDC text only | `false` | `true` | AKAI CDC tools, not `Scp1Client` |

Keep `InitiatorScsiBridgePIO=true` for SCP1 streaming reads and split-control uploads. In Hybrid mode, setting only `AKAI_SCP1_TARGET=6` in the VST client sends a binary probe before the switch and can time out.

### Optional: internal SCSI on the AKAI S2000

The S2000 mainboard has an unpopulated footprint for an internal 50-pin SCSI connector. You can solder a 50-pin header to the board and connect a BlueSCSI v2 Desktop with a 50-pin ribbon cable. See the [AKAI S2000 internal SCSI mod](https://amazingdiy.wordpress.com/2013/01/20/akai-s2000-internal-scsi-mod/) for an example of fitting the header. The article describes the sampler-side modification, not validation of this firmware in an internal installation.

Unplug the sampler before opening it. Before powering on, check pin 1 orientation, the BlueSCSI power supply, and termination for the complete SCSI bus, including any devices connected externally.

## Choose a path by operation

Start with Hybrid unless your client needs binary SCP1 as soon as the port opens.

| Operation | Hybrid | SCP1 only |
| --- | --- | --- |
| Check the connection and list RAM samples | Send `PING` then `LIST`, or use `AkaiTextClient::list_samples()` for the list. | Use `Scp1Client::connect_metadata(port, 6)` then `list_samples()`. |
| Read the XL panel mode and page | Use `AkaiTextClient::panel_state()` while still in text mode. It reads the page only in plain Single/Multi. | Use `Scp1Client::connect_metadata(port, 6)` then `panel_state()`. SCP1 can also read supported Program Edit pages. |
| Download PCM | Use `Scp1Client::connect_hybrid(port, 6)` then `download_pcm()`. | Use `Scp1Client::connect(port, 6)` then `download_pcm()`. |
| Upload PCM | Start in text mode. Use `AkaiTextClient::prepare_split_append()` then `append_split_prepared()` for an upload with full PCM readback verification. | The recommended split-control upload needs Hybrid. Direct SCP1 upload APIs are deprecated. |

For a normal SCP1 session entered with `SCP1BEGIN`, finish Bulk mode, drop DTR,
close, and reopen the port to return to text. For a
[split-control upload](cdc-protocol.md), do
not send `SCP1BEGIN`: `SCP1WRITE` prepares the sample header and switches to
SCP1 for PCM writes only. The final successful reply returns the port to text
without reopening it.

## Confirm the connection

For a read-only SCP1 connection check, use `Scp1Client::connect_metadata` (SCP1 only) or `Scp1Client::connect_hybrid_metadata` (Hybrid), then run `list_samples()` with the sampler powered on. The connection probe checks SCP1 without selecting the sampler or probing PCM streaming; listing checks the SCSI path without writing sample data.

For AKAI CDC text mode, send `PING` followed by LF and check for `AKAI-LIST-1`, then send `LIST` to fetch the sampler's RAM sample list. These commands also work on a fresh Hybrid connection before switching, but not in SCP1-only mode. When AKAI CDC is enabled, its write and delete features are enabled by default; set their individual flags to `false` if not needed. See the [USB CDC protocol reference](cdc-protocol.md) for framing, capability checks, and feature flags.

The [hardware test guide](bluescsi-akai-roundtrip.md) starts with the recommended Hybrid split-control upload and records the older 64 KiB direct SCP1 measurement separately from the AKAI text feature tests. Recorded results apply only to the tested setups. Use disposable RAM data for write tests, avoid concurrent edits from the front panel or other clients, and read the data back after writing.

## Implementation map

| Source file | Responsibility |
| --- | --- |
| `BlueSCSI_initiator.cpp` | Loads the `[SCSI]` flags, reserves CDC for protocol traffic, and dispatches to the SCP1 bridge or AKAI CDC handler. |
| `BlueSCSI_scsi_bridge.h` | Parses SCP1 frames, executes SCSI commands, and returns status and data to the host. |
| `BlueSCSI_akai_serial.h` | Parses LF-terminated commands, dispatches capability checks and SCSI requests, and manages SDS upload and response buffering. Start at `akaiSerialPoll`. |
| `BlueSCSI_akai_panel.h` | Defines the read-only panel register requests and validates `MODE` and `MODEPAGE` replies. |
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

### USB-only CDC IN benchmark (RP2040 Pico)

With `SCP1_WIDE_DATA_IN=ON` and `SCP1_USB_IN_SLOTS_TEST=ON`, the
`usb-in` command checks a fixed 64 KiB response without selecting SCSI.
It is a diagnostic for the USB link, not a sampler transfer benchmark; use
the [direct SCP1 round-trip test](bluescsi-akai-roundtrip.md)
to verify a real write and readback.
Use the SCP1 passthrough INI, with `InitiatorScsiBridgeTiming=false`, and keep
the other build options and the Mac USB port unchanged between runs:

| Variant | `SCP1_USB_IN_256` | `SCP1_USB_IN_SLOTS_DIRECT` |
| --- | --- | --- |
| 64-byte FIFO control | OFF | OFF |
| A0: 256-byte FIFO requests | ON | OFF |
| A: direct 2 KiB requests | OFF | ON |
| A-noZLP: A without ZLPs between slots | OFF | ON, plus `SCP1_USB_IN_SLOTS_NO_ZLP=ON` |

The standard `just build-pico-release` build uses A0 (`SCP1_USB_IN_256=ON`):
CDC IN requests can carry up to 256 bytes, but USB packets are still at most
64 bytes. A0 requires the generated CDC driver provided by the release's
`SCP1_USB_OUT_BYTES=1024` setting. For a 64-byte control or other diagnostic
variants, use `just build-pico` with explicit CMake options instead.

Direct mode submits each diagnostic body slot to CDC IN without copying it
through the TX FIFO. The `SPR1` header still uses the FIFO. Direct mode does
not change the byte stream or the regular SCP1 and PCM transfer paths.

```sh
python3 tools/bluescsi_akai_passthrough.py /dev/cu.usbmodem1234561 usb-in
```

Replace the port with your Pico's port. Compare the median of several runs
per variant. The reported time excludes the capability probe and payload
verification; each successful run verifies all 65,536 bytes.

### Local checks

- `just docs` generates the English HTML in `build/docs/html/index.html`. It requires Doxygen, Git, and `just`, but not the Pico SDK, Graphviz, LaTeX, or sampler hardware. The first run may need network access to fetch BlueSCSI. It uses the same pinned and patched checkout as the firmware build.
- `just test-akai` runs the C++17 host-side protocol tests against the patched source. They exercise packet validation, handshakes and timeouts, and edit guards without hardware. They do not establish sampler or OS compatibility.
- `cargo test --manifest-path rust/akai-client/Cargo.toml` runs the Rust client tests, including protocol tests with simulated responses. It does not exercise an attached sampler or a running UF2.