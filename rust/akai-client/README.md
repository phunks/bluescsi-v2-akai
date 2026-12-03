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
writes are handled by the library; it does not own or configure the device.

For PCM reads in AKAI CDC mode, use `probe_timed_pcm` once on the open port,
then `read_timed_pcm_window` for each window of up to 8,192 frames. It
validates `OK`, the exact PCM byte count, and `DONE PCM_US`; its returned
duration measures the firmware's PCM SCSI commands. No SCP1 switch or
fallback is performed. Use `Scp1Client::download_pcm` on a port already in
SCP1 mode. The legacy AKAI CDC functions
`download_pcm` (`BPSR`/`BPSR4`/`BPSRW`) and `upload_pcm` (`BBHD`/`BBDT`),
and their `ReadMode` type, are deprecated but retained for compatibility.
For uploads, use the `SCP1WRITE` split-control workflow: prepare the header
over AKAI CDC and send only PCM over SCP1. Use
`AkaiTextClient::prepare_split_append` and `append_split_prepared` on a port
that starts in AKAI text mode (Hybrid firmware, target ID 6). Do not send
`SCP1BEGIN`: `SCP1WRITE` itself switches to binary and the final successful
PCM reply switches back to text on the same connection. The API checks
`SCP1WRITECAPS` and `BPSRTCAPS`, verifies the header and all PCM bytes, and
returns the firmware's PCM SCSI timings. Cancellation is only supported
before `SCP1WRITE`. Close the port after a failure and inspect sampler RAM
before trying again. See the
[CDC protocol reference](../../docs/cdc-protocol.md#split-control-pcm-upload-scp1write)
and the Python CLI's `--hybrid upload … --split-control --roundtrip-timing` path. The crate's
direct SCP1 upload APIs (`prepare_append`, `append_prepared`, `append_sample`,
and `append_stereo_channel`) are deprecated and retained for compatibility.

`prepare_split_mono_append` permits resident native stereo samples and checks
their headers and the existing list before and after each append. The
Hybrid Zones-only stereo workflow takes a fresh mono plan for each channel
and does not write native links. It uses `append_split_right_channel` for
R so the PCM can be verified even if the sampler populates stereo fields.
The caller must verify any resulting reciprocal links using the actual Zone
addresses before accepting the pair. The conservative `prepare_split_append`
still refuses to start if native stereo samples are present.

### Fast PCM transfers

- **Upload:** use the same split preparation, then call
  `append_split_prepared_fast` (or `append_split_right_channel_fast` for R).
  These methods check transfer completion, LIST, and headers as above, but
  do not download PCM to compare it with the source. They cannot detect
  corruption confined to stored PCM. `readback_pcm` is zero, and the
  `Verifying` progress event still covers post-write metadata checks.
  Use the existing methods without `_fast` when full verification is needed.
- **Download:** use `Scp1Client::connect` (or `connect_hybrid` on a Hybrid
  port), then `download_pcm`. This is already the streaming path: it prefers
  32 KiB per SCSI READ and uses 16 KiB only when 32 KiB support is explicitly
  absent. It still checks framing, length, and SCSI completion. See
  [SCP1 streaming reads](#scp1-streaming-reads) for firmware and port settings.

With firmware that supports `SCP1BEGIN` and both `InitiatorAkaiCdcText=true`
and `InitiatorScsiBridge=true`, each CDC connection starts in AKAI mode.
Use `AkaiTextClient` for sample metadata, and `Scp1Client::connect_hybrid`
for an idle connection that will run SCP1 PCM operations. Finish Bulk mode,
then drop DTR, close and reopen the port to use AKAI commands again. Do not
run the two protocols concurrently or send text during SCP1. The crate
borrows the port and does not manage DTR. Use `Scp1Client::connect` when the
firmware already starts the connection in SCP1 mode. Both connection methods
are supported; `connect_hybrid` only switches the connection to SCP1.
Older UF2s use `InitiatorAkaiSerial` for the AKAI text-mode setting.

## Read-only sample metadata

Both `AkaiTextClient` and `Scp1Client` expose the same sample types and operations:

- `list_samples()` returns zero-based slots and display names only; it does
  not fetch any headers or PCM.
- `list_samples_grouped()` returns `GroupedSampleEntry` rows in LIST order.
  A unique `NAME-L` / `NAME-R` candidate with an XL stereo tag (`0x83`) on
  both headers becomes one `Stereo { name, left_slot, right_slot }` row at
  the earlier position, even if the channels are separated or R comes first.
  All other entries stay `Single`; this does not assert that they are mono.
  Only matching name candidates incur header reads, and no PCM or reciprocal
  partner pointers are verified. Keep the inventory unchanged during the scan.
- `sample_info(slot)` reads one header and returns its name, frame count,
  root note and sample rate (when present). `Ok(None)` means the sampler
  returned the exact no-header response, not that the operation failed.
- `sample_memory()` returns available sample RAM bytes and header blocks.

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
`connect` uses USB-only probes to choose 32 KiB or 16 KiB streaming READs.
It does not fall back to the text/binary transport or ordinary SCP1 reads.
`download_pcm` returns raw signed 16-bit little-endian PCM (no WAV header)
only after validating every chunk and final reply and leaving Bulk mode.
Do not reuse a failed session or automatically retry.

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
The returned slot is verified by header and full PCM readback. If a write
fails, close/reconnect and inspect sampler RAM; a partial sample may remain.
The client never overwrites intentionally, retries, deletes, or rolls back.

### Preflight and verified mono append

For an interactive upload, start with `prepare_append()`. It does not write or
reserve RAM. The returned `PreparedAppend` supplies the candidate `slot()`,
`max_frames()` (including an eight-frame RAM margin), and `entries()` for name
selection. The application decides whether to offer trimming. When the caller
provides PCM to `append_prepared()`, the client checks the same inventory,
vacancy, name uniqueness and current capacity before writing. On success it
returns the slot and decoded verified header after full PCM and list readback.

The progress callback reports before the first write, after each acknowledged
PCM block, and at the start of verification. Return `ControlFlow::Break(())` to
cancel before the header or after a non-final PCM block. Once the final block
is acknowledged, verification still runs. `AppendError` distinguishes a
completed cancellation from an I/O or verification error and indicates whether
RAM may have changed. An error leaving Bulk mode is not a successful
cancellation. Close the connection on failure; never resend automatically.
This operation is for unpaired mono samples, not for completing a stereo pair.

`connect_session()` negotiates base and PCM capabilities for an already-open
SCP1 port. Buffered PCM is selected only when both streaming probes return
explicit negative replies, not after an I/O or transfer error. To avoid PCM
probes before the user confirms a trim, start with `connect_metadata()` and
call `enable_pcm()` on the same client only when needed. For Hybrid,
`switch_to_scp1()` performs only the mode switch; `connect_hybrid_session()`
combines that switch with session negotiation. Legacy constructors retain
their original streaming requirements.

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
cover capability negotiation, fragmented I/O, dependent 16/32 KiB READs, frame
offsets, the three-byte readiness count, short final windows, malformed chunks,
failed final status or Bulk exit, disconnects and timeouts. Append coverage
includes slot/name/capacity guards, waiting for the header ACK before sending PCM,
64 KiB DATA OUT count encoding, a large multi-window round trip, and rejection
of corrupted readback including its final sample.
Metadata tests cover both transports, vacant slots, fragmented I/O, malformed
and truncated replies, and explicit unsupported capabilities.

This is API coverage, not a port of every Python CLI test. The Rust API does not
expose USB-only and discard diagnostics, arbitrary CDBs, manual depths/windows,
or CLI benchmark output; those remain in the Python suite. Mock tests do not
measure throughput or confirm Rust client behavior on a physical sampler.