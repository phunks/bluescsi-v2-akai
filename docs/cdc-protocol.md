# USB CDC Protocol Reference

## Framing

- Send one uppercase command per line, terminated by LF (`\n`), not CRLF. When a command takes arguments, put one ASCII space after the command followed by lowercase hex without separators.
- Names use the [AKAI SysEx character set](https://lakai.sourceforge.net/docs/s1000_sysex.html), not ASCII: `0–9` are codes 0–9, space is 10 (`0a` hex), `A–Z` are 11–36, and `# + - .` are 37–40 (`25 26 27 28` hex). Pad name fields to 12 bytes with `0a`. Lowercase hex is the CDC transport syntax; lowercase letters are not valid in AKAI names. The host tools show out-of-range readback codes as `?` rather than interpreting them as letters.
- Wait for the complete LF-terminated reply before sending the next command, except for `CANCEL` as described below. Capability queries return a plain identifier or an `ERR` line. Metadata and PCM reads return `OK <hex>` or `ERR <reason>`, except `HWSTAT`, which returns `OK <JSON>` on success. Upload commands have their own progress responses.
- `PING` returns `AKAI-LIST-1` without accessing the sampler. SCSI operations described here require Initiator ID 7 and target the sampler at ID 6. Capability replies describe firmware features and settings, not sampler support.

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

`GDAT` sends `RMDATA` (`0x10`), returning a valid `MDATA` (`0x11`) frame with 48 decoded bytes, encoded low-nibble first on the wire. It reads the whole-block settings rather than the separate byte registers, which can contain stale Global values. No additional INI flag is needed for reading. The field mapping comes from S2000 measurements; compare against the panel on other models.

`HWSTAT` sends only `RSTAT` (`0x00`). Firmware validates the device-0 `STAT` reply and its 15-byte S1000-style payload, then returns `OK <JSON>` with `sample_ram_total_bytes`, `sample_ram_free_bytes`, `stat_version_raw` (two bytes in wire order), and `boards` (`eb16`, `ib304f`, `ibm208p`, `simm`, `flash_rom`). RAM is reported as addressable sample memory (sample words × 2), not a physical SIMM inventory or a Flash ROM measurement. All board values in this version are `"unknown"`: `STAT` has no presence flags, and readable FX/routing/filter settings do not establish physical installation. No FX or filter probe or sampler setting write is performed. An unsupported layout, malformed reply, or transport failure returns `ERR`, not a report of absent hardware. No additional INI flag is required.

## Optional features

Set only the required flag under `[SCSI]` and reboot. These flags default to off in the firmware, even though the example INI enables several of them. `InitiatorAkaiSerial=true` is required for all commands.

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