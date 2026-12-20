# BlueSCSI v2 AKAI Firmware

**Firmware documentation:** Start with the [quick start and firmware overview](docs/firmware.md) or the [USB CDC protocol reference](docs/cdc-protocol.md). Run `just docs` to generate the HTML manual and source reference at `build/docs/html/index.html`.

**GitHub Pages:** [Firmware manual (C++)](https://phunks.github.io/bluescsi-v2-akai/) · [Rust client API](https://phunks.github.io/bluescsi-v2-akai/rust/bluescsi_akai_client/)

**For client developers:** See the Rust [`bluescsi-akai-client` crate](rust/akai-client/README.md). Use `Scp1Client` for PCM downloads over SCP1, and `AkaiTextClient` for AKAI text operations and split-control PCM uploads. Both clients support sample metadata.

This experimental firmware patch uses a BlueSCSI v2 (2023.9a or later) as a SCSI initiator to control AKAI samplers from a computer over USB CDC serial. You do not need a VST plug-in, Rust, or the host CLI to build the firmware. See `LICENSE` for the upstream license.

## Verified SCP1 streaming read results

On S3200XL OS 2.00, Python Hybrid `benchmark` with CP64 streaming reads, a 2 MiB sampler window and pipeline 4 read a resident mono sample 10 times with **Decode A** (an experimental Pico patch, not merged into `main` and not included in the normal release UF2). The median for the 1,119,344-byte short sample was **1819.91 ms** (**600.64 KiB/s**); the 2,141,380-byte long sample (2 MiB + 44,228 bytes, 1,070,690 frames) had a median of **3481.67 ms** (**600.63 KiB/s**). Every trial matched the reference PCM. The long 10-run session recorded 440 commands with zero failed or interrupted commands, 10,120/10,120 immediate restarts, and no PCM transmit-frame wait. The baseline Pico build with the same P4 settings had a 10-run short-sample median of **1823.27 ms** (**599.53 KiB/s**).

The normal `--fast-read` preset remains a 512 KiB sampler window with CP32 and pipeline 2; uploads still default to split control, and this experiment adds no Rust client or app support. See the [S3200XL Decode A results](docs/bluescsi-akai-roundtrip.md#s3200xl-os-200-decode-a-streaming-read-comparison), [reproduction commands](docs/bluescsi-akai-roundtrip.md#reproduce-the-decode-a-benchmark), and [CP64/window notes](docs/bluescsi-akai-roundtrip.md#experimental-1-mib-and-2-mib-sampler-windows).

## Verified SCP1 round trip

In one RP2040 hardware run, the now-deprecated `Scp1Client::append_sample()` wrote **64 KiB of PCM** to a new slot and verified the header and every PCM byte on readback in **517.382 ms**. That time includes the append's preflight, Bulk setup and exit, and verified readback, but not the initial connection. It is not a measurement of split-control upload, a one-way transfer rate, or a benchmark of the release UF2. See the [hardware round-trip guide](docs/bluescsi-akai-roundtrip.md#historical-direct-scp1-append-measurement) for the build and measurement details.

## SCP1 passthrough quick start

**USB CDC is the serial connection; SCP1 is the binary protocol on it.** The host sends SCSI commands and raw PCM over that one USB port, and BlueSCSI executes the commands on the physical SCSI bus to the sampler.

Use a UF2 built with `just build-pico-release` from this revision. It includes SCP1 streaming reads for the Rust client without extra build flags. Merge [`bluescsi-akai.example.ini`](bluescsi-akai.example.ini) into `bluescsi.ini` on the SD card for **Hybrid** (AKAI text and SCP1), then reboot. Use [`bluescsi-passthrough.example.ini`](bluescsi-passthrough.example.ini) instead if your client expects **SCP1 only**. Use a dedicated SCSI bus with no other initiators: a failed transfer can reset the bus.

Run `list_samples()` first to check the sampler without writing. For PCM downloads, use `Scp1Client::download_pcm()`. For PCM uploads, start in Hybrid text mode and use `AkaiTextClient::prepare_split_append()` followed by `append_split_prepared()`, without sending `SCP1BEGIN`. See the [firmware guide](docs/firmware.md#choose-a-path-by-operation) for the mode settings and which client to use for each operation.

For a read-only check of the bridge in **SCP1-only** mode without the Rust client, replace the example port with your BlueSCSI CDC port:

```sh
python3 tools/bluescsi_akai_passthrough.py /dev/cu.usbmodem1234561 list
```

The Python check is not a test of the Rust client's streaming round trip. Leave `InitiatorScsiBridgePIO=true` for `akai-client`; SD-card timing logs (`InitiatorScsiBridgeTiming=true`) are optional diagnostics.

## Get the source and apply the patch

This repository keeps AKAI support in `patches/bluescsi-akai.patch`. It does not include the BlueSCSI v2 source or its commit history. With Git and `just` installed, run the following from the repository root:

```sh
just setup-bluescsi
```

On the first run, this clones the official [BlueSCSI-v2](https://github.com/BlueSCSI/BlueSCSI-v2) repository into `ext/bluescsi-v2/`, checks out the commit pinned by `upstream_rev` in `justfile`, and applies the patch to the clone's index and working tree without creating a commit. Git does not track `ext/` or `build/`.

If the same patch is already applied, the recipe reuses the clone. If it finds other changes, it stops without overwriting them. Set `https_proxy` when running the recipe if you need a proxy.

## Hardware

- This guide targets a 50-pin BlueSCSI v2 Desktop that can be configured for Initiator mode, paired with an original Raspberry Pi Pico (RP2040). The upstream Desktop PCB design is marked `BlueSCSI V2 - 2023.10a`.
- `2023.10a` is a marking from the upstream PCB design. It does not establish the minimum supported board revision or confirm that this standalone firmware build has been tested on that board. Verify that you have a BlueSCSI **v2**, the correct Pico model, and an Initiator jumper. The Pico 2 and other models are outside the scope of this guide.

### AKAI sampler compatibility

**The standard hardware write suite has passed on the S2000, S3200XL, and CD3000XL.** These results cover only the suite's tested operations, not every feature or bit-for-bit restoration of every Sample header. **The EB-16 effects board and IB-304F expansion board have not been tested.** Start with read-only commands such as `LIST` and use disposable RAM data for any write tests.

| Model | Approx. introduction | Sampler generation | Display and hardware notes | Firmware test status |
| --- | --- | --- | --- | --- |
| S3000 / S3200 (non-XL) | 1993 | Original 3000 series; earlier DSP generation | Large LCD and eight individual outputs; the S3200 adds built-in effects. | Likely candidates; untested |
| S2000 | 1995 | XL-era architecture; related to the S3000XL and S3200XL | Two-line LCD and stereo output as standard; optional expansion adds individual outputs. | Tested |
| S3000XL | Mid-1990s | XL series; later DSP generation | Large graphic LCD and eight individual outputs. Check the specific unit for digital I/O and fitted options. | Likely candidate; untested |
| CD3000XL | Mid-1990s | XL series | Rack sampler with a built-in CD-ROM drive. | Tested |
| S3200XL | Mid-1990s | XL series; later DSP generation | Large graphic LCD; the XL counterpart to the original S3200, not the same sampler. | OS 1.50 and 2.00 (`STAT`): all seven write stages passed and automatic Single → Multi verified by readback. [Sample header differences recorded; audio not tested](docs/bluescsi-akai-roundtrip.md#s3200xl-validation-checklist). |


Tried another sampler, OS version, or BlueSCSI setup? [Please share your hardware test results](docs/bluescsi-akai-roundtrip.md#verified-hardware-runs), even if only some stages ran or passed.

Some listeners describe the original S3200 as fuller or rougher and the S3200XL as cleaner. Those are subjective impressions, not compatibility criteria. When buying either used, check the display backlight, power supply, and installed options; also account for the weight of the rack unit.

## Build

Building requires CMake and an embedded Arm toolchain such as `arm-none-eabi-gcc`. See the upstream `BUILDING.md` for toolchain details. `just build-pico` fetches the Pico SDK and its submodules into `ext/pico-sdk/` on the first run and reuses them on subsequent runs. The SDK version is pinned by `pico_sdk_tag` and `pico_sdk_rev` in `justfile`. You need a network connection to fetch missing dependencies.

```sh
just setup-pico-sdk  # Optional: fetch the SDK ahead of time.
just build-pico-release # Build the same configuration used for GitHub Releases.
```

The output is `build/firmware/<upstream-commit>/<sdk-tag>/BlueSCSI_Pico.uf2`. If you set `PICO_SDK_PATH`, the build uses that SDK without fetching one and writes `build/firmware/<upstream-commit>/BlueSCSI_Pico.uf2` instead.

### AKAI text mode: SDS waveform reads

`PCMCAPS` returns `AKAI-PCM-1`. With Initiator ID 7, `PCM iioooooooocccc` reads a RAM Sample. All fields are hexadecimal: `ii` is the list index, `oooooooo` the starting frame, and `cccc` the frame count (1–800). The firmware uses `RSPACK` and the SDS receive handshake and returns `OK ` followed by hex-encoded, signed 16-bit little-endian PCM. This does not modify the Sample or require any write options. `just test-akai` covers packet validation and timeout handling on the host.

### AKAI text mode: Bulk waveform reads

Set `InitiatorAkaiBulkRead=true` under `[SCSI]` to enable `BPCM iioooooooocccc` on Initiator ID 7. `BULKREADCAPS` then returns `AKAI-BULK-READ-1`. The arguments have the same format as `PCM`, but allow **1–2048 frames**. Use `LIST` and `SDAT` to check the list index and Sample length before requesting a range. `PCM`, `BNHD`, and `BDAT` are unchanged.

The firmware sends `RSPACK` in Bulk mode (`09 00 01 01 00 00`). Only if the 24-bit response to `0D 00 00 00 00 80` equals the requested byte count (`2 × frame count`) does it read chunks of up to 2048 bytes with `0E 00 len.h len.m len.l 80`. It returns `OK <PCM hex>` only after successfully restoring normal mode. It does not convert byte order, send SDS ACK/CANCEL, return partial data, retry, or fall back automatically.

`0E … 80` comes from static analysis of ReCycle; the startup sequence follows `lakai_get_sample` and `sendrecv_scsimidi2` in Lakai 0.1. Use the [hardware comparison against SDS](docs/bluescsi-akai-roundtrip.md#compare-bulk-reads-with-sds) to check behavior and PCM byte order on your model and OS. CAPS indicates firmware capability and does not guarantee that a connected sampler supports the operation.

If you are migrating from the old layout, move matching clones to `ext/bluescsi-v2/` and `ext/pico-sdk/` to avoid fetching them again. The CMake cache retains the old paths and cannot be reused, so move the old `build/firmware/<upstream-commit>/` directory aside before building.

## Update the upstream BlueSCSI revision

The following example tries upstream `main`. Pass the full resolved commit SHA to `just`. The checkout path is fixed, so move the existing `ext/bluescsi-v2/` aside first. Build output is stored by commit and can be kept. To try a release tag, use the SHA of the upstream commit it points to.

```sh
rev=$(git ls-remote --exit-code https://github.com/BlueSCSI/BlueSCSI-v2.git refs/heads/main | cut -f1)
just setup-bluescsi "$rev" && just test-akai "$rev" && just build-pico "$rev"
```

If the patch does not apply, create a separate working clone under `ext/` and adapt the changes to the target upstream commit. Stage the changes, including new files, in that clone and generate the patch with `git diff --cached --binary --full-index HEAD`. Review the result before replacing `patches/bluescsi-akai.patch`. You do not need to commit in the upstream clone.

Update the default `upstream_rev` in `justfile` only after building and testing the new version on hardware. If upstream changes its SDK, update both `pico_sdk_tag` and `pico_sdk_rev`, move `ext/pico-sdk/` aside, and run `just setup-pico-sdk`. Even when replacing a patch for the same commit, move the old BlueSCSI clone aside and recreate it with `just setup-bluescsi`. Flashing an official UF2 over this firmware removes AKAI support.

## SD card and first startup

1. Save the sampler's data and power off before setting jumpers and termination according to the [BlueSCSI Initiator instructions](https://bluescsi.com/docs/Initiator-Mode). This experimental firmware uses **SCSI ID 7 for BlueSCSI and LOCAL SCSI ID 6 for the AKAI**. Disconnect any other initiators on the same bus.
2. Use [`bluescsi-akai.example.ini`](bluescsi-akai.example.ini) for Hybrid, or [`bluescsi-passthrough.example.ini`](bluescsi-passthrough.example.ini) for SCP1 only. Merge the selected settings into the SD card's `bluescsi.ini` without duplicating `[SCSI]`. `InitiatorAkaiCdcText=true` enables the AKAI text features (including writes and deletes); set an individual `InitiatorAkai…=false` to disable a feature. If you previously relied on omitted flags to disable features, set them explicitly to `false` before upgrading. For UF2s that predate the rename, use `InitiatorAkaiSerial` instead; older versions may also require explicit `true` feature flags.
3. Verify the board is supported before flashing the UF2 with the Pico's BOOTSEL mode. After rebooting, follow the [SCP1 connection check](#scp1-passthrough-quick-start) for direct transfers. For AKAI text mode only, send `PING` followed by a newline to check USB, then `LIST` to check communication with the sampler. These text commands do not work in SCP1-only mode.

With `InitiatorAkaiLoopWrite=true`, the firmware supports `TRIMCAPS` and `TSET` in addition to `LOOPCAPS` and `SSET`. `TRIMCAPS` returns `AKAI-TRIM-1`. `TSET` validates and sends the playback range from the Sample header without retransferring PCM. The host should verify the target header before writing and read it back afterward.

With the same setting, `CLEARCAPS` returns `AKAI-LOOP-CLEAR-1`. `CSET` uses the `SSET` Sample header format and accepts only a header with Loop 1 cleared: loop count zero, non-looping playback, and zero dwell in every loop slot. The host should check that the other loop slots are unused and preserve unrelated fields such as playback range. Existing `SSET` and `TSET` restrictions still apply.

## Create, rename, and delete RAM Programs (AKAI text mode)

Run these commands from the repository root and set `PORT` to your serial device. Omit `--apply` for a read-only preflight. Save the sampler's data first, and do not edit RAM from the sampler or another application during the operation.

```sh
PORT=/dev/cu.usbmodem1234561
TOOL="$PWD/tools/bluescsi_akai_program_ops.py"
python3 "$TOOL" "$PORT" create 'MY KIT' --template 'BASE KIT' --apply
python3 "$TOOL" "$PORT" add-keygroup 'MY KIT' --apply
python3 "$TOOL" "$PORT" rename 'MY KIT' 'KIT 02' --apply
python3 "$TOOL" "$PORT" delete 'KIT 02' --apply
```

Creation uses an existing Program's header and Keygroup 0 as a read-only template for a new single-Keygroup Program with no Samples assigned. The template may have multiple Keygroups. Renaming changes only the name in the Program header. Deletion removes the Program and its Keygroups, not the Samples. The CLI reads back each write and does not retry or restore automatically on a mismatch. A failed creation can leave an incomplete Program in RAM.

### USB CDC API for control applications

Commands are LF-terminated and arguments use lowercase hexadecimal. Names are 12 bytes of [Akai character codes](https://lakai.sourceforge.net/docs/s1000_sysex.html), padded with spaces (`0a`). An index is a zero-based position in the most recent `PLIST`, not a MIDI Program number.

The 41 allowed name characters are digits, space, uppercase `A–Z`, and `# + - .`. The symbols have hex codes `25 26 27 28`, respectively. The CLI rejects explicitly supplied lowercase names rather than converting them to uppercase.

| Operation | CAPS and INI settings | Command |
| --- | --- | --- |
| Create by name | `PNEWCAPS` → `AKAI-PNAME-NEW-1` / `InitiatorAkaiWorkCreate=true` | `PNEW <192-byte Program header, expanded low nibble first and hex-encoded>` → read back → `KNEW <empty Keygroup header in the same format>` |
| Append a Keygroup | `KADDCAPS` → `AKAI-KADD-1` / `InitiatorAkaiKeygroupAdd=true` | `KADD <1-byte index + 1-byte original count + 12-byte current name>` |
| Delete one Keygroup | `KDELCAPS` → `AKAI-KDEL-1` / `InitiatorAkaiKeygroupDelete=true` | `KDEL <1-byte index + 1-byte original count + 1-byte Keygroup index + 2-byte block address + 12-byte current name>` |
| Rename | `PRENCAPS` → `AKAI-PREN-1` / `InitiatorAkaiProgramWrite=true` | `PREN <1-byte index + 12-byte current name + 12-byte new name>` (`PHEADER 0x28`) |
| Delete | `PDELCAPS` → `AKAI-PDEL-1` / `InitiatorAkaiProgramDelete=true` | `PDEL <1-byte index + 12-byte current name>` (`DELP 0x12`) |

Each command acknowledges success with `OK f04700164800f7`. Do not rely on the ACK alone: read back `PLIST` and, when needed, `PDAT` and `KDAT`. The firmware fetches `PLIST` immediately before `PNEW`, `PREN`, and `PDEL` to reject name collisions, name/index mismatches, ambiguous duplicate names, and deletion of the last Program. It rejects `PNEW` when there are already 254 or more Programs to avoid colliding with reserved creation indices. `NEWCAPS` and `SDEL` are unchanged.

Protocol references: [Lakai S1000 SysEx specification (PDATA and DELP)](https://lakai.sourceforge.net/docs/s1000_sysex.html) and [s3ked S3000 extended frame definitions (PHEADER)](https://github.com/lentferj/s3ked/blob/665e855c45da9fe8102328961503f3282311862a/s3k/messages.py).

`add-keygroup` appends an unassigned Keygroup to a Program with 1–98 Keygroups, using the last Keygroup's settings. It updates the old last Keygroup's link but leaves existing Zone assignments unchanged. The hardware test command `lifecycle` takes two unused names, creates a Program, appends a Keygroup, changes and restores the note range of Keygroup 1, renames the Program, and deletes the Program it created.

```sh
python3 "$TOOL" "$PORT" lifecycle 'KG TEST' 'KG DONE' --template 'BASE KIT'
python3 "$TOOL" "$PORT" lifecycle 'KG TEST' 'KG DONE' --template 'BASE KIT' --apply
```

Preflight requires the INI settings for creation, append, Keygroup writes, Program writes, and Program deletion. On failure the test stops without retrying or deleting anything automatically. `KADD` involves multiple SCSI operations, so a failure can leave test data or incomplete links. Save your data and start with a disposable Program.

`delete-keygroup` removes only the specified Keygroup and keeps the Program. Indices are **zero-based**, and the last Keygroup cannot be removed. The CLI checks the order and headers of the remaining Keygroups, including their Zones, and compares the Program and Sample lists. This experimental feature targets 192-byte headers on the S2000 and S3000 series, not the S1000. Save your data and use a disposable Program when testing on hardware. An error after writing does not mean nothing changed; check RAM before trying again.

```sh
python3 "$TOOL" "$PORT" delete-keygroup 'MY KIT' 1         # Preview removal of the second Keygroup.
python3 "$TOOL" "$PORT" delete-keygroup 'MY KIT' 1 --apply  # Apply the change in RAM.
```

### Edit existing Programs and Keygroups

| CDC | Extended capability and INI setting | Hex payload (no spaces) |
|---|---|---|
| `PSET` | `PSETCAPS2` → `AKAI-PSET-2` / `InitiatorAkaiProgramWrite=true` | Low 7 bits of Program index, then high 7 bits, followed by the Program header |
| `KSET` | `KSETCAPS` → `AKAI-KSET-2` / `InitiatorAkaiKeygroupWrite=true` | Same Program index, followed by a 1-byte Keygroup index and the Keygroup header |

These commands target existing Programs in RAM (zero-based `PLIST` indices 0–253; 254 and 255 are reserved for creation) and their existing Keygroups (zero-based indices 0–127, below the Program's Keygroup count). The 192-byte headers still expand each byte low nibble first, then high nibble. The firmware reads the target before writing and rejects changes to the Program name, Keygroup count, or link pointers. Use `PREN` to rename. The legacy `PSETCAPS` and `WRITECAPS` responses and existing payload formats remain unchanged. Do not confuse the readback index format of `PDAT` and `KDAT` with the two-byte write index.

Use `--program` and `--keygroup` with the CLI's `settings` and `assign-zone` commands to select the target. See the [Program and Keygroup hardware tests](docs/bluescsi-akai-roundtrip.md#program-and-keygroup-settings).

## Hardware information (read-only)

```sh
python3 "$PWD/tools/bluescsi_akai_info.py" "$PORT" --hardware
```

On supported firmware, `HWCAPS` returns `AKAI-HARDWARE-1`. `HWSTAT` reports total and free Sample RAM in bytes from the `RSTAT` response. These figures do not tell you how many SIMMs are installed or whether Flash ROM is present. The known responses cannot identify installed expansion boards, including the EB16, IB-304F, and IB-M208P, so `boards` reports them as `unknown`. No probe changes any settings.

## Read and write Global and Misc settings

You can read Master Tune (semitones and cents), the Global Program Change receive channel, and the raw output level. These are separate from Multi Part tuning and `STAT`. On supported firmware, `GDATCAPS` returns `AKAI-GLOBAL-READ-1`. Reading requires no additional INI settings and does not write to the sampler.

```sh
python3 "$PWD/tools/bluescsi_akai_info.py" "$PORT" --global
```

The CLI decodes the 48-byte `RMDATA` block and includes the raw block in its JSON output. Field interpretations are based on S2000 measurements; compare against the front-panel display on other models. Output level is reported as a raw value, not converted to dB.

Writes are available only after booting with `InitiatorAkaiGlobalWrite=true` under `[SCSI]`. You can change the Program Change receive channel (1–16, `off`, or `omni`), Master Tune in semitones, and Fine Tune in cents. Both tuning ranges are −50 to +50. You cannot change Output Level, individual Misc registers, or SCSI settings.

Writing, reading back, and restoring the receive channel (`1 → 6 → 1`) was verified on hardware through BlueSCSI. Writing Off, Omni, and tuning settings has not been validated. You can change Global settings over USB CDC alone. Assigning a Program to a Multi Part is separate and uses either external MIDI or the experimental SCSI route below.

```sh
GLOBAL="$PWD/tools/bluescsi_akai_global.py"
BACKUP="$PWD/tests/global-before.json"  # Local hardware backup (ignored by Git).
python3 "$GLOBAL" "$PORT" read
python3 "$GLOBAL" "$PORT" set --program-change-channel 6
python3 "$GLOBAL" "$PORT" set --program-change-channel 6 --apply --backup "$BACKUP"
python3 "$GLOBAL" "$PORT" restore "$BACKUP"
python3 "$GLOBAL" "$PORT" restore "$BACKUP" --apply
```

Without `--apply`, the CLI previews the change without writing. Applying `set` requires a new backup filename and saves the original block first. If the original value of the field to be changed is outside the writable range, the command stops before applying anything. Use `restore` on the same sampler; it stops if the current block matches neither the original nor the intended block in the backup. See the [hardware verification and recovery guide](docs/bluescsi-akai-roundtrip.md#write-and-restore-global-and-misc-settings).

## Read and write RAM Multi and Part settings (not validated on hardware)

You can read the Multi header and all 16 Parts. Writing the Multi name or a Part's MIDI channel, level, pan, priority, or note range requires `InitiatorAkaiMultiWrite=true` under `[SCSI]`. The CLI accepts Part numbers and MIDI channels **1–16** (channels also accept `omni`). Each write changes one field. Without `--apply`, the CLI only shows the current and proposed values.

You can also write Part `transpose` (semitones) and `tune-cents` (cents) as integers from −50 to +50. Firmware that supports pitch writes returns `AKAI-MULTI-PITCH-1` to `MPITCAPS` with the same INI setting enabled.

```sh
TOOL="$PWD/tools/bluescsi_akai_multi.py"
python3 "$TOOL" "$PORT" read
python3 "$TOOL" "$PORT" read --part 2
python3 "$TOOL" "$PORT" set-part 2 pan -20 --apply
python3 "$TOOL" "$PORT" set-part 2 transpose 5 --apply
python3 "$TOOL" "$PORT" set-part 2 tune-cents -20 --apply
python3 "$TOOL" "$PORT" set-name 'MY MULTI' --apply
```

**Individual outputs and FX (experimental):** Set `InitiatorAkaiMultiRoutingWrite=true` in addition to `InitiatorAkaiMultiWrite=true`. `MROUTCAPS` returning `AKAI-MULTI-ROUTING-1` indicates support for Part `output-raw` (raw `0`–`7` or `off`), `fx-bus` (`0`–`4`), and `fx-send` (`0`–`99`).

You can change `FX1` through `FX4` in the Multi header one at a time on firmware that returns `AKAI-MULTI-FX-1` to `MFXCAPS`. Use **raw values `0`–`204`**, not the numbers shown on the panel. Values of `205` and above are rejected. Before applying a change, note `before.fx_indices_raw` from the preview so you can restore it. The CLI reads back the entire header, but neither FX writes through BlueSCSI nor their audible effects have been validated on hardware. On error, use `read` to check the state before retrying.

```sh
python3 "$TOOL" "$PORT" set-part 2 output-raw 0 --apply
python3 "$TOOL" "$PORT" set-part 2 fx-send 25 --apply
python3 "$TOOL" "$PORT" set-fx fx4 1         # Preview.
python3 "$TOOL" "$PORT" set-fx fx4 1 --apply # Change RAM only.
```

**Program assignment (macOS):** BlueSCSI is used only for readback. Connect a MIDI interface from the computer to the AKAI MIDI IN and specify the CoreMIDI output endpoint ID. Put the sampler in Multi mode and do not edit it from other clients during the operation.

```sh
python3 "$TOOL" - midi-outputs
python3 "$TOOL" "$PORT" assign-program 2 'MY KIT'  # Preflight.
python3 "$TOOL" "$PORT" assign-program 2 'MY KIT' --midi-id "$MIDI_ID" --apply
```

**Without a MIDI cable (experimental SCSI route):** Set `InitiatorAkaiMultiAssign=true` under `[SCSI]`, reboot, and select Multi mode on the sampler's panel. For a round trip, use two existing Programs with unique MIDI Program numbers and a Part with its own MIDI channel. The Part must already have a Program assigned; the current CLI cannot restore an empty assignment.

```sh
python3 "$TOOL" "$PORT" assign-program 2 'MY KIT' --via-scsi
python3 "$TOOL" "$PORT" assign-program 2 'MY KIT' --via-scsi --apply
python3 "$TOOL" "$PORT" read
```

Use the [SCSI-only Program assignment test](docs/bluescsi-akai-roundtrip.md#test-program-assignment-over-scsi-only) to verify both the change and restoration. On error, read back all Parts instead of retrying. The CLI does not fall back to external MIDI automatically. Keep the CoreMIDI helper until you have verified the round trip on your hardware.

Neither route sends an assignment if a channel is shared, OMNI is in use, or the target MIDI Program number is duplicated. The CLI does not automatically renumber Programs. After sending, it checks the assignment names for all 16 Parts.

## Upload stereo WAV channels as separate Samples

Upload one stereo WAV or two mono WAVs with matching sample rates and lengths as two mono Samples in RAM, named `NAME-L` and `NAME-R`. Inputs must be 16-bit PCM at 22.05 or 44.1 kHz; a `.wav` extension is not required. Set `InitiatorAkaiCdcText=true` and `InitiatorAkaiBulkUpload=true` under `[SCSI]` and use a UF2 whose `BULKUPLOADCAPS` returns `AKAI-BULK-UPLOAD-3`.

```sh
TOOL="$PWD/tools/bluescsi_akai_stereo_upload.py"
python3 "$TOOL" "$PORT" /path/to/take.wav --name TAKE01
python3 "$TOOL" "$PORT" /path/to/take.wav --name TAKE01 --apply
python3 "$TOOL" "$PORT" "$PWD/tests/TEST-L" "$PWD/tests/TEST-R" --name TAKE01 --apply
```

`--name` takes a base name of 1–10 characters without an extension. If omitted, the CLI removes the first file's extension, converts the name to uppercase, and removes a trailing `-L` when using two mono files. Names that are too long are rejected rather than truncated. Without `--apply`, the CLI only checks for name collisions, free memory, and the next insertion position. After transfer, it verifies names, lengths, and rates using `LIST` and `SDAT`. Add `--verify-pcm` to read back and compare all PCM bytes for both channels over SDS.

The upload does not assign Zones or set `SSPAIR`. Do not edit the sampler from its panel or another application during the transfer. The channels are transferred separately, so the first Sample may remain if the second transfer fails. There is no automatic retry or deletion.

## Inspect stereo links in RAM Samples (read-only)

Uploading the left and right channels as separate Samples and assigning them to two Keygroup Zones is not the same as the sampler's native stereo link. `XSET` and `SREN` reject Samples whose `SSPAIR` field (zero-based Sample header offsets 136–137) is neither `0000` nor `ffff`. `SSPAIR` is an internal block address, not a `LIST` index. The snapshot command below does not create or clear links.

You can compare a stereo pair recorded on the sampler with independently uploaded left and right Samples. To investigate a panel operation such as changing modes, capture a snapshot before and after the operation. If the Sample names change, check them with `bluescsi_akai_list.py` and use the new names in the snapshot command.

```sh
TOOL="$PWD/tools/bluescsi_akai_info.py"
python3 "$TOOL" "$PORT" --stereo-snapshot 'TEST-L' 'TEST-R' > before.json
# Perform the operation you want to inspect on the AKAI.
python3 "$TOOL" "$PORT" --stereo-snapshot 'TEST-L' 'TEST-R' > after.json
diff -u before.json after.json
```

The JSON includes `stereo_partner_address_raw` and the full decoded header for both Samples. Neither `-L`/`-R` suffixes nor the `SSPAIR` values alone establish that the two Samples link to each other. Do not edit the sampler from its panel or another application while capturing a snapshot.

If the left and right Samples are assigned to different Zones in the same Keygroup, add `--keygroup PROGRAM KEYGROUP` to compare against `SBADD1` through `SBADD4` in that Keygroup's `KDAT`. These are the Sample header block addresses for each Zone. Both indices are zero-based; `PROGRAM` is the position in `PLIST`, not the MIDI Program number.

```sh
python3 "$TOOL" "$PORT" --stereo-snapshot 'TEST-L' 'TEST-R' --keygroup 0 0
```

`reciprocal_address_match` is `true` when each Sample's `SSPAIR` matches the other Sample's `SBADD`. It is `false` if both directions can be checked and at least one does not match, or `null` if unassigned, unresolved, or ambiguous references prevent comparison. This checks addresses only; it does not create or clear a link or verify playback on the sampler.

### Set `SSPAIR` and stereo tags

Use a UF2 that supports stereo pointer writes and set `InitiatorAkaiStereoPointers=true` under `[SCSI]`. Assign two disposable mono Samples to different Zones in the same Keygroup before running the command. Without `--apply`, the command is read-only. Do not edit the sampler from its panel or another application during the operation.

```sh
python3 "$PWD/tools/bluescsi_akai_stereo_pointers.py" "$PORT" TEST-L TEST-R --keygroup 0 0
python3 "$PWD/tools/bluescsi_akai_stereo_pointers.py" "$PORT" TEST-L TEST-R --keygroup 0 0 --apply
```

`AKAI-SPTR-2` writes reciprocal addresses to both `SSPAIR` fields, changes the type byte from `0x03` to `0x83`, and reads back the full headers. The same set operation can update just the tags on a reciprocal pair created with `AKAI-SPTR-1` that still uses `0x03`. `--clear --apply` resets the reciprocal pair's tags to `0x03` and pointers to `ffff`. Tag writes have not been validated on hardware. These writes are not atomic. After an error, reread both Samples; the CLI does not retry or restore automatically.

## Rename RAM Samples (not validated on hardware)

Set `InitiatorAkaiSampleRename=true` to enable `SREN`, which changes only the name of an existing mono Sample. The new name must be unused and consist of 1–12 characters from the Akai character table. Stereo-linked Samples are not supported.

```sh
TOOL="$PWD/tools/bluescsi_akai_sample_edit.py"
python3 "$TOOL" "$PORT" --sample 'OLD SAMPLE' --rename-to 'NEW SAMPLE'
python3 "$TOOL" "$PORT" --sample 'OLD SAMPLE' --rename-to 'NEW SAMPLE' --apply --verify-pcm
```

Without `--apply`, the CLI only runs preflight checks. After applying, it looks up the Sample by its new name even if the list was reordered, and verifies that the rest of the header is unchanged. Optional `--verify-pcm` reads over SDS and compares all PCM bytes. The operation does not rewrite Program Zones. How the sampler handles existing assignment displays and references has not been verified on hardware, so start with a disposable Sample that is not assigned to a Zone. If an error occurs, check RAM before retrying.

## Edit RAM Sample settings (not validated on hardware)

Set `InitiatorAkaiSampleEdit=true` under `[SCSI]` and reboot. This targets RAM Samples with 192-byte XL-format headers and a valid Rate field. Start with a disposable Sample that you have confirmed on the sampler is not stereo-paired. Do not edit the Sample concurrently from another application or the sampler itself.

```sh
TOOL="$PWD/tools/bluescsi_akai_sample_edit.py"
PORT=/dev/cu.usbmodem1234561
python3 "$TOOL" "$PORT" --sample ROUNDTRIP --root-key 64 --tune-raw -128 --rate 44100
python3 "$TOOL" "$PORT" --sample ROUNDTRIP --mode loop \
  --loop 1 1200 300 32768 217 --loop 2 3500 900 0 9999 --apply --verify-pcm
```

Without `--apply`, the CLI reads the current settings and shows the proposed changes. `--verify-pcm` reads Samples of 1–32,768 frames through `PCM`/SDS before and after editing and compares every byte. Changing Rate updates the header only; it does not resample PCM.

| Option | Values |
| --- | --- |
| `--root-key` | MIDI note number 21–127 |
| `--tune-raw` | −12800 to 12800 in units of 1/256 semitone (±50 semitones) |
| `--bandwidth` / `--rate` | Bandwidth `0` = 10 kHz, `1` = 20 kHz. Rate is a header value of 1–65535 Hz; actual support varies by model. |
| `--hold-loop-tune` | −50 to 50 cents |
| `--mode` | `loop`, `loop-until-release`, `no-loop`, or `one-shot` |
| `--loop SLOT AT FRAMES FRACTION DWELL` | Slots 1–4. `AT` is the end position where the loop wraps around. Length is `FRAMES + FRACTION/65536`. `DWELL`: `0` = OFF, `1–9998` = milliseconds, `9999` = HOLD. The option can be repeated. |
| `--loop-off SLOT` | Sets the slot's Dwell to zero while preserving its position and length. When disabling the last loop, also select a non-looping mode such as `--mode no-loop`. |

**CDC API:** On Initiator ID 7, `XSETCAPS` returns `AKAI-SAMPLE-EDIT-1`. Send `XSET <1-byte index + 192-byte original raw SDAT header + 192-byte edited raw header>` as lowercase hex, terminated by LF. Headers use raw bytes decoded from SysEx nibbles. The firmware reads `SDAT` again and checks that it exactly matches the original header, then uses `SHEADER (0x2C)` to write only the permitted ranges. Loop-table edits send the 48 bytes for slots 1–4 together. A successful reply is `OK <hex-encoded SDAT SysEx readback>`. Internal bookkeeping bytes 16–18 are excluded from comparisons when editing loops but are included in the result. The Sample name, stereo links, PCM address, total length, and Trim are unchanged. `TSET`, `SSET`, and `CSET` are unchanged.

Changes to multiple fields are not a single transaction. If an error occurs, earlier accepted changes may remain. The CLI does not retry or restore automatically; check the state on the sampler or with `SDAT`.

## Read and write settings on AKAI hardware

Use the [hardware write suite](docs/bluescsi-akai-roundtrip.md#compare-samplers-with-the-same-write-suite) to run the same real-device tests on different sampler models with a single command. See the [verified runs](docs/bluescsi-akai-roundtrip.md#verified-hardware-runs) for tested models, OS versions, and readback exceptions. The guide also explains what the suite leaves in RAM and what it does not test.

See the [hardware round-trip test guide](docs/bluescsi-akai-roundtrip.md). The Python 3 CLI in `tools/` uses only the standard library. It reads Samples, Programs, and Keygroups over USB CDC; `suite --sample ROUNDTRIP --apply` verifies settings writes and readback on disposable data. Omitting `--apply` makes it read-only. Use the [compatibility table above](#akai-sampler-compatibility) for the confirmed hardware test scope; older model labels in the round-trip notes are not additional compatibility evidence.

## Tests without hardware

Host CLI tests (no hardware or UF2 required):

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tools -p 'test_bluescsi_akai_*.py'
```

Firmware-side tests:

```sh
just test-akai
```

These tests use a C++17 compiler and the patched sources. They use stubs to test protocol behavior, including WAIT/ACK handling at the start of Bulk transfers. They do not verify compatibility with specific sampler models or OS versions.
