#!/bin/bash
# Build the playtest APK. libmpv.so is unpacked into mobile/prebuilt and is not committed.
set -euo pipefail
cd "$(dirname "$0")"

export ANDROID_HOME="${ANDROID_HOME:-$HOME/opt/android-sdk}"
export JAVA_HOME="${JAVA_HOME:-$HOME/opt/jdk}"
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$(ls -d "$ANDROID_HOME"/ndk/* | sort -V | tail -1)}"
export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME"
export ANDROID_NDK="$ANDROID_NDK_HOME"
# cargo-ndk sets ANDROID_PLATFORM to the native API level. Slint's Java helper
# still needs the current android.jar, because newer classes are referenced
# even inside runtime version checks.
export ANDROID_JAR="$ANDROID_HOME/platforms/android-35/android.jar"
GRADLE="${GRADLE:-$HOME/opt/gradle/gradle-8.11.1/bin/gradle}"
export PATH="$JAVA_HOME/bin:$ANDROID_HOME/platform-tools:$ANDROID_HOME/cmdline-tools/latest/bin:$PATH"

MPV_SRC="${MPV_SRC:-$HOME/opt/src}"
mkdir -p prebuilt/arm64-v8a prebuilt/x86_64
if [[ ! -f prebuilt/arm64-v8a/libmpv.so ]]; then
    unzip -jo "$MPV_SRC/mpv-arm64.jar" 'lib/arm64-v8a/*.so' -d prebuilt/arm64-v8a
fi
if [[ ! -f prebuilt/x86_64/libmpv.so ]]; then
    unzip -jo "$MPV_SRC/mpv-x64.jar" 'lib/x86_64/*.so' -d prebuilt/x86_64
fi

if [[ -d apk/app/src/main/jniLibs ]]; then
    rm -r apk/app/src/main/jniLibs
fi
cargo ndk --platform 26 -t arm64-v8a -o apk/app/src/main/jniLibs build --lib

copy_runtime() {
    local abi="$1" triple="$2"
    local dest="apk/app/src/main/jniLibs/$abi"
    cp -a "prebuilt/$abi/." "$dest/"
    if [[ ! -f "$dest/libc++_shared.so" ]]; then
        cp "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/sysroot/usr/lib/$triple/libc++_shared.so" "$dest/"
    fi
}
copy_runtime arm64-v8a aarch64-linux-android

printf 'sdk.dir=%s\n' "$ANDROID_HOME" > apk/local.properties
(cd apk && "$GRADLE" assembleDebug)
echo "APK apk/app/build/outputs/apk/debug/app-debug.apk"
