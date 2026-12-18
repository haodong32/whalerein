#!/usr/bin/env bash
set -euo pipefail

# Proves the compile-time build-channel contract for every Android variant
# without packaging anything: each generated BuildConfig must carry the expected
# ENABLE_DEV_TOOLS/BUILD_CHANNEL pair and application ID. Only
# generate*BuildConfig tasks run, so no Rust/NDK toolchain or device is needed.
#
# Usage: apps/android/scripts/verify-build-channels.sh [gradle args...]
#   apps/android/scripts/verify-build-channels.sh --offline --console=plain
#
# CI: call this from the Android job of .github/workflows/full-ci.yml in
# addition to the existing assemble step.

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
android_dir="$(cd -- "$script_dir/.." && pwd)"
cd "$android_dir"

if [[ -z "${JAVA_HOME:-}" && -x /opt/homebrew/opt/openjdk@21/bin/java ]]; then
    export JAVA_HOME=/opt/homebrew/opt/openjdk@21
fi

# variant flavor buildType channel devtools applicationId
expected=(
    "GmsDebug gms debug dev true com.whalerein.android.debug"
    "GmsPreview gms preview preview true com.whalerein.android.preview"
    "GmsRelease gms release prod false com.whalerein.android"
    "NoGmsDebug noGms debug dev true com.whalerein.android.debug"
    "NoGmsPreview noGms preview preview true com.whalerein.android.preview"
    "NoGmsRelease noGms release prod false com.whalerein.android"
)

generate_tasks=()
for spec in "${expected[@]}"; do
    read -r variant _rest <<<"$spec"
    generate_tasks+=(":app:generate${variant}BuildConfig")
done

./gradlew "${generate_tasks[@]}" "$@"

status=0
for spec in "${expected[@]}"; do
    read -r variant flavor build_type channel devtools application_id <<<"$spec"
    build_config="app/build/generated/source/buildConfig/${flavor}/${build_type}/com/whalerein/android/BuildConfig.java"
    if [[ ! -f "$build_config" ]]; then
        echo "FAIL ${variant}: missing ${build_config}" >&2
        status=1
        continue
    fi

    failures=()
    grep -qF "public static final boolean ENABLE_DEV_TOOLS = ${devtools};" "$build_config" ||
        failures+=("ENABLE_DEV_TOOLS is not ${devtools}")
    grep -qF "public static final String BUILD_CHANNEL = \"${channel}\";" "$build_config" ||
        failures+=("BUILD_CHANNEL is not \"${channel}\"")
    grep -qF "public static final String BUILD_TYPE = \"${build_type}\";" "$build_config" ||
        failures+=("BUILD_TYPE is not \"${build_type}\"")
    grep -qF "public static final String APPLICATION_ID = \"${application_id}\";" "$build_config" ||
        failures+=("APPLICATION_ID is not \"${application_id}\"")

    if ((${#failures[@]} > 0)); then
        echo "FAIL ${variant} (${flavor}/${build_type}):" >&2
        printf '  - %s\n' "${failures[@]}" >&2
        status=1
    else
        echo "ok   ${variant}: ENABLE_DEV_TOOLS=${devtools} BUILD_CHANNEL=${channel} APPLICATION_ID=${application_id}"
    fi
done

if ((status != 0)); then
    echo "Build channel verification failed." >&2
    exit 1
fi
echo "All Android build channels match the expected contract."
