#!/usr/bin/env bash
# Adds a Mac Catalyst slice to the generated WhaleRein XCFrameworks.
#
# The shared crates/core/scripts/build-xcframework.sh invocation
# documented for iOS produces device and Simulator slices only. Mac Catalyst
# needs a third slice built for the Rust aarch64-apple-ios-macabi target.
# This script rebuilds only that slice, reuses the generated Swift bindings and
# C headers from the existing XCFramework, and atomically replaces it. Re-run
# build-xcframework.sh first when the Rust binding changes.
#
# Usage:
#   bash apps/ios/scripts/build-catalyst-slice.sh
#
# Environment:
#   DEVELOPER_DIR  Defaults to /Applications/Xcode.app/Contents/Developer.
#   PROFILE        Cargo profile, release by default.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
IOS_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
REPO_ROOT="$(cd "${IOS_DIR}/../.." && pwd)"

export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
export PATH="${DEVELOPER_DIR}/usr/bin:${PATH}"
unset SDKROOT

VENDOR_DIR="${IOS_DIR}/Vendor"
XCFRAMEWORK="${VENDOR_DIR}/WhaleReinMobile.xcframework"
FRAMEWORK_NAME="WhaleReinMobileFFI"
CATALYST_TARGET="aarch64-apple-ios-macabi"
PROFILE="${PROFILE:-release}"
MIN_IOS_VERSION="18.0"
WORK_DIR="${REPO_ROOT}/target/ios-catalyst-slice"

if [[ ! -d "${XCFRAMEWORK}" ]]; then
  echo "error: ${XCFRAMEWORK} is missing" >&2
  echo "error: run: bash crates/core/scripts/build-xcframework.sh" >&2
  exit 1
fi
if [[ "${PROFILE}" == "release" ]]; then
  PROFILE_DIR="release"
  PROFILE_FLAG="--release"
elif [[ "${PROFILE}" == "debug" ]]; then
  PROFILE_DIR="debug"
  PROFILE_FLAG="--profile=dev"
else
  PROFILE_DIR="${PROFILE}"
  PROFILE_FLAG="--profile=${PROFILE}"
fi
if ! rustup target list --installed | grep -qx "${CATALYST_TARGET}"; then
  echo "error: Rust target ${CATALYST_TARGET} is not installed" >&2
  echo "error: run: rustup target add ${CATALYST_TARGET}" >&2
  exit 1
fi

device_framework() {
  printf '%s\n' "$1/ios-arm64/$2.framework"
}
simulator_framework() {
  find "$1" -maxdepth 2 -type d -name "$2.framework" -path '*simulator*' | head -n 1
}

MOBILE_DEVICE="$(device_framework "${XCFRAMEWORK}" "${FRAMEWORK_NAME}")"
MOBILE_SIM="$(simulator_framework "${XCFRAMEWORK}" "${FRAMEWORK_NAME}")"
if [[ ! -d "${MOBILE_DEVICE}" ]]; then
  echo "error: the existing XCFramework does not contain the expected iOS device slice" >&2
  echo "error: run: bash crates/core/scripts/build-xcframework.sh" >&2
  exit 1
fi
if [[ -z "${MOBILE_SIM}" ]]; then
  echo "error: the existing XCFramework does not contain a Simulator slice" >&2
  exit 1
fi

echo "Building ${CATALYST_TARGET} (${PROFILE})"
# Match the app's iOS 18 deployment target so the linked objects do not claim a
# newer minimum OS than the Catalyst app.
(cd "${REPO_ROOT}" && MACOSX_DEPLOYMENT_TARGET=15.0 IPHONEOS_DEPLOYMENT_TARGET="${MIN_IOS_VERSION}" \
  cargo build -p whalerein-core --lib --no-default-features --features ffi "${PROFILE_FLAG}" --target "${CATALYST_TARGET}")
CATALYST_LIB="${REPO_ROOT}/target/${CATALYST_TARGET}/${PROFILE_DIR}/libwhalerein_core.a"
if [[ ! -f "${CATALYST_LIB}" ]]; then
  echo "error: Catalyst static library not found: ${CATALYST_LIB}" >&2
  exit 1
fi

make_catalyst_framework() {
  local device_framework=$1
  local framework_name=$2
  local label=$3
  local framework_dir="${WORK_DIR}/${label}/${framework_name}.framework"
  mkdir -p "${framework_dir}/Headers" "${framework_dir}/Modules"
  cp "${CATALYST_LIB}" "${framework_dir}/${framework_name}"
  cp "${device_framework}/Headers/${framework_name}.h" "${framework_dir}/Headers/"
  cp "${device_framework}/Modules/module.modulemap" "${framework_dir}/Modules/"
  cat > "${framework_dir}/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleExecutable</key><string>${framework_name}</string>
  <key>CFBundleIdentifier</key><string>com.whalerein.mobile.${framework_name}</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>${framework_name}</string>
  <key>CFBundlePackageType</key><string>FMWK</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>MinimumOSVersion</key><string>${MIN_IOS_VERSION}</string>
  <key>CFBundleSupportedPlatforms</key><array><string>MacOSX</string></array>
  <key>DTPlatformName</key><string>macosx</string>
</dict>
</plist>
PLIST
  printf '%s\n' "${framework_dir}"
}

rebuild_xcframework() {
  local output=$1
  local label=$2
  local device=$3
  local simulator=$4
  local catalyst=$5
  local target="${WORK_DIR}/${label}.xcframework"
  echo "Creating ${label}.xcframework with a Mac Catalyst slice"
  xcodebuild -create-xcframework \
    -framework "${device}" \
    -framework "${simulator}" \
    -framework "${catalyst}" \
    -output "${target}"
  # Replace only after a successful create. The XCFramework is generated and
  # gitignored; the previous copy remains until the new one is ready.
  local previous="${WORK_DIR}/${label}.previous.xcframework"
  rm -rf "${previous}"
  mv "${output}" "${previous}"
  mv "${target}" "${output}"
  plutil -p "${output}/Info.plist" | grep -E 'LibraryIdentifier|SupportedPlatform' || true
  echo "Updated ${output}"
}

rm -rf "${WORK_DIR}"
mkdir -p "${WORK_DIR}"
MOBILE_CATALYST="$(make_catalyst_framework "${MOBILE_DEVICE}" "${FRAMEWORK_NAME}" "mobile")"

rebuild_xcframework "${XCFRAMEWORK}" "mobile" "${MOBILE_DEVICE}" "${MOBILE_SIM}" "${MOBILE_CATALYST}"