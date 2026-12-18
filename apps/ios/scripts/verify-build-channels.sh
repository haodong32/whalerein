#!/usr/bin/env bash
# Verifies the iOS build-channel contract without building a product.
#
#   Debug   -> channel dev,     dev tools on,  -Onone, com.whalerein.ios,         AppIconDev
#   Preview -> channel preview, dev tools on,  -O,     com.whalerein.ios.preview, AppIconPreview
#   Release -> channel prod,    dev tools off, -O,     com.whalerein.ios,         AppIcon
#
# Only `xcodebuild -showBuildSettings` runs; no target is compiled. Exits
# non-zero when a configuration or scheme drifts from the contract.
set -euo pipefail

IOS_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
PROJECT="${IOS_DIR}/WhaleRein.xcodeproj"

export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
if [[ ! -d "${DEVELOPER_DIR}" ]]; then
  echo "Xcode developer directory not found: ${DEVELOPER_DIR}" >&2
  exit 1
fi

bash "${IOS_DIR}/scripts/generate-project.sh"

failures=()
preview_bundle=""
release_bundle=""
debug_bundle=""

# The build settings block for the app target only. The channel schemes build
# no other target, but the filter keeps this correct if that ever changes.
block=""
value() {
  sed -n "s/^[[:space:]]*$1 = //p" <<<"${block}" | head -n 1 | sed -e 's/^"//' -e 's/"$//'
}

check_equal() { # label expected actual
  if [[ "$2" != "$3" ]]; then
    failures+=("$1: expected '$2', got '$3'")
  fi
}

verify() {
  # configuration scheme channel dev_tools optimization bundle_id app_icon
  local configuration="$1" scheme="$2" expected_channel="$3" expected_dev_tools="$4"
  local expected_optimization="$5" expected_bundle="$6"
  local expected_app_icon="$7"
  local before="${#failures[@]}"
  local output channel conditions optimization bundle app_icon

  if ! output="$(xcodebuild \
    -project "${PROJECT}" \
    -scheme "${scheme}" \
    -configuration "${configuration}" \
    -destination 'generic/platform=iOS Simulator' \
    -showBuildSettings 2>&1)"; then
    printf 'FAIL  %-8s xcodebuild -showBuildSettings failed\n%s\n' "${configuration}" "${output}" >&2
    failures+=("${configuration}: xcodebuild -showBuildSettings failed")
    return
  fi

  block="$(awk '/^Build settings for action/ { in_target = ($0 ~ /target WhaleRein:/) } in_target' <<<"${output}")"
  channel="$(value WHALEREIN_BUILD_CHANNEL)"
  conditions="$(value SWIFT_ACTIVE_COMPILATION_CONDITIONS)"
  optimization="$(value SWIFT_OPTIMIZATION_LEVEL)"
  bundle="$(value PRODUCT_BUNDLE_IDENTIFIER)"
  app_icon="$(value ASSETCATALOG_COMPILER_APPICON_NAME)"

  check_equal "${configuration} WHALEREIN_BUILD_CHANNEL" "${expected_channel}" "${channel}"
  check_equal "${configuration} SWIFT_OPTIMIZATION_LEVEL" "${expected_optimization}" "${optimization}"
  check_equal "${configuration} PRODUCT_BUNDLE_IDENTIFIER" "${expected_bundle}" "${bundle}"
  check_equal "${configuration} PRODUCT_NAME" "WhaleRein" "$(value PRODUCT_NAME)"
  check_equal "${configuration} ASSETCATALOG_COMPILER_APPICON_NAME" "${expected_app_icon}" "${app_icon}"
  case "${expected_dev_tools}" in
    on)
      if [[ " ${conditions} " != *" ENABLE_DEV_TOOLS "* ]]; then
        failures+=("${configuration}: SWIFT_ACTIVE_COMPILATION_CONDITIONS '${conditions}' misses ENABLE_DEV_TOOLS")
      fi
      ;;
    off)
      if [[ " ${conditions} " == *" ENABLE_DEV_TOOLS "* ]]; then
        failures+=("${configuration}: SWIFT_ACTIVE_COMPILATION_CONDITIONS '${conditions}' must not contain ENABLE_DEV_TOOLS")
      fi
      ;;
  esac

  case "${configuration}" in
    Debug) debug_bundle="${bundle}" ;;
    Preview) preview_bundle="${bundle}" ;;
    Release) release_bundle="${bundle}" ;;
  esac

  local dev_tools_label=off
  if [[ " ${conditions} " == *" ENABLE_DEV_TOOLS "* ]]; then
    dev_tools_label=on
  fi
  if [[ "${#failures[@]}" -eq "${before}" ]]; then
    printf 'PASS  %-8s channel=%-7s dev-tools=%-3s opt=%-6s bundle=%-26s icon=%s\n' \
      "${configuration}" "${channel}" "${dev_tools_label}" "${optimization}" "${bundle}" "${app_icon}"
  else
    printf 'FAIL  %-8s channel=%-7s dev-tools=%-3s opt=%-6s bundle=%-26s icon=%s\n' \
      "${configuration}" "${channel}" "${dev_tools_label}" "${optimization}" "${bundle}" "${app_icon}"
  fi
}

verify Debug WhaleRein-Dev dev on -Onone com.whalerein.ios AppIconDev
verify Preview WhaleRein-Preview preview on -O com.whalerein.ios.preview AppIconPreview
verify Release WhaleRein-Prod prod off -O com.whalerein.ios AppIcon

# Coexistence: dev and prod share an id (so they replace each other), preview
# carries its own id and can sit next to either of them on one device.
check_equal "coexistence" "${release_bundle}" "${debug_bundle}"
if [[ -n "${preview_bundle}" && "${preview_bundle}" == "${release_bundle}" ]]; then
  failures+=("Preview bundle id '${preview_bundle}' must differ from the Release bundle id")
fi

if [[ "${#failures[@]}" -gt 0 ]]; then
  printf '\nBuild channels: FAIL\n' >&2
  for failure in "${failures[@]}"; do
    printf '  - %s\n' "${failure}" >&2
  done
  exit 1
fi

printf '\nBuild channels: PASS\n'
