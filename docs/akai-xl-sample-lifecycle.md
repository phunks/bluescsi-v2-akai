# Akai XL Sample Lifecycle and Tag `83` Reference

- Date: 2026-12-22
- Targets: Akai S3200XL OS 2.00, Akai S3000XL OS 1.50, CD3000XL OS 2.00, CD3000XL OS 1.52 (comparison)
- Related: local supplement `s3200xl-sample-index.md` (git-excluded)
- Baseline: compilation of static ROM disassembly results. Addresses use ROM linear `80000` as base. See the separate hardware test result below.

## Conclusions (key points to read first)

- On S3200XL 2.00, new registration is basically `03`, and existing detection at `F593A` targets only an exact match of `03`.
- The CD3000XL 2.00 save branch `DA35F..DA3CF` has 3 paths.
  - When `[7760] == 1` (HARD-/CDROM) or tag bit7 = 1, temporarily clear bit7, call F3 (including PCM), and always set bit7 after the call (the original `03` also becomes `83`).
  - Otherwise, if `[7F2D] == 1`, call F3 directly; if `[7F2D] == 0`, use E8 (`C0h`, parameters only).
- On floppy (mode 0), only parameters may be saved, so the strong inference is that giving recorded samples `83` (bit7 = 1) puts them on the F3 path and prevents PCM loss.
- Strong corroboration: type `68h` parameter load `DA9B7` performs a 12-byte exact comparison of `[7EBA]` with the existing name `+3` at `F4A58..F4A63`, and fails with `Can't find original sample in memory.` on mismatch. Since it overwrites only on match, E8-family parameter-only files assume an existing sample in memory.
- Type `68h`/E8 at `DA9B7` and type `73h`/F3 at `DA506` are file types, separate from the leading tag `03`/`83`.
- The CD3000XL 2.00 Hybrid normal path (`SCP1WRITE` -> `SHDR` -> `SCP1 PCM` -> end) has no basis for becoming `83`. The final SDAT is unmeasured.
- CD-family recording sets the start of the working header to `83` before the Mono/Stereo branch. Stereo registers with fixed names (`-L`/`-R`) and `SSPAIR`.
- On CD3000XL 2.00, `[7760] == 1` is shared SCSI for HARD- and CDROM. CD-ROM is identified by INQUIRY `05h` (`DBFDC`), and mode 1 normal save is bypassed at `D9800`/`D9807`, resulting in `CAN'T WRITE TO READ-ONLY DEVICE` (`D9EFE..D9F0C`).
- However, design intent cannot be asserted. Do not assert that `83` is "recording only" or "dirty". Distinguish the tag in RAM, the save buffer, `SSPAIR`, and the final value in the saved file. The final saved-file value is unmeasured.

## Key values and flags

| Item | Description |
|---|---|
| `[7760]` | Save destination/mode. In CD3000XL 2.00, 0 = `FLOPPY`, 1 = `HARD-`/`CDROM` shared SCSI, 2 = `FLASH`. CD-ROM is not mode 2. CD/HDD are identified by INQUIRY `05h`. |
| Tag byte | Value at the start of the sample header. `03` (bit7 = 0), `83` (bit7 = 1), etc. bit7 is not a pair flag. |
| `SSPAIR` | Header `+88h`. Pair partner segment. Separate from the tag. |
| `[7761]` | Value related to selection/screen state. Used in branches such as skipping on 2 or 6, and single selection at 5. 9 corresponds to the `C66B4` prompt `COPY FLASH SAMPLE TO WAVERAM?  COPY LOAD` at `D9C97..D9CB2`. |
| `[7FBE]` | INQUIRY comparison value for CD/HDD identification. `05h` = CD-ROM. |
| `[7F2D]` | Flag involved in the CD3000XL 2.00 save path. Set to 1 at `D9813`, set to 0 at `D9877`. |
| `[7330]` | Flag referenced by S3200XL recording, deletion, and pair processing. bit0 is used in conditions. |
| File type | Type `68h` and E8 at `DA9B7`, and type `73h` and F3 at `DA506`, are file types. Separate from the leading tag `03`/`83`. |
| `[7EBA]` | Value exact-compared (12 bytes) against the existing name `+3` during type `68h` parameter load. |
| `[7DE0]` | CD3000XL 2.00 Hybrid/SHDR processing flag. `|= 20h` at `D78FF`, `&= F8` at `D715A`. |
| `[78AD]` | `4E18`. `D4D78` -> `D4DC6`, `D4E51` callback. |
| `[7AC9]` | Copy/normalization processing selection. Peak normalization at `33C1h`, signed multiply and saturation at `4F00h`. |

## S3200XL 2.00 key points (independent summary of existing material)

### ROM and identification

- Analyzed ROM: `Akai - S3200XL - OSv2.00.bin`
- SHA-256: `56f27a766838448ee064aa20b38fa67fbecb79e9a0a957caa87f5b060a3313e4`
- It is not proven to be identical to the ROM of the previous hardware run.

### Registration, free-slot search, and new detection

- The opcode `0Bh` table entry for `F000:B251` is `02 42 7F`. Runtime CS is `0FFFh` (`CFFF0 + 7F42 = D7F32`).
- `D000:7F4B`: `CL = [7326]` -> `E000:8030`. If the selector is less than the count, it is treated as existing, and a same-length comparison plus a 191-byte overwrite copy excluding the first byte is performed. Out of range continues from `D7F9F`. At `D88DD`, the 12-byte same-name match also has a `D2ED2` delete path.
- `D7FB9` -> `E5D05`: free-slot search. Searches for a leading 0 among `3EE` entries from segment `9000` at `+C`. Scans ascending from `9000`, stores adopted segments at `B240 + 2*Program count` and later, and keeps the count in `7326`.
- `D7FE2`: on new registration, forces `03` (far `24E3:3200` = `E8030`). `D8009` -> `D2929` -> `D295F` (far `3593:0` = `F5930`). The `cmp byte ptr es:[0],3` at `F593A` targets only an exact match.
- `D81EE`: sends LIST.
- Note that if the flag bit0 at `D7F56` is set, even an existing number takes the new-side branch.

### Names and automatic pairing (SSPAIR)

- From `D2989`: initializes header `+88h` `SSPAIR` to `FFFE`.
- `D29B0` / `D29B8` use fixed references to header `+0Dh` / `+0Eh` and compare only the last 2 bytes of the 12-byte name.
- Searches for the partner of suffix `-L` / `-R` (`27h`, `16h/1Ch`) with a 12-byte comparison at `D2D5A`; if matched, mutual segments are set, otherwise `FFFF`.
- `LIFE ST-L` is 9 characters with 3 trailing characters as spaces, so it does not auto-pair.
- The automatic-pair condition is only "10-character base + `-L` / `-R`". The 10-character part may have internal space padding.
- `D800F` -> `D2C52` -> `F5F38` -> `E651F`: re-resolves all Zone names. On mismatch, `FFFF` at `E6577`, `E6581`.
- The SDEL path `D84B7` -> `D2ED2` -> `D2ED9` -> `D2929` is similar, so care is needed.

### Recording, deletion, pair rebuild, Trim (additional static analysis)

- `D42D4`: if `[7330] == 0`, calls `D3638` once from `D42DB`. If nonzero, at `D42E0` sets `[891Dh/E] = 27h 16h` (`-L`) -> `D42EA` calls `D3638`; at `D431E` sets `27h 1Ch` (`-R`) -> `D4328` calls `D3638`. Regarded as recording commit processing.
- `D3638`: `[7326]` `FFh` limit. `D3640` -> `E5D05`; `D3651` copies `C0` bytes from `8910`; `D3669` -> `D2929`; `D3672` -> `D52D6`; `D3675` -> `D2C52`. Per-channel rebuild; cannot be assumed atomic (indivisible).
- `D385F`: copies `99h` bytes from `1531` to `8910`. ROM `C1531` = `03 01 3C` + `NEW SAMPLE` (2 spaces). A template candidate, but does not determine tags for all recording paths.
- `D3EF8` (same-name delete): if nonzero, at `D3F0B` processes `-R` first, then at `D3F1F` processes `-L`. In each `E66EE` search, if `CF = 1`, go to `D2ED9`.
- `D2EAA`: if `[7330]` bit0 is set and `SSPAIR != FFFFh`, preserves BP. At `D2EC5` rebuilds selected tag 0 via `D2ED9`, then at `D2EC9` reselects the partner via `E6724`, and `D2ECE` -> `D2ED2`. SysEx SDEL `D84C7` is a one-sided path that goes directly through `D2ED2`, and renumbering is required.
- `D52D6`: even with bit0 and partner `!= FFFFh`, goes to `D52FC`. `D5389`, if `SSPAIR != FFFFh`, checks `D53B3` on both sides (aborts at the first `CF`). `D53B3` has 4 loops, with loop start `+26h`, stride `0Ch`, validity check `+30h`, and boundary comparison at `D53CD`. The both-sides check condition at `D537A` also requires `[7330]` bit0 at `D5382`.
- `D5014`: after `D537A` succeeds, if `[7330] != 0` at `D5020` and `SSPAIR != FFFFh` at `D5027`, `D5031..D5054` copies the 32-bit `+1E` start / `+22` inclusive end to the partner.
- `D5069` -> `D537A`, then `D506E` -> `D50B0`. On success, if bit0 is set at `D5074`, also execute `D5099` at `D507B`.
- `D509A` goes through far `E5EAF` -> `E5EC8` with `BX = 0`, so `es:[bx+88]` at `D509F` is the partner. Anything other than `FFFFh` goes to the same `D50D0`.
- Trim equivalent `D50D0..D510B`: `A = [79A4] & ~15` (32-bit), `start -= A`, `+16` base `+= A`, `end = [79A8] - A`, `+1A` length `= end + 1`; at `D5111`, subtract `A` from valid `+26` positions in 4 loops. A path applying the same correction to left and right was confirmed, but do not assert all operation interlocking or PCM movement.

### Save/load paths (direct comparison)

- S3200XL 2.00 save: get selection at `DAAC3` -> check `+98h` bit0 at `DAACE`. Normally `DAADD` length × 2 + `C0h` -> `DAB13` type F3 fixed -> `DAB3D` `C634F` `saving sample`.
- S3200XL 1.50 save: `DAABE` / `DAB03` / `DAB2D` have the same shape.
- S3200XL 2.00 load: `DAC2C` type `73h` -> `DACA1` `C6361` `loading sample` -> `DAD28` header copy -> `DAD39` far `F57EB` compatibility correction (`F5829` bit7 is `+0F`, not the leading byte) -> `DAD92` near 16-bit wrap rebuild via `D2929`.
- The CD-family `DA366` leading bit7 branch is not in this section. There is no basis for bringing `83` into S3200XL.

### Hardware observations (previous run) and notes

- In the previous hardware observation: 4 standard items + `LIFE LARGE`, `LIFE ST-L/R` (`9054/9060`), `LIFE SMALL` = 8. The `83` on `LIFE ST-L/R` was manually set via SPTR-2 and is not used as evidence limited to recordings.
- Registering `NAT MONO` 32 frames 22050 as new became the 7th item, slot 6, and both Zones became `FFFF`. The count is based on `F593A` excluding 2 existing `83` items (8 - 2 + 1 = 7).
- The Zone `FFFF` is separate processing at `E6577`, distinct from `SSPAIR` `FFFF`.
- Writing `83` with `SPTR-2` is dangerous on S3200XL. `SSPAIR` and the tag are separate things, and physical PCM erasure cannot be asserted. Existing guards are kept, and no hardware retry has been performed.

## CD3000XL 2.00 additional confirmation (static analysis)

### Comparison ROMs

- CD3000XL OSv2.00: SHA-256 `7cfe4376943f35a0b16070d513e313293a3bf2cf357bb282079cce856857bc73`
- CD3000XL OS 1.52: `AM27C040_DIP32_CD32000XL_v1.52.bin` (original filename; user-confirmed direct dump from the user's own CD3000XL, provenance only and not hardware operation verification), SHA-256 `88261e8eca0c18b8b69484eb5d79414d878db38ffe814e0a276b8b628ea0c5cc`
- S3200XL 1.50: SHA-256 `6bcc2a64764d7a657b8071ad005f56d99d89a9c7616d743a32f3ff740f270048`
- Except for the user-confirmed direct dump provenance of the CD3000XL OS 1.52 image, identity with the hardware ROM is unconfirmed.
- `83` was observed on hardware during unit recording on the user's CD3000XL (no CD-ROM) (existing record).

### Save destination and `[7760]`

- `C0ACA` is the `[7760]` pointer. From `C0ACE`, `C0FA3` = `FLOPPY` (0), `C0FAB` = `HARD-` (1), `C0FB2` = `FLASH` (2).
- This is corroborated by references at `D9621`, `D963D`, and `C663D`/`C668C`.
- `[7760] == 1` is shared SCSI for HARD- and CDROM. CD-ROM is not mode 2.
- CD/HDD identification: `DBFDC` issues INQUIRY `12h` for `24h` bytes to `B98C`, and `DB5E6` calls `DBFDC`. At `DB5E9..DB5EF`, `B98C` (`[7FBE]`) is compared with `05h`.
- On `05h`, copies `C0F2E` `CDROM` to `C0FAB`; otherwise uses the base display `C0F33` `HARD-`.
- In mode 1 and `05h` (CD-ROM), normal save is bypassed at `D9800`/`D9807`, resulting in `C6990` `CAN'T WRITE TO READ-ONLY DEVICE` at `D9EFE..D9F0C`.
- In normal load `DA59E`, both HDD and CD are mode 1, using the common copy (`DA5D9`). Do not interpret CD-ROM as the FLASH branch (mode 2).

### Recording and same-name risk (CD family)

- Recording sets the start of the working header to `83` before the Mono/Stereo branch (2.00 `D42CF`, 1.52 `D42AF`).
- The Mono/Stereo branch is 2.00 `D4404`, 1.52 `D43E4`. Mono is `D440B` / `D43EB`; Stereo registers with fixed names (`-L`/`-R`) and `SSPAIR` (2.00 `D442F` / `D44A0`, 1.52 `D440F` / `D4480`, common registration `D3744` / `D3724`).
- CD3000XL 2.00 same-name risk: 12-byte match `D779F` -> `D77A2`, `D80DD` -> `D8109` yields `CF = 1` at `D811A` -> `D77AC`. Then `D2FDC` -> `D2FE3`, and `D2FF0` rebuilds tag 0. This comes before the capacity check at `D77AF`.

### Branches on `[7F2D]`, `[7761]`, and tag bit7

- `D9813`: sets `[7F2D] = 1`.
- `D9818`: mode 0 only.
- If `[7761]` is 2 or 6: skip.
- For single selection with `[7761] == 5`: if tag bit7 is set, skip at `D985D` (1.52 `D989D`).
- `D986D`: `C67FA` question (`CD-ROM sample parameters only ?`). At `D9689` -> `D96AA`, when `AL == 47h` matches, sets `[7F2D] = 0` at `D9877`.
- `[7761] == 9`: `C66B4` prompt `COPY FLASH SAMPLE TO WAVERAM?  COPY LOAD` at `D9C97..D9CB2`.
- Selection expansion: all samples (`3`) is `D98BB..D98C4` -> `D96E0` -> `DA329` -> `DA342`, each `DA34D`. Single (`[7761] == 5`) is `D9911` -> `DA34D`.

### Save path `DA35F..DA3CF` (truth table of the 3 paths)

| `[7760] == 1` | Tag bit7 | `[7F2D] == 1` | Path | Result |
|---|---|---|---|---|
| 1 | 0 | 0/1 | A: temporarily clear bit7 -> F3 -> always set bit7 after call | Original `03` also becomes `83`. With PCM. CF preserved. |
| 1 | 1 | 0/1 | A | After the call, bit7 is always set (`83`). With PCM. CF preserved. |
| 0 | 1 | 0/1 | A | After the call, bit7 is always set (`83`). With PCM. CF preserved. |
| 0 | 0 | 1 | B: direct F3 | `03` preserved. With PCM. |
| 0 | 0 | 0 | C: E8 | `03` preserved. `C0h`, parameters only. |

- Path A: `DA35F` `[7760] == 1` or `DA366` tag bit7 = 1 -> temporarily clear with `AND 7Fh` at `DA37F` -> call `DA396` (F3) -> at `DA38B` always do `OR 80h` to set bit7. CF is preserved, not limited to success. Even if the original was `03`, it becomes `83`.
- `[7760] == 1` is shared HARD-/CDROM. CD-ROM (`05h`) bypasses normal save at `D9800`/`D9807` and results in `C6990` `CAN'T WRITE TO READ-ONLY DEVICE` at `D9EFE..D9F0C`.
- Path B: if `[7F2D] == 1`, direct F3. Preserves `03`.
- Path C: otherwise E8.
- F3 length is normally `C0h + 2 * frames`. There is an exception for `+98h` bit0.
- E8 length is `C0h`.
- `DA410` display is `C6536` `saving sample` / `C6452` `saving sample parameters`.
- `DA441..DA452` copies `60h` words from the start of ES to `91B0`.
- Distinguish `83` in RAM from `03` in the save buffer. The final value in the saved file is unmeasured.
- 1.52 is the same shape at `DA3A6` / `DA3BF` / `DA3CB`.

### Load path

- `DA4F5` -> `DA506` (type 73) -> `DA54A`
- `DA6D2` (length `C0h` / `96h`) -> `DA57B` -> `DA587` -> `DA6BD` read
- `DA59E`: FLASH reference branch if `[7760] == 2` and `[7761] != 9`; otherwise `DA5D9`
- `DA602`: copy
- `DA613`: `F50CA` / `F5108`. bit7 at `+0F` is a separate thing
- `DA66C`: rebuild
- In normal load `DA59E`, both HDD and CD are mode 1, using the common copy (`DA5D9`).
- HARD-family load: `DBD3F` -> `E8B86` masks and compares both the read file type and directory `+10` with `7Fh` (`E8BB7`). Separate from the RAM tag.
- Final load tags for CD-ROM / HDD / FD are undetermined.

### Parameter load and identity check (type 68h)

- `DA9B7` checks type `68h` -> `DA9CA` far `F4A36` -> `F4A58..F4A63` performs a 12-byte exact comparison of `[7EBA]` with the existing name `+3`.
- On mismatch, fails at `DA9D1..DA9DF` -> `366C:0461` (ROM `F6B21`) with the actual string `Can't find original sample in memory.`.
- Only on match does it proceed to the overwrite at `DA9E7` -> `DAA2C`. `DA9E7..DAA33` restores the `+16` PCM base after the header copy.
- This shows that E8-family parameter-only files assume an existing sample in memory and cannot be restored if it is not found. Saving a sample with no reference source, such as a recording, via E8 would make it unrestorable; this strongly corroborates the inference that `83` routes such samples to F3 normal save.
- Type `68h`/E8 at `DA9B7` and type `73h`/F3 at `DA506` are file types, separate from the leading tag `03`/`83`.

### Trim

- There is no direct tag operation in `D4CF9`, `D4D22..D4D5A`.

### Copy/normalization equivalent

- Targets both sides via `D30EC` bit0 and `D30F6` `SSPAIR`.
- `D318F..D31A0`: copies the entire original header `C0h` bytes including the tag. If different, updates the `+16` base.
- `D31BD..D31D0`: name 12/10.
- `D31E2`: `call [78AD]` -> `D31EB` rebuild.
- `D31F5` / `D3227`: copy equivalent.
- `D3265..D3289`: `[7AC9] == 33C1h` -> absolute-value peak at `D3321`.
- `D32A7`: gain is `7FFFFFh / max(peak, 80h)`. `7FFFFFh` is `DX:AX = 007F:FFFF` (32-bit value `007FFFFFh`).
- `D32DA`: `[7AC9] == 4F00h` -> signed multiply and saturation at `D4E60`.
- In both cases, `[78AD] = 4E18` -> `D4D78` -> `D4DC6`, `D4E51` callback. Runtime CS is `0FF6h`.
- Within the investigated range, no automatic setting of the leading tag bit7 was found. However, this does not guarantee all edit paths.

### Hybrid upload and CD3000XL 2.00 ROM completion branch

- Hybrid order is `SCP1WRITE` -> `SHDR` -> `SCP1 PCM` -> end. `akaiBulkPrepare` in `patches/bluescsi-akai.patch` is enabled with `09 00 01 01 00 00`.
- SHDR new: `D77E2` sets `03` -> `D7809` rebuild -> `D781B` -> `D78FF` `[7DE0] |= 20h` -> `D7909` skips the bit5 clear at `D704D` and goes to `D7052`.
- `D7075`: if `[7678] == 1` and `[8413] == 1`, at `D8180` sets `frames * 2` to `[8420..22]` and the PCM base to `[78B2..B5]`.
- `CDB0C` at `DDB79` -> bit7 at `DDB9B` is unrelated to the header tag. If 0, `DDF13`; if 1, `DDBA5` check -> `DDBC1` `DE506` -> `DE586`/`DE5D5` PCM processing.
- At `DDBC9`, remaining amount 0 -> `DDBD6` -> at `D715A` `[7DE0] &= F8`, then at `D715F` `test 20h`. If already set, proceed to `D7188` and skip alternative header registration at `D7166..D7185`.
- End `09 00 00 00 00 00`. `DDB55` -> `DDA53`, mode/communication reset at `DDE10`.
- This normal path has no basis for becoming `83`. The final SDAT is unmeasured.
- The normal paths in the host (Rust) and Pico do not append a tag. The final tag after ROM completion processing is unproven.

## S3000XL OS 1.50 (static analysis)

- ROM: `Akai S3000XL V1-50.bin`, SHA-256 `ce6e68415305710f7ee367e6f80129ad8b9b184b259cf8e8e59ff48d87bd337d`. Linear base `80000`.
- SHDR: `D7D7B` reads the sample count; the existing path compares frame length at `D7D97..D7DAA`; `D7DAF` skips the first byte and copies `BFh` bytes.
- New execution path: from `D7DCF`, `D7DD2` calls `D870D`, and `D8727` compares the 12-byte name. On match, `D7DDC` calls `D2DFC` (delete before allocation). `D7DDF` enforces the `FFh` limit. `D7DE9` calls `E5AC5`, which finds the first zero tag starting at `9000` with step `0Ch` over `3EEh` entries. `D7E12` forces `03` after the `C0h` copy.
- Tag detection: `D7E39` calls `D2853`; `D2889` calls `F50F0`, whose `F50FA` is an exact `03` comparison (`83` is excluded), and `F510D` stores the count to `[72E6]`.
- LIST is emitted from `D801E` onward.
- Names and pairing: `SSPAIR` at `+88h` is initialized to `FFFE` (`D28B7..D28BC`). Fixed suffix references at `+Dh` / `+Eh` use `27h`, `16h`/`1Ch` (`D28DA..D28EB`). `D290D` calls `D2C84` for a 12-byte comparison; on match, `D2919` / `D2920` set mutual segments, otherwise `FFFF` at `D2927`.
- Deletion: SysEx SDEL `D82F7` -> `D2DFC` -> `D2E03` clears the tag at `D2E10`, then `D2E17` calls `D2853`.
- Zone rebuild: `D2B7C` -> `F56D4` -> `E629C`; `E62F4` loads `FFFF` into DX on mismatch, and `E62FE` stores DX at `ES:[DI+38h]` in normal mode.
- Recording: `D41D3` reads the mode; mono calls `D3562` at `D41DA`, and stereo sets suffixes at `D41DF` and `D421D` followed by calls at `D41E9` and `D4227`. The template at `D3789` copies from `C1531`, which starts with `03`.
- Save: `DA8BC..DA901` is fixed type F3 and has no CD-family tag-bit branch here.
- Bulk: `D7F2F`; `DD9CE` -> `D778A`.
- S3000XL is a candidate for reusing the S3200XL algorithm, not vice versa. Duplicate preflight and `83` rejection are required, LIST must be re-read, and this is not hardware tested.

## Per-model evidence addresses

### Comparison points

| Item | S3200XL 2.00 | S3200XL 1.50 | CD3000XL 2.00 | CD3000XL 1.52 |
|---|---|---|---|---|
| `03` detection | `F593A` exact match | `F58BA` exact match (entry `F58B0`) | `F5170` lower 4bit == 3 | `F5130` lower 4bit == 3 |
| New SHDR | `03` at `D7FE2` (far `24E3:3200` = `E8030`) | `03` at `D7FC2` | `03` at `D77E2` | `03` at `D7822` |
| Recording working header | `D385F` / `C1531` (`03` template candidate) | Unconfirmed in this material | `83` at `D42CF` | `83` at `D42AF` |
| Save branch | `DAAC3..DAB3D` (type F3 fixed, no bit7 branch) | `DAABE..DAB2D` same shape | `DA35F..DA3CF` (has bit7 branch) | `DA3A6` / `DA3BF` / `DA3CB` same shape |
| CD/HDD identification / read-only | Unconfirmed in this material | Unconfirmed in this material | `DBFDC` INQUIRY `05h`, `DB5E6`, `DB5E9..DB5EF`, `D9800`/`D9807` | Unconfirmed in this material |
| Tag bit7 skip | Unconfirmed in this material | Unconfirmed in this material | `D985D` | `D989D` |
| Trim | `D50D0..D510B` | Unconfirmed in this material | `D4CF9`, `D4D22..D4D5A` (no direct tag operation) | Unconfirmed in this material |
| Load | `DAC2C` type `73h` -> `DACA1` -> `DAD28` -> `DAD39` -> `DAD92` / `D2929` | Unconfirmed in this material | `DA4F5..DA66C` | Unconfirmed in this material |
| Parameter identity check | Unconfirmed in this material | Unconfirmed in this material | `DA9B7` -> `DA9CA` / `F4A36` -> `F4A58..F4A63`, mismatch `DA9D1..DA9DF` / `F6B21`, match `DA9E7..DAA33` | Unconfirmed in this material |
| Copy/normalization | Unconfirmed in this material | Unconfirmed in this material | `D30EC..D32DA`, `[78AD] = 4E18` | Unconfirmed in this material |
| Hybrid ROM completion | Only main branches in table below confirmed | Only main branches in table below confirmed | `D77E2..D8180`, `DDB79..DDE10` | Only main branches in table below confirmed |

### Per-model notes

- **S3200XL 2.00**: new `03` (`D7FE2`, far `24E3:3200` = `E8030`); `03` exact match (`F593A`); save fixed type F3 (`DAAC3..DAB3D`); load `DAC2C` -> `DACA1` -> `DAD28` -> `DAD39` -> `DAD92`; Trim `D50D0..D510B`.
- **S3200XL 1.50**: new `03` (`D7FC2`); `03` exact match (entry `F58B0`, test instruction `F58BA`); save same shape as 2.00 (`DAABE` / `DAB03` / `DAB2D`).
- **CD3000XL 2.00**: `[7760]` = 0/1/2; mode 1 shared HARD-/CDROM. CD identification is INQUIRY `05h` (`DBFDC` / `DB5E6` / `DB5E9..DB5EF`); CD has read-only guard (`D9800` / `D9807`). Save `DA35F..DA3CF`, type `68h` identity check `DA9B7`, same-name risk `D779F` / `D80DD` / `D811A`, HARD load comparison `DBD3F` -> `E8B86`.
- **CD3000XL OS 1.52**: recording sets `83` at `D42AF`, new `03` (`D7822`), `03` lower 4bit test (`F5130`), save `DA3A6` / `DA3BF` / `DA3CB`, tag bit7 skip `D989D`.

### Bulk completion path comparison (optional)

| Model | bit5 set | jmp when remaining is zero | Completion entry |
|---|---|---|---|
| S3200XL 2.00 | `D80FF` | `DDBF8` | `D795A` |
| S3200XL 1.50 | `D80DF` | `DDBDE` | `D793A` |
| CD3000XL 1.52 | `D793F` | `DDC16` | `D719A` |
| CD3000XL 2.00 | `D78FF` | `DDBD6` | `D715A` |

## Why `83` (strong inference)

- Save-branch observation: in mode 0 (floppy), when tag bit7 = 0 and `[7F2D] == 0`, E8 (`C0h`, parameters only) is selected. F3 is `C0h + 2 * frames` and includes PCM.
- In CD3000XL unit recording, the start of the working header is set to `83` (`D42CF` / `D42AF`). Since `83` has bit7 = 1, saving enters path A F3 and PCM is saved even on floppy.
- Operation that saves only parameters is assumed when source PCM exists on the CD-ROM side, etc. (the `C67FA` question). If a recorded sample with no reference source were saved parameters-only, it would lose PCM; therefore the inference holds that recorded samples are set to `83` to route them to normal save (with PCM).
- Strong corroboration: type `68h` parameter load `DA9B7` performs a 12-byte exact comparison of `[7EBA]` and existing name `+3` at `DA9CA` -> `F4A58..F4A63`, and fails with `Can't find original sample in memory.` on mismatch. Only on match does it proceed to overwrite at `DA9E7` -> `DAA2C`. E8-family parameter-only files assume an existing sample in memory, so this strongly corroborates the inference that recorded samples with no reference source are excluded from E8 and routed to F3 normal save via `83`.
- File types `68h`/`E8` and `73h`/`F3` are separate from leading tags `03`/`83`; do not confuse them.
- The S3200XL save path `DAAC3..DAB3D` (1.50 `DAABE..DAB2D`) is fixed type F3 and has no CD-family `DA366` leading bit7 branch. There is no basis for bringing `83` into S3200XL.
- Do not assert the following.
  - Designer intent itself. Stay at inference from control flow.
  - That `83` is "recording only" or "dirty". CD `DA38B` always does `OR 80h`, and even an original `03` becomes `83`, so `83` cannot be asserted to be a recording-only or dirty mark.
  - That bit7 alone is the sole condition for PCM save. F3 is also selected for mode 1 or `[7F2D] == 1`.
  - The tag value finally written to the saved file. Unmeasured.
  - The guess that the CD3000XL 2.00 Hybrid normal path (`SCP1WRITE` -> `SHDR` -> `SCP1 PCM` -> end) creates `83`. This path has no basis for becoming `83`, and the final SDAT is also unmeasured.
  - That copy/normalization never changes the tag on all paths. No automatic setting of leading bit7 was found in the investigated range, but this is not a guarantee for all edit paths.

## Unconfirmed / cautions

- The final saved-file value is unmeasured. Distinguish `83` in RAM from `03` in the save buffer.
- Final load tags per CD-ROM / HDD / FD are undetermined. bit7 at `+0F` is separate from the tag.
- The Hybrid normal path has no basis for becoming `83`, and the final SDAT is unmeasured. bit7 at `DDB9B` is unrelated to the header tag. The final tag after ROM completion processing is unproven. The normal host/Pico paths do not append a tag.
- In the copy/normalization investigated range (runtime CS `0FF6h`), no automatic setting of leading bit7 was found. This is not a guarantee for all edit paths, and all interlocking of deletion, pairing, Trim, and copy/normalization is also unconfirmed.
- CD-ROM identification (INQUIRY `05h`) and the read-only guard are static analysis only. HARD load comparison (`DBD3F`) is separate from the RAM tag. `SSPAIR` and the tag are separate things, and physical PCM erasure cannot be asserted. The S3200XL save path has no `DA366` bit7 branch. Keep the existing S3200XL guards; writing `83` with `SPTR-2` is dangerous.

## Verification plan (not executed on hardware)

Not executed on hardware. If performed, do so only with the entire disposable RAM. Protect existing samples and do not revive old paths.

1. Save-path file comparison: in mode 0, combine tag `03` / `83` with `[7F2D]` 0 / 1, compare the saved file size against `C0h` and `C0h + 2 * frames`, and check the tag at the start of the saved file.
2. `[7F2D]` and the `C67FA` question: check how `[7F2D]` changes with the answer to the question and its correspondence with the save path.
3. Post-load tag and type `68h`: load from each CD-ROM / HDD / FD medium, and check the RAM tag and `+0F` bit7 separately. For type `68h`, check both when the existing name matches and when it does not (`Can't find original sample in memory.`).
4. Hybrid: with the entire disposable RAM, run `SCP1WRITE` -> `SHDR` -> `SCP1 PCM` -> end, and check tags in RAM, the saved file, and the final SDAT. Also check `[7DE0]` bit5, `DDB9B` bit7, and `[8420..22]` / `[78B2..B5]` settings.
5. Names, pairing, Trim, copy/normalization: check S3200XL `03` auto-link (`D29B0..D29F6`) and fixed-position comparison, tag invariance after Trim and the `+16` base, and tag preservation after copy/normalization (`D318F..D31A0`) plus leading bit7.
6. Safety conditions: do not overwrite existing `83` samples, and do not revive writing `83` via `SPTR-2`, old paths that bypass guards, or deprecated direct SCP1 uploads.

## Hardware lifecycle test (OS 2.00)

The Rust integration test `hardware_xl_cycle` passed on OS 2.00 in 28.54 s. It reported mono on slot 7 after stereo B 5/6, and after deletion stereo E returned 4/5 instead of the tail. The tag was `03` and `SSPAIR` was set automatically at runtime, PCM, headers, and programs were preserved, and the baseline was restored. Audio playback was not tested. The scope of this result is unchanged from the observations above.

## INQUIRY ROM evidence (predicted, not hardware-verified)

- Status: static ROM disassembly predictions only; no INQUIRY bytes were captured on hardware. This does not extend the `hardware_xl_cycle` result above (tag/`SSPAIR` only).
- Legacy 11-byte reply (S3000XL 1.50): `C7 00 00 00 06 01 48 10 32 0B xx`. Model init is `E4C9D`, handler `DDAAE`.
- S3200XL 1.50: model init `E4E4D`, handler `DDCBE`; legacy bytes 7..9 are `10 32 0C`.
- CD3000XL 1.52: model init `E4E2D`, handler `DDDB2`; bytes 7..9 are `10 34 0D`.
- The final legacy byte `xx` is the channel; ignore it for model identification.
- ROM source detail: `C001C` starts as `32 00 10 00` (S3200XL) or `34 00 10 00` (CD3000XL). Boot `C0061` reads `[001E]` into AH and `C0065` stores it at `[001D]`; the INQUIRY handler swaps the `[001C]` word, predicting `10 32` / `10 34` in the legacy reply.
- OS 2.00: 36-byte reply with header `03 00 01 01 20 00 00 00`, vendor `AKAI EMI`, product `'S3200XL SAMPLER '` (`DDCCF`/`C69A0`) or `'CD3000XL SAMPLER'` (`DDD72`/`C6C30`), revision `2.00`.
- Target vs drive: these signatures identify the addressed sampler target, not an attached drive. Do not confuse them with attached-drive INQUIRY (for example the `05h` CD-ROM classification at `DBFDC`) or BlueSCSI media identity.

## Rust LIST semantics

- `list_samples()` returns one entry per resident `LIST` slot/physical sample channel (zero-based). A stereo pair is two entries (`-L` and `-R`), and it reads no headers or PCM.
- `list_samples_grouped()` is display-only. It collapses a unique fixed 12-byte `-L`/`-R` pair into one `Stereo` row at the earlier LIST position only when both XL headers have valid, distinct reciprocal `SSPAIR` segment links in reverse LIST/segment order. Grouping is based on the fixed suffix and `SSPAIR`, not the leading tag `0x03`/`0x83`.
- Grouping does not change slots or capacity accounting: one displayed stereo row still occupies two physical rows/headers, and `Single` does not imply mono. Use raw slots and separate capacity checks, not grouped row count.
