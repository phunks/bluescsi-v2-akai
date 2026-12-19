set positional-arguments

upstream_rev := "5e64e3b4a09088c67a2a6728385600ea67ddbe0d"
upstream_url := "https://github.com/BlueSCSI/BlueSCSI-v2.git"
root_dir := justfile_directory()
source_dir := "ext/bluescsi-v2"
# Match the Pico SDK selected by BlueSCSI's flake.nix.
pico_sdk_url := "https://github.com/BlueSCSI/pico-sdk-internal.git"
pico_sdk_tag := "v2.2.0-UltraSupport-rel3"
pico_sdk_rev := "172e68dc3893eab515b08751d2a701c58d7cadb0"
pico_sdk_dir := "ext/pico-sdk"

default:
    @just --justfile "{{justfile()}}" --list

# Set the AKAI firmware release version and its FWVER documentation example.
set-firmware-version version:
    #!/usr/bin/env bash
    set -euo pipefail
    cd {{quote(root_dir)}}
    python3 - "$1" <<'PY'
    from pathlib import Path
    import re
    import sys

    version = sys.argv[1].encode()
    release = rb"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}"
    if not re.fullmatch(release, version):
        sys.exit("Expected MAJOR.MINOR.PATCH (for example, 0.3.1).")

    targets = (
        (Path("patches/bluescsi-akai.patch"),
         rb'^\+constexpr char akaiFirmwareVersion\[\] = "(' + release + rb')";'),
        (Path("docs/cdc-protocol.md"),
         rb'^OK \{"firmware_version":"[^"\r\n]+","akai_firmware_version":"(' + release + rb')"'),
    )
    updates = []
    for path, pattern in targets:
        content = path.read_bytes()
        matches = list(re.finditer(pattern, content, re.MULTILINE))
        if len(matches) != 1:
            sys.exit(f"Expected exactly one firmware version in {path}; no files changed.")
        start, end = matches[0].span(1)
        if content[start:end] != version:
            updates.append((path, content[:start] + version + content[end:]))

    for path, content in updates:
        path.write_bytes(content)
        print(f"Updated {path}")
    print(f"AKAI firmware version: {version.decode()}")
    PY

# Clone upstream on first use, then apply the AKAI patch to the pinned commit.
setup-bluescsi rev=upstream_rev:
    #!/usr/bin/env bash
    set -euo pipefail
    rev=$1
    if [[ ! "$rev" =~ ^[0-9a-f]{40}$ ]]; then
        echo 'Specify the full 40-character upstream commit SHA.' >&2
        exit 1
    fi
    cd {{quote(root_dir)}}
    src="$PWD/{{source_dir}}"
    patch="$PWD/patches/bluescsi-akai.patch"
    url={{quote(upstream_url)}}
    if [[ -L "$src" ]]; then
        echo "Unexpected symlink at $src; leaving it unchanged." >&2
        exit 1
    fi
    tmp=$(mktemp -d)
    clone_tmp=''
    trap 'rm -f "$tmp/index"; rmdir "$tmp"; if [[ -n "$clone_tmp" ]]; then rm -rf -- "$clone_tmp"; fi' EXIT

    checkout="$src"
    if [[ ! -e "$src" ]]; then
        mkdir -p "$(dirname "$src")"
        clone_tmp=$(mktemp -d "$(dirname "$src")/.clone.XXXXXX")
        checkout="$clone_tmp/${src##*/}"
        git clone --depth 1 --no-checkout -c core.autocrlf=false "$url" "$checkout"
        if ! git -C "$checkout" cat-file -e "$rev^{commit}" 2>/dev/null; then
            git -C "$checkout" fetch --depth 1 origin "$rev"
        fi
        git -C "$checkout" checkout --detach "$rev"
    fi
    if [[ ! -d "$checkout/.git" || "$(git -C "$checkout" config --local --get remote.origin.url)" != "$url" \
        || "$(git -C "$checkout" rev-parse HEAD)" != "$rev" ]] || git -C "$checkout" symbolic-ref -q HEAD >/dev/null; then
        echo "Unexpected checkout at $src (expected $rev); leaving it unchanged. Move it aside before retrying." >&2
        exit 1
    fi
    cd "$checkout"

    # Compute the exact expected tree without modifying the checkout's index.
    expected=$(
        export GIT_INDEX_FILE="$tmp/index"
        git read-tree "$rev" &&
        git apply --cached --check "$patch" &&
        git apply --cached "$patch" &&
        git write-tree
    )

    if ! git diff --quiet -- || [[ -n "$(git ls-files --others)" ]]; then
        echo "Unexpected local files or edits at $src; leaving them unchanged." >&2
        exit 1
    fi
    actual=$(git write-tree)
    if [[ "$actual" == "$expected" ]]; then
        echo "AKAI patch already applied: $src"
    elif [[ "$actual" == "$(git rev-parse "$rev^{tree}")" ]]; then
        git -c core.autocrlf=false apply --index --check "$patch"
        git -c core.autocrlf=false apply --index "$patch"
        if [[ -n "$clone_tmp" ]]; then
            cd "$(dirname "$src")"
            mv -n "$checkout" "$(dirname "$src")/"
            if [[ -e "$checkout" ]]; then
                echo "BlueSCSI path appeared during setup: $src; retry setup." >&2
                exit 1
            fi
        fi
        echo "AKAI patch applied: $src"
    else
        echo "Unexpected staged changes at $src; leaving them unchanged." >&2
        exit 1
    fi

# Clone the pinned Pico SDK and its submodules, or reuse the existing checkout.
setup-pico-sdk:
    #!/usr/bin/env bash
    set -euo pipefail
    cd {{quote(root_dir)}}
    sdk="$PWD/{{pico_sdk_dir}}"
    url={{quote(pico_sdk_url)}}
    rev={{quote(pico_sdk_rev)}}
    if [[ -e "$sdk" || -L "$sdk" ]]; then
        if [[ -L "$sdk" || ! -d "$sdk/.git" || ! -f "$sdk/pico_sdk_init.cmake" \
            || "$(git -C "$sdk" config --local --get remote.origin.url)" != "$url" \
            || "$(git -C "$sdk" rev-parse HEAD)" != "$rev" ]]; then
            echo "Unexpected Pico SDK checkout at $sdk (expected $rev); leaving it unchanged. Move it aside before retrying." >&2
            exit 1
        fi
        submodules=$(git -C "$sdk" submodule status --recursive)
        if grep -qE '^[-+U]' <<< "$submodules"; then
            echo "Missing or unexpected Pico SDK submodule revisions at $sdk; leaving them unchanged." >&2
            exit 1
        fi
        echo "Pico SDK already available: $sdk"
        exit 0
    fi

    mkdir -p "$(dirname "$sdk")"
    tmp=$(mktemp -d "$(dirname "$sdk")/.clone.XXXXXX")
    trap 'rm -rf -- "$tmp"' EXIT
    checkout="$tmp/${sdk##*/}"
    git clone --depth 1 --branch {{quote(pico_sdk_tag)}} --no-checkout "$url" "$checkout"
    if [[ "$(git -C "$checkout" rev-parse 'HEAD^{commit}')" != "$rev" ]]; then
        echo 'The Pico SDK tag does not match the pinned commit.' >&2
        exit 1
    fi
    git -C "$checkout" checkout --detach "$rev"
    git -C "$checkout" submodule update --init --recursive --depth 1
    # GNU mv can name the exact destination. On macOS, use its parent so an
    # existing directory is not interpreted as a place to put the checkout.
    move_status=0
    if [[ "$(uname -s)" == Linux ]]; then
        mv -nT -- "$checkout" "$sdk" || move_status=$?
    else
        mv -n -- "$checkout" "$(dirname "$sdk")/" || move_status=$?
    fi
    if [[ -e "$checkout" || "$move_status" -ne 0 ]]; then
        if [[ -e "$sdk" || -L "$sdk" ]]; then
            echo "Pico SDK path appeared during setup: $sdk; leaving it unchanged. Retry setup." >&2
        else
            echo "Could not move the Pico SDK checkout from $checkout to $sdk (mv exit $move_status)." >&2
        fi
        exit 1
    fi
    echo "Pico SDK ready: $sdk"

# Build a UF2 for the original Pico (RP2040), fetching the Pico SDK if needed.
build-pico rev=upstream_rev *cmake_args:
    #!/usr/bin/env bash
    set -euo pipefail
    rev=$1
    shift
    cd {{quote(root_dir)}}
    src="$PWD/{{source_dir}}"
    patch_id=$(git hash-object --no-filters patches/bluescsi-akai.patch)
    out="$PWD/build/firmware/$rev"
    if [[ "${AKAI_IMPORT_PROFILE:-0}" == 1 ]]; then
        src="$PWD/build/akai-profile/base-$rev"
        just --justfile {{quote(justfile())}} --set source_dir "build/akai-profile/base-$rev" setup-bluescsi "$rev"
        overlay="$PWD/patches/akai-import-profile.patch"
        # Apply the overlay in a disposable working tree, never in ext/bluescsi-v2.
        tmp=$(mktemp -d "$PWD/build/akai-profile/work.XXXXXX")
        trap 'rm -rf -- "$tmp"' EXIT
        git clone --quiet --shared --no-checkout "$src" "$tmp"
        git -C "$tmp" checkout --quiet --detach "$rev"
        git -C "$tmp" apply --index "$PWD/patches/bluescsi-akai.patch"
        git -C "$tmp" apply --index "$overlay"
        src="$tmp"
        patch_id=$(cat patches/bluescsi-akai.patch "$overlay" | git hash-object --stdin)
        out="$out/import-profile"
        # CMake caches its source directory; this build tree is disposable too.
        build_copy="$tmp/build"
        set -- "$@" -DAKAI_IMPORT_PROFILE=ON
    else
        just --justfile {{quote(justfile())}} setup-bluescsi "$rev"
    fi
    if [[ -z "${PICO_SDK_PATH:-}" ]]; then
        just --justfile {{quote(justfile())}} setup-pico-sdk
        PICO_SDK_PATH="$PWD/{{pico_sdk_dir}}"
        out="$out/{{pico_sdk_tag}}"
    fi
    if [[ ! -f "$PICO_SDK_PATH/pico_sdk_init.cmake" ]]; then
        echo "Invalid PICO_SDK_PATH: $PICO_SDK_PATH" >&2
        exit 1
    fi
    if [[ "${AKAI_BULK_TIMING:-0}" == 1 ]]; then
        out="$out/bulk-timing"
        set -- "$@" -DAKAI_BULK_TIMING=ON
    fi
    cmake -S "$src" -B "${build_copy:-$out}" \
        -DPICO_SDK_PATH="$PICO_SDK_PATH" -DPICO_BOARD=pico \
        -DBLUESCSI_TARGET=Pico -DCMAKE_BUILD_TYPE=Release "$@" \
        -DAKAI_PATCH_ID="$patch_id"
    cmake --build "${build_copy:-$out}" --parallel 4
    if [[ -n "${build_copy:-}" ]]; then
        mkdir -p "$out"
        cp "$build_copy/BlueSCSI_Pico.uf2" "$out/BlueSCSI_Pico.uf2"
    fi
    test -s "$out/BlueSCSI_Pico.uf2"
    printf '%s\n' "$out/BlueSCSI_Pico.uf2"

# Build the release configuration for AKAI CDC and SCP1.
build-pico-release rev=upstream_rev *cmake_args:
    #!/usr/bin/env bash
    set -euo pipefail
    just --justfile {{quote(justfile())}} build-pico "$@" \
        -DSCP1_WIDE_DATA_IN=ON -DSCP1_PCM_STREAM_IN=ON \
        -DSCP1_USB_IN_256=ON -DSCP1_USB_OUT_BYTES=1024 -DSCP1_USB_RX_FIFO_BYTES=2048 \
        -DSCP1_USB_RX_SLOTS=ON -DSCP1_USB_RX_DIRECT_FIFO=ON -DSCP1_USB_RX_WORD_COPY=ON \
        -DSCP1_USB_RX_SKIP_EMPTY_READ=ON -DSCP1_USB_RX_TIMING=ON \
        -DSCP1_USB_RX_FIFO_WAIT=ON -DSCP1_USB_RX_STAGING_STATS=ON \
        -DSCP1_PIO_OUT_CHAIN=ON -DSCP1_PIO_OUT_HW_PARITY=ON -DSCP1_PIO_OUT_MSG_JMP=ON \
        -DSCP1_PIO_OUT_4K=OFF -DSCP1_USB_RX_IRQ_TIMING=OFF -DSCP1_USB_RX_DOUBLE_BUFFER=OFF \
        -DSCP1_USB_RX_DISCARD=OFF -DSCP1_USB_RX_DISCARD_NO_COPY=OFF \
        -DSCP1_USB_RX_RING_TEST=OFF -DSCP1_USB_RX_RING_DMA=OFF -DSCP1_USB_RX_RING_PIO=OFF

# Build a separate UF2 with AKAI Bulk timing logs enabled.
build-pico-bulk-timing rev=upstream_rev *cmake_args:
    #!/usr/bin/env bash
    set -euo pipefail
    AKAI_BULK_TIMING=1 just --justfile {{quote(justfile())}} build-pico "$@"

# Build a separate release-configured UF2 with opt-in AKP wait profiling.
build-pico-import-profile rev=upstream_rev *cmake_args:
    #!/usr/bin/env bash
    set -euo pipefail
    AKAI_IMPORT_PROFILE=1 just --justfile {{quote(justfile())}} build-pico-release "$@"

# Generate the English firmware manual and source reference.
docs rev=upstream_rev:
    #!/usr/bin/env bash
    set -euo pipefail
    cd {{quote(root_dir)}}
    if ! command -v doxygen >/dev/null; then
        echo 'Install Doxygen before running just docs.' >&2
        exit 1
    fi
    just --justfile {{quote(justfile())}} setup-bluescsi "$1"
    mkdir -p build/docs
    doxygen Doxyfile
    test -s build/docs/html/index.html
    printf '%s\n' "$PWD/build/docs/html/index.html"

# Run the host-side Akai protocol tests without a Pico SDK or hardware.
test-akai rev=upstream_rev: (setup-bluescsi rev)
    #!/usr/bin/env bash
    set -euo pipefail
    cd {{quote(root_dir)}}
    mkdir -p build
    "${CXX:-c++}" -std=c++17 -I"$PWD/{{source_dir}}/src" \
        tests/test_akai_bulk_wait.cpp -o build/test_akai_bulk_wait
    ./build/test_akai_bulk_wait
    "${CXX:-c++}" -std=c++17 -I"$PWD/{{source_dir}}/src" \
        tests/test_akai_pcm.cpp -o build/test_akai_pcm
    ./build/test_akai_pcm
    "${CXX:-c++}" -std=c++17 -I"$PWD/{{source_dir}}/src" \
        tests/test_akai_cancel.cpp -o build/test_akai_cancel
    ./build/test_akai_cancel
    "${CXX:-c++}" -std=c++17 -I"$PWD/{{source_dir}}/src" \
        tests/test_akai_loop_clear.cpp -o build/test_akai_loop_clear
    ./build/test_akai_loop_clear
    "${CXX:-c++}" -std=c++17 -I"$PWD/{{source_dir}}/src" \
        tests/test_akai_program_ops.cpp -o build/test_akai_program_ops
    ./build/test_akai_program_ops
    "${CXX:-c++}" -std=c++17 -I"$PWD/{{source_dir}}/src" \
        tests/test_akai_bulk_read.cpp -o build/test_akai_bulk_read
    ./build/test_akai_bulk_read
    "${CXX:-c++}" -std=c++17 -I"$PWD/{{source_dir}}/src" \
        tests/test_akai_sample_edit.cpp -o build/test_akai_sample_edit
    ./build/test_akai_sample_edit
    "${CXX:-c++}" -std=c++17 -I"$PWD/{{source_dir}}/src" \
        tests/test_akai_multi.cpp -o build/test_akai_multi
    ./build/test_akai_multi
    "${CXX:-c++}" -std=c++17 -I"$PWD/{{source_dir}}/src" \
        tests/test_akai_global.cpp -o build/test_akai_global
    ./build/test_akai_global
    "${CXX:-c++}" -std=c++17 -I"$PWD/{{source_dir}}/src" \
        tests/test_akai_panel.cpp -o build/test_akai_panel
    ./build/test_akai_panel
    "${CXX:-c++}" -std=c++17 -I"$PWD/{{source_dir}}/src" \
        tests/test_akai_hardware.cpp -o build/test_akai_hardware
    ./build/test_akai_hardware

# Exercise the independent raw SCSI bridge without USB or a sampler.
test-scsi-bridge rev=upstream_rev: (setup-bluescsi rev)
    #!/usr/bin/env bash
    set -euo pipefail
    cd {{quote(root_dir)}}
    mkdir -p build
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge
    ./build/test_scsi_bridge
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_WIDE_DATA_IN -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_wide_in
    ./build/test_scsi_bridge_wide_in
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_WIDE_DATA_IN -DSCP1_USB_IN_SLOTS_TEST -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_usb_in_slots
    ./build/test_scsi_bridge_usb_in_slots
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_WIDE_DATA_IN -DSCP1_USB_IN_SLOTS_TEST -DSCP1_USB_IN_SLOTS_DIRECT -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_usb_in_slots_direct
    ./build/test_scsi_bridge_usb_in_slots_direct
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_WIDE_DATA_IN -DSCP1_USB_IN_SLOTS_TEST -DSCP1_USB_IN_SLOTS_DIRECT -DSCP1_USB_IN_SLOTS_NO_ZLP -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_usb_in_slots_no_zlp
    ./build/test_scsi_bridge_usb_in_slots_no_zlp
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_WIDE_DATA_IN -DSCP1_DISCARD_RAW_SLOTS -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_raw_store
    ./build/test_scsi_bridge_raw_store
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_WIDE_DATA_IN -DSCP1_DISCARD_RAW_SLOTS -DSCP1_DISCARD_RAW_VERIFY -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_raw_verify
    ./build/test_scsi_bridge_raw_verify
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_WIDE_DATA_IN -DSCP1_DISCARD_RAW_SLOTS -DSCP1_DISCARD_RAW_PCM -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_raw_pcm
    ./build/test_scsi_bridge_raw_pcm
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_WIDE_DATA_IN -DSCP1_PCM_STREAM_IN -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_pcm_in
    ./build/test_scsi_bridge_pcm_in
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_PIO_OUT_4K -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_4k
    ./build/test_scsi_bridge_4k
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_PIO_OUT_CHAIN -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_chain
    ./build/test_scsi_bridge_chain
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_PIO_OUT_CHAIN -DSCP1_PIO_OUT_HW_PARITY -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_hw_parity
    ./build/test_scsi_bridge_hw_parity
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_PIO_OUT_CHAIN -DSCP1_PIO_OUT_HW_PARITY -DSCP1_USB_RX_TIMING -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_usb_rx
    ./build/test_scsi_bridge_usb_rx
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_PIO_OUT_CHAIN -DSCP1_PIO_OUT_HW_PARITY -DSCP1_USB_RX_TIMING -DSCP1_USB_RX_SKIP_EMPTY_READ -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_usb_rx_skip_empty
    ./build/test_scsi_bridge_usb_rx_skip_empty
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_PIO_OUT_CHAIN -DSCP1_PIO_OUT_HW_PARITY -DSCP1_USB_RX_TIMING -DSCP1_USB_RX_SKIP_EMPTY_READ -DSCP1_USB_RX_FIFO_WAIT -DSCP1_USB_RX_STAGING_STATS -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_usb_rx_fifo_wait
    ./build/test_scsi_bridge_usb_rx_fifo_wait
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_PIO_OUT_CHAIN -DSCP1_PIO_OUT_HW_PARITY -DSCP1_USB_RX_TIMING -DSCP1_USB_RX_SKIP_EMPTY_READ -DSCP1_USB_RX_FIFO_WAIT -DSCP1_USB_RX_STAGING_STATS -DSCP1_USB_RX_RING_TEST -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_usb_ring
    ./build/test_scsi_bridge_usb_ring
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_PIO_OUT_CHAIN -DSCP1_PIO_OUT_HW_PARITY -DSCP1_USB_RX_TIMING -DSCP1_USB_RX_SKIP_EMPTY_READ -DSCP1_USB_RX_FIFO_WAIT -DSCP1_USB_RX_STAGING_STATS -DSCP1_USB_RX_RING_TEST -DSCP1_USB_RX_RING_DMA -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_usb_ring_dma
    ./build/test_scsi_bridge_usb_ring_dma
    "${CXX:-c++}" -std=c++17 -Wall -Wextra -DSCP1_PIO_OUT_CHAIN -DSCP1_PIO_OUT_HW_PARITY -DSCP1_USB_RX_TIMING -DSCP1_USB_RX_SKIP_EMPTY_READ -DSCP1_USB_RX_FIFO_WAIT -DSCP1_USB_RX_STAGING_STATS -DSCP1_USB_RX_RING_TEST -DSCP1_USB_RX_RING_DMA -DSCP1_USB_RX_RING_PIO -I"$PWD/{{source_dir}}/src" \
        tests/test_scsi_bridge.cpp -o build/test_scsi_bridge_usb_ring_pio
    ./build/test_scsi_bridge_usb_ring_pio
    PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tools -p test_bluescsi_akai_passthrough.py

# Exercise the fixed CDC RX slots on the host.
test-scp1-usb-rx-slots rev=upstream_rev: (setup-bluescsi rev)
    #!/usr/bin/env bash
    set -euo pipefail
    cd {{quote(root_dir)}}
    mkdir -p build
    "${CC:-cc}" -std=c11 -Wall -Wextra -DBLUESCSI_CDC_OUT_BYTES=1024 -I"$PWD/{{source_dir}}/src" \
        tests/test_scp1_usb_rx_slots.c -o build/test_scp1_usb_rx_slots
    ./build/test_scp1_usb_rx_slots

# Exercise the direct RX FIFO helpers against the pinned TinyUSB FIFO on the host.
test-scp1-usb-rx-direct-fifo rev=upstream_rev: (setup-bluescsi rev) setup-pico-sdk
    #!/usr/bin/env bash
    set -euo pipefail
    cd {{quote(root_dir)}}
    mkdir -p build
    tinyusb="$PWD/{{pico_sdk_dir}}/lib/tinyusb/src"
    for bytes in 256 512 1024; do
        exe="build/test_scp1_usb_rx_direct_fifo_$bytes"
        "${CC:-cc}" -std=c11 -Wall -Wextra -DCFG_TUSB_MCU=OPT_MCU_NONE -DTUP_DCD_ENDPOINT_MAX=8 \
            -DBLUESCSI_CDC_OUT_BYTES="$bytes" -I"$tinyusb" -I"$PWD/{{source_dir}}/src" \
            tests/test_scp1_usb_rx_direct_fifo.c "$tinyusb/common/tusb_fifo.c" -o "$exe"
        "$exe"
    done

# Exercise aligned and unaligned CDC OUT copies without USB hardware.
test-scp1-usb-rx-word-copy rev=upstream_rev: (setup-bluescsi rev)
    #!/usr/bin/env bash
    set -euo pipefail
    cd {{quote(root_dir)}}
    mkdir -p build
    "${CC:-cc}" -std=c11 -O2 -Wall -Wextra -I"$PWD/{{source_dir}}/src" \
        tests/test_scp1_usb_rx_word_copy.c -o build/test_scp1_usb_rx_word_copy
    ./build/test_scp1_usb_rx_word_copy

test-scp1-usb-rx-pair rev=upstream_rev: (setup-bluescsi rev)
    #!/usr/bin/env bash
    set -euo pipefail
    cd {{quote(root_dir)}}
    mkdir -p build
    "${CC:-cc}" -std=c11 -O2 -Wall -Wextra -I"$PWD/{{source_dir}}/src" \
        tests/test_scp1_usb_rx_pair.c -o build/test_scp1_usb_rx_pair
    ./build/test_scp1_usb_rx_pair

test-scp1-usb-rx-irq-timing rev=upstream_rev: (setup-bluescsi rev)
    #!/usr/bin/env bash
    set -euo pipefail
    cd {{quote(root_dir)}}
    mkdir -p build
    "${CC:-cc}" -std=c11 -O2 -Wall -Wextra -I"$PWD/{{source_dir}}/src" \
        tests/test_scp1_usb_rx_irq_timing.c -o build/test_scp1_usb_rx_irq_timing
    ./build/test_scp1_usb_rx_irq_timing