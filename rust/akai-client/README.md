# BlueSCSI AKAI sampler client

Add the crate to the Rust editor's `Cargo.toml` as a path dependency. Adjust
the path relative to the editor manifest:

```toml
[dependencies]
bluescsi-akai-client = { path = "../bluescsi-v2-akai/rust/akai-client" }
```

If upgrading from `bluescsi-akai-bulk`, update the dependency name and path
as above and change Rust imports to `bluescsi_akai_client`. API method names
and the wire protocols are unchanged by the rename.

Pass the editor's existing raw CDC connection (`Read + Write`) to the library.
Use a worker thread for blocking I/O and keep the port exclusively borrowed
while transferring. Configure read/write timeouts on the connection (the
Python reference allows up to 35 seconds for bulk replies). Partial reads and
writes are handled by the client. On macOS the optional `macos-transport`
feature provides device discovery and an exclusive, raw `RawPort` with DTR
handling. The caller still owns polling, timeouts, and cancellation scheduling.

`Capability` maps exact versioned replies to their CDC probes; unknown tokens
are not treated as support. `FirmwareVersion::parse` reads the FWVER envelope
and reports known MODEPAGE incompatibility without guessing support for other
builds.

For PCM reads in AKAI CDC mode, use `probe_timed_pcm` once on the open port,
then `read_timed_pcm_window` for each window of up to 8,192 frames. It
validates `OK`, the exact PCM byte count, and `DONE PCM_US`; its returned
duration measures the firmware's PCM SCSI commands. No SCP1 switch or
fallback is performed. Use `Scp1Client::download_pcm` on a port already in
SCP1 mode. The legacy AKAI CDC functions
`download_pcm` (`BPSR`/`BPSR4`/`BPSRW`) and `upload_pcm` (`BBHD`/`BBDT`),
and their `ReadMode` type, are deprecated but retained for compatibility.
For uploads, use `AkaiTextClient::append_split_sample`:

```rust,ignore
fn append_split_sample(
    &mut self,
    name: &str,
    rate: u16,
    pcm: SplitSamplePcm<'_>,
    progress: impl FnMut(AppendProgress) -> ControlFlow<()>,
) -> Result<SplitSampleResult, AppendError>
```

`SplitSamplePcm` and `SplitSampleResult` are exported at the crate root:
`SplitSamplePcm::Mono(&[u8])` and
`SplitSamplePcm::Stereo { left: &[u8], right: &[u8] }` select one or two
channels; `SplitSampleResult::Mono(SplitAppendResult)` and
`SplitSampleResult::Stereo { left: SplitAppendResult, right: SplitAppendResult }`
return their verified results. Each PCM slice is signed 16-bit little-endian
mono per channel; `rate` is 11025, 22050 or 44100 Hz. For stereo, pass the
base `name`: the call uploads the `NAME-L` and `NAME-R` Samples.

```rust,ignore
use bluescsi_akai_client::{AkaiTextClient, SplitSamplePcm, SplitSampleResult};
use std::ops::ControlFlow;

let mut text = AkaiTextClient::connect(&mut port)?;
let result = text.append_split_sample(
    "KICK",
    44100,
    SplitSamplePcm::Mono(&kick_pcm),
    |_| ControlFlow::Continue(()),
)?;
if let SplitSampleResult::Mono(mono) = result {
    println!("KICK at slot {}", mono.sample.slot);
}
let result = text.append_split_sample(
    "SNARE",
    44100,
    SplitSamplePcm::Stereo { left: &snare_left, right: &snare_right },
    |_| ControlFlow::Continue(()),
)?;
if let SplitSampleResult::Stereo { left, right } = result {
    println!("SNARE at slots {} and {}", left.sample.slot, right.sample.slot);
}
```

- `list_samples_grouped()` is display-only. Do not use it to choose append
  names, pair channels, or derive slots. Mono uploads one Sample; stereo
  uploads two.
- Slot numbers are not fixed IDs. The crate checks that the required candidate
  slot is vacant (both candidate slots for stereo) and that capacity is
  available, rechecking the live LIST before writing; do not calculate append
  or result slots in the caller. Keep exclusive access to the sampler for the
  whole upload. After any deletion or insertion, verify against the actual slot
  numbers in the fresh live `LIST`, not previously returned indices.
- The upload writes only the PCM Samples (`-L`/`-R` for stereo); it does not
  write Zones or stereo tags/pointers. To pair them, assign both Samples to
  Zones in the same Keygroup separately, then use `operations::prepare_stereo`
  and `SPTR` with `AKAI-SPTR-2` (`InitiatorAkaiStereoPointers=true`), and
  verify both final headers and reciprocal links.
- If L succeeds and R fails, RAM may contain a partial change. Close the port,
  inspect the sampler RAM and live LIST, and never automatically resend either
  channel. Do the same after any upload error.

The call uses the `SCP1WRITE` split-control workflow on a port that starts in
AKAI text mode (Hybrid firmware, target ID 6): prepare the header over AKAI
CDC and send only PCM over SCP1. Do not send `SCP1BEGIN`: `SCP1WRITE` itself
switches to binary and the final successful PCM reply switches back to text on
the same connection. The API checks `SCP1WRITECAPS` and `BPSRTCAPS`, verifies
the header (including full-range, non-looping playback) and all PCM bytes, and
returns the firmware's PCM SCSI timings. `Break(())` cancels only before
writing starts. Close the port after a failure and inspect sampler RAM before
trying again. See the
[CDC protocol reference](../../docs/cdc-protocol.md#split-control-pcm-upload-scp1write)
and the Python CLI's `--hybrid upload … --split-control --roundtrip-timing` path.

The lower-level split APIs (`prepare_split_append`/`append_split_prepared` and
their `_fast`, `append_split_right_channel`, and batch variants) remain
available for compatibility, but new callers should use
`append_split_sample`. The crate's direct SCP1 upload APIs (`prepare_append`,
`append_prepared`, `append_sample`, and `append_stereo_channel`) are
deprecated and retained for compatibility.

For legacy SDS and Bulk text uploads, `UploadSession` tracks command boundaries
and possible RAM changes. Call `begin_command` before sending and `after_reply`
only after receiving a complete reply. `cancel` sends and checks the handshake
only while an upload is open; `DONE` closes it before verification. An
in-flight BPCM or final readback must finish before its result can be discarded.

In the lower-level split API, `prepare_split_mono_append` permits resident
native stereo samples and checks their headers and the existing list before
and after each append. The Hybrid Zones-only stereo workflow takes a fresh
mono plan for each channel and does not write native links. It uses
`append_split_right_channel` for R so the PCM can be verified even if the
sampler populates stereo fields. The caller must verify any resulting
reciprocal links using the actual Zone addresses before accepting the pair.
The conservative `prepare_split_append` still refuses to start if native
stereo samples are present.

### Fast PCM transfers

- **Upload (lower-level split API):** use the same split preparation, then call
  `append_split_prepared_fast` (or `append_split_right_channel_fast` for R).
  These methods check transfer completion, LIST, and headers as above, but
  do not download PCM to compare it with the source. They cannot detect
  corruption confined to stored PCM. `readback_pcm` is zero, and the
  `Verifying` progress event still covers post-write metadata checks.
  Use the existing methods without `_fast` when full verification is needed.
- **Download:** use `Scp1Client::connect` (or `connect_hybrid` on a Hybrid
  port), then `download_pcm`. This is the fast streaming path: it prefers
  CP64 (64 KiB reads), then CP32 (32 KiB), then CPI1 (16 KiB), and uses 2 MiB
  sampler request windows with pipeline 4 by default. It still checks framing,
  length, sentinel replies, and SCSI completion. See
  [SCP1 streaming reads](#scp1-streaming-reads) for compatibility settings,
  firmware, and port settings.

### Verify a batch over SCP1

For one or more independent mono channels, keep the port exclusive, retain
the original PCM slices, and verify them together after the last append:

```rust,ignore
use bluescsi_akai_client::{AkaiTextClient, PcmReadWindow};
use std::ops::ControlFlow;

let mut text = AkaiTextClient::connect(&mut port)?;
let mut plan = text.prepare_split_mono_append()?;
let sources: &[(&str, &[u8])] = &[("KICK", &kick_pcm), ("SNARE", &snare_pcm)];
for &(name, pcm) in sources {
    text.append_split_batch_fast(&mut plan, name, 44100, pcm, |_| ControlFlow::Continue(()))?;
}
text.finish_split_batch_scp1(&plan, sources, PcmReadWindow::MiB2)?;
```

`finish_split_batch_scp1` uses the default CP64/CP32/CPI1 probe order and
pipeline 4, with the supplied window. Use
`finish_split_batch_scp1_with_config(plan, sources, Scp1Config::compatibility())`
for the previous CP32/CPI1, 64 KiB, pipeline-2 behavior.

Pass sources in append order. The finisher validates the final inventory and
resident stereo headers, then switches **once** and verifies PCM at the final
slots, including middle insertions. It consumes the text client. The initial
split checks still require BPSRT capability, but no BPSRT data is requested.
Confirm streaming support and window size with a read-only test first: failure
after the switch leaves the samples in RAM, not rolled back. Drop DTR and
close on success or failure. Never automatically repeat the uploads.

With firmware that supports `SCP1BEGIN` and both `InitiatorAkaiCdcText=true`
and `InitiatorScsiBridge=true`, each CDC connection starts in AKAI mode.
Use `AkaiTextClient` for sample metadata, and `Scp1Client::connect_hybrid`
for an idle connection that will run SCP1 PCM operations. Finish Bulk mode,
then drop DTR, close and reopen the port to use AKAI commands again. Do not
run the two protocols concurrently or send text during SCP1. The crate
borrows the port and does not manage DTR. After closing a Hybrid port, keep
exclusive ownership through `HYBRID_TEARDOWN` before opening it again. Use `Scp1Client::connect` when the
firmware already starts the connection in SCP1 mode. Both connection methods
are supported; `connect_hybrid` only switches the connection to SCP1.
Older UF2s use `InitiatorAkaiSerial` for the AKAI text-mode setting.

## Read-only sample metadata

Both `AkaiTextClient` and `Scp1Client` expose the same sample types and operations:

Use `scan_inventory(&mut client)` with either `AkaiCatalog` implementation to
read memory, sample headers, stereo display candidates, and a possible append
slot. It rechecks LIST for changes in names or order, and groups samples from
the headers it already read. It does not guarantee a same-name sample's header
stayed unchanged. Use `SampleInfo::header()` for a typed view of playback bounds,
loops and stereo fields. Playback bounds use a half-open range.

`Scp1Client::select_sample_for_play` and `select_cdc_sample_for_play` verify the
expected name and header, then read one frame to select the sample for PLAY.
They return the frame offset and PCM value for cache probes. SCP1 also offers
`exit_single_rnum`, `xl_effects_snapshot`, `open_xl_effects` and
`refresh_xl_single_effects`. Use `midi_session` for
remaining raw SysEx batches. The session owns MIDI mode, checks the queue before
sending, and stops sending after a framing or I/O failure. The shared `sysex`
and `scsi_midi` codecs can also be used by legacy adapters.

For XL Trim and Loop edits, `MidiSession::edit_sample` and `edit_cdc_sample`
share the protected-field checks, ACK validation and readback rules. Supply a
fresh preflight header and the proposed header built using `SampleHeader`.
SCP1 compares the live header again before writing. The caller handles stereo
partner resolution and verification of the pair as a whole.

- `list_samples()` returns zero-based slots and display names only; it does
  not fetch any headers or PCM.
- `list_samples_grouped()` returns `GroupedSampleEntry` rows in LIST order.
  A unique fixed 12-byte `NAME      -L` / `NAME      -R` candidate (10-byte base
  padded with spaces, then `-L`/`-R`) becomes one `Stereo { name, left_slot,
  right_slot }` row at the earlier position, even if the channels are separated
  or R comes first, when both XL headers have valid, distinct reciprocal `SSPAIR`
  segment links in reverse LIST/segment order. The `0x03`/`0x83` leading tag bit
  is not used for grouping. All other entries stay `Single`; this does not assert
  that they are mono. Only matching name candidates incur header reads, and no
  PCM or reciprocal Zone/SBADD links are verified. Keep the inventory unchanged
  during the scan.
- `sample_info(slot)` reads one header and returns its name, frame count,
  root note and sample rate (when present). `Ok(None)` means the sampler
  returned the exact no-header response, not that the operation failed.
- `sample_memory()` returns available sample RAM bytes and header blocks.

## Front-panel mode and Single Program

`AkaiTextClient::panel_mode()` (requires CDC `MODE` support) and
`Scp1Client::panel_mode()` read the current panel state without changing it.
They return `PanelMode` with the XL mode mapping:

| Register | Mode | Switchable via SCP1 display-only API |
| --- | --- | --- |
| 0–3 | `Single`, `SingleEdit`, `Multi`, `MultiEdit` | Yes |
| 4–5 | `Sample`, `SampleEdit` | No |
| 6–7 | `Effects`, `EffectsEdit` | No |
| 8–10 | `Global`, `Save`, `Load` | No |

`Other(raw)` preserves unrecognized values. Read errors are returned as errors.
Effects modes were not checked on the test unit because it has no EB16 board.
Both clients also expose `panel_state()`. Text mode reads `word[15]` in plain
Single or Multi using firmware `MODEPAGE`; SCP1 uses `RMISCDATA` and also reads
the page word in Single Edit and Multi Edit. `PanelState` preserves the raw
`page_word`; known Edit pages include MAIN, KGRP, SPAN and FILT. Unmapped pages
keep their raw values, and Edit pages never count as a mode-switch base.
Use `state.page()` for a typed page such as `Some(PanelPage::Multi(MultiPage::Out))`
and `state.page_name()` for its label. `page()` returns `None` for unknown or
unread pages and does not perform any I/O. This is a readback API, not a page
switch or a check of playback routing.
Malformed or mode-inconsistent replies return an error.
See the [page mapping](../../docs/cdc-protocol.md#read-only-commands).
`is_mode_switch_base()` identifies the landing page, not whether the sampler is idle.

Use `Scp1Client::connect_hybrid_metadata` on a fresh Hybrid port if you
want SCP1 metadata without probing for PCM streaming support.

`Scp1Client::set_panel_mode(mode)` sends a Single or Multi key press and release
via SysEx `0x20`, then verifies the base page and playback mode. Use it only on
an XL confirmed to run OS 1.52; the client does not detect the OS version.
It accepts a known plain Single or Multi source page, with no requirement to
press a physical key first. It sends the key even when the display already
matches, because display readback does not expose the internal playback request.
The key command has no SysEx ACK. After an error, check the sampler and
reconnect before retrying: the mode may have changed or release may be unconfirmed.
The mode key does not write Single Program or Multi Part assignments.
There is no display-only mode setter. `AkaiTextClient` only reads panel state.
Keep the sampler idle and do not operate the panel concurrently.

`Scp1Client::select_panel_page(PanelPage)` uses the same key transport for
navigation within plain Single/Multi. It checks the current page, verifies
each Fn landing and playback, and never writes the page word. RNUM EXIT uses
the actual return page, not an assumed base page. Edit and other modes are not
supported by this navigation API.

The old display-only setters were removed. Do not replace them with `MODESET`
or raw writes to Misc bytes 75/91 or word 15: those writes are not equivalent
to a panel key. This does not retire the separate Single Program-number API.

```rust
use bluescsi_akai_client::{PanelMode, Scp1Client};
use std::io::{self, Read, Write};

fn switch_to_multi(port: &mut (impl Read + Write)) -> io::Result<PanelMode> {
    let mut sampler = Scp1Client::connect_hybrid_metadata(port, 6)?;
    sampler.set_panel_mode(PanelMode::Multi)
}
```

For Single program selection, use `Scp1Client::single_program_number()` to
read Misc byte 55, or `Scp1Client::set_single_program_number(number)` to
change it. The panel must be in Single or Single + Edit, and the actual
playback mode (XL Misc byte 75) must be Single before and after the selection,
even if the selected number is unchanged. The method writes at most once and
verifies the selected number; it does not switch playback modes. This is a
zero-based MIDI number (0–127), not a `PLIST` index; the panel displays 1–128. All Programs
sharing the number become active, and a number without a Program is allowed.
No Program header or Multi Part is changed. Keep the sampler idle and do not
operate its panel concurrently. Read the selection again after an error before
retrying. The byte 55 mapping comes from S3000XL measurements in `s3ked`;
do not assume it applies to other models.

```rust
use bluescsi_akai_client::Scp1Client;
use std::io::{self, Read, Write};

fn select_single(port: &mut (impl Read + Write), number: u8) -> io::Result<u8> {
    let mut sampler = Scp1Client::connect_hybrid_metadata(port, 6)?;
    sampler.set_single_program_number(number)
}
```

The port must already be open with finite I/O timeouts. SCP1 still uses USB
CDC, but the crate handles the handshake, binary framing, SCSI and SysEx.
Drop DTR and close the port before reopening it in text mode.

To read the Program only when the panel is in the Single family, use
`let mode = sampler.panel_mode()?;` then `sampler.read_single_program(mode)?`
on an `AkaiTextClient`. This reads `GDAT` (`SELPNM`), then matches the MIDI
Program number against `PLIST`/`PDAT` to return its name and volatile list
index. `GDAT` alone still reports the retained Single selection in Multi mode.
Confirmed non-Single modes produce `Ok(None)` without Program queries;
`PanelMode::Unknown` and failed or ambiguous lookups return `Err`.

```rust
use bluescsi_akai_client::{AkaiTextClient, SampleInfo};
use std::io::{self, Read, Write};

fn sample_info(port: &mut (impl Read + Write), slot: u8) -> io::Result<Option<SampleInfo>> {
    let mut sampler = AkaiTextClient::connect(port)?;
    sampler.sample_info(slot)
}
```

Use `AkaiTextClient::connect` on an AKAI text port (including a Hybrid port
that has not switched to SCP1). On a port already in SCP1 mode, use
`Scp1Client::connect_metadata(port, target)` to read metadata without requiring
PCM streaming capability. Its PCM methods return `Unsupported`; use the
existing `Scp1Client::connect` or `connect_hybrid` when PCM is also needed.
Neither metadata connection automatically switches protocols or retries.
Close the port after any failed request before reconnecting. Slot numbers are
current list indices, not stable IDs across sampler edits.

## SCP1 streaming reads

Use firmware with `SCP1_PCM_STREAM_IN=ON` and set `InitiatorScsiBridge=true`
and `InitiatorScsiBridgePIO=true` under `[SCSI]`. Timing logging is not needed.
Use a blocking, raw CDC stream with DTR asserted and finite I/O timeouts. The
caller owns the stream and is responsible for closing it after a failed transfer.
For a GUI, run the transfer off the UI thread.

`Scp1Client::list_samples()` returns `Vec<SampleListEntry>`. Each entry has a
zero-based `slot` and a display `name`. This uses the same SCP1 connection as
reads and appends; it does not require the legacy `LIST` command. It does not
fetch sample headers, lengths, or rates.

```rust
use bluescsi_akai_client::{SampleListEntry, Scp1Client};
use std::io::{self, Read, Write};

fn list_samples(port: &mut (impl Read + Write)) -> io::Result<Vec<SampleListEntry>> {
    let mut sampler = Scp1Client::connect(port, 6)?;
    sampler.list_samples()
}
```

```rust
use bluescsi_akai_client::Scp1Client;
use std::io::{self, Read, Write};

fn read_sample(port: &mut (impl Read + Write), slot: u8, frames: u32) -> io::Result<Vec<u8>> {
    let mut sampler = Scp1Client::connect(port, 6)?;
    sampler.download_pcm(slot, 0, frames)
}
```

Pass frame offsets and counts from the sample inventory, not byte offsets.
The fast defaults are:

- **Streaming capability probes:** `CP64` (64 KiB full-count reads), then
  `CP32` (32 KiB), then `CPI1` (16 KiB). A probe is skipped only after a valid
  explicit unsupported reply (zero flags). A malformed probe reply is an
  error and is never treated as unsupported.
- **Sampler request window:** 2 MiB (`PcmReadWindow::MiB2`).
- **Read pipeline:** 4 CDBs per exchange (`PcmReadPipeline::Four`).

Use `set_pcm_read_window` or `set_pcm_read_pipeline` before `download_pcm` or
`verify_pcm(slot, frame_offset, expected_pcm)` to adjust a setting individually.
Windows are 64, 128, 256 and 512 KiB, 1 MiB, or 2 MiB; pipeline depths are
1, 2, or 4. `verify_pcm` compares against a PCM slice with at most one window
of scratch (2 MiB by default; 16 KiB for buffered fallback).

For the previous behavior (CP32 then CPI1 probes, 64 KiB window, pipeline 2),
select the compatibility policy **before connecting**:

```rust,ignore
use bluescsi_akai_client::{Scp1Client, Scp1Config};

let mut sampler =
    Scp1Client::connect_with_config(&mut port, 6, Scp1Config::compatibility())?;
```

Individual pre-connection settings use the same config type; `connect_hybrid_with_config`,
`connect_session_with_config`, `connect_hybrid_session_with_config`,
`connect_metadata_with_config`, and `connect_hybrid_metadata_with_config` are
also available. On a metadata-only connection, `set_pcm_read_config` can replace
the policy before `enable_pcm`; after negotiation, change only the window and
pipeline setters. The selected protocol, window and pipeline survive
`base_capabilities` and `resume_session`/`resume_metadata`.

`connect` and `connect_hybrid` use USB-only probes and do not fall back to the
text/binary transport or ordinary SCP1 reads. Session negotiation still uses
buffered PCM only when every configured streaming probe returns an explicit
negative reply; buffered fallback keeps its 16 KiB window, 4 KiB blocks and
sequential reads. `download_pcm` returns raw signed 16-bit little-endian PCM
(no WAV header) only after validating every SPD1 chunk, tag, offset, sentinel
or short final SPR1, status, message and Bulk exit. Do not reuse a failed
session or automatically retry.

Compatibility scope: existing connect/read method signatures and
`PcmReadWindow` variants retain their meaning; the default behavior of
`connect`/`connect_hybrid`/`connect_session`/`connect_hybrid_session` and
`finish_split_batch_scp1` is now the fast policy above. `PcmReadWindow` adds
`MiB1`/`MiB2`, and `PcmReadPipeline`, `PcmReadProtocol`, `Scp1Config` are new
public types. The CDC text `BPSRT` upload-verification path and its 16 KiB
payload framing are unchanged. The bridge cannot probe the sampler's maximum
window; using 2 MiB on a particular sampler remains a hardware-specific choice.
See the
[read-only comparison](../../docs/bluescsi-akai-roundtrip.md#fast-scp1-streaming-readback-read-only).

## Deprecated direct SCP1 uploads

The following API is retained for compatibility only.

```rust
use bluescsi_akai_client::Scp1Client;
use std::io::{self, Read, Write};

#[allow(deprecated)]
fn append_sample(port: &mut (impl Read + Write), pcm: &[u8]) -> io::Result<u8> {
    let mut sampler = Scp1Client::connect(port, 6)?;
    sampler.append_sample("TEST PCM", 22050, pcm)
}
```

`append_sample` takes raw mono 16-bit little-endian PCM at 11025, 22050, or
44100 Hz. Give the client exclusive control of the sampler (including no
concurrent front-panel edits). It checks the inventory, the vacant append
slot, and available capacity before writing. Compatible firmware uses PIO
streaming for large DATA OUT commands; otherwise writes use 4 KiB commands.
The returned slot is the sample's actual index in the updated LIST, which can
differ from the write selector. The client verifies the header (including
full-range, non-looping playback) and full PCM at that index, then checks that
LIST is unchanged. If a write fails, close/reconnect and inspect sampler RAM;
a partial sample may remain.
The client never overwrites intentionally, retries, deletes, or rolls back.

### Preflight and verified mono append

For an interactive upload, start with `prepare_append()`. It does not write or
reserve RAM. The returned `PreparedAppend` supplies the candidate `slot()`,
`max_frames()` (including an eight-frame RAM margin), and `entries()` for name
selection. The application decides whether to offer trimming. When the caller
provides PCM to `append_prepared()`, the client checks the same inventory,
vacancy, name uniqueness and current capacity before writing. On success it
returns the actual LIST index and decoded verified header after full PCM and
list readback.

The progress callback reports before the first write, after each acknowledged
PCM block, and at the start of verification. Return `ControlFlow::Break(())` to
cancel before the header or after a non-final PCM block. Once the final block
is acknowledged, verification still runs. `AppendError` distinguishes a
completed cancellation from an I/O or verification error and indicates whether
RAM may have changed. An error leaving Bulk mode is not a successful
cancellation. Close the connection on failure; never resend automatically.
This operation is for unpaired mono samples, not for completing a stereo pair.

`connect_session()` negotiates base and PCM capabilities for an already-open
SCP1 port. Buffered PCM is selected only when every configured streaming probe
returns an explicit negative reply, not after an I/O or transfer error. To
avoid PCM probes before the user confirms a trim, start with
`connect_metadata()` and call `enable_pcm()` on the same client only when
needed. For Hybrid, `switch_to_scp1()` performs only the mode switch;
`connect_hybrid_session()` combines that switch with session negotiation.
Legacy constructors retain their original streaming requirements.

## Deprecated direct SCP1 stereo channel appends

All append APIs fetch the current sample list, compare each entry against its
`SDAT` header, and require an exact no-header reply at the candidate slot before
writing. As a temporary safety measure, they refuse to send a write if any
resident header has an XL stereo tag (`0x83`) or a set XL partner pointer.
On S2000 OS 1.02 a resident stereo pair disappeared after an append even though
`SDAT` reported no header at the requested slot. The cause is not yet verified.
Read-only operations are unaffected. Use `list_samples()?.len()` for the number
of entries, not as proof of vacancy.
Appends are limited to 255 total samples (destination slots 0–254); the read API
still accepts slot 255. No alternate destination is tried on failure.

`Scp1Client::append_stereo_channel` is for applications that manage the full
stereo transaction. Enable PCM, then call it once for `NAME-L` and once for
`NAME-R`, passing the full expected sample name list before each write (including
`NAME-L` for the second call). The client rechecks the list, append slot, and
capacity. After each write it locates the unique new name in the sampler's
updated list and checks that the previous names are still present in order.
It reads the header and full PCM at the actual slot, which may differ from
the write selector. Refresh the list between calls; L need not be last.

The right channel may come back already paired by the sampler. A verified
channel is not a verified stereo pair: the caller still owns the Program and
Keygroup edits and must verify both SSPAIR links against the two Zone addresses
and read back both final headers. Keep exclusive access to the sampler throughout
and do not retry or delete automatically on a partial failure.

## Test coverage

Run `cargo test --locked` from this crate. The tests use a mock CDC stream and
cover capability negotiation (including strict CP64/CP32/CPI1 probe handling),
fragmented I/O, dependent 16/32/64 KiB READs, CP64 full-count sentinel and
short final replies, 2 MiB windows and pipeline boundaries, compatibility
configuration and session resume, frame offsets, the three-byte readiness
count, short final windows, malformed chunks, failed final status or Bulk
exit, disconnects and timeouts. Append coverage
includes slot/name/capacity guards, waiting for the header ACK before sending PCM,
64 KiB DATA OUT count encoding, a large multi-window round trip, and rejection
of corrupted readback including its final sample.
Metadata tests cover both transports, vacant slots, fragmented I/O, malformed
and truncated replies, and explicit unsupported capabilities.

This is API coverage, not a port of every Python CLI test. The Rust API does not
expose USB-only and discard diagnostics, arbitrary CDBs, or CLI benchmark
output; those remain in the Python suite. Mock tests do not
measure throughput or confirm Rust client behavior on a physical sampler.
