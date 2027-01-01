#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
skip_rust=0
release=0
include_guest=0
for arg in "$@"; do
    case "$arg" in
        --skip-rust) skip_rust=1 ;;
        --release) release=1 ;;
        --include-guest) include_guest=1 ;;
        *) echo "Usage: $0 [--skip-rust] [--release] [--include-guest]" >&2; exit 2 ;;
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
    variant=release
else
    task=assembleDebug
    variant=debug
fi
gradle_args=("$task" --no-daemon --console=plain)
if [[ "$include_guest" == 1 ]]; then
    echo 'Warning: bundling local guest firmware; keep this APK private.' >&2
    gradle_args+=(-PincludeGuest=true)
fi
gradle "${gradle_args[@]}"
output="$(find "app/build/outputs/apk/$variant" -maxdepth 1 -type f -name '*.apk' -print -quit)"
if [[ -z "$output" ]]; then
    echo "Expected APK not found under app/build/outputs/apk/$variant" >&2
    exit 1
fi
printf '%s\n' "$PWD/$output"
