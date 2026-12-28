#!/usr/bin/env bash
# Archives and exports an Ad Hoc (release-testing) iOS .ipa for WhaleRein.
#
# Environment-agnostic build entrypoint: callers supply the Apple Team ID and
# provisioning profile mappings via flags or environment variables so no
# personal signing identifiers, cloud buckets, or distribution URLs live in
# this repository.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
IOS_DIR="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
ROOT="$(cd -- "${IOS_DIR}/../.." && pwd)"

export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
if [[ ! -d "${DEVELOPER_DIR}" ]]; then
  echo "error: Xcode developer directory not found: ${DEVELOPER_DIR}" >&2
  exit 1
fi

CHANNEL="preview"
TEAM_ID="${DEVELOPMENT_TEAM:-}"
OUTPUT_DIR=""
BUILD_NUMBER=""
SIGNING_STYLE=""
SIGNING_CERTIFICATE="Apple Distribution"
DERIVED_DATA="${ROOT}/.data/ios-adhoc-derived"
ARCHIVE_PATH=""
KEEP_ARCHIVE=0
PROFILES=()

usage() {
  cat <<'EOF'
Usage: export-adhoc.sh --team-id <TEAM_ID> --output-dir <DIR> [options]

Options:
  --channel <preview|prod>        Build channel (default: preview)
  --team-id <TEAM_ID>             Apple Developer Team ID (or env DEVELOPMENT_TEAM)
  --output-dir <DIR>              Directory for exported .ipa and metadata.json
  --build-number <NUM>            Override CURRENT_PROJECT_VERSION (default: UTC YYYYMMDDHHMM)
  --signing-style <manual|auto>   Signing style (default: manual when --profile is set, else automatic)
  --signing-certificate <NAME>    Signing certificate name (default: Apple Distribution)
  --profile <TARGET:BUNDLE=NAME>  Repeatable manual profile mapping, e.g.:
                                  WhaleRein:com.whalerein.ios.preview=WhaleRein Preview AdHoc
  --derived-data <DIR>            DerivedData path (default: <repo>/.data/ios-adhoc-derived)
  --archive-path <PATH>           Custom .xcarchive output path (implies --keep-archive)
  --keep-archive                  Keep the intermediate .xcarchive after exporting .ipa
  -h, --help                      Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --channel)
      CHANNEL="$2"
      shift 2
      ;;
    --team-id)
      TEAM_ID="$2"
      shift 2
      ;;
    --output-dir)
      OUTPUT_DIR="$2"
      shift 2
      ;;
    --build-number)
      BUILD_NUMBER="$2"
      shift 2
      ;;
    --signing-style)
      SIGNING_STYLE="$2"
      shift 2
      ;;
    --signing-certificate)
      SIGNING_CERTIFICATE="$2"
      shift 2
      ;;
    --profile)
      PROFILES+=("$2")
      shift 2
      ;;
    --derived-data)
      DERIVED_DATA="$2"
      shift 2
      ;;
    --archive-path)
      ARCHIVE_PATH="$2"
      KEEP_ARCHIVE=1
      shift 2
      ;;
    --keep-archive)
      KEEP_ARCHIVE=1
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

case "${CHANNEL}" in
  preview)
    SCHEME="WhaleRein-Preview"
    CONFIGURATION="Preview"
    BUNDLE_ID="com.whalerein.ios.preview"
    DISPLAY_NAME="WhaleRein Preview"
    ICON_ASSET_DIR="${IOS_DIR}/WhaleRein/Resources/Assets.xcassets/AppIconPreview.appiconset"
    ;;
  prod)
    SCHEME="WhaleRein-Prod"
    CONFIGURATION="Release"
    BUNDLE_ID="com.whalerein.ios"
    DISPLAY_NAME="WhaleRein"
    ICON_ASSET_DIR="${IOS_DIR}/WhaleRein/Resources/Assets.xcassets/AppIcon.appiconset"
    ;;
  *)
    echo "error: unsupported --channel '${CHANNEL}' (expected preview or prod)" >&2
    exit 2
    ;;
esac

if [[ -z "${TEAM_ID}" ]]; then
  echo "error: --team-id (or DEVELOPMENT_TEAM) is required" >&2
  exit 2
fi
if [[ -z "${OUTPUT_DIR}" ]]; then
  echo "error: --output-dir is required" >&2
  exit 2
fi
if [[ -z "${SIGNING_STYLE}" ]]; then
  if [[ ${#PROFILES[@]} -gt 0 ]]; then
    SIGNING_STYLE="manual"
  else
    SIGNING_STYLE="automatic"
  fi
fi
if [[ "${SIGNING_STYLE}" == "auto" ]]; then
  SIGNING_STYLE="automatic"
fi
if [[ "${SIGNING_STYLE}" != "manual" && "${SIGNING_STYLE}" != "automatic" ]]; then
  echo "error: --signing-style must be manual or automatic (got '${SIGNING_STYLE}')" >&2
  exit 2
fi
if [[ "${SIGNING_STYLE}" == "manual" && ${#PROFILES[@]} -eq 0 ]]; then
  echo "error: manual signing requires at least one --profile TARGET:BUNDLE=SPECIFIER entry" >&2
  exit 2
fi

if [[ -z "${BUILD_NUMBER}" ]]; then
  BUILD_NUMBER="$(date -u +%Y%m%d%H%M)"
fi

mkdir -p "${OUTPUT_DIR}"
OUTPUT_DIR="$(cd -- "${OUTPUT_DIR}" && pwd)"

WORK_TMP="$(mktemp -d "${OUTPUT_DIR}/.adhoc-work.XXXXXXXX")"
cleanup() {
  rm -rf -- "${WORK_TMP}"
}
trap cleanup EXIT

if [[ -z "${ARCHIVE_PATH}" ]]; then
  ARCHIVE_PATH="${WORK_TMP}/WhaleRein-${CHANNEL}.xcarchive"
fi

echo "==> Generating Xcode project (${CHANNEL} / ${CONFIGURATION})"
bash "${IOS_DIR}/scripts/generate-project.sh"

echo "==> Preparing Rust device XCFramework bindings"
EFFECTIVE_PLATFORM_NAME="-iphoneos" python3 "${IOS_DIR}/scripts/prepare-bindings.py"

SIGNING_XCCONFIG="${WORK_TMP}/adhoc-signing.xcconfig"
EXPORT_OPTIONS_PLIST="${WORK_TMP}/ExportOptions.plist"
EXPORT_DIR="${WORK_TMP}/export"
mkdir -p "${EXPORT_DIR}"

python3 - "${SIGNING_XCCONFIG}" "${EXPORT_OPTIONS_PLIST}" "${TEAM_ID}" "${SIGNING_STYLE}" "${SIGNING_CERTIFICATE}" "${BUILD_NUMBER}" "${PROFILES[@]+"${PROFILES[@]}"}" <<'PY'
import plistlib
import sys
from pathlib import Path

xcconfig_path = Path(sys.argv[1])
export_plist_path = Path(sys.argv[2])
team_id = sys.argv[3]
signing_style = sys.argv[4]
signing_cert = sys.argv[5]
build_number = sys.argv[6]
profile_specs = sys.argv[7:]

xc_lines = [
    f"DEVELOPMENT_TEAM = {team_id}",
    f"CURRENT_PROJECT_VERSION = {build_number}",
]

provisioning_profiles = {}
if signing_style == "manual":
    for spec in profile_specs:
        if ":" not in spec or "=" not in spec:
            raise SystemExit(f"Invalid --profile format (expected TARGET:BUNDLE=NAME): {spec}")
        target_name, rest = spec.split(":", 1)
        bundle_id, profile_name = rest.split("=", 1)
        target_name = target_name.strip()
        bundle_id = bundle_id.strip()
        profile_name = profile_name.strip()
        if not (target_name and bundle_id and profile_name):
            raise SystemExit(f"Invalid --profile entry: {spec}")
        provisioning_profiles[bundle_id] = profile_name
        xc_lines.append(f"WHALEREIN_SIGN_STYLE_{target_name} = Manual")
        xc_lines.append(f"WHALEREIN_SIGN_IDENTITY_{target_name} = {signing_cert}")
        xc_lines.append(f"WHALEREIN_PROFILE_{target_name} = {profile_name}")
    # Scope manual signing settings strictly to targets listed in --profile so
    # SwiftPM resource bundles and static libraries are unaffected.
    xc_lines.extend([
        "CODE_SIGN_STYLE = $(WHALEREIN_SIGN_STYLE_$(TARGET_NAME))",
        "CODE_SIGN_IDENTITY = $(WHALEREIN_SIGN_IDENTITY_$(TARGET_NAME))",
        "PROVISIONING_PROFILE_SPECIFIER = $(WHALEREIN_PROFILE_$(TARGET_NAME))",
    ])

xcconfig_path.write_text("\n".join(xc_lines) + "\n", encoding="utf-8")

export_options = {
    "method": "release-testing",
    "teamID": team_id,
    "signingStyle": signing_style,
    "compileBitcode": False,
    "stripSwiftSymbols": True,
    "thinning": "<none>",
}
if signing_style == "manual":
    export_options["signingCertificate"] = signing_cert
    export_options["provisioningProfiles"] = provisioning_profiles

with export_plist_path.open("wb") as handle:
    plistlib.dump(export_options, handle)
PY

ARCHIVE_ARGS=(
  -project "${IOS_DIR}/WhaleRein.xcodeproj"
  -scheme "${SCHEME}"
  -configuration "${CONFIGURATION}"
  -destination "generic/platform=iOS"
  -derivedDataPath "${DERIVED_DATA}"
  -archivePath "${ARCHIVE_PATH}"
  -xcconfig "${SIGNING_XCCONFIG}"
)
if [[ "${SIGNING_STYLE}" == "automatic" ]]; then
  ARCHIVE_ARGS+=(-allowProvisioningUpdates)
fi

echo "==> Archiving ${SCHEME} (${CONFIGURATION}, build ${BUILD_NUMBER})"
xcodebuild archive "${ARCHIVE_ARGS[@]}"

EXPORT_ARGS=(
  -exportArchive
  -archivePath "${ARCHIVE_PATH}"
  -exportPath "${EXPORT_DIR}"
  -exportOptionsPlist "${EXPORT_OPTIONS_PLIST}"
)
if [[ "${SIGNING_STYLE}" == "automatic" ]]; then
  EXPORT_ARGS+=(-allowProvisioningUpdates)
fi

echo "==> Exporting Ad Hoc .ipa"
xcodebuild "${EXPORT_ARGS[@]}"

EXPORTED_IPA="$(find "${EXPORT_DIR}" -maxdepth 1 -name '*.ipa' -print -quit)"
if [[ -z "${EXPORTED_IPA}" || ! -f "${EXPORTED_IPA}" ]]; then
  echo "error: xcodebuild -exportArchive did not produce an .ipa in ${EXPORT_DIR}" >&2
  exit 1
fi

FINAL_IPA="${OUTPUT_DIR}/WhaleRein-${CHANNEL}.ipa"
mv -f "${EXPORTED_IPA}" "${FINAL_IPA}"

# Copy an app icon PNG if available for OTA manifests and download pages.
ICON_OUT=""
if [[ -d "${ICON_ASSET_DIR}" ]]; then
  ICON_SRC="$(find "${ICON_ASSET_DIR}" -maxdepth 1 -name '*.png' -print | sort | head -n 1 || true)"
  if [[ -n "${ICON_SRC}" && -f "${ICON_SRC}" ]]; then
    ICON_OUT="${OUTPUT_DIR}/app-icon.png"
    cp -f "${ICON_SRC}" "${ICON_OUT}"
  fi
fi

# Extract authoritative version/bundle metadata from the exported archive Info.plist.
APP_INFO_PLIST="${ARCHIVE_PATH}/Products/Applications/WhaleRein.app/Info.plist"
GIT_COMMIT="$(git -C "${ROOT}" rev-parse --short=12 HEAD 2>/dev/null || echo unknown)"
GIT_BRANCH="$(git -C "${ROOT}" rev-parse --abbrev-ref HEAD 2>/dev/null || echo unknown)"
BUILT_AT_UTC="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
METADATA_JSON="${OUTPUT_DIR}/metadata.json"

python3 - "${METADATA_JSON}" "${FINAL_IPA}" "${APP_INFO_PLIST}" "${CHANNEL}" "${SCHEME}" "${CONFIGURATION}" "${BUNDLE_ID}" "${DISPLAY_NAME}" "${BUILD_NUMBER}" "${GIT_COMMIT}" "${GIT_BRANCH}" "${BUILT_AT_UTC}" "${ICON_OUT}" <<'PY'
import hashlib
import json
import plistlib
import sys
from pathlib import Path

meta_path = Path(sys.argv[1])
ipa_path = Path(sys.argv[2])
info_plist_path = Path(sys.argv[3])
channel = sys.argv[4]
scheme = sys.argv[5]
configuration = sys.argv[6]
bundle_id = sys.argv[7]
display_name = sys.argv[8]
build_number = sys.argv[9]
git_commit = sys.argv[10]
git_branch = sys.argv[11]
built_at_utc = sys.argv[12]
icon_out = sys.argv[13]

marketing_version = "0.1.0"
if info_plist_path.is_file():
    with info_plist_path.open("rb") as handle:
        info = plistlib.load(handle)
    marketing_version = str(info.get("CFBundleShortVersionString") or marketing_version)
    build_number = str(info.get("CFBundleVersion") or build_number)
    bundle_id = str(info.get("CFBundleIdentifier") or bundle_id)
    display_name = str(info.get("CFBundleDisplayName") or info.get("CFBundleName") or display_name)

h = hashlib.sha256()
with ipa_path.open("rb") as handle:
    for chunk in iter(lambda: handle.read(1024 * 1024), b""):
        h.update(chunk)

metadata = {
    "channel": channel,
    "scheme": scheme,
    "configuration": configuration,
    "bundle_id": bundle_id,
    "display_name": display_name,
    "marketing_version": marketing_version,
    "build_number": build_number,
    "git_commit": git_commit,
    "git_branch": git_branch,
    "built_at_utc": built_at_utc,
    "ipa_path": str(ipa_path),
    "ipa_size_bytes": ipa_path.stat().st_size,
    "ipa_sha256": h.hexdigest(),
    "icon_path": icon_out or None,
}
meta_path.write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")
print(json.dumps(metadata, indent=2))
PY

if [[ "${KEEP_ARCHIVE}" == "1" && "${ARCHIVE_PATH}" == "${WORK_TMP}"/* ]]; then
  FINAL_ARCHIVE="${OUTPUT_DIR}/WhaleRein-${CHANNEL}.xcarchive"
  rm -rf -- "${FINAL_ARCHIVE}"
  mv -f "${ARCHIVE_PATH}" "${FINAL_ARCHIVE}"
fi

echo "==> Exported ${FINAL_IPA}"
