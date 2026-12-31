#!/usr/bin/env bash
# Builds, signs, optionally notarizes, and packages WhaleRein Hub for macOS
# (Apple Silicon arm64 .dmg).
#
# Environment-agnostic build entrypoint: callers supply channel, signing
# identities, or notarization flags via CLI options/env so no personal signing
# identifiers, cloud buckets, or distribution URLs live in this repository.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
DESKTOP_DIR="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
ROOT="$(cd -- "${DESKTOP_DIR}/../.." && pwd)"

OUTPUT_DIR=""
CHANNEL="preview"
BUILD_NUMBER=""
TARGET_TRIPLE="aarch64-apple-darwin"
SIGNING_IDENTITY="auto"
NOTARIZE="auto"

usage() {
  cat <<'EOF'
Usage: export-macos.sh --output-dir <DIR> [options]

Options:
  --output-dir <DIR>           Directory for exported .dmg and metadata.json
  --channel <preview|prod>     Build channel (default: preview)
  --build-number <NUM>         Build identifier (default: UTC YYYYMMDDHHMM)
  --target <TRIPLE>            Rust target triple (default: aarch64-apple-darwin)
  --signing-identity <ID>      Code signing identity, 'auto' (Developer ID if
                               available, else ad-hoc '-'), or '-' (ad-hoc)
  --notarize <auto|on|off>     Run `asc notarization submit --wait` + staple
                               (default: auto when Developer ID cert is used)
  -h, --help                   Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --output-dir)
      OUTPUT_DIR="$2"
      shift 2
      ;;
    --channel)
      CHANNEL="$2"
      shift 2
      ;;
    --build-number)
      BUILD_NUMBER="$2"
      shift 2
      ;;
    --target)
      TARGET_TRIPLE="$2"
      shift 2
      ;;
    --signing-identity)
      SIGNING_IDENTITY="$2"
      shift 2
      ;;
    --notarize)
      NOTARIZE="$2"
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

if [[ -z "${OUTPUT_DIR}" ]]; then
  echo "error: --output-dir is required" >&2
  exit 2
fi
if [[ -z "${BUILD_NUMBER}" ]]; then
  BUILD_NUMBER="$(date -u +%Y%m%d%H%M)"
fi

case "${CHANNEL}" in
  preview)
    PRODUCT_NAME="WhaleRein Hub Preview"
    BUNDLE_ID="com.whalerein.hub.preview"
    DMG_PREFIX="WhaleRein-Hub-Preview"
    DISPLAY_NAME="WhaleRein Hub Preview (macOS)"
    ICON_SRC="${DESKTOP_DIR}/icons/preview/128x128@2x.png"
    TAURI_EXTRA_ARGS=(--features preview --config tauri.preview.conf.json)
    ;;
  prod)
    PRODUCT_NAME="WhaleRein Hub"
    BUNDLE_ID="com.whalerein.hub"
    DMG_PREFIX="WhaleRein-Hub"
    DISPLAY_NAME="WhaleRein Hub (macOS)"
    ICON_SRC="${DESKTOP_DIR}/icons/128x128@2x.png"
    TAURI_EXTRA_ARGS=()
    ;;
  *)
    echo "error: unsupported --channel '${CHANNEL}' (expected preview or prod)" >&2
    exit 2
    ;;
esac

mkdir -p "${OUTPUT_DIR}"
OUTPUT_DIR="$(cd -- "${OUTPUT_DIR}" && pwd)"

# Resolve signing identity.
SIGNED_DEVELOPER_ID=0
if [[ "${SIGNING_IDENTITY}" == "auto" ]]; then
  DETECTED="$(security find-identity -v -p codesigning 2>/dev/null | sed -n 's/.*"\(Developer ID Application: [^"]*\)".*/\1/p' | head -n 1 || true)"
  if [[ -n "${DETECTED}" ]]; then
    SIGNING_IDENTITY="${DETECTED}"
    SIGNED_DEVELOPER_ID=1
  else
    SIGNING_IDENTITY="-"
  fi
elif [[ "${SIGNING_IDENTITY}" == Developer\ ID\ Application:* ]]; then
  SIGNED_DEVELOPER_ID=1
fi

SHOULD_NOTARIZE=0
case "${NOTARIZE}" in
  on|true|1)
    if [[ "${SIGNED_DEVELOPER_ID}" != "1" ]]; then
      echo "error: --notarize on requires a 'Developer ID Application' signing identity" >&2
      exit 2
    fi
    SHOULD_NOTARIZE=1
    ;;
  off|false|0)
    SHOULD_NOTARIZE=0
    ;;
  auto)
    SHOULD_NOTARIZE="${SIGNED_DEVELOPER_ID}"
    ;;
  *)
    echo "error: invalid --notarize '${NOTARIZE}' (expected auto, on, or off)" >&2
    exit 2
    ;;
esac

echo "==> Ensuring workspace dependencies & building Hub frontend and App Server plugin"
if [[ ! -f "${ROOT}/node_modules/.modules.yaml" || ! -d "${ROOT}/host/plugins/opencode-app-server/node_modules/esbuild" ]]; then
  (cd "${ROOT}" && pnpm install --frozen-lockfile)
fi
(cd "${ROOT}" && pnpm --dir host/desktop/ui build)
(cd "${ROOT}" && pnpm --filter @whalerein/opencode-app-server build)

echo "==> Building ${PRODUCT_NAME}.app (channel=${CHANNEL}, target=${TARGET_TRIPLE})"
(
  cd "${DESKTOP_DIR}"
  # Disable Tauri's internal DMG AppleScript bundler (fails headless in launchd);
  # we create a deterministic UDZO DMG via hdiutil below.
  APPLE_SIGNING_IDENTITY="-" pnpm dlx @tauri-apps/cli@2 build \
    --bundles app \
    --target "${TARGET_TRIPLE}" \
    "${TAURI_EXTRA_ARGS[@]}"
)

CARGO_TARGET_ROOT="${CARGO_TARGET_DIR:-${ROOT}/target}"
APP_BUNDLE="${CARGO_TARGET_ROOT}/${TARGET_TRIPLE}/release/bundle/macos/${PRODUCT_NAME}.app"
if [[ ! -d "${APP_BUNDLE}" ]]; then
  echo "error: built app bundle not found at ${APP_BUNDLE}" >&2
  exit 1
fi

WORK_TMP="$(mktemp -d "${OUTPUT_DIR}/.hub-macos-work.XXXXXXXX")"
cleanup() {
  rm -rf -- "${WORK_TMP}"
}
trap cleanup EXIT

STAGED_APP="${WORK_TMP}/dmg-root/${PRODUCT_NAME}.app"
mkdir -p "${WORK_TMP}/dmg-root"
cp -R "${APP_BUNDLE}" "${STAGED_APP}"
ln -s /Applications "${WORK_TMP}/dmg-root/Applications"

echo "==> Signing ${PRODUCT_NAME}.app (identity: ${SIGNING_IDENTITY})"
if [[ "${SIGNED_DEVELOPER_ID}" == "1" ]]; then
  codesign --force --deep --options runtime --timestamp --sign "${SIGNING_IDENTITY}" "${STAGED_APP}"
  codesign --verify --deep --strict --verbose=2 "${STAGED_APP}"
else
  codesign --force --deep --sign - "${STAGED_APP}"
fi

VERSION="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "${DESKTOP_DIR}/tauri.conf.json")"
ARCH_LABEL="arm64"
if [[ "${TARGET_TRIPLE}" == x86_64-* ]]; then
  ARCH_LABEL="x64"
elif [[ "${TARGET_TRIPLE}" == universal-* ]]; then
  ARCH_LABEL="universal"
fi

DMG_NAME="${DMG_PREFIX}-${VERSION}-${BUILD_NUMBER}-${ARCH_LABEL}.dmg"
FINAL_DMG="${OUTPUT_DIR}/${DMG_NAME}"
rm -f "${FINAL_DMG}"

echo "==> Creating DMG: ${DMG_NAME}"
hdiutil create \
  -volname "${PRODUCT_NAME}" \
  -srcfolder "${WORK_TMP}/dmg-root" \
  -ov \
  -format UDZO \
  "${FINAL_DMG}"

NOTARIZED=0
if [[ "${SIGNED_DEVELOPER_ID}" == "1" ]]; then
  codesign --force --timestamp --sign "${SIGNING_IDENTITY}" "${FINAL_DMG}"
fi
if [[ "${SHOULD_NOTARIZE}" == "1" ]]; then
  echo "==> Submitting ${DMG_NAME} for Apple notarization"
  asc notarization submit --file "${FINAL_DMG}" --wait
  echo "==> Stapling notarization ticket"
  xcrun stapler staple "${FINAL_DMG}"
  xcrun stapler validate "${FINAL_DMG}"
  NOTARIZED=1
fi

ICON_OUT=""
if [[ -f "${ICON_SRC}" ]]; then
  ICON_OUT="${OUTPUT_DIR}/hub-icon.png"
  cp -f "${ICON_SRC}" "${ICON_OUT}"
fi

GIT_COMMIT="$(git -C "${ROOT}" rev-parse --short=12 HEAD 2>/dev/null || echo unknown)"
GIT_BRANCH="$(git -C "${ROOT}" rev-parse --abbrev-ref HEAD 2>/dev/null || echo unknown)"
BUILT_AT_UTC="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
METADATA_JSON="${OUTPUT_DIR}/metadata.json"

python3 - "${METADATA_JSON}" "${FINAL_DMG}" "${CHANNEL}" "${BUNDLE_ID}" "${DISPLAY_NAME}" "${VERSION}" "${BUILD_NUMBER}" "${ARCH_LABEL}" "${GIT_COMMIT}" "${GIT_BRANCH}" "${BUILT_AT_UTC}" "${SIGNED_DEVELOPER_ID}" "${NOTARIZED}" "${ICON_OUT}" <<'PY'
import hashlib
import json
import sys
from pathlib import Path

meta_path = Path(sys.argv[1])
dmg_path = Path(sys.argv[2])
channel = sys.argv[3]
bundle_id = sys.argv[4]
display_name = sys.argv[5]
version = sys.argv[6]
build_number = sys.argv[7]
arch = sys.argv[8]
git_commit = sys.argv[9]
git_branch = sys.argv[10]
built_at_utc = sys.argv[11]
signed = sys.argv[12] == "1"
notarized = sys.argv[13] == "1"
icon_out = sys.argv[14]

h = hashlib.sha256()
with dmg_path.open("rb") as fh:
    for chunk in iter(lambda: fh.read(1024 * 1024), b""):
        h.update(chunk)

metadata = {
    "target": "hub-macos",
    "channel": channel,
    "bundle_id": bundle_id,
    "display_name": display_name,
    "arch": arch,
    "marketing_version": version,
    "build_number": build_number,
    "git_commit": git_commit,
    "git_branch": git_branch,
    "built_at_utc": built_at_utc,
    "artifact_path": str(dmg_path),
    "artifact_filename": dmg_path.name,
    "artifact_size_bytes": dmg_path.stat().st_size,
    "artifact_sha256": h.hexdigest(),
    "signed": signed,
    "notarized": notarized,
    "icon_path": icon_out or None,
}
meta_path.write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")
print(json.dumps(metadata, indent=2))
PY

echo "==> Exported ${FINAL_DMG}"
