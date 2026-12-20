# BlueSCSI AKAI hardware round-trip tests

## Hybrid: verify a split-control append

Use the Hybrid build and INI settings in [the firmware guide](firmware.md). Back
up the sampler, keep other clients disconnected, and use a unique test name
and a disposable mono PCM16LE sample. This test appends to RAM and leaves the
test sample there; it does not save to disk or clean up automatically.

1. Open a fresh raw CDC port with finite timeouts and connect using
   `AkaiTextClient::connect(&mut port)`. Do not send `SCP1BEGIN`.
2. Call `prepare_split_append()` to check the firmware capabilities and
   capture the sample inventory. Then call
   `append_split_prepared(&plan, name, rate, pcm, |_| ControlFlow::Continue(()))`
   (`ControlFlow` is from `std::ops`). Pass raw PCM bytes, not a WAV header.
3. Success means the sample list, new header, and all PCM bytes passed
   readback checks. Use the full-verification API for this test, not the
   `_fast` variant. The port is back in text mode after a successful write;
   on failure, close it and inspect RAM before trying again.

The split-control section of the [protocol reference](cdc-protocol.md)
describes the capability checks and timings. To run the equivalent kind of
write/readback test with the Python CLI, set `PORT` to the USB serial device
and choose a name that is not already in RAM:

```sh
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid \
  upload 'SPLIT TEST' tests/sine_mono_22050.wav --roundtrip-timing --apply
```

Run from the repository root. `--apply` permits the RAM write. The CLI uses
`SCP1WRITE` for the upload and `BPSRT` for timed PCM readback.

## Fast SCP1 streaming readback (read-only)

On a dedicated Hybrid bus, use a resident unlinked mono sample and its
matching PCM16LE WAV. Replace `4` with the actual slot. This checks the
entire PCM after each read, without appending anything:

```sh
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid benchmark 4 "$WAV" \
  --pcm-in --window-bytes 524288 --block-bytes 32768 --pipeline 2 --runs 20
```

This is a **512 KiB sampler request**, split into 32 KiB SCSI commands with
two outstanding at a time, not a 512 KiB allocation on the Pico. CP32 probes
the bridge's command support, not the sampler's maximum request size. Check
each model/OS with read-only tests before using large requests for verification.
Stop and reconnect after any transfer error. Do not automatically retry a write.

`--fast-read` remains a reproducible fixed preset using CP32 and pipeline 2.
Pipeline 4 (P4) is supported with explicit options; in the earlier CP32
measurements (different run counts, so a reference comparison only), pipeline 4
was about 0.9% faster than pipeline 2. Use
`--pcm-in --window-bytes 524288 --block-bytes 32768 --pipeline 4` for P4.

**Experimental CP64 comparison (validated on S3200XL OS 2.00 at 512 KiB).** Use a backed-up
sampler, one client, and a known resident mono sample. Keep the last working
UF2. With timing enabled, run each command separately and check the result
before continuing. Stop and reconnect on any error. Do not use an upload
to test support. A 64 KiB write does not establish 64 KiB read support.

```sh
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid benchmark 4 "$WAV" --fast-read --runs 1
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid benchmark 4 "$WAV" \
  --pcm-in --window-bytes 524288 --block-bytes 65536 --pipeline 2 --runs 1 --timing
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid last-timing --json
```

For 1,119,344 PCM bytes expect 17 full reads and a 5,232-byte tail, 547
chunks and 529 internal boundaries (versus 35 reads and 512 boundaries for
CP32). Check exact PCM equality, `bulk_bytes`, `failed` and `interrupted`
before comparing speed. `last-timing` covers the **whole** previous session.

### S3200XL OS 2.00: CP64 validation, 2026-12-20

SCSI ID 6, slot 4 `LOGIC01`, mono 44.1 kHz, 559,672 frames (1,119,344 PCM
bytes). Python Hybrid benchmark, 512 KiB window, pipeline 2. Release Pico
build with streaming reads, patch blob `a274a21ade403314b36b37cc0d2981e53fb007f7`,
UF2 SHA-256 `5338ce413dbc17c24b966a13e410b93cea3daf745cc7680e367a76f79e258359`.

| CDB | Runs | Median ms | KiB/s | PCM CDBs per read |
|---|---:|---:|---:|---:|
| CP32 | 1 | 2003.29 | 545.66 | 35 |
| CP64 | 1 | 1919.36 | 569.52 | 18 |
| CP64 | 10 | 1920.07 | 569.31 | 18 |

The CP64 benchmark verified PCM against the reference. The ten-run session
recorded 330 commands, zero failures or interruptions, 11,193,440 Bulk IN
bytes across 180 reads, 5,470 chunks, 5,290 immediate restarts in 5,290
internal boundaries, and no observed wait for a free PCM transmit frame.

Separate-host 24 MHz captures (local files, not bundled) showed no invalid
handshakes. In `s3200xl_202612201429_download.sr` (CP32) and
`s3200xl_202612201552_download.sr` (CP64), PCM first-to-last REQ spans were
1,951.78 and 1,865.97 ms. Inter-phase gaps fell from 301.99 to 194.88 ms;
the sum of within-phase spans rose from 1,649.78 to 1,671.09 ms. Each full
CDB had 7 and 15 long ACK-release to next-REQ intervals respectively
(median 531.58 µs in both). This is a bus observation, not proof of a
particular sampler buffer size. The captures are not host benchmark times.

### Experimental 1 MiB and 2 MiB sampler windows

Python `benchmark` and `download` only, with explicit `--pcm-in`. Keep the
same CP64 UF2; no Pico buffer change. `--fast-read` still fixes the window
at 512 KiB and uses CP32. Run the following **one at a time** and stop on
any error or PCM mismatch. Query `last-timing` before starting another read.

```sh
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid benchmark 4 "$WAV" \
  --pcm-in --window-bytes 1048576 --block-bytes 65536 --pipeline 2 --runs 1 --timing
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid last-timing --json
```

After a successful check, repeat with `--window-bytes 2097152`. The window
is a ceiling, not padding: request `min(remaining PCM bytes, window)` each
time. The CDB count stays at 18 for this sample; the number of Bulk sessions
changes. With one ready poll per window, expected counts are:

| Window ceiling | Actual PCM requests (bytes) | Commands | Inner gaps | Batch boundary gaps |
|---|---|---:|---:|---:|
| 512 KiB | 524288 + 524288 + 70768 | 33 | 9 | 6 |
| 1 MiB | 1048576 + 70768 | 28 | 9 | 7 |
| 2 MiB | 1119344 | 23 | 9 | 8 |

A successful single request here validates **1,119,344 bytes**, not a full
2 MiB. Use at least 1,048,576 mono 16-bit frames to test an actual 2 MiB
request. Neither the CP64 probe nor this particular OS establishes a safe
window ceiling for other samplers.

### S3200XL OS 2.00: Decode A streaming read comparison

Python Hybrid `benchmark` on S3200XL OS 2.00 (SCSI ID 6, slot 4 `LOGIC01`),
with `--pcm-in`, a 2 MiB window, `--block-bytes 65536` (CP64) and
`--pipeline 4`. The short sample is mono 44.1 kHz, 559,672 frames
(1,119,344 PCM bytes). The long sample has 1,070,690 frames (2,141,380 PCM
bytes = 2 MiB + 44,228 bytes); its source rate was not recorded.

The baseline is the release Pico build with streaming reads above (SHA-256
`5338ce413dbc17c24b966a13e410b93cea3daf745cc7680e367a76f79e258359`). The
Decode A result uses an experimental Pico build (SHA-256
`2b5230cd5d37526023dd77bc3d127feb40aaec18921a232c6dab9586221b0349`).
Decode A is an experimental decode-path patch, not merged into `main` and
not included in the normal release UF2. It changes no CDC framing, leaves
`--fast-read` at 512 KiB / CP32 / pipeline 2 and split-control upload as the
default, and adds no Rust client or app support.

| Build | Sample | Runs | Median ms | KiB/s |
|---|---|---:|---:|---:|
| Baseline P4 | 1,119,344 B short | 10 | 1823.27 | 599.53 |
| Decode A P4 | 1,119,344 B short | 10 | 1819.91 | 600.64 |
| Decode A P4 | 2,141,380 B long | 10 | 3481.67 | 600.63 |

All trials matched the reference PCM. The 10-run medians exceed 600 KiB/s
for Decode A, but not every individual trial necessarily does. The short
Decode A 10-run session recorded 230 commands with zero failed or
interrupted commands, 180 Bulk commands, 5,290/5,290 immediate restarts,
and no PCM transmit-frame wait. The long Decode A 10-run session recorded
440 commands with zero failed or interrupted commands, 340 Bulk commands,
21,413,800 Bulk IN bytes across 10,460 chunks, 10,120/10,120 immediate
restarts, and `frame_wait_count` 0. The long sample is 32 full 64 KiB reads
plus a 32,768-byte read and an 11,460-byte tail; it validates a full 2 MiB
sampler request (1,070,690 mono 16-bit frames) plus the remainder. Keep the
last working UF2, verify both UF2 SHA-256 values before flashing, and avoid
heavy concurrent USB load.

### Reproduce the Decode A benchmark

Use a backed-up sampler on a dedicated bus, one client, and a resident
unlinked mono sample with its matching PCM16LE WAV. Run the timed single
run first and check exact PCM equality, `failed`, `interrupted`,
`frame_wait_count`, `bulk_bytes` and `immediate_rearms` before continuing.
Query `last-timing` after the session:

```sh
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid benchmark 4 "$WAV" \
  --pcm-in --window-bytes 2097152 --block-bytes 65536 --pipeline 4 --runs 1 --timing
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid last-timing --json
```

Only after the single run passes, run 10 trials without `--timing` and read
the counters for the whole 10-run session immediately afterward:

```sh
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid benchmark 4 "$WAV" \
  --pcm-in --window-bytes 2097152 --block-bytes 65536 --pipeline 4 --runs 10
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid last-timing --json
```

Stop and reconnect on any transfer error or PCM mismatch. `--fast-read`
remains the 512 KiB / CP32 / pipeline 2 preset, and uploads still default to
split control. Do not use an upload to test read support. The CP64 probe
still checks the bridge only; the 2 MiB window result is specific to this
S3200XL OS 2.00 setup and does not establish a safe limit for other samplers.

### Earlier CP32 measurements (OS 2.00; model and UF2 revision not recorded)
1,119,344 PCM bytes, mono 44.1 kHz, slot 4. Median host download time includes
Bulk setup, polling and exit per window, excluding initial metadata, WAV input
and comparison. All reads in the table matched the reference.

| Window | CDB | Pipeline | Runs | Median ms | KiB/s |
|---:|---:|---:|---:|---:|---:|
| 64 KiB | 32 KiB | 2 | 3 | 2691.48 | 406.14 |
| 128 KiB | 32 KiB | 2 | 3 | 2286.01 | 478.17 |
| 256 KiB | 32 KiB | 2 | 3 | 2105.35 | 519.20 |
| 512 KiB | 32 KiB | 2 | 20 | 2015.89 | 542.25 |
| 512 KiB | 32 KiB | 4 | 3 | 1997.90 | 547.13 |

These are Python SCP1 reads, not verified upload round trips, Rust timings,
or repeated disconnect tests. The separate BPSRT comparison stopped on a
PCM mismatch in a 16 KiB request beginning at frame 57344; cause unknown.

## Compare BPSRT request sizes without uploading (CDC diagnostic)

Use Hybrid firmware and an existing unlinked mono sample with a matching
PCM16LE WAV (at least 64 KiB of PCM, preferably 1 MiB or more). Replace `0`
with the resident slot. No `--apply`, firmware rebuild or RAM write is needed.

```sh
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid benchmark-readback 0 reference.wav --runs 6
```

Each round rotates the order of 16, 32 and 64 KiB requests. Each request
contains up to four `OK` + 16 KiB payloads and one `DONE PCM_US` trailer.
Host time includes transfer and comparison against the WAV; Pico time covers
PCM SCSI commands only. A mismatch or framing error stops the run. Compare
median host times and their spread, not just the fastest trial. This measures
readback, not upload throughput or stack headroom.

The default remains 16 KiB. To try a larger request for a verified upload,
use `--readback-window-bytes 65536` with the Hybrid upload command above or
call `plan.set_readback_request_bytes(65_536)?` on a mutable Rust plan before
`append_split_prepared`. Rust compares one payload at a time with at most
16 KiB of heap scratch; Pico still uses its two existing 16 KiB windows.

## Historical direct SCP1 append measurement

The procedure below describes the recorded direct upload, not the
recommended workflow. `Scp1Client::append_sample()` is deprecated; use
the Hybrid procedure above for new upload tests. Direct SCP1 metadata and
PCM downloads are still supported.

Use the SCP1 build and INI settings in [the firmware guide](firmware.md) and the
[`bluescsi-akai-client` crate](https://github.com/phunks/bluescsi-v2-akai/tree/main/rust/akai-client). On a fresh raw
CDC port, use `Scp1Client::connect(port, 6)` for SCP1-only firmware settings,
or `Scp1Client::connect_hybrid(port, 6)` when AKAI text commands are enabled
alongside SCP1. Hybrid's `SCP1BEGIN` only switches the protocol; the operations
below all use SCP1. They do not use `SCP1WRITE` or `BPSRT`.

1. Run `list_samples()` first for a read-only connection and sampler check.
2. With exclusive access to the sampler and backed-up data, call
   `append_sample(name, 22050, pcm)` with a unique test name and 65,536 raw
   mono 16-bit little-endian PCM bytes (32,768 frames, no WAV header).
3. Success returns the new slot after header verification and comparison of
   every PCM byte read back. The test sample remains in RAM. On failure,
   close the connection and inspect RAM before retrying; do not retry automatically.

**Recorded hardware run (2026-12-01):** The RP2040 build with
`SCP1_WIDE_DATA_IN=ON`, `SCP1_PCM_STREAM_IN=ON` and patch ID
`c65f9f4df29cd0eeb04edb8cb0f234894dbe1de8` passed a 64 KiB append in
**517.382 ms** after connecting via `SCP1BEGIN`. Both the header and all
65,536 PCM bytes matched; USB CDC stayed connected. The build predates the
`InitiatorAkaiCdcText` rename. The log does not record sampler model or OS.

This is one host-side `append_sample()` measurement, including its own
inventory/capacity checks, Bulk setup and exit, write, and verified readback.
It excludes the initial connection and separate `list_samples()` call. It is
not upload-only or download-only throughput, a USB/PIO benchmark, or a
measurement of the release UF2. Report those metrics separately if measured.

## AKAI text protocol: sampler feature tests

The Python suites below exercise firmware-driven AKAI text features, not
SCP1 or split-control upload. Enable `InitiatorAkaiCdcText=true` (or `InitiatorAkaiSerial=true`
on builds before the rename). Select `--model` manually for the connected
sampler. The CLIs read the OS version from `STAT`; `--os-version` is an
optional override. If unavailable, the report records no OS version without
changing the test behavior.

## Compare samplers with the same write suite

Use `tools/bluescsi_akai_hardware_suite.py` to run the same stages on a CD3000XL and an S2000. For a meaningful comparison, keep the UF2, `[SCSI]` flags, and suite options the same; change the port, model and displayed OS version as needed.

### Verified hardware runs

| Sampler | OS | Result with `--apply` |
| --- | --- | --- |
| S2000 | 1.02, 2.00 | All seven standard stages passed (`summary.complete: true`). |
| CD3000XL | 1.52 | All seven standard stages passed (`summary.complete: true`). |
| CD3000XL | 2.00 | All seven standard stages passed (`summary.complete: true`). The existing Program assignment on Part 1 was restored. |
| S3200XL | 1.50 | All seven standard stages passed (`summary.complete: true`). Automatic Single → Multi verified by readback. The [Sample header was not restored byte-for-byte](#s3200xl-validation-checklist). |
| S3200XL | 2.00 | All seven standard stages passed (`summary.complete: true`). Automatic Single → Multi verified by readback. An assignment to empty Part 2 was verified and retained. |

The runs that used Part 1 changed and restored its existing Program assignment via SCSI, including an initial S3200XL OS 2.00 run that passed the assignment stage before the host timed out later. The completed S3200XL OS 2.00 run verified assignment to empty Part 2 without changing other Parts. In a separate CD3000XL run, Part 2 remained empty after the SCSI Program Change.

**Tried a different sampler, OS version, or BlueSCSI setup?** Please share your results in [GitHub Issues](https://github.com/phunks/bluescsi-v2-akai/issues/new). Include the sampler model, OS version shown on the front panel, BlueSCSI board model and firmware build, and the suite options you used. Passes, failures, and partial runs are all useful. Paste the JSONL `summary` and any relevant error lines if available; redact local paths and serial device names before posting.

### Run the suite

Before running, back up RAM and close other clients. Use a resident one-Keygroup Program as a read-only template and disposable Multi data. By default, Program assignment auto-selects a Part with a restorable assignment (unique MIDI Program number and unshared MIDI channel). If none exists, it assigns a fresh Program to an empty Part with an unshared MIDI channel and **leaves that assignment and Program in RAM**; it never overwrites an assignment it cannot restore. By default the pitch test uses Part 1. Pass `--multi-part` to restrict both tests to a specific Part. The stage capabilities are enabled by default in current AKAI text firmware; check for explicit `false` overrides and look under **Optional features** in the [protocol reference](cdc-protocol.md) if a capability is missing. Output/FX routing tests require explicit CLI opt-in.

```sh
# Run from the repository root. Set PORT and use the OS displayed on the connected unit.
SUITE="$PWD/tools/bluescsi_akai_hardware_suite.py"
python3 "$SUITE" "$PORT" --model CD3000XL --apply
python3 "$SUITE" "$PORT" --model S2000 --apply
```

Run only the line for the connected model. With `--apply`, S3200XL OS 1.50 and 2.00 use the automatic Multi check described below. For other OS versions or models, select **Multi** on the front panel and type `MULTI` in an interactive terminal; pass `--manual-multi` on S3200XL to use this path. Enter alone or Ctrl-C cancels without connecting; piped input is not accepted in manual mode. Omit `--apply` for a read-only preflight without panel switching or confirmation; the rename and link stages need fixtures created during an applied run and are `not-run` in preflight. If no eligible assignment Part is found, the report lists the rejected Parts and reasons, marks assignment `not-run`, and continues with the other stages. The command still exits nonzero to indicate incomplete coverage.

The stages cover:

- Multi Program assignment via SCSI: restore the original assignment and delete the temporary Program when possible, otherwise verify and retain the new empty-Part assignment (`multi-fixture-retained`).
- Program lifecycle: create, append and edit a Keygroup, rename, and delete the disposable Program.
- Global Program Change channel and coarse/fine tuning: change, read back, and restore the original block. The recovery backup is saved before writing.
- `provision-suite`: mono Bulk upload with PCM comparison, Sample settings, Program/Keygroup/Zone settings, and Multi Part pitch write/readback/restore.
- Two-channel Bulk upload with SDS PCM verification, unassigned Sample rename and rename-back with PCM checks, and stereo pointer set/clear using two Zones of the new Program.

### Interpret the report and clean up

The printed report path contains a JSONL log with model, OS and a per-stage status (`pass`, `fail`, `preflight-ok`, or `not-run`). `summary.complete: true` means every stage in the applied run passed, not that every firmware feature was tested. A failure stops subsequent stages; inspect the log and sampler RAM before retrying. The provisioned Program and three Samples stay in RAM. A new assignment to an empty Part also leaves its test Program in RAM. Remove the test fixtures manually before reusing the same `--prefix`, or select a new unused prefix.

**Outside the standard suite:** Sample deletion, standalone Keygroup deletion, RAM exhaustion, transfer interruption, external MIDI input, and audible playback. No external MIDI interface is required: the Multi assignment stage uses SCSI and verifies the result by readback, not by listening. Individual Part output/FX tests require explicitly passing `--multi-routing` / `--multi-fx` and matching hardware; neither option was used in the verified runs above. Program and Multi-header FX are outside the suite.

### S3200XL validation checklist

**Verified result:** All seven standard stages passed on S3200XL OS `1.50` (`STAT`) with AKAI firmware `0.3.0` (reported patch ID `1e9568990e1e555319afb77c18b8f387c2932521`). With the default routing/FX options, the suite switched the sampler from Single to Multi and verified the display, page, and playback-mode registers before running the write stages (`switched: true`). The mono fixture matched the reference PCM and its PCM was unchanged after editing. Audible playback, physical MIDI, and the separate Hybrid/SCP1 PCM checks below are not part of this result.

**OS 2.00 result:** All seven stages passed on the same AKAI firmware build. With no front-panel input, the suite verified that playback mode, display mode, and page changed from `(0, 0, 0x0000)` to `(1, 2, 0x0002)` before writing. The mono PCM matched the reference and was unchanged after editing. The test assigned and retained `BS RT 000` on previously empty Part 2, verifying that the other Parts were unchanged during assignment.

**Header verification caveat:** On OS 1.50, two `SSET` calls changed the inactive Loop 5 AT from `00000000` to `007d6000` and then `e05d8000`, with its Dwell still zero. The report recorded `header_restored_exactly: false`, with offsets `44`, `86`, `87`, and `88` still different: the cleared Loop 1 length was `1` instead of `0`, and the inactive Loop 5 AT remained changed. ROM analysis identified the AT bytes as two words derived from the corresponding active loop's 32.16 length. The current S3200XL suite computes and checks those words after `SSET` and during `XSET` loop edits. The OS 1.50 readbacks passed the new checks in offline replay, and the OS 2.00 run passed the checks on hardware. On OS 2.00 the same `SSET` offsets differed after restore; `XSET` reported differences at offsets `86`, `87`, `88`, `99`, `100`, `111`, `112`, `123`, and `124` within the inactive loop AT fields.

1. Set `PORT` to the BlueSCSI CDC device and use the [Hybrid configuration](firmware.md). Record the front-panel OS, `STAT`, `FWVER`, and the board and installed options. Back up the sampler, use disposable RAM data, and close other clients. From the repository root, run the two preflight commands below. Use an unused test prefix.

   ```sh
   RUN=$(mktemp -d /tmp/akai-s3200xl.XXXXXX)
   TOOL="$PWD/tools/bluescsi_akai_roundtrip.py"
   SUITE="$PWD/tools/bluescsi_akai_hardware_suite.py"
   python3 "$TOOL" "$PORT" --model S3200XL --report "$RUN/baseline.jsonl" baseline
   python3 "$SUITE" "$PORT" --model S3200XL --prefix S32RT
   ```

2. If preflight succeeds, run the write suite. With S3200XL OS 1.50 or 2.00 reported by `STAT`, `--apply` uses SCP1 to check the display, page and playback mode. It skips the key if already in plain Multi; from plain Single it sends the Multi key press/release and verifies all three values before reopening CDC in text mode. No prompt is required and the unit is left in Multi. Unknown or inconsistent states stop the suite before RAM writes. Use `--manual-multi` to select Multi yourself and confirm with `MULTI` (required on other S3200XL OS versions). Save `report.jsonl`; record the seven stage statuses and `summary.complete`. On failure, stop and inspect RAM before continuing.

   ```sh
   python3 "$SUITE" "$PORT" --model S3200XL --prefix S32RT --apply
   ```

3. Test the [Hybrid split-control append](#hybrid-verify-a-split-control-append) with a different unused sample name. Separately, run the SCP1 streaming read benchmark below with the new sample's zero-based slot from `LIST`; set `SLOT` before running it. The append checks text-mode readback, while the benchmark checks SCP1 PCM against the original WAV.

   ```sh
   python3 "$PWD/tools/bluescsi_akai_passthrough.py" "$PORT" --hybrid \
     benchmark "$SLOT" "$PWD/tests/sine_mono_22050.wav" --pcm-in --runs 1 --pipeline 1
   ```

4. Use the front panel to select Single and Multi and verify playback of a known test Program through MIDI IN and the stereo outputs. Record the physical result separately from SCSI readback. Compare read-only `MODE`/`MODEPAGE` with the panel if testing those APIs. The suite's Multi check does not verify other host-driven keys or page navigation. Record individual outputs, FX, and other optional tests separately as tested or not run.

5. Preserve the reports, then remove only the disposable test objects or reload the backup. Update the README compatibility row with the observed scope; a complete suite result does not imply playback, optional hardware, or every firmware path passed.

## Setup and read-only checks

- Save the sampler's data and close your DAW, VST, and any other applications using the serial port. Do not edit, create, or delete RAM objects on the sampler during a test.
- Set the BlueSCSI Initiator ID to `7` and the AKAI LOCAL SCSI ID to `6`. Set `InitiatorIdentify=false` and `InitiatorMSC=false`. Even with the `InitiatorAkai*` flags enabled, the CLI writes only when you pass `--apply`. CAPS checks verify firmware and configuration, not whether the sampler supports the write.
- Start with `baseline` to verify communication. If you have prepared a disposable Program named `VST WORK` and a Sample named `ROUNDTRIP`, you can also capture their raw headers before write testing. Omit `--sample` and `--program` if you have not prepared those objects.

```sh
TOOL="$PWD/tools/bluescsi_akai_roundtrip.py"  # Run from the repository root.
PORT=/dev/cu.usbmodem1234561                 # Replace with your serial port.
MODEL=S2000                                 # Change this for the S3000XL.
RUN=$(mktemp -d /tmp/akai-roundtrip.XXXXXX)

python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/baseline.jsonl" baseline --sample ROUNDTRIP --program 'VST WORK'

# Read all addressable Samples, Programs, and Keygroups in RAM without writing.
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/scan.jsonl" scan
```

## End-to-end tests

**Neither `suite` nor `provision-suite` requires an expansion board by default.** Automated tests omit the Program FX Bus, individual output, and individual output level, and record these under `skipped_settings` or `suite-skip`. The standard filter is tested; there is no dedicated second-filter test. The CLI does not detect installed boards. For Multi Parts, FX Bus and Send are tested only with `--multi-fx`, and individual outputs only with `--multi-routing`. Neither suite writes `FX1` through `FX4` in the Multi header.

Prepare a disposable Sample named `ROUNDTRIP` and a Program that meet the requirements below. The default target is `VST WORK`, Keygroup 0. This test does not create or delete objects or upload PCM. Zone 2 of the target Keygroup must be empty or already use the same Sample with Velocity `0–127` and Pan `0`. The test assigns `ROUNDTRIP` to empty Zones 1, 3, and 4 without overwriting existing assignments.

```sh
# Check firmware capabilities, test data, and planned values without writing.
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/suite-preflight.jsonl" suite --sample ROUNDTRIP

# After preflight passes, run the full read/write test.
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/suite.jsonl" suite --sample ROUNDTRIP --apply
```

The suite opens USB CDC once and tests, in order: Trim, Loop, and PCM; **valid `XSET` edits and rejection of out-of-range loops**; assignment to empty Zones; Program and Keygroup settings; and the `E_FREQ` regression. `suite --phase sample` runs the two Sample stages, while `suite --phase settings` does not write to Samples. The full suite, the Sample phase, and `provision-suite` **check `XSETCAPS` before the first write** and require `InitiatorAkaiSampleEdit=true`. Numeric settings are restored individually; new Zone assignments are left in place. The report records a `suite-skip` reason for already assigned Zones or fields with no alternative valid value. The suite stops on failure and records `suite-pass` only if all stages pass.

The software checks also run against host-side mocks. The individual measurements below are from S3000XL OS 1.52; the seven-stage hardware suite runs recorded above cover S2000 and CD3000XL. These results do not cover every option or every firmware build. No other projects, DAW, or third-party Python packages are required.

### Test a named Program with multiple Keygroups

With a UF2 that supports `PSETCAPS2` and `KSETCAPS`, use `--program` to select an **existing disposable Program** and the zero-based `--keygroup` option to select one of its Keygroups. For example, to test the second Keygroup of `RT MULTI`, which must have at least two:

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/multi-preflight.jsonl" suite --phase settings \
  --sample ROUNDTRIP --program 'RT MULTI' --keygroup 1
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/multi-suite.jsonl" suite --phase settings \
  --sample ROUNDTRIP --program 'RT MULTI' --keygroup 1 --apply
```

The suite reads back and restores the selected Program settings written with `PSET`. It applies `KSET` and Zone assignment only to the selected Keygroup, and checks that the 192-byte headers of all other Keygroups match before and after the test. The same options work in the full suite. Older UF2 builds only support `VST WORK`, Keygroup 0, subject to the original test requirements.

### Test a Multi Part in the same suite

Add `--multi-part 2` to change, read back, and restore transpose and tuning on the **second Multi Part** after the Program and Keygroup tests. Parts are numbered from 1 and are independent of `--keygroup 1`. `--multi-routing` adds individual output tests, and `--multi-fx` adds FX Bus and Send tests. You can omit `--multi-fx` if you do not have an EB16. These tests verify settings, not audio output.

```sh
python3 "$TOOL" "$PORT" --model CD3000XL \
  --report "$RUN/multi-preflight.jsonl" suite --phase settings \
  --sample ROUNDTRIP --program 'RT MULTI' --keygroup 1 --multi-part 2
python3 "$TOOL" "$PORT" --model CD3000XL \
  --report "$RUN/multi-suite.jsonl" suite --phase settings \
  --sample ROUNDTRIP --program 'RT MULTI' --keygroup 1 --multi-part 2 --apply
```

- Writes require `InitiatorAkaiMultiWrite=true`. Individual output and FX tests also require `InitiatorAkaiMultiRoutingWrite=true`. If your UF2 already supports these features, you do not need to reflash it to run these tests.
- To test Program assignment, add `--multi-program 'OTHER EXISTING NAME' --multi-via-scsi`. To use external MIDI instead, pass `--multi-midi-id "$MIDI_ID"` in place of `--multi-via-scsi` and connect the macOS MIDI output to AKAI MIDI IN. The target Part must already have a different Program assigned. Both Programs must have unique MIDI Program numbers; shared channels and OMNI are not supported. Run the test in Multi mode.
- The report records the initial state, intended writes, readback results, `multi-skip` entries, and `multi-suite-pass` when restoration is verified. A mismatch prevents `suite-pass`. Without `--apply`, nothing is written to the sampler. Specify a new report filename for each run because reports are never overwritten.

### Test Program assignment over SCSI only

On S3000XL OS 1.52 hardware, SCSI changed Part 1 (CH1) from `TEST PROGRAM` (raw MIDI Program `0`) to `BS RT 000` (raw value `1`) and back. The other Parts were unchanged, and deletion of the temporary Program was verified. Just **select Multi mode on the sampler's front panel** before testing; there is no need to change the Part's Program manually. In a separate Single mode test, sending raw value `1` to the regular MIDI IN changed only the displayed Single Program (number `2`), not the Multi assignment.

The CLI cannot restore an empty assignment. To repeat the round trip on Part 1 specifically, use `multi-assignment 1` in both commands below.

For both previews and writes, `multi-assignment` and `suite` with Program assignment print a reminder to select Multi mode before connecting to the hardware and log `multi-mode-required`. They neither detect the mode nor wait for confirmation. Check the sampler's panel before adding `--apply`.

If you pass neither a Part nor a Program name to `multi-assignment`, it selects a Part it can restore, an existing Program with at least one Keygroup, and an unused MIDI Program number. The source Program can have several Keygroups; only its header and Keygroup 0 are used as a read-only template. `PNEW` and `KNEW` create a temporary Program with no Sample assignments. After assignment and restoration are verified, `PDEL` deletes only that temporary Program. Set `InitiatorAkaiMultiAssign=true`, `InitiatorAkaiWorkCreate=true`, and `InitiatorAkaiProgramDelete=true` under `[SCSI]`, and put the sampler in Multi mode. The test does not write if restoration is impossible (for example, if every Part is empty). It does not modify Sample or existing Program headers.

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" multi-assignment
python3 "$TOOL" "$PORT" --model "$MODEL" multi-assignment --apply
```

If you omit `--report`, the report is saved to `/tmp/bluescsi-multi.*/report.jsonl`. Use `multi-assignment 2` to select only the Part, or `multi-assignment 2 'EXISTING NAME'` to use an existing Program instead of creating a temporary one.

Preview is read-only. With `--apply`, the test reads back both the change and the restoration. It records `multi-suite-pass` only when the Multi header and all 16 Parts match their initial state, excluding the last-note byte that changes during playback. When the test creates a temporary Program, it records `multi-fixture-pass` after verifying deletion. On failure, it rereads the target Part and attempts to restore the original Program if the temporary one is still assigned. It deletes the temporary Program only after verifying the original Multi and logs successful cleanup as `multi-fixture-cleanup-pass`. This does not mean the test itself passed. If cleanup could not be verified, check `restore_program` and `temporary_program` in the log and inspect the sampler.

If you changed channels, check `multi-fixture-plan.channel_raw` in the preview (`0` is CH1, `1` is CH2). Even an empty Part counts as sharing the channel if its channel number matches. On assignment errors, `multi-assign-diagnostic` records the target Part's Program name and the numbers of any other Parts whose assignments changed, as read before cleanup. A matching readback does not turn the original error into a pass.

### Test coverage

| Area | Coverage and exclusions |
| --- | --- |
| Connection and enumeration | `baseline` and `suite` verify the target. `scan` reads Samples and Programs at CDC-addressable indices `0–255`, along with their Keygroups, and reports how many entries are out of range. |
| Trim and Loop | Normal ranges, start-only and end-only changes, single frames at each end, three invalid Trim cases, and setting, moving, resizing, and clearing Loop 1 before restoring Trim. |
| PCM | Compares the complete data before and after the test, and checks independent reads at the start, end, and 800-frame boundary against the corresponding portions of the full read. Exact comparison with the original WAV requires `--reference-wav`. |
| Program | MIDI number and channel, Polyphony, Priority, note range, Level, Pan, Tune, Bend, Portamento, Legato, LFO 1 and 2, modulation sources and depths, and more. Automated tests skip `OUTPUT`, individual output level, and FX Bus; use standalone `settings` tests if needed. |
| Keygroup and Zone | **74 fields**, including note range, Tune, Env 1 and 2, Filter, modulation depth, velocity crossfade, mute group, and assignments and settings for Zones 1–4: Velocity, Tune, Level, Filter, Pan, playback mode, fixed pitch, and velocity-dependent start position. With extended firmware, `suite` can select existing Keygroups at index 1 and above. Internally calculated `LKXF` and `RKXF` values are logged as observations, as described below. |
| Detailed Sample settings | `xset-suite` writes and restores Root Key, Tune, Bandwidth, Rate, Hold-loop Tune, playback mode, and multiple loops. Stereo links are not written. |
| Multi and Global | `--multi-part` tests Multi pitch. Additional options test individual outputs, FX, and MIDI Program assignment. The automated suite does not cover Global/Misc; use the separate write and restore procedure below. |
| Creation, transfer, and deletion | The settings suite does not cover `PNEW`/`KNEW`, SDS/Bulk transfers, `SDEL`, name collisions, insufficient capacity, or interruptions. Firmware Bulk unit tests are separate. |

See `tools/bluescsi_akai_fields.py` for field names, offsets, and allowed test values. These ranges do not guarantee support on any particular model. If the firmware or sampler rejects or normalizes a value, the test stops on a mismatch except for documented exceptions. Use `settings <field> <value> --apply` for a standalone test or `assign-zone --zone 1` (Zone `1–4`) to assign an empty Zone.

For model comparisons, `LKXF` and `RKXF` log a `settings-observation` with the original raw value, requested value, actual value, and whether they match. A mismatch against the requested value is allowed only in the target byte and is counted separately from a normal settings pass. If readback differs from the original value, the test attempts to restore it. It stops if restoration fails or any other byte does not match. Run these individually with `settings key-crossfade-low 1 --apply` or `settings key-crossfade-high 1 --apply`.

| Individual hardware test on S3000XL OS 1.52 | Confirmed values |
| --- | --- |
| Trim and Loop 1 | Full range `0–22627` → Trim `1414–21213`. Loop 1 read back as `AT=16971`, length `5657`, Dwell `9999`. |
| Clear Loop 1 | Standalone `CSET` yielded `AT=0`, length `1`, and Dwell `0`. Full range `0–22627` was preserved, and PCM matched before the first test, before clearing, and after clearing. |
| Keygroup | Attack `25 → 70 → 25`; Sustain and Cutoff each `99 → 60 → 99`. |
| Program | LFO1 Rate `50 → 30 → 50`; individual output `255 → 0 → 255`. |
| Zone 2 | Assigned `ROUNDTRIP`. Pan `0 → -25 → 0`, Velocity Low `0 → 32 → 0`, and Velocity High `127 → 96 → 127`. |

### Provision test data from a WAV file

`provision-suite` **uploads via Bulk** to a free slot using `BNHD` and `BDAT`, then creates a new test Program with `PNEW` and `KNEW` using an existing single-Keygroup Program as a read-only template. If you omit `--template`, it selects the first such Program in the list. If none exists in memory, the suite stops before writing. `--program` defaults to `VST WORK`. With `--keygroup 1`, the suite adds a second Keygroup with `KADD` and tests it. It does not overwrite, reuse, or delete an existing Program or Sample with the requested name. Newly created test data stays in RAM whether the test passes or fails.

```sh
WAV="$PWD/tests/sine_mono_22050.wav"  # Run from the repository root.
# The included WAV is mono 16-bit PCM at 22,050 Hz; no --channel is needed.
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/provision-preflight.jsonl" provision-suite \
  --wav "$WAV" --sample ROUNDTRIP --program 'RT MULTI' --keygroup 1 --multi-part 1

# Once preflight passes, use the same options with a new report name and --apply.
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/provision-suite.jsonl" provision-suite \
  --wav "$WAV" --sample ROUNDTRIP --program 'RT MULTI' --keygroup 1 --multi-part 1 --apply
```

`provision-suite` uses `PCM` (SDS) to verify the upload immediately after the Bulk transfer. At the start of the Sample stage it compares every byte from `BPCM`, `PCM`, and the original WAV. The included WAV has 3,003 frames and crosses the 2,048-frame `BPCM` boundary. Bulk upload requires `InitiatorAkaiBulkUpload=true`, Program creation requires `InitiatorAkaiWorkCreate=true`, and adding a Keygroup requires `InitiatorAkaiKeygroupAdd=true`. `--multi-part` adds setting changes and restoration for an existing disposable Part; it does not assign the new Program to that Part. Enable individual output and FX tests with `--multi-routing` and `--multi-fx`, respectively. The standard hardware suite above runs `provision-suite` as one of its stages.

## Compare Bulk reads with SDS

### Measure legacy AKAI CDC Bulk upload and download speed

With `InitiatorAkaiBulkUpload=true` and `InitiatorAkaiBulkRead=true` under `[SCSI]`, reboot and run from the repository root. Set `MODEL` and `PORT` as in the examples above.

```sh
python3 "$PWD/tools/bluescsi_akai_roundtrip.py" "$PORT" --model "$MODEL" \
  --report "$PWD/bulk-speed.jsonl" bulk-speed --apply
```

`bulk-speed` defaults to `tests/sine_mono_22050.wav` (3,003 frames, 6,006 PCM bytes). Omit `--apply` for a read-only preflight. With `--apply`, it appends a RAM Sample named `BULK SPEED`, then times the Bulk readback and compares it byte-for-byte with the WAV. Do not edit RAM from the front panel or another client during the test. No automatic deletion is performed, even after failure. To rerun, use a fresh report path and `--sample 'BULK SPEED 2'`, or remove the disposable Sample manually first.

The default hex-mode KiB/s uses decoded PCM bytes divided by host elapsed time: `BNHD` through `DONE` for upload and all `BPCM` requests and replies for download. It includes USB CDC, hex conversion, command latency and SCSI, but excludes the WAV file read, capability checks, metadata checks and PCM comparison. This measures short transfers on the legacy path; do not compare it directly with the verified SCP1 append above or with USB-only timings.

#### Measure the SCSI data phase separately

Run `just build-pico-bulk-timing` to build a separate `bulk-timing/BlueSCSI_Pico.uf2` for the original RP2040 Pico. Flash it on the **BlueSCSI**, not the sampler. Run `bulk-speed` as above, or use `bulk-read` on a resident Sample for a read-only run. Wait a few seconds for BlueSCSI to save the log, then power off before removing the SD card and read `log.txt`:

```sh
grep 'Akai Bulk' /Volumes/BLUESCSI/log.txt  # Adjust the SD card mount path.
```

- `TX header`: `ack_us` measures from the start of ACK polling after the header command returns. `waits` counts explicit AKAI SysEx WAIT messages; `empty_polls` counts polls that returned no bytes. The two counts are not interchangeable.
- `TX PCM` and `RX`: `data_us` times the actual SCSI DATA OUT/IN routines, including pacing by either side. `command_us` also includes selection, command/status and bus cleanup for the PCM command(s). Use successful log rows only (`status=0` and, for RX, `disable=0`). For the PCM data-phase rate, divide `sum(bytes) × 1,000,000` by `sum(data_us) × 1024` to get KiB/s. This is not a logic-analyzer measurement of the bus signal rate.
- `RX`: `ready_us` includes the readiness polls and their delays; `hex_us` covers reply encoding and `total_us` covers the complete request through normal-mode restoration, before USB reply queuing.
- `RX CDC`: `queue_us` is elapsed firmware time until all reply bytes have been queued to TinyUSB, not the time until the last byte reaches the PC. The host benchmark still measures end-to-end time. Keep debug logging off during comparisons; log writes can perturb host timings.

#### Compare 2 KiB and 4 KiB SCSI commands without uploading

To compare the legacy AKAI CDC read modes, use a build that advertises `BPSRCAPS` and `BPSR4CAPS`, enable `InitiatorAkaiBulkRead=true`, and set `REFERENCE_WAV` to the reference WAV for a uniquely named sample already in RAM. Timing logs on the Pico are optional; do not change sampler RAM during the run.

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" --report "$RUN/bulk-stream-ab.jsonl" \
  bulk-stream-ab --sample 'STREAM TEST' --wav "$REFERENCE_WAV"
```

This is read-only; it records `FWVER`, the OS version reported by `STAT`, and both streaming capabilities. It alternates `BPSR` (2 KiB SCSI commands) and `BPSR4` (4 KiB) five times each, with the same 8 KiB windows and USB pipeline. Each read must match the WAV byte-for-byte and leave the sample list/header unchanged. A failure stops the run without a retry or fallback. The report includes the host medians and PCM SHA-256. For SD-side details, share only representative `Akai Bulk RX stream` lines for each mode, not the full log (`grep 'Akai Bulk RX stream' /Volumes/BLUESCSI/log.txt`).

### Verify Bulk readback against SDS

The full `suite`, `suite --phase sample`, and `provision-suite` check `BULKREADCAPS` before the first write. With `--apply`, they verify the target Sample as described below before Trim or XSET testing. They also compare the WAV when you pass `--reference-wav` or run `provision-suite`. A mismatch stops later settings tests. `--phase settings` does not require Bulk reads. To test reads alone, use `bulk-read`:

Flash a UF2 that supports Bulk reads, set `InitiatorAkaiBulkRead=true` under `[SCSI]` on the SD card, and reboot. `bulk-read` does not write to RAM and does not require `--apply`. Choose a uniquely named existing Sample with 1–32,768 frames, ideally a non-silent waveform longer than 2,048 frames. Do not edit RAM from the sampler or another application during the test.

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/bulk-read.jsonl" bulk-read --sample ROUNDTRIP
```

The test reads all data separately using `BPCM` (Bulk) and `PCM` (SDS), verifies that the Sample list and header are unchanged, and compares every PCM byte. On a match it logs `bulk-read-pass` and the SHA-256 digest; on a mismatch it logs the first differing frame and both digests. If Bulk fails, it stops without falling back to SDS. If `disable` also fails, check the sampler's state before retrying.

## Sample: XSET edits and out-of-range rejection

Set `InitiatorAkaiSampleEdit=true` and use a UF2 that supports `XSETCAPS`. Choose a disposable mono Sample with all loops off, no stereo link, a playback range of at least 17 frames, and at most 32,768 frames total. The Sample can already be trimmed. Without `--apply`, the test reads the current header and shows the proposed header without writing to the sampler.

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/xset-preflight.jsonl" xset-suite --sample ROUNDTRIP
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/xset-suite.jsonl" xset-suite --sample ROUNDTRIP --apply
```

After editing basic settings, the test sets loops 1–4 together (Dwell values of `1`, `217`, and `9998` ms and `HOLD`, with a `0.5`-frame fractional length). It then bypasses host-side input validation to send two cases to the firmware: **AT is one frame past the playback end**, and **the fractional part of the length alone puts the loop start before the playback start**. Both must return `ERR invalid-sample-loop`; the test immediately checks that `SDAT` and the Sample list are unchanged. For valid edits, it checks each readback and restores settings, then verifies that all PCM is unchanged and logs any differences in the restored header. It stops if the target changes unexpectedly or the firmware returns anything other than the expected rejection for an invalid case.

## Sample: Trim, Loop, and PCM

Prepare a disposable mono Sample of 64–32,768 frames. Use the full playback range, with no loop (Loop 1 initially has AT=0, length=0 or 1, and Dwell=0), and **confirm on the sampler that there is no stereo pair**. The CLI accepts only `SSPAIR` values of `0000` or `ffff` and does not modify this field. If possible, use a known 16-bit PCM WAV that is not all zeros, and pass the original file with `--reference-wav`.

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/sample.jsonl" sample --sample ROUNDTRIP --apply
```

The test reads back a fresh header after each stage: Trim, set Loop 1, clear Loop 1, and restore Trim. It also sends three invalid Trim requests (end position equal to the frame count, start and end reversed, and a range that excludes an active loop), and checks that the firmware rejects them without changing the header. It compares every PCM byte before and after the test. Without `--reference-wav`, this checks only that PCM stayed unchanged, not that it matches the original waveform. Samples of 801 frames or more require multiple `PCM` requests.

The same `SSET` and loop-edit `XSET` readback rule applies regardless of sampler model or OS version. For each active loop's corresponding inactive slot, the AT words must match either the request or the ROM-derived result computed from the requested 32.16 loop length. The paired slot's Dwell must remain zero, and this rule does not relax checks for `TSET` or `CSET`. The suite still reports exact header restoration separately. A sampler that produces a different value fails verification; a shared rule does not establish compatibility with untested hardware.

On S3000XL OS 1.52, `ROUNDTRIP` read back as 22,628 frames with `SSPAIR=ffff` and an unused Loop 1 length of `0`. The test sends length `1` to `CSET`, as required by the firmware. Only if the original length was `0` does the test accept either `0` or `1` after clearing, provided the other loop fields remain disabled. The final report records `header_restored_exactly` and the differing offsets separately, so `0 → 1` is not reported as an exact restoration.

### AT remains set after turning TIME off on the sampler

If you cannot set AT to `0` from the sampler, use `clear-loop --sample ROUNDTRIP --apply` to test only `CSET`. This requires zero Dwell in every loop slot and a playback mode of `No looping` or `One-shot`. The test preserves the current playback mode and Trim. To compare the pre-clear PCM with an earlier read, pass the `pcm_sha256` from a previous report's `sample-backup` entry to `--expected-pcm-sha256`. Otherwise, the test compares only the reads taken before and after the current CSET operation.

### Start with the S2000's current OS

Do not update the sampler OS for the initial comparison. Power off both devices before reconnecting the SCSI cable. Keep the same BlueSCSI UF2 and INI. Omit `--sample ROUNDTRIP` if no test Sample with that name exists.

```sh
python3 "$TOOL" "$PORT" --model S2000 \
  --report "$RUN/s2000-baseline.jsonl" baseline --sample ROUNDTRIP
```

## Program and Keygroup settings

`settings` and `assign-zone` still default to `VST WORK`, Keygroup 0. With extended firmware, `--program` accepts a unique Program name in RAM, and `--keygroup` accepts a zero-based index of an existing Keygroup. You do not need to select a Keygroup for Program fields. Older firmware supports only the original test conditions: `VST WORK` at list index 0–15, with one Keygroup and a playable range that includes note 60.

If the Zone is empty, the test assigns the existing `ROUNDTRIP` Sample from RAM and reads back Velocity `0–127` and Pan `0`. It does not transfer PCM. The assignment stays in place, and occupied Zones are never overwritten.

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/zone2-assignment.jsonl" assign-zone2 --sample ROUNDTRIP --apply
```

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/attack.jsonl" settings attack 70 --apply
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/lfo.jsonl" settings lfo1-rate 30 --apply
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/output.jsonl" settings output-raw 0 --apply
```

These examples edit a named Program and its second Keygroup. Start with a copy of saved data.

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/bass-kg1.jsonl" settings attack 70 --program 'BASS TEST' --keygroup 1 --apply
python3 "$TOOL" "$PORT" --model "$MODEL" \
  --report "$RUN/bass-level.jsonl" settings program-level 80 --program 'BASS TEST' --apply --retain
```

`settings` reads back the target header to verify the change and restores the original by default. When changing a Keygroup, it also checks the Program header. `--apply --retain` leaves the verified value in the sampler's RAM; it does not save to disk. No write occurs if the requested value already matches. Other available fields include `sustain`, `cutoff`, `zone2-pan`, `zone2-velocity-low`, and `zone2-velocity-high`.

`output-raw` accepts only raw values `0` and `255` (observed as `1` and `OFF` on the CD3000XL display). **The test does not verify audio at the physical outputs.** To check routing, set the value on the sampler and record both the selected and unselected outputs. Check envelope attack and LFO period separately from the readback test as well.

## Write and restore Global and Misc settings

A hardware log captured through BlueSCSI confirmed a Program Change receive channel round trip of `1 → 6 → 1`. Only offset `0` changed on write (`00 → 05`), and all 48 bytes matched the original after restoration. This log did not establish the model or OS version, panel display, Off or Omni behavior, or tuning behavior.

1. On an S2000 or S3000-series sampler, note the current GLOBAL panel settings. Do not change them from another client or the panel during the test. Use a UF2 that supports Global writes and set `InitiatorAkaiGlobalWrite=true`.
2. Follow the README to run `read` and preview `set`. Start by choosing a different normal channel number and apply it with `--apply --backup <new-file>`. Compare `actual` in the JSON output with the display. Run `restore <same-file> --apply` and verify that the original 48 bytes and panel display are restored.
3. Test Off, Omni, `--tune-semitones`, and `--tune-cents` separately. Use small tuning changes and a fresh backup for each test, then restore from it. For tuning, compare both the panel display and the sound. Matching readback does not guarantee an audible change.
4. If ACK or readback fails, run `read` instead of resending the write. If the state matches the original, no restore is needed. If it matches the intended change, restore from the backup. If it matches neither, do not restore automatically. Compare the actual values with the backup and verify and recover from the panel. Disable the INI write flag after testing.

## Reports and error recovery

The CLI never overwrites JSON Lines reports. They record the original header, the header to be written, and the readback. If the firmware accepts a write that should have been rejected, a timeout occurs, or the response does not match, the test stops. There is no general automatic retry, rollback, or deletion; the temporary Program cleanup described above is a specific exception. After a failure, check the sampler and review the report before restoring from saved data if necessary.
