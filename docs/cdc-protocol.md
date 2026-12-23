# USB CDC Protocol Reference

USB CDC is the transport for both binary SCP1 and AKAI text commands. The
text framing rules below do not apply to SCP1 binary messages. For the INI
settings and build options, see **Build and install** in [the firmware guide](firmware.md).

## AKAI text framing

- Send one uppercase command per line, terminated by LF (`\n`), not CRLF. When a command takes arguments, put one ASCII space after the command followed by lowercase hex without separators.
- Names use the [AKAI SysEx character set](https://lakai.sourceforge.net/docs/s1000_sysex.html), not ASCII: `0–9` are codes 0–9, space is 10 (`0a` hex), `A–Z` are 11–36, and `# + - .` are 37–40 (`25 26 27 28` hex). Pad name fields to 12 bytes with `0a`. Lowercase hex is the CDC transport syntax; lowercase letters are not valid in AKAI names. The host tools show out-of-range readback codes as `?` rather than interpreting them as letters.
- Wait for the complete LF-terminated reply before sending the next command, except for `CANCEL` as described below. Capability queries return a plain identifier or an `ERR` line. Metadata and PCM reads return `OK <hex>` or `ERR <reason>`, except `HWSTAT` and `FWVER`, which return `OK <JSON>` on success. Upload commands have their own progress responses.
- `PING` returns `AKAI-LIST-1` without accessing the sampler. SCSI operations described here require Initiator ID 7 and target the sampler at ID 6. Capability replies describe firmware features and settings, not sampler support.

## Sharing one CDC port with SCP1

With both `InitiatorAkaiCdcText=true` and `InitiatorScsiBridge=true`, each new
CDC connection starts in ordinary AKAI command mode. To use SCP1, send
`SCP1BEGIN\n` while idle and wait for exactly `OK SCP1-1\n` before sending
binary frames. An active AKAI transfer refuses the switch. Do not pipeline
across the switch or send text during SCP1.

Finish SCP1 Bulk mode normally, then drop DTR and close the port. Reopen for
AKAI text commands after firmware cleanup; don't queue commands during teardown.

### Direct SCP1 (metadata and PCM reads)

`Scp1Client::connect` expects a port already in SCP1 mode. Use
`Scp1Client::connect_hybrid` when both firmware flags are enabled. After the
switch, the Rust client uses SCP1 for inventory and PCM reads. Its direct
upload APIs, which send both the sample header and PCM over SCP1, are
deprecated. Metadata and PCM reads are not deprecated.
Streaming PCM reads require a Pico build with `SCP1_WIDE_DATA_IN=ON` and
`SCP1_PCM_STREAM_IN=ON`, and `InitiatorScsiBridgePIO=true` in the INI.

SCP1 requests carry CDBs and any outgoing data; `SPR1` replies carry status and
the transferred lengths. Streaming DATA IN returns raw PCM chunks in `SPD1`
frames before the final `SPR1`. Treat the chunks as provisional until the
command completes successfully. Capability probes (`CP32`, `CPI1`, `CAP1`)
do not select the sampler. See the [Rust client guide](https://github.com/phunks/bluescsi-v2-akai/tree/main/rust/akai-client)
for the API and the [hardware round-trip guide](bluescsi-akai-roundtrip.md)
for the verified test scope.

`SCP1BEGIN` itself issues no SCSI command. On a dedicated sampler bus,
disconnecting SCP1 before successful AKAI mode exit may reset the whole SCSI
bus, even between CDBs. Do not retry writes automatically.

### Experimental CP64 streaming read (Python and Pico only)

`CP64` extends the PCM **read** size, not the sampler window, DATA OUT,
ordinary reads or discard diagnostics. A zero-CDB probe with tag `CP64`
requires `SPR1` byte 11 equal to `0xc0` for support. Zero means unsupported.
Like `CP32`, it tests the bridge, **not** the sampler or OS. The normal
`--fast-read` preset still uses CP32.

**No protocol change:** This update makes no CDC or SCP1 protocol change;
the command and frame definitions below are unchanged. The `CP64` probe
tests the bridge only, not sampler or OS support. Decode A is an experimental
Pico-side decode change, not merged into `main` and not included in the
normal release UF2; it adds no Rust client or app support and leaves the
default split-control upload path and `--fast-read` preset unchanged. The
S3200XL OS 2.00 hardware observations and reproduction commands are in the
[round-trip guide](bluescsi-akai-roundtrip.md#s3200xl-os-200-decode-a-streaming-read-comparison).

* Only a 65,536-byte read uses request flags `0x00c0` (`0x00c1` if
  conditional on previous GOOD), zero DATA IN and OUT length words and the
  exact six-byte CDB `0e 00 01 00 00 80`. The high-count bit `0x80` is not
  a generic length extension. The ordinary PCM flags `0x40`/`0x41` still
  encode nonzero lengths through 32,768. Split intermediate tails into
  ordinary reads no larger than 32,768 bytes.
* `SPD1` framing is unchanged: offsets are byte **starts**, so the last of
  32 full 2 KiB chunks begins at 63,488. Keep the running total wider than
  16 bits. No 64 KiB PCM buffer is needed on the Pico.
* For PCM replies, `SPR1` byte 11 is `0xc0` with a zero IN word only when
  the actual count is 65,536. Short counts, including zero, use `0x40` and
  the actual IN word. The full-count marker alone never commits data:
  require matching tags, contiguous chunks, exact total, zero OUT count,
  successful transport, GOOD status and command-complete message.

The sampler request is independent of the CDB size. Python `benchmark` and
`download` accept experimental `--window-bytes 1048576` or `2097152` with
`--pcm-in`. Each request is capped at the remaining sample length. This does
not extend upload verification, change `--fast-read`, or detect the target's
limit. Sampler-window hardware facts and reproduction commands are in
[window validation](bluescsi-akai-roundtrip.md#experimental-1-mib-and-2-mib-sampler-windows),
not in this protocol reference.

### Python compatibility paths

For the Python CLI, `--hybrid list` stays in AKAI text mode. `--hybrid download`
and `--hybrid benchmark` fetch sample metadata through AKAI text commands
before switching to SCP1; these commands require target ID 6. Bulk setup,
readiness polling and teardown are still SCP1 requests.

`--fast-read` on `benchmark` or `download` selects 512 KiB requests, 32 KiB
streaming CDBs (CP32) and pipeline 2. Confirm this on a matching resident
sample before `--hybrid upload ... --scp1-readback`. That option uses the
same streaming settings after LIST and SDAT verification; override the sampler
window with `--readback-window-bytes`. Text capability checks still run before
writing, but CP32 is probed **after** the upload and one-way `SCP1BEGIN`.
Failure leaves the uploaded sample in RAM; no automatic fallback or retry.
With `--roundtrip-timing`, `SCP1PCMTIME` is queried before switching, outside
reported durations. `read_pcm_ms` is unavailable and omitted for SCP1 reads.

### Split-control PCM upload (`SCP1WRITE`)

Use this workflow for uploads. Start in AKAI text mode on a Hybrid port and
do not send `SCP1BEGIN` first. In Rust, use
[`AkaiTextClient`](https://github.com/phunks/bluescsi-v2-akai/tree/main/rust/akai-client) with `prepare_split_append()`
then `append_split_prepared()` for full PCM readback verification. This path
checks `SCP1WRITECAPS` and `BPSRTCAPS`. The Python CLI's `--hybrid upload …`
defaults to split control and checks `SCP1WRITECAPS` and `BPSRWCAPS` before
writing, or `SCP1WRITECAPS` and `BPSRTCAPS` with `--roundtrip-timing`.

In Hybrid mode with `InitiatorScsiBridgePIO=true`, compatible Pico firmware
answers `SCP1WRITECAPS` with `SCP1WRITE-1` when `InitiatorAkaiBulkUpload` is
enabled and the initiator ID is 7. The readback capability also requires
`InitiatorAkaiBulkRead`. Both flags default to `true` in AKAI text mode. The
client checks the append slot, name and capacity over AKAI CDC before
sending `SCP1WRITE <hex>`: slot (1 byte),
frame count (3 bytes little-endian), rate (2 bytes little-endian) and the 12
encoded name bytes. Use exclusive control of the sampler; firmware does not
repeat the host's append checks.

`OK SCP1WRITE-1` means the sampler acknowledged the header and the port has
switched to SCP1. Send only matching Bulk PCM DATA OUT commands to target 6,
never raw control CDBs or text. The final successful `SPR1` signals the
return to AKAI CDC on the same connection. Wait for it before `SDAT` or
`BPSRT`/`BPSRW`; these readback commands start in text mode and return raw PCM.
On failure, close the connection and inspect sampler RAM;
cleanup can reset the SCSI bus. Do not retry automatically.
Rust's `append_split_prepared_fast()` still verifies transfer completion,
the sample list and the new header, but skips PCM readback. It uses the same
preparation and capability checks. For a batch of independent mono channels,
start with `prepare_split_mono_append()`, reuse the plan with
`append_split_batch_fast()`, and finish with `verify_split_batch()` to check
the final inventory and pre-existing native stereo headers. A new sample can
appear before the end of `LIST` (for example, when a deleted sample's position
is reused). Use `plan.entries()` after verification for final indices, since
later inserts can shift earlier results. Neither fast path detects corruption
confined to stored PCM without additional readback. For a verified batch,
use `finish_split_batch_scp1` instead of `verify_split_batch`: it checks the
inventory and resident stereo headers before a single one-way `SCP1BEGIN`,
then compares every uploaded channel at its final slot. Close the connection
before using AKAI text again.


The old direct upload path requires `--legacy-direct` and prints a deprecation
warning. `--split-control` remains accepted as an explicit alias for the
default. This does not deprecate the underlying SCP1 protocol.

With `--split-control --roundtrip-timing`, `upload_ms` is host time from
preflight through the final successful write reply, `read_ms` is host time
from header readback through full PCM verification, and `elapsed_ms` covers
both. `upload_pcm_ms` and `read_pcm_ms` are Pico-side sums of PCM SCSI command
durations, including the commands' selection and completion, not USB wire
timings or the raw SCSI data-phase duration. They exclude Bulk setup/exit and
readiness polling. The upload command duration can include USB backpressure
while SCSI is waiting for more PCM. Use `--timing` as well for JSON.

Timed readback requires `BPSRTCAPS` → `AKAI-BULK-STREAM-TIMED-1` and uses
`BPSRT` with the same parameters and PCM framing as `BPSRW`. Only its final
reply differs: `DONE PCM_US <decimal>`. After the successful split upload,
`SCP1PCMTIME` returns `PCM_US <decimal>` once in AKAI CDC mode. The CLI reads
that statistic after verification, outside the reported action times.

## Read the last SCP1 session over USB

Enable `InitiatorScsiBridgeTiming=true` in the existing `[SCSI]` section of
the Hybrid configuration and reboot once. After a transfer, close the port
(drop DTR), then reconnect in text mode **without** sending `SCP1BEGIN`.
Send `SCP1LASTTIMING\n`. This read-only query does not select a SCSI target,
consume the snapshot, or read the SD log. Power loss or reset clears the RAM
snapshot. The existing `scp1-timing.txt` log is still written when enabled.

```sh
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid benchmark 4 "$WAV" --pipeline 4 --runs 1
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid last-timing
python3 tools/bluescsi_akai_passthrough.py "$PORT" --hybrid last-timing --json
```

Use a resident mono sample and its matching WAV. A single benchmark session
aggregates **all** trials and pipeline depths, not just the last trial. Use
one run and one depth to compare against a single host measurement.

The response is one `SCP1LASTTIMING` line with space-separated decimal
`key=value` fields. Parse by name, not position. `ERR no-timing` means no
snapshot is available; `ERR timing-disabled` means timing is disabled.

| Fields | Meaning |
| --- | --- |
| `commands`, `failed`, `interrupted`, `in_bytes`, `out_bytes` | Session totals and interruption flag, including non-PCM commands. |
| `chunks`, `boundaries`, `immediate_rearms` | Streaming PCM IN DMA chunks, internal chunk boundaries and same-poll restarts. |
| `dma_us`, `decode_us`, `rearm_us` | DMA start to observed completion, chunk processing, and observed completion to next DMA start within a CDB. |
| `frame_wait_count`, `frame_wait_us` | Waits for a free PCM transmit frame after DMA completion was observed. |
| `bulk_commands`, `bulk_bytes` | Bulk IN commands and bytes. |
| `inner_gaps`, `inner_us`, `boundary_gaps`, `boundary_us` | Counts and times between consecutive Bulk IN commands within a batch and across batches, respectively. |

Times are cumulative microseconds. Processing and frame waits can overlap
the restart interval; do not add all counters to estimate wall time.

## BlueSCSI firmware version

Send `FWVER\n` while idle. It does not issue any SCSI command and works without a connected sampler, provided AKAI CDC mode is enabled. For example:

```text
OK {"firmware_version":"2026.08.18-dev","akai_firmware_version":"0.3.1","akai_patch_id":"0123456789abcdef0123456789abcdef01234567","akai_api_version":1,"bulk_timing":false}
```

- `firmware_version` is the upstream `BLUE_FW_VERSION` (`FW_VER_NUM` and `FW_VER_SUFFIX` in `src/BlueSCSI_config.h`), not the sampler OS. This repository pins the upstream source revision in `justfile`.
- `akai_firmware_version` is this custom firmware's release number, maintained as `akaiFirmwareVersion` in the `BlueSCSI_akai_serial.h` section of `patches/bluescsi-akai.patch`. Run `just set-firmware-version 0.3.1` (with the desired version) to update the patch and the example above together. The recipe does not create a Git tag or publish a release.
- `akai_patch_id` is the Git blob ID of `patches/bluescsi-akai.patch` at build time. The value above is illustrative. `just build-pico` and `just build-pico-bulk-timing` populate it, including for uncommitted patch changes. Direct CMake builds default to `unknown` unless an ID is provided. This identifies patch contents, not the complete binary or toolchain.
- `akai_api_version` versions the `FWVER` response schema only; continue to use the individual CAPS queries for feature support. `bulk_timing` identifies a build with Bulk timing logs enabled.

`FWVER` returns `ERR transfer-active` during an upload without cancelling it. Early `FWVER` replies omit `akai_firmware_version` and `akai_patch_id`; older firmware may return `ERR invalid-command`.

The host equivalent is `bluescsi_akai_info.py PORT --firmware-version`. To read the sampler OS instead, use `--status`.

## Experimental queued Bulk upload

`BULKQCAPS` returns `AKAI-BULK-QUEUE-1` with `InitiatorAkaiBulkUpload=true` and Initiator ID 7. The old `BNHD` / `BDAT` protocol is unchanged. On the host, use `bulk-speed --queued --apply` to benchmark the new upload against ordinary `bulk-speed`; use a different unused Sample name and report path for each run.

Each window contains exactly two PCM blocks (up to 4,096 bytes each), except when only one remains. Send the entire window before waiting for its single LF-terminated response:

- First line of the first window: `BQHD <BNHD metadata and first PCM block in hex>`.
- First line of later windows: `BQDT <8 lowercase hex digits for the zero-based PCM byte offset, then PCM hex>`.
- Second line when the window contains two blocks: `BQNX <8 lowercase hex digits for the PCM byte offset, then PCM hex>`.

BlueSCSI can drain the look-ahead line while polling for the sampler's header ACK or while SCSI is busy; it does not send any PCM to the sampler before the header ACK. Each window returns `ACK; received=N scsi_done=M` or, for the final window, `DONE; received=N scsi_done=M` after bulk-mode cleanup. The decimal offsets count the contiguous validated USB input and the PCM bytes in successful SCSI commands, respectively. On an error they can differ. They do not prove that an interrupted SCSI block left RAM unchanged, and the test CLI does not automatically retransmit, resume, or roll back. Wait for the window reply before sending more data, `CANCEL`, or another command. The existing timing log fields can overlap with each other in this mode; do not add CDC and SCSI durations to estimate wall time.

## Experimental binary Bulk transport

These are AKAI CDC commands, not SCP1 frames. In the Rust crate, the standalone `upload_pcm`, `download_pcm`, and `ReadMode` APIs are deprecated. Use `Scp1Client::download_pcm` for reads and `SCP1WRITE` split control for uploads.

`BULKBCAPS` returns `AKAI-BULK-BINARY-1` on Initiator ID 7. The usual `BULKUPLOADCAPS` and `BULKREADCAPS` still determine whether each direction is enabled. Binary framing does not change the AKAI header ACK handling or the SCSI data block sizes. `bulk-speed --binary --apply` uses both binary directions and a maximum download size of 4 KiB per request. Use `--binary-8k` instead to compare with 8 KiB requests at the same upload settings. Host clients can call `upload_windows(..., binary=True)` and `read_binary_block(...)` in `tools/bluescsi_akai_bulk.py` with an open raw CDC port. The caller must handle sampler metadata, slot checks and capability negotiation.

- Upload: send `BBHD <18-byte BNHD metadata in hex>\n` followed immediately by raw PCM for the first window. For later windows, send `BBDT <8 lowercase hex digits for the PCM byte offset>\n` followed immediately by raw PCM. Send exactly `min(8192, remaining PCM bytes)` per window, with **no trailing LF**. The window replies and cumulative offsets are the same as queued hex. Only send `CANCEL` between complete windows. If a window is rejected or truncated, stop, disconnect/reopen CDC before issuing commands (reboot BlueSCSI if it has not detected disconnect), and inspect sampler RAM before retrying. Never retry SCSI writes automatically.
- Download: send `BPRW` with the same argument format as `BPCM`. Use at most 2,048 frames unless `BPR8CAPS` returns `AKAI-BULK-READ-8K-1`, which allows up to 4,096 frames (8 KiB) in one request. The firmware still reads the SCSI data in chunks of up to 2 KiB and requires the sampler to advertise exactly the requested total size. Success is `OK\n` followed by exactly `2 × frame count` raw bytes, with no trailing LF; failure returns `ERR` with no PCM and no automatic fallback. Read by length, not by delimiter, once the success header is received.

## Experimental pipelined Bulk read

With `InitiatorAkaiBulkRead=true` and Initiator ID 7, `BPSRCAPS` returns `AKAI-BULK-STREAM-1`. Send `BPSR` with the `BPRW` argument format, requesting 1–32,768 frames. The firmware alternates between two buffers, each holding up to 4,096 frames. Each SCSI window uses the existing Bulk read procedure (up to four 2 KiB SCSI data commands). Only fully validated windows are sent. The previous window is queued to USB while the next SCSI window is being prepared and read; the firmware services USB at SCSI polling opportunities, not during a blocking DATA IN routine.

With the same guards, `BPSR4CAPS` returns `AKAI-BULK-STREAM-4K-1`. `BPSR4` takes the same arguments and is an opt-in experiment: it uses up to two 4 KiB SCSI `0E/80` commands per window, with no retry or fallback. The window size and USB pipeline are the same as `BPSR`. This capability indicates firmware support, not sampler compatibility.

Both replies are a sequence of `OK\n` headers, each followed by exactly `2 × min(4096, remaining frames)` raw bytes, and a final `DONE\n`. A failed window produces an `ERR` line instead of that window or `DONE`; the client must discard all previously received windows for that request. Do not send any command while a stream is in progress. If USB disconnects or stalls before the reply is fully queued, reconnect before issuing another command. `read_binary_stream(...)` in the host library handles this framing (`scsi_4k=True` selects `BPSR4`). Use `bulk-stream-ab` to compare the two on a resident Sample without an upload.

`BPSRWCAPS` returns `AKAI-BULK-STREAM-WIDE-1` under the same guards. Experimental `BPSRW` keeps the `BPSR4` command size but requests 16 KiB (8,192 frames) per sampler window, so its `OK\n` replies contain exactly `2 × min(8192, remaining frames)` PCM bytes. All other framing and failure rules are unchanged. Use `bulk-stream-ab --wide` to compare `BPSR4` and `BPSRW`; sampler compatibility with the larger request is not implied by the capability.

`BPSRECAPS` returns `AKAI-BULK-STREAM-EARLY-1` under the same guards as `BPSRWCAPS`. `BPSRE` uses the same request arguments and SCSI operation sizes as `BPSRW`, but sends `OK\n` plus `2 × min(2048, remaining frames)` PCM bytes for each strictly completed SCSI data command. A short final block is allowed. All blocks remain provisional until `DONE\n`, which requires successful sampler-mode cleanup. An `ERR` may follow any complete block, including the last one; discard the entire request on error, missing `DONE`, or truncation. This mode does not accept raw SCSI commands. Compare it against `BPSRW` using `bulk-stream-ab --early`.

The timing build emits one `Akai Bulk RX stream` summary per valid stream request. `scsi_us` sums full window calls; `command_us` covers PCM SCSI commands and includes `data_us`. `overlap_queued_bytes` counts reply bytes queued inside those calls (only previous-window bytes on `BPSRW`, possibly current-window blocks on `BPSRE`). `final_drain_us` measures how long the final drain takes to queue the remainder, not USB delivery completion. `windows` and `commands` count attempts; `bytes` counts PCM from successful data commands. Use `status=0 disable=0 usb_incomplete=0` for performance comparison.

## Experimental PC-driven read CDB bridge

With Bulk read enabled on initiator ID 7, `CDBCAPS` returns `AKAI-READ-CDB-1`. `CDB <12 lowercase hex digits>[<36 lowercase hex digits>]\n` sends a host-specified six-byte CDB to sampler ID 6. The optional bytes are allowed only for the 18-byte read request SysEx. An allowlist restricts the bridge to Bulk read mode enable/disable (`09`), queue polls (`0D`), the `RSPACK` read request (`0C`), and Bulk DATA IN (`0E/80`, at most 4096 bytes). No sample writes or arbitrary CDBs are supported.

Each command returns `OK\n` followed by exactly the command's DATA IN length (0, 3, or the byte count encoded in `0E`), or one `ERR` line with no data. `ERR cdb-status N` reports the status from the strict SCSI executor. The host waits for each reply before sending another CDB; it owns readiness polling, window offsets, validated counts, and mode disable. Other operations are blocked during a CDB session. The bridge attempts to disable Bulk mode on CDC disconnect or after ten seconds without a new CDB; after timeout or a broken binary reply, reconnect before sending more commands. Do not automatically retry. `bulk-stream-ab --cdb` compares this stop-and-wait bridge with `BPSRE` using the same 16 KiB sampler requests and 4 KiB data commands. This is a baseline, not a queued CDB implementation.

This text-command CDB bridge checks the read-only request envelope but does not interpret the sampler's sample index, frame offset, or window size. Those policies belong to the host. DATA IN lands directly in the aligned CDC response buffer and uses no intermediate PCM copy. This is not the SCP1 streaming path.

## Transfer cancellation

Send `CANCELCAPS\n` while idle. Initiator ID 7 returns `AKAI-TRANSFER-CANCEL-1`; no additional INI flag is required. `CANCEL\n` takes no arguments. Keep reading from the same port; there is one LF-terminated response per command, in send order.

- **SDS download (`PCM`):** A GUI may send `CANCEL` while awaiting the `PCM` reply. If the firmware sees the complete cancel line before the final packet acknowledgment, the `PCM` reply is `ERR transfer-cancelled` (no partial PCM), followed by the `CANCEL` reply. If `PCM` has already finished or failed, read its ordinary reply first, then the `CANCEL` reply (`OK IDLE`). In either case, stop issuing further `PCM` requests and discard any accumulated data if the GUI is cancelling the entire download.
- **SDS and Bulk uploads:** Stop sending `DAT` or `BDAT` and send `CANCEL` at a command boundary. If a complete upload command is already in flight, its `ACK`, `DONE`, or `ERR` arrives before the `CANCEL` reply. The current SCSI operation is not interrupted. Never insert `CANCEL` into a partially sent command line.
- **Bulk download (`BPCM`) and single-block probe (`BULK`):** No in-flight cancellation; wait for the ordinary reply and do not start another request. A `CANCEL` queued during the command returns `OK IDLE` after that reply.

| `CANCEL` reply | Meaning |
| --- | --- |
| `OK CANCELLED` | An active transfer was stopped and the applicable SCSI cleanup commands completed. SDS sends a CANCEL handshake if the exchange has started; streaming Bulk upload exits MIDI-over-SCSI mode. |
| `OK IDLE` | No active cancellable transfer. No SCSI command was sent for this `CANCEL`. |
| `ERR cancel-cleanup; sds <status>; disable <status>` | The firmware stopped the transfer locally, but sending SDS CANCEL and/or disabling MIDI-over-SCSI returned a nonzero status. Inspect the sampler before trying another transfer. |

Cancellation never deletes or rolls back a Sample. An interrupted upload can leave a Sample (possibly incomplete) in RAM. Inspect `LIST` / `SDAT` and use a separate explicit delete operation if needed. The cancellation path has been tested with a simulated sampler, not on hardware.

## Read-only commands

| Command | Purpose |
| --- | --- |
| `LIST` | List RAM samples. |
| `STAT` | Query sampler status (`INFOCAPS` returns `AKAI-INFO-1`). |
| `INQUIRY` | Read fixed 11-byte and, when the standard prefix matches, 36-byte SCSI INQUIRY data from sampler ID 6. |
| `MODE` | Read the current front-panel mode without switching it. |
| `MODEPAGE` | Read the raw XL panel page word without switching the panel. |
| `MODEFLAGS` | Read raw diagnostic `dword[51]` without changing the panel. |
| `HWSTAT` | Report sampler RAM telemetry and board presence status. `HWCAPS` returns `AKAI-HARDWARE-1`. |
| `GDAT` | Read the Global Misc block. `GDATCAPS` returns `AKAI-GLOBAL-READ-1`. |
| `PLIST` | List RAM programs (`READCAPS` returns `AKAI-PROGRAM-1`). |
| `SDAT 00ii` | Read a Sample header. `ii` is the one-byte Sample list index. |
| `PDAT ii` | Read a Program header. `ii` is the one-byte Program list index, not a MIDI Program number. |
| `KDAT iikk` | Read a Keygroup header. `ii` is the Program list index and `kk` is the Keygroup index (`00`–`7f`). |
| `MDAT tt` | Read the resident Multi header (`ff`) or a Part (`00`–`0f`). `MULTICAPS` returns `AKAI-MULTI-READ-1`. |
| `PCM iioooooooocccc` | Read 1–800 frames through SDS (`PCMCAPS` returns `AKAI-PCM-1`). |
| `BPCM iioooooooocccc` | Read 1–2048 frames through SCSI bulk (`BULKREADCAPS` returns `AKAI-BULK-READ-1` when enabled). |

List indices are zero-based. Metadata payloads are AKAI SysEx bytes represented as hex. For `PCM` and `BPCM`, `ii` is the Sample list index, `oooooooo` is the four-byte big-endian start frame, and `cccc` is the two-byte big-endian frame count. Check `LIST` and `SDAT` first and request only frames within the sample. For example, `PCM 00000000000001` requests one frame starting at frame 0 of Sample index 0.

`PCM` returns signed 16-bit little-endian PCM bytes as hex. `BPCM` requires `InitiatorAkaiBulkRead=true` in `[SCSI]`. It returns the raw byte order from the sampler, so compare against SDS on the target sampler and OS before assuming the same byte order. Bulk read does not return partial data, retry, or fall back to SDS.

`INQUIRY` takes no arguments and requires no additional INI flag. It requires Initiator ID 7 and is rejected with `ERR transfer-active` while an SDS or Bulk upload, a CDB session, or a pending created-work Keygroup handoff is active. Otherwise it sends at most two fixed six-byte CDBs to sampler ID 6: `12 00 00 00 0b 00` for 11 bytes, then `12 00 00 00 24 00` for 36 bytes only if the first reply begins with `03 00 01 01 20 00 00 00 41 4b 41`. Success is `OK <lowercase hex>` followed by LF, containing the 11-byte reply or the full 36-byte reply. A SCSI or transport failure returns `ERR inquiry-status <status>`. It does not change sampler mode, issue writes, or disable Bulk mode.

`MODE` sends `RMISCDATA` (`0x33`) to read byte bank `1`, index `91` (`0x5b`), offset `0`, count `1`. A validated `MISCDATA` (`0x34`) response is returned as `OK <SysEx hex>`, with the value encoded low nibble first. Values `0`, `1`, `2`, `3` are Single, Single + Edit, Multi, Multi + Edit respectively. Higher values are not classified as Single or Multi. An unsupported or malformed reply is an error, not a mode. No mode-register write or additional INI flag is required. This mapping is for the XL-style panel; verify it against the panel when using another model or OS.

`MODESET` is retired. Firmware built from the current patch recognizes the old command only to return `ERR unsupported-panel-write`, without accessing the sampler. Older flashed firmware may still implement the display-only write; do not call it. For mode changes and page navigation on a confirmed, idle XL OS 1.52 sampler, the [Rust client](https://github.com/phunks/bluescsi-v2-akai/tree/main/rust/akai-client) provides `Scp1Client::set_panel_mode()` and `select_panel_page()`. These send panel keys in plain Single/Multi rather than writing the display registers. `MODE`, `MODEPAGE`, and `MODEFLAGS` remain read-only.

`MODEPAGE` uses `RMISCDATA` (`0x33`), bank `2`, index `15`, offset `0`, count `2` and returns `OK <MISCDATA SysEx hex>` with two little-endian bytes (low nibble first within each byte). Rust's `AkaiTextClient::panel_state()` reads `MODE` first and requests the page only in plain SINGLE (`0`) or MULTI (`2`). The page word's low byte must match the mode; its high byte selects the page below.

| High byte | SINGLE (`0`) | MULTI (`2`) |
| --- | --- | --- |
| `0` | SLCT | MIX |
| `1` | MIX | OUT |
| `2` | MIDI | TUNE |
| `3` | LOUD | RNGE |
| `4` | DISK | PRIO |
| `5` | DEL | RNUM |
| `6` | RNUM | Unmapped |

`Scp1Client::panel_state()` also reads the page word in Single Edit (`1`)
and Multi Edit (`3`). In both Edit modes, high bytes `0`, `4`, `5`, and `6`
map to MAIN, KGRP, SPAN, and FILT. An unrecognized page has no decoded name;
the raw word is still available. The Rust navigation API does not navigate
Edit pages.

`dword[51]` was `0x00800000` on RNUM in both modes, but is not needed to distinguish the observed pages. MULTI `INIT` is an action, not an observed page, and was not pressed.

`MODEFLAGS` uses `RMISCDATA` bank `3`, index `51`, offset `0`, count `4`. It returns `OK <SysEx hex>` with the sampler's response; a valid `MISCDATA` payload contains four little-endian bytes. Both Rust clients expose this via `panel_flags()` for diagnostics, not as a safety check for mode switches. The client returns `None` when the sampler explicitly rejects the register or when older text firmware reports `ERR invalid-command`; malformed replies are errors.

`GDAT` sends `RMDATA` (`0x10`), returning a valid `MDATA` (`0x11`) frame with 48 decoded bytes, encoded low-nibble first on the wire. It reads the whole-block settings rather than the separate byte registers, which can contain stale Global values. No additional INI flag is needed for reading. The field mapping comes from S2000 measurements; compare against the panel on other models.

`HWSTAT` sends only `RSTAT` (`0x00`). Firmware validates the device-0 `STAT` reply and its 15-byte S1000-style payload, then returns `OK <JSON>` with `sample_ram_total_bytes`, `sample_ram_free_bytes`, `stat_version_raw` (two bytes in wire order), and `boards` (`eb16`, `ib304f`, `ibm208p`, `simm`, `flash_rom`). RAM is reported as addressable sample memory (sample words × 2), not a physical SIMM inventory or a Flash ROM measurement. All board values in this version are `"unknown"`: `STAT` has no presence flags, and readable FX/routing/filter settings do not establish physical installation. No FX or filter probe or sampler setting write is performed. An unsupported layout, malformed reply, or transport failure returns `ERR`, not a report of absent hardware. No additional INI flag is required.

The Python `bluescsi_akai_info.py --status` and `--hardware` outputs also include `os_version` (a string such as `"2.00"`), decoded on the host without changing the CDC replies. The 21-byte S1000-style `STAT` frame has minor and major version bytes at offsets 5 and 6, respectively (zero-based). Real S2000 replies use a major bias of 15 (`1e 10` → `1.30`, `00 11` → `2.00`); the tool subtracts 15 for major bytes at or above 15 and otherwise uses the byte as-is. `stat_version_raw` preserves the wire values, and `os_version` is `null` if the version is unavailable. The test CLIs read the version from `STAT` by default; `--os-version` optionally overrides the report label.

## Optional features

`InitiatorAkaiCdcText=true` enables the features below by default. The former `InitiatorAkaiSerial` key is used only if the new key is absent. If SCP1 passthrough is also enabled, these features are available until the host explicitly switches the connection to SCP1. To disable a feature, add its flag with `=false` under `[SCSI]` and reboot. Existing explicit values are honored; older firmware required explicit `=true`. `InitiatorAkaiMultiRoutingWrite` also requires `InitiatorAkaiMultiWrite` to be enabled. Capability checks and command guards still apply.

| Feature | Capability query → enabled reply | Commands | INI flag |
| --- | --- | --- | --- |
| SDS upload | `CAPS` → `SDS-2` | `HDR`, `DAT` | `InitiatorAkaiSdsUpload` |
| Bulk probe | `BULKCAPS` → `AKAI-BULK-PROBE-2` | `BULK` | `InitiatorAkaiBulkProbe` |
| Bulk upload | `BULKUPLOADCAPS` → `AKAI-BULK-UPLOAD-3` | `BHDR`, `BNHD`, `BDAT` | `InitiatorAkaiBulkUpload` |
| Bulk read | `BULKREADCAPS` → `AKAI-BULK-READ-1` | `BPCM` | `InitiatorAkaiBulkRead` |
| Sample delete | `DELCAPS` → `AKAI-SDEL-1` | `SDEL` | `InitiatorAkaiSampleDelete` |
| Trim and loop settings | `TRIMCAPS` → `AKAI-TRIM-1`; `LOOPCAPS` → `AKAI-LOOP-1`; `CLEARCAPS` → `AKAI-LOOP-CLEAR-1` | `TSET`, `SSET`, `CSET` | `InitiatorAkaiLoopWrite` |
| Stereo-tagged Trim and Loop | `LOOPPAIRCAPS` → `AKAI-LOOP-PAIR-1` | Same commands; also accept XL Sample tag `83` | `InitiatorAkaiLoopWrite` |
| Extended Sample header edit | `XSETCAPS` → `AKAI-SAMPLE-EDIT-1` | `XSET` | `InitiatorAkaiSampleEdit` |
| Sample rename | `SRENCAPS` → `AKAI-SREN-1` | `SREN` | `InitiatorAkaiSampleRename` |
| Stereo pair and tag edit | `SPTRCAPS` → `AKAI-SPTR-2` | `SPTR` | `InitiatorAkaiStereoPointers` |
| Multi/Part field edit | `MSETCAPS` → `AKAI-MULTI-WRITE-1` | `MSET` | `InitiatorAkaiMultiWrite` |
| Global Misc edit (numbered channel write and restore verified on hardware; Off/Omni and tuning unverified) | `GSETCAPS` → `AKAI-GLOBAL-WRITE-1` | `GSET` | `InitiatorAkaiGlobalWrite` |
| Multi Part pitch edit | `MPITCAPS` → `AKAI-MULTI-PITCH-1` | `MSET` | `InitiatorAkaiMultiWrite` |
| Multi Part Program Change over SCSI (round-trip verified on S3000XL OS 1.52) | `MASGCAPS` → `AKAI-MULTI-ASSIGN-1` | `MASG` | `InitiatorAkaiMultiAssign` |
| Multi Part routing edit (experimental) | `MROUTCAPS` → `AKAI-MULTI-ROUTING-1` | `MSET` | `InitiatorAkaiMultiWrite` and `InitiatorAkaiMultiRoutingWrite` |
| Multi header FX index edit (experimental) | `MFXCAPS` → `AKAI-MULTI-FX-1` | `MSET` | `InitiatorAkaiMultiWrite` and `InitiatorAkaiMultiRoutingWrite` |
| Program creation | `PNEWCAPS` → `AKAI-PNAME-NEW-1` | `PNEW`, `KNEW` | `InitiatorAkaiWorkCreate` |
| Program header edit and rename | `PSETCAPS2` → `AKAI-PSET-2`; `PRENCAPS` → `AKAI-PREN-1` | `PSET`, `PREN` | `InitiatorAkaiProgramWrite` |
| Keygroup header edit | `KSETCAPS` → `AKAI-KSET-2` | `KSET` | `InitiatorAkaiKeygroupWrite` |
| Append an empty Keygroup (experimental) | `KADDCAPS` → `AKAI-KADD-1` | `KADD` | `InitiatorAkaiKeygroupAdd` |
| Delete one Keygroup (experimental) | `KDELCAPS` → `AKAI-KDEL-1` | `KDEL` | `InitiatorAkaiKeygroupDelete` |
| Program delete | `PDELCAPS` → `AKAI-PDEL-1` | `PDEL` | `InitiatorAkaiProgramDelete` |

Program and Keygroup write commands use a different header encoding from readback: `PSET` takes two 7-bit bytes for the Program index (low first), and `KSET` adds one Keygroup index byte. Both then take a 192-byte header expanded low nibble first into two bytes per header byte, and hex-encoded for CDC. Ordinary settings edits cannot change the Program name, Keygroup count, or link pointers. Use `PREN` for renaming.

`GSET` takes 192 lowercase hex characters: the original 48-byte **decoded** Global block followed by the desired 48-byte decoded block. The writable fields are Program Change reception (offset `00`: channel 0–15; `01`: Omni; `02`: enabled), fine tune (`06`: cents + 50) and master tune (`07`: signed two's-complement semitones + 9). Both tuning ranges are −50…+50. Off/Omni may preserve the current channel byte. All other bytes, including output level, must remain unchanged. The firmware compares all 48 bytes with a fresh `RMDATA`, sends at most one `MDATA` write, requires the exact success ACK, and verifies all 48 bytes with another `RMDATA`. `OK <MDATA SysEx hex>` contains the verified readback; an unchanged request returns the current frame without writing. An error after sending `MDATA` does not imply unchanged settings. Read `GDAT` before recovery; do not resend automatically. This command does not access byte registers or write to disk.

`MASG` takes 27 hex-encoded bytes: zero-based Part, zero-based MIDI channel, MIDI Program number (0–127, not the `PLIST` index), the existing 12-byte Akai-encoded Part Program name and the desired 12-byte name. The host must verify that the Program number is unique among resident Programs, and the sampler must be in Multi mode. Firmware checks the target's name and channel and rejects shared channels and OMNI Parts. It issues one MIDI Program Change using standard SCSI SEND, then checks the names of all 16 Parts. `OK` confirms that the target reached the requested name and the other names are unchanged; an already-matching target does not send MIDI. An `ERR` after SEND can leave a change in place: inspect all Parts before retrying. No automatic resend, external MIDI fallback, Program renumber, or pointer write occurs. On an S3000XL running OS 1.52, Part 1 on MIDI CH1 changed from `TEST PROGRAM` to `BS RT 000` and back (raw numbers `0 → 1 → 0`), with all other Part assignments unchanged.

`KADD` takes 14 hex-encoded bytes: one volatile `PLIST` index (0–253), one expected current Keygroup count (1–98), and the 12-byte Akai-encoded, space-padded Program name. The firmware checks the current identity, available header blocks, and tail, sends indexed `KDATA` with cleared sample assignments, and sends `PDATA` with only `GROUPS` incremented if the sampler has not updated it itself. The `OK f04700164800f7` response requires readback of the count and tail. This operation is not atomic: an `ERR` after `KDATA` does not imply that no write occurred. Inspect RAM before retrying. Do not edit the sampler concurrently. Model compatibility remains to be verified on hardware.

`XSET` takes a one-byte Sample index followed by the original and desired 192-byte **decoded** Sample headers, all hex-encoded. The firmware re-reads the current header, rejects stale data, writes allowed fields, and reads the result back. On loop-table or playback-mode edits only, the readback can differ in calculated bytes 16–18 and the four-byte AT fields of inactive slots 5–8 (dwell must remain zero). The latter normalization was observed on CD3000XL OS 1.52; those slots still cannot be written via `XSET`. The edit is not atomic: after an error, read `SDAT` again before deciding what to do. Do not automatically resend write requests; a sampler may have accepted part of an operation even if the host received an error.

`SREN` takes a one-byte `LIST` index, the original 192-byte decoded Sample header and a new 12-byte Akai-encoded, space-padded name, all hex-encoded. It requires an unpaired XL-style Sample header, a unique old name at the given index and a vacant new name. It writes only `SHNAME` (offset 3, length 12) using `SHEADER` (`0x2c`), then searches `LIST` again and verifies `SDAT` at the new index. Success is `OK f04700164800f7`. The command sends no PCM or Zone writes; sampler-side effects on Zone references are not verified. Do not blindly resend after an error.

`SPTR` takes hex-encoded `Program index + Keygroup index (bit 7 set to clear) + left Sample index + right Sample index + two original decoded 192-byte Sample headers`. `AKAI-SPTR-2` derives reciprocal addresses from matching Zone names and `SBADD` in fresh `KDAT`. To set the pair, both originals must be `03`, with either two unset pointers or an already reciprocal pair (upgrade from `AKAI-SPTR-1`). Set writes the pointers at offsets 136–137 first, then changes both tags at offset 0 to `83`. Clear requires matching tags (`03` or `83`) and reciprocal pointers; it restores both tags to `03` before clearing the pointers to `ffff`. Only these fields are written via `SHEADER` (`0x2c`). Success is `OK f04700164800f7` after comparing both complete headers. The writes are not atomic; on error inspect both headers without resending. Use disposable Samples for live testing; the tagged write is not yet hardware-verified. Older `AKAI-SPTR-1` firmware changes pointers only.

`MDAT` uses `RMULTIDATA` (`0x41`), selector 0 for the 32-byte Multi header or selector 1 for a 192-byte Part. `MSET` takes hex-encoded `target byte + offset byte + original decoded block + new field bytes`. The Multi header allows offset `03` (12 Akai name bytes). Without experimental routing enabled, Parts allow only one byte at `10` (MIDI channel 0–15 or 255), `12` (priority 0–3), `13`/`14` (low/high note 21–127, ordered), `17` (level 0–99), `18` (pan), `4b` (transpose in semitones), or `73` (fine tune in cents). The last three use signed two's-complement bytes from −50 to +50. Check `MPITCAPS` before writing `4b` or `73`; `MSETCAPS` keeps its original response for compatibility. The firmware checks the original block and writes only that field using `MULTIDATA` (`0x42`). It then verifies the readback, ignoring only the volatile Part last-note byte (`6d`). Both commands return `OK <MULTIDATA SysEx hex>`. Intended for S2000/S3000-series Multi mode; this firmware path has not yet been verified on hardware.

With the experimental routing flags enabled, `MSET` also allows Part offset `16` (raw `OUTPUT` 0–7 or 255), `71` (`PFXCHAN` 0–4), and `72` (`PFXSLEV` 0–99). Program binding and pointers remain protected.

With those same two flags and `MFXCAPS` support, `MSET` can write one Multi header FX index (`FX1`–`FX4`, offsets `10`–`13` hex). The payload is 35 decoded bytes: `ff`, one offset byte, the original 32-byte header, and one raw index byte. Only raw indices `0`–`204` are allowed; raw `205` has crashed hardware in prior research. Do not send one-based display numbers. Firmware compares the entire header before writing, requires a success ACK for a change, and verifies the entire header on readback. An unchanged request returns the fresh header without writing. The FX filename and other header bytes are not writable through this path. If a write fails, read `MDAT ff` before deciding how to recover; do not resend automatically. Readback verifies RAM bytes, not sound or FX-board support; this CDC write path is unverified on hardware and does not save to disk.

`KDEL` takes 17 hex-encoded bytes: the `PLIST` index (0–253), expected Keygroup count (2–99), zero-based Keygroup index, expected two raw block-address bytes, and the 12-byte Akai-encoded Program name. Use the Program header's bytes 1–2 for Keygroup 0, or the preceding Keygroup's bytes 1–2 otherwise (zero-based byte offsets, in readback order). The firmware rejects stale identity, count or address and requires the 192-byte Program and Keygroup header format. It sends one `DELK` (`0x13`) and returns `OK f04700164800f7` only after verifying that the count fell by one and the affected links and neighboring headers agree. This operation is intended for S2000/S3000-series samplers, not S1000. An error after `DELK` does not imply no change. Do not resend or write a replacement count automatically; inspect RAM first.
