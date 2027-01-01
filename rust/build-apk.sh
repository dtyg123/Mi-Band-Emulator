#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
skip_rust=0
release=0
for arg in "$@"; do
    case "$arg" in
        --skip-rust) skip_rust=1 ;;
        --release) release=1 ;;
        *) echo "Usage: $0 [--skip-rust] [--release]" >&2; exit 2 ;;
    esac
done

: "${ANDROID_HOME:?Set ANDROID_HOME to the Android SDK directory.}"
command -v gradle >/dev/null || { echo 'gradle is required on PATH.' >&2; exit 1; }
if [[ "$skip_rust" == 0 ]]; then
    bash "$script_dir/build-android.sh"
fi

cd "$script_dir/android"
if [[ "$release" == 1 ]]; then
    task=assembleRelease
    output='app/build/outputs/apk/release/app-release-unsigned.apk'
else
    task=assembleDebug
    output='app/build/outputs/apk/debug/app-debug.apk'
fi
gradle "$task" --no-daemon --console=plain
printf '%s\n' "$PWD/$output"
