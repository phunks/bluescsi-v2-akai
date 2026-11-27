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
build-pico rev=upstream_rev *cmake_args: (setup-bluescsi rev)
    #!/usr/bin/env bash
    set -euo pipefail
    rev=$1
    shift
    cd {{quote(root_dir)}}
    out="$PWD/build/firmware/$rev"
    if [[ -z "${PICO_SDK_PATH:-}" ]]; then
        just --justfile {{quote(justfile())}} setup-pico-sdk
        PICO_SDK_PATH="$PWD/{{pico_sdk_dir}}"
        out="$out/{{pico_sdk_tag}}"
    fi
    if [[ ! -f "$PICO_SDK_PATH/pico_sdk_init.cmake" ]]; then
        echo "Invalid PICO_SDK_PATH: $PICO_SDK_PATH" >&2
        exit 1
    fi
    cmake -S "$PWD/{{source_dir}}" -B "$out" \
        -DPICO_SDK_PATH="$PICO_SDK_PATH" -DPICO_BOARD=pico \
        -DBLUESCSI_TARGET=Pico -DCMAKE_BUILD_TYPE=Release "$@"
    cmake --build "$out" --parallel 4
    test -s "$out/BlueSCSI_Pico.uf2"
    printf '%s\n' "$out/BlueSCSI_Pico.uf2"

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
        tests/test_akai_hardware.cpp -o build/test_akai_hardware
    ./build/test_akai_hardware