# BlueSCSI USB CDC hardware round-trip tests

This guide targets the S2000 and S3000XL. You can also select the CD3000XL for comparison. The `--model` and `--os-version` options record the values you checked on the sampler; they do not detect them automatically.

## Compare samplers with the same write suite

Use `tools/bluescsi_akai_hardware_suite.py` to run the same stages on a CD3000XL and an S2000. For a meaningful comparison, keep the UF2, `[SCSI]` flags, and suite options the same; change the port, model and displayed OS version as needed.

### Verified hardware runs

| Sampler | OS | Result with `--apply` |
| --- | --- | --- |
| S2000 | 1.02 | All seven standard stages passed (`summary.complete: true`). |
| CD3000XL | 1.52 | All seven standard stages passed (`summary.complete: true`). |

Both successful runs changed and restored the existing Program assignment on Part 1 via SCSI. These results do not establish support for assigning a Program to an empty Part: a separate CD3000XL run created the test Program but Part 2 remained empty after the SCSI Program Change.

**Tried a different sampler, OS version, or BlueSCSI setup?** Please share your results in [GitHub Issues](https://github.com/phunks/bluescsi-v2-akai/issues/new). Include the sampler model, OS version shown on the front panel, BlueSCSI board model and firmware build, and the suite options you used. Passes, failures, and partial runs are all useful. Paste the JSONL `summary` and any relevant error lines if available; redact local paths and serial device names before posting.

### Run the suite

Before running, back up RAM, close other clients, and select **Multi** mode on the sampler. Use a resident one-Keygroup Program as a read-only template and disposable Multi data. By default, Program assignment auto-selects a Part with a restorable assignment (unique MIDI Program number and unshared MIDI channel). If none exists, it assigns a fresh Program to an empty Part with an unshared MIDI channel and **leaves that assignment and Program in RAM**; it never overwrites an assignment it cannot restore. By default the pitch test uses Part 1. Pass `--multi-part` to restrict both tests to a specific Part. Enable the write capabilities in `bluescsi-akai.example.ini` for the stages below; output/FX flags are only needed for optional routing tests.

```sh
# Run from the repository root. Set PORT and use the OS displayed on the connected unit.
SUITE="$PWD/tools/bluescsi_akai_hardware_suite.py"
python3 "$SUITE" "$PORT" --model CD3000XL --os-version 1.52 --apply
python3 "$SUITE" "$PORT" --model S2000 --os-version 1.02 --apply
```

Run only the line for the connected model. With `--apply`, the suite waits for you to select **Multi** on the front panel and type `MULTI` in an interactive terminal before opening the serial port. It cannot detect the panel mode. Enter alone or Ctrl-C cancels without connecting; piped input is not accepted. Omit `--apply` for a read-only preflight without confirmation; the rename and link stages need fixtures created during an applied run and are `not-run` in preflight. If no eligible assignment Part is found, the report lists the rejected Parts and reasons, marks assignment `not-run`, and continues with the other stages. The command still exits nonzero to indicate incomplete coverage.

The stages cover:

- Multi Program assignment via SCSI: restore the original assignment and delete the temporary Program when possible, otherwise verify and retain the new empty-Part assignment (`multi-fixture-retained`).
- Program lifecycle: create, append and edit a Keygroup, rename, and delete the disposable Program.
- Global Program Change channel and coarse/fine tuning: change, read back, and restore the original block. The recovery backup is saved before writing.
- `provision-suite`: mono Bulk upload with PCM comparison, Sample settings, Program/Keygroup/Zone settings, and Multi Part pitch write/readback/restore.
- Two-channel Bulk upload with SDS PCM verification, unassigned Sample rename and rename-back with PCM checks, and stereo pointer set/clear using two Zones of the new Program.

### Interpret the report and clean up

The printed report path contains a JSONL log with model, OS and a per-stage status (`pass`, `fail`, `preflight-ok`, or `not-run`). `summary.complete: true` means every stage in the applied run passed, not that every firmware feature was tested. A failure stops subsequent stages; inspect the log and sampler RAM before retrying. The provisioned Program and three Samples stay in RAM. A new assignment to an empty Part also leaves its test Program in RAM. Remove the test fixtures manually before reusing the same `--prefix`, or select a new unused prefix.

**Outside the standard suite:** Sample deletion, standalone Keygroup deletion, RAM exhaustion, transfer interruption, external MIDI input, and audible playback. No external MIDI interface is required: the Multi assignment stage uses SCSI and verifies the result by readback, not by listening. Individual Part output/FX tests require explicitly passing `--multi-routing` / `--multi-fx` and matching hardware; neither option was used in the verified runs above. Program and Multi-header FX are outside the suite.

## Setup and read-only checks

- Save the sampler's data and close your DAW, VST, and any other applications using the serial port. Do not edit, create, or delete RAM objects on the sampler during a test.
- Set the BlueSCSI Initiator ID to `7` and the AKAI LOCAL SCSI ID to `6`. Set `InitiatorIdentify=false` and `InitiatorMSC=false`. Even with the `InitiatorAkai*` flags enabled, the CLI writes only when you pass `--apply`. CAPS checks verify firmware and configuration, not whether the sampler supports the write.
- Start with `baseline` to verify communication. If you have prepared a disposable Program named `VST WORK` and a Sample named `ROUNDTRIP`, you can also capture their raw headers before write testing. Omit `--sample` and `--program` if you have not prepared those objects.

```sh
TOOL="$PWD/tools/bluescsi_akai_roundtrip.py"  # Run from the repository root.
PORT=/dev/cu.usbmodem1234561                 # Replace with your serial port.
MODEL=S2000                                 # Change this for the S3000XL.
printf 'Sampler OS version: '
read -r AKAI_OS
RUN=$(mktemp -d /tmp/akai-roundtrip.XXXXXX)

python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/baseline.jsonl" baseline --sample ROUNDTRIP --program 'VST WORK'

# Read all addressable Samples, Programs, and Keygroups in RAM without writing.
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/scan.jsonl" scan
```

## End-to-end tests

**Neither `suite` nor `provision-suite` requires an expansion board by default.** Automated tests omit the Program FX Bus, individual output, and individual output level, and record these under `skipped_settings` or `suite-skip`. The standard filter is tested; there is no dedicated second-filter test. The CLI does not detect installed boards. For Multi Parts, FX Bus and Send are tested only with `--multi-fx`, and individual outputs only with `--multi-routing`. Neither suite writes `FX1` through `FX4` in the Multi header.

Prepare a disposable Sample named `ROUNDTRIP` and a Program that meet the requirements below. The default target is `VST WORK`, Keygroup 0. This test does not create or delete objects or upload PCM. Zone 2 of the target Keygroup must be empty or already use the same Sample with Velocity `0–127` and Pan `0`. The test assigns `ROUNDTRIP` to empty Zones 1, 3, and 4 without overwriting existing assignments.

```sh
# Check firmware capabilities, test data, and planned values without writing.
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/suite-preflight.jsonl" suite --sample ROUNDTRIP

# After preflight passes, run the full read/write test.
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/suite.jsonl" suite --sample ROUNDTRIP --apply
```

The suite opens USB CDC once and tests, in order: Trim, Loop, and PCM; **valid `XSET` edits and rejection of out-of-range loops**; assignment to empty Zones; Program and Keygroup settings; and the `E_FREQ` regression. `suite --phase sample` runs the two Sample stages, while `suite --phase settings` does not write to Samples. The full suite, the Sample phase, and `provision-suite` **check `XSETCAPS` before the first write** and require `InitiatorAkaiSampleEdit=true`. Numeric settings are restored individually; new Zone assignments are left in place. The report records a `suite-skip` reason for already assigned Zones or fields with no alternative valid value. The suite stops on failure and records `suite-pass` only if all stages pass.

The expanded coverage has been tested with host-side mocks. The table below lists the individual tests confirmed on S3000XL OS 1.52 hardware. The full end-to-end workflow and S2000 suite have not been validated on hardware. No other projects, DAW, or third-party Python packages are required.

### Test a named Program with multiple Keygroups

With a UF2 that supports `PSETCAPS2` and `KSETCAPS`, use `--program` to select an **existing disposable Program** and the zero-based `--keygroup` option to select one of its Keygroups. For example, to test the second Keygroup of `RT MULTI`, which must have at least two:

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/multi-preflight.jsonl" suite --phase settings \
  --sample ROUNDTRIP --program 'RT MULTI' --keygroup 1
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/multi-suite.jsonl" suite --phase settings \
  --sample ROUNDTRIP --program 'RT MULTI' --keygroup 1 --apply
```

The suite reads back and restores the selected Program settings written with `PSET`. It applies `KSET` and Zone assignment only to the selected Keygroup, and checks that the 192-byte headers of all other Keygroups match before and after the test. The same options work in the full suite. Older UF2 builds only support `VST WORK`, Keygroup 0, subject to the original test requirements.

### Test a Multi Part in the same suite

Add `--multi-part 2` to change, read back, and restore transpose and tuning on the **second Multi Part** after the Program and Keygroup tests. Parts are numbered from 1 and are independent of `--keygroup 1`. `--multi-routing` adds individual output tests, and `--multi-fx` adds FX Bus and Send tests. You can omit `--multi-fx` if you do not have an EB16. These tests verify settings, not audio output.

```sh
python3 "$TOOL" "$PORT" --model CD3000XL --os-version "$AKAI_OS" \
  --report "$RUN/multi-preflight.jsonl" suite --phase settings \
  --sample ROUNDTRIP --program 'RT MULTI' --keygroup 1 --multi-part 2
python3 "$TOOL" "$PORT" --model CD3000XL --os-version "$AKAI_OS" \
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
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" multi-assignment
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" multi-assignment --apply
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
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/provision-preflight.jsonl" provision-suite \
  --wav "$WAV" --sample ROUNDTRIP --program 'RT MULTI' --keygroup 1 --multi-part 1

# Once preflight passes, use the same options with a new report name and --apply.
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/provision-suite.jsonl" provision-suite \
  --wav "$WAV" --sample ROUNDTRIP --program 'RT MULTI' --keygroup 1 --multi-part 1 --apply
```

`provision-suite` uses `PCM` (SDS) to verify the upload immediately after the Bulk transfer. At the start of the Sample stage it compares every byte from `BPCM`, `PCM`, and the original WAV. The included WAV has 3,003 frames and crosses the 2,048-frame `BPCM` boundary. Bulk upload requires `InitiatorAkaiBulkUpload=true`, Program creation requires `InitiatorAkaiWorkCreate=true`, and adding a Keygroup requires `InitiatorAkaiKeygroupAdd=true`. `--multi-part` adds setting changes and restoration for an existing disposable Part; it does not assign the new Program to that Part. Enable individual output and FX tests with `--multi-routing` and `--multi-fx`, respectively. Automatic provisioning has not been validated on hardware.

## Compare Bulk reads with SDS

The full `suite`, `suite --phase sample`, and `provision-suite` check `BULKREADCAPS` before the first write. With `--apply`, they verify the target Sample as described below before Trim or XSET testing. They also compare the WAV when you pass `--reference-wav` or run `provision-suite`. A mismatch stops later settings tests. `--phase settings` does not require Bulk reads. To test reads alone, use `bulk-read`:

Flash a UF2 that supports Bulk reads, set `InitiatorAkaiBulkRead=true` under `[SCSI]` on the SD card, and reboot. `bulk-read` does not write to RAM and does not require `--apply`. Choose a uniquely named existing Sample with 1–32,768 frames, ideally a non-silent waveform longer than 2,048 frames. Do not edit RAM from the sampler or another application during the test.

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/bulk-read.jsonl" bulk-read --sample ROUNDTRIP
```

The test reads all data separately using `BPCM` (Bulk) and `PCM` (SDS), verifies that the Sample list and header are unchanged, and compares every PCM byte. On a match it logs `bulk-read-pass` and the SHA-256 digest; on a mismatch it logs the first differing frame and both digests. If Bulk fails, it stops without falling back to SDS. If `disable` also fails, check the sampler's state before retrying.

## Sample: XSET edits and out-of-range rejection

Set `InitiatorAkaiSampleEdit=true` and use a UF2 that supports `XSETCAPS`. Choose a disposable mono Sample with all loops off, no stereo link, a playback range of at least 17 frames, and at most 32,768 frames total. The Sample can already be trimmed. Without `--apply`, the test reads the current header and shows the proposed header without writing to the sampler.

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/xset-preflight.jsonl" xset-suite --sample ROUNDTRIP
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/xset-suite.jsonl" xset-suite --sample ROUNDTRIP --apply
```

After editing basic settings, the test sets loops 1–4 together (Dwell values of `1`, `217`, and `9998` ms and `HOLD`, with a `0.5`-frame fractional length). It then bypasses host-side input validation to send two cases to the firmware: **AT is one frame past the playback end**, and **the fractional part of the length alone puts the loop start before the playback start**. Both must return `ERR invalid-sample-loop`; the test immediately checks that `SDAT` and the Sample list are unchanged. For valid edits, it checks each readback and restores settings, then verifies that all PCM is unchanged and logs any differences in the restored header. It stops if the target changes unexpectedly or the firmware returns anything other than the expected rejection for an invalid case.

## Sample: Trim, Loop, and PCM

Prepare a disposable mono Sample of 64–32,768 frames. Use the full playback range, with no loop (Loop 1 initially has AT=0, length=0 or 1, and Dwell=0), and **confirm on the sampler that there is no stereo pair**. The CLI accepts only `SSPAIR` values of `0000` or `ffff` and does not modify this field. If possible, use a known 16-bit PCM WAV that is not all zeros, and pass the original file with `--reference-wav`.

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/sample.jsonl" sample --sample ROUNDTRIP --apply
```

The test reads back a fresh header after each stage: Trim, set Loop 1, clear Loop 1, and restore Trim. It also sends three invalid Trim requests (end position equal to the frame count, start and end reversed, and a range that excludes an active loop), and checks that the firmware rejects them without changing the header. It compares every PCM byte before and after the test. Without `--reference-wav`, this checks only that PCM stayed unchanged, not that it matches the original waveform. Samples of 801 frames or more require multiple `PCM` requests.

On the CD3000XL, the test allows normalization of AT for unused Loop 5 (offsets 86–89). On the S2000 and S3000XL, it allows this only after `SSET`. In all cases, the loop's Dwell must be zero both in the write and on readback, and all other bytes must match. The report logs the accepted difference. On S2000 OS 1.02, AT was observed to change from `00000000` to `007d6000` after `SSET`. Checks for `TSET` and `CSET` are not relaxed on the S2000.

On S3000XL OS 1.52, `ROUNDTRIP` read back as 22,628 frames with `SSPAIR=ffff` and an unused Loop 1 length of `0`. The test sends length `1` to `CSET`, as required by the firmware. Only if the original length was `0` does the test accept either `0` or `1` after clearing, provided the other loop fields remain disabled. The final report records `header_restored_exactly` and the differing offsets separately, so `0 → 1` is not reported as an exact restoration.

### AT remains set after turning TIME off on the sampler

If you cannot set AT to `0` from the sampler, use `clear-loop --sample ROUNDTRIP --apply` to test only `CSET`. This requires zero Dwell in every loop slot and a playback mode of `No looping` or `One-shot`. The test preserves the current playback mode and Trim. To compare the pre-clear PCM with an earlier read, pass the `pcm_sha256` from a previous report's `sample-backup` entry to `--expected-pcm-sha256`. Otherwise, the test compares only the reads taken before and after the current CSET operation.

### Start with the S2000's current OS

Do not update the sampler OS for the initial comparison. Power off both devices before reconnecting the SCSI cable. Keep the same BlueSCSI UF2 and INI, and check the OS version on the S2000's display. Set `AKAI_OS` to **the S2000's version** before running the command below. Omit `--sample ROUNDTRIP` if no test Sample with that name exists.

```sh
printf 'S2000 OS version: '
read -r AKAI_OS
python3 "$TOOL" "$PORT" --model S2000 --os-version "$AKAI_OS" \
  --report "$RUN/s2000-baseline.jsonl" baseline --sample ROUNDTRIP
```

## Program and Keygroup settings

`settings` and `assign-zone` still default to `VST WORK`, Keygroup 0. With extended firmware, `--program` accepts a unique Program name in RAM, and `--keygroup` accepts a zero-based index of an existing Keygroup. You do not need to select a Keygroup for Program fields. Older firmware supports only the original test conditions: `VST WORK` at list index 0–15, with one Keygroup and a playable range that includes note 60.

If the Zone is empty, the test assigns the existing `ROUNDTRIP` Sample from RAM and reads back Velocity `0–127` and Pan `0`. It does not transfer PCM. The assignment stays in place, and occupied Zones are never overwritten.

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/zone2-assignment.jsonl" assign-zone2 --sample ROUNDTRIP --apply
```

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/attack.jsonl" settings attack 70 --apply
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/lfo.jsonl" settings lfo1-rate 30 --apply
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/output.jsonl" settings output-raw 0 --apply
```

These examples edit a named Program and its second Keygroup. Start with a copy of saved data.

```sh
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
  --report "$RUN/bass-kg1.jsonl" settings attack 70 --program 'BASS TEST' --keygroup 1 --apply
python3 "$TOOL" "$PORT" --model "$MODEL" --os-version "$AKAI_OS" \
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