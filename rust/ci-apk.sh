#!/usr/bin/env bash
# Validate Gradle's release APK before staging a single file for Actions.
set -euo pipefail
rust_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
apk=$rust_dir/android/app/build/outputs/apk/release/app-release-unsigned.apk
out=${1:?Expected the output APK path}
tools=${ANDROID_HOME:?}/build-tools/36.0.0
signer=$tools/apksigner
if [[ -f $signer.bat ]]; then signer+=.bat; fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

jni=lib/arm64-v8a/libn67_android.so
unzip -tq "$apk"
"$tools/zipalign" -c -P 16 4 "$apk"
unzip -Z1 "$apk" > "$tmp/files"
# unzip -p concatenates entries with the same name. Require unambiguous paths.
LC_ALL=C sort "$tmp/files" | uniq -d > "$tmp/duplicates"
if [[ -s $tmp/duplicates ]]; then
  echo 'Duplicate APK entries:' >&2
  cat "$tmp/duplicates" >&2
  exit 1
fi
if ! grep -Fxq "$jni" "$tmp/files"; then
  echo "Missing $jni in APK" >&2
  exit 1
fi
while IFS= read -r entry; do
  case "$entry" in
    "$jni"|AndroidManifest.xml|resources.arsc|classes.dex|classes[0-9]*.dex) ;;
    kotlin/*.kotlin_builtins) ;;
    DebugProbesKt.bin)
      # Kotlin coroutines ships a JVM class under this filename.
      unzip -p "$apk" "$entry" > "$tmp/probe.class"
      javap "$tmp/probe.class" | grep -F 'class kotlin.coroutines.jvm.internal.DebugProbesKt ' >/dev/null
      ;;
    META-INF/com/android/build/gradle/app-metadata.properties|META-INF/version-control-info.textproto) ;;
    META-INF/kotlinx_coroutines_android.version|META-INF/kotlinx_coroutines_core.version) ;;
    META-INF/services/kotlinx.coroutines.CoroutineExceptionHandler|META-INF/services/kotlinx.coroutines.internal.MainDispatcherFactory) ;;
    *) echo "Unexpected file in APK: $entry" >&2; exit 1 ;;
  esac
done < "$tmp/files"

# Compare loadable contents directly. AGP may strip debug symbols on some hosts.
target=${CARGO_TARGET_DIR:-target}
[[ $target == /* || $target == ?:* ]] || target=$rust_dir/$target
bridge=$target/aarch64-linux-android/release/libn67_android.so
objcopy=("${ANDROID_NDK_HOME:?}"/toolchains/llvm/prebuilt/*/bin/llvm-objcopy)
unzip -p "$apk" "$jni" > "$tmp/packaged.so"
"${objcopy[0]}" -O binary "$bridge" "$tmp/cargo.bin"
"${objcopy[0]}" -O binary "$tmp/packaged.so" "$tmp/apk.bin"
cmp "$tmp/cargo.bin" "$tmp/apk.bin"

# A tagged release needs a maintainer's stable signature before distribution.
"$signer" version >/dev/null
if [[ ${GITHUB_REF:-} == refs/tags/v* ]]; then
  if "$signer" verify "$apk" >/dev/null 2>&1; then
    echo 'Expected an unsigned release APK' >&2
    exit 1
  fi
  out=${out%.apk}-unsigned.apk
  cp "$apk" "$out"
else
  export CI_STORE_PASS
  CI_STORE_PASS=$(openssl rand -hex 24)
  keytool -genkeypair -keystore "$tmp/ci.p12" -storetype PKCS12 -alias ci -keyalg RSA -keysize 3072 \
    -validity 3650 -dname 'CN=Mi Band Emulator CI' -storepass:env CI_STORE_PASS
  "$signer" sign --ks "$tmp/ci.p12" --ks-pass env:CI_STORE_PASS \
    --v4-signing-enabled false --out "$tmp/ci.apk" "$apk"
  "$signer" verify --verbose "$tmp/ci.apk"
  mv "$tmp/ci.apk" "$out"
fi
if [[ -n ${GITHUB_OUTPUT:-} ]]; then
  printf 'path=%s\n' "$out" >> "$GITHUB_OUTPUT"
fi
