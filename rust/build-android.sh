#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$script_dir"

target="${TARGET:-aarch64-linux-android}"
case "$target" in
    aarch64-linux-android) ndk_target="$target" ;;
    armv7-linux-androideabi) ndk_target='armv7a-linux-androideabi' ;;
    *) echo "Unsupported Android target: $target" >&2; exit 2 ;;
esac

ndk="${ANDROID_NDK_HOME:-}"
if [[ -z "$ndk" && -n "${ANDROID_HOME:-}" && -d "$ANDROID_HOME/ndk" ]]; then
    ndk="$(python3 - "$ANDROID_HOME/ndk" <<'PY'
from pathlib import Path
import re
import sys

root = Path(sys.argv[1])
def version(path):
    return tuple(int(part) for part in re.findall(r"\d+", path.name))

paths = [path for path in root.iterdir() if path.is_dir() and re.search(r"\d", path.name)]
print(max(paths, key=version) if paths else "")
PY
)"
fi
if [[ -z "$ndk" || ! -d "$ndk" ]]; then
    echo 'Set ANDROID_NDK_HOME or install the NDK under ANDROID_HOME/ndk.' >&2
    exit 1
fi

case "$(uname -s)" in
    Linux*) hosts=(linux-x86_64) ;;
    Darwin*) hosts=(darwin-arm64 darwin-x86_64) ;;
    *) echo "Unsupported host: $(uname -s)" >&2; exit 2 ;;
esac
compiler=''
for host in "${hosts[@]}"; do
    candidate="$ndk/toolchains/llvm/prebuilt/$host/bin/${ndk_target}24-clang"
    if [[ -x "$candidate" ]]; then
        compiler="$candidate"
        break
    fi
done
if [[ -z "$compiler" ]]; then
    echo "Missing NDK linker for $target under $ndk" >&2
    exit 1
fi

key="$(printf '%s' "$target" | tr '[:lower:]-' '[:upper:]_')"
export "CARGO_TARGET_${key}_LINKER=$compiler"
cargo build --locked -p n67-android --release --target "$target"
