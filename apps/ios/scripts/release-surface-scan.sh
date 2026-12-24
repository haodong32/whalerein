#!/usr/bin/env bash
# Verifies that the Debug state gallery, the scenario catalog and the developer
# tools are absent from a Release-configured product.
#
# Fails when the Release build settings still compile ENABLE_DEV_TOOLS, when the
# channel is not prod, or when the Release binary or its bundled strings contain
# a gallery identifier, the scenario launch flag, or the Debug surface marker.
# Only the prod configuration is scanned; Preview is a local validation build
# and is covered by `verify-build-channels.sh`.

set -euo pipefail

IOS_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
DERIVED="${DERIVED_DATA:-${IOS_DIR}/.release-scan}"

# The simulator device names change with every Xcode release, so the default
# destination is resolved from the installed runtimes instead of naming a model
# this machine may not have. An explicit DESTINATION still wins.
if [[ -z "${DESTINATION:-}" ]]; then
  DEFAULT_IPHONE_UDID="$(xcrun simctl list devices available 2>/dev/null \
    | sed -n 's/^ *iPhone[^(]*(\([A-F0-9-]\{36\}\)) (.*/\1/p' \
    | head -n 1)"
  if [[ -n "${DEFAULT_IPHONE_UDID}" ]]; then
    DESTINATION="platform=iOS Simulator,id=${DEFAULT_IPHONE_UDID}"
  else
    DESTINATION="generic/platform=iOS Simulator"
  fi
fi

export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"

bash "$IOS_DIR/scripts/generate-project.sh"

# Checked before the build so a channel regression fails fast and cheaply.
if ! RELEASE_SETTINGS="$(xcodebuild \
  -project "${IOS_DIR}/WhaleRein.xcodeproj" \
  -target WhaleRein \
  -configuration Release \
  -sdk iphonesimulator \
  -showBuildSettings 2>/dev/null)"; then
  echo "Could not read the Release build settings" >&2
  exit 1
fi
if grep -q 'ENABLE_DEV_TOOLS' <<<"${RELEASE_SETTINGS}"; then
  echo "ENABLE_DEV_TOOLS leaked into the Release build settings:" >&2
  grep -E 'SWIFT_ACTIVE_COMPILATION_CONDITIONS|ENABLE_DEV_TOOLS' <<<"${RELEASE_SETTINGS}" | head -5 >&2
  exit 1
fi
RELEASE_CHANNEL="$(sed -n 's/^[[:space:]]*WHALEREIN_BUILD_CHANNEL = //p' <<<"${RELEASE_SETTINGS}" | head -n 1)"
if [[ "${RELEASE_CHANNEL}" != "prod" ]]; then
  echo "Release build channel is '${RELEASE_CHANNEL}', expected 'prod'" >&2
  exit 1
fi

BUILD_LOG="${DERIVED}/release-scan-build.log"
mkdir -p "${DERIVED}"
SPM_ARGS=()
if [[ -n "${SPM_DIR:-}" ]]; then
  SPM_ARGS=(-clonedSourcePackagesDirPath "${SPM_DIR}")
fi
if ! xcodebuild \
  -project "${IOS_DIR}/WhaleRein.xcodeproj" \
  -scheme WhaleRein \
  -configuration Release \
  -destination "${DESTINATION}" \
  -derivedDataPath "${DERIVED}" \
  ${SPM_ARGS[@]+"${SPM_ARGS[@]}"} \
  ARCHS=arm64 \
  build >"${BUILD_LOG}" 2>&1; then
  tail -n 120 "${BUILD_LOG}" >&2
  exit 1
fi

APP="${DERIVED}/Build/Products/Release-iphonesimulator/WhaleRein.app"
BINARY="${APP}/WhaleRein"
if [[ ! -f "${BINARY}" ]]; then
  echo "Release binary not found at ${BINARY}" >&2
  exit 1
fi

# Markers that only exist when the Debug surface is compiled in.
PATTERN='gallery\.current|gallery\.scenario|conversation\.gallery|developer\.open|developer\.gallery|developer\.bootstrap|developer\.fixture\.switchEnvironment|developer\.resetFixture|developer\.tools\.switchEnvironment|settings\.developer|developer\.exitFixture|-ui-scenario|State gallery|ScenarioCatalog|DeveloperToolsView|FixtureSessionService|FixtureCatalog|FixtureCloudAuthenticator|WhaleReinFixtures'

status=0
if strings -a "${BINARY}" | grep -Eq "${PATTERN}"; then
  echo "Debug surface leaked into the Release binary:" >&2
  strings -a "${BINARY}" | grep -E "${PATTERN}" | head -10 >&2
  status=1
fi

# Bundled resources must not carry the catalog either.
if grep -RIlEq "${PATTERN}" "${APP}" --include='*.json' --include='*.plist' 2>/dev/null; then
  echo "Debug surface leaked into a bundled resource:" >&2
  grep -RIlE "${PATTERN}" "${APP}" --include='*.json' --include='*.plist' | head -10 >&2
  status=1
fi

if find "${APP}" \( -name 'Developer.strings' -o -name 'Developer.loctable' \) -print -quit | grep -q .; then
  echo "Debug localization table leaked into the Release bundle" >&2
  status=1
fi

if [[ "${status}" -eq 0 ]]; then
  echo "Release surface scan: OK (channel prod; no dev tools, gallery or scenario markers)"
fi
exit "${status}"
