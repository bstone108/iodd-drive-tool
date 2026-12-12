#!/usr/bin/env bash
# Package a thin macOS binary into an .app, a zip, and a dmg.
#
#   ./scripts/package-macos.sh --unsigned
#   ./scripts/package-macos.sh --sign
#
# --unsigned never calls codesign, notarytool, or stapler. Pull-request CI
# uses that mode. --sign is for the release workflow only.
#
# The binary must already be built (target/release/iodd-drive-tool) for this
# job's architecture. Universal binaries are refused.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MODE="${1:-}"
if [[ "${MODE}" != "--unsigned" && "${MODE}" != "--sign" ]]; then
  echo "Usage: $0 --unsigned|--sign" >&2
  exit 1
fi
if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "macOS packaging must run on macOS." >&2
  exit 1
fi

ARCH="$(uname -m)"
if [[ "${ARCH}" != "arm64" && "${ARCH}" != "x86_64" ]]; then
  echo "Unsupported architecture ${ARCH}." >&2
  exit 1
fi
ARCH_LABEL="${ARCH}"
if [[ "${ARCH}" == "x86_64" ]]; then
  ARCH_LABEL="x64"
else
  ARCH_LABEL="arm64"
fi

BINARY="${ROOT_DIR}/target/release/iodd-drive-tool"
if [[ ! -f "${BINARY}" ]]; then
  echo "Missing ${BINARY}. Build the release binary before packaging." >&2
  exit 1
fi
LIPO_INFO="$(lipo -info "${BINARY}")"
if [[ "${LIPO_INFO}" == *"Architectures in the fat file"* ]]; then
  echo "Refusing a universal binary: ${LIPO_INFO}" >&2
  exit 1
fi
if [[ "${LIPO_INFO}" != *"${ARCH}"* ]]; then
  echo "Expected a ${ARCH} binary, lipo reports: ${LIPO_INFO}" >&2
  exit 1
fi

if [[ -n "${IODD_RELEASE_VERSION:-}" ]]; then
  VERSION="${IODD_RELEASE_VERSION}"
  LABEL="${IODD_RELEASE_VERSION}"
else
  VERSION="0.0.0-dev"
  LABEL="ci"
fi

IDENTITY="${MACOS_CODESIGN_IDENTITY:-Developer ID Application: BRANDON BROWNING STONE (K6N4J68LTY)}"
NOTARY_TIMEOUT="${MACOS_NOTARY_TIMEOUT:-45m}"
APP_NAME="iODD Drive Tool"
DIST_DIR="${ROOT_DIR}/dist"
WORK_DIR="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/iodd-macos-${ARCH}"
APP_DIR="${WORK_DIR}/${APP_NAME}.app"
rm -rf "${WORK_DIR}"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources" "${DIST_DIR}"

sed "s/@VERSION@/${VERSION}/g" "${ROOT_DIR}/packaging/macos/Info.plist" > "${APP_DIR}/Contents/Info.plist"
cp "${BINARY}" "${APP_DIR}/Contents/MacOS/iodd-drive-tool"
chmod 755 "${APP_DIR}/Contents/MacOS/iodd-drive-tool"

sign_item() {
  local item="$1"
  echo "Signing ${item}"
  codesign --force --options runtime --timestamp --sign "${IDENTITY}" "${item}"
}

sign_app() {
  local app="$1"
  xattr -cr "${app}" 2>/dev/null || true
  while IFS= read -r macho; do
    [[ -n "${macho}" ]] || continue
    sign_item "${macho}"
  done < <(find "${app}" -type f -print0 | xargs -0 file | awk -F: '/Mach-O/ { print $1 }')
  sign_item "${app}"
  codesign --verify --deep --strict --verbose=2 "${app}"
  local info
  info="$(codesign --display --verbose=2 "${app}" 2>&1)"
  echo "${info}"
  if grep -q "Signature=adhoc" <<<"${info}"; then
    echo "Developer ID signing produced an ad-hoc signature." >&2
    exit 1
  fi
  if ! grep -Eq "flags=.*runtime" <<<"${info}"; then
    echo "Hardened runtime is missing from the app signature." >&2
    exit 1
  fi
}

make_icns() {
  local source="$1"
  local dest="$2"
  if [[ ! -f "${source}" ]]; then
    echo "Missing ${source}." >&2
    exit 1
  fi
  local iconset="${WORK_DIR}/AppIcon.iconset"
  rm -rf "${iconset}"
  mkdir -p "${iconset}"
  sips -z 16 16 "${source}" --out "${iconset}/icon_16x16.png" >/dev/null
  sips -z 32 32 "${source}" --out "${iconset}/icon_16x16@2x.png" >/dev/null
  sips -z 32 32 "${source}" --out "${iconset}/icon_32x32.png" >/dev/null
  sips -z 64 64 "${source}" --out "${iconset}/icon_32x32@2x.png" >/dev/null
  sips -z 128 128 "${source}" --out "${iconset}/icon_128x128.png" >/dev/null
  sips -z 256 256 "${source}" --out "${iconset}/icon_128x128@2x.png" >/dev/null
  sips -z 256 256 "${source}" --out "${iconset}/icon_256x256.png" >/dev/null
  sips -z 512 512 "${source}" --out "${iconset}/icon_256x256@2x.png" >/dev/null
  sips -z 512 512 "${source}" --out "${iconset}/icon_512x512.png" >/dev/null
  sips -z 1024 1024 "${source}" --out "${iconset}/icon_512x512@2x.png" >/dev/null
  iconutil -c icns "${iconset}" -o "${dest}"
  rm -rf "${iconset}"
}

zip_app() {
  local app="$1"
  local archive="$2"
  rm -f "${archive}"
  ditto -c -k --keepParent "${app}" "${archive}"
}

submit_notarization() {
  local artifact="$1"
  local label="$2"
  local output
  output="$(mktemp "${WORK_DIR}/notary.XXXXXX")"
  echo "Submitting ${label} for notarization: ${artifact}"
  if ! xcrun notarytool submit "${artifact}" \
      --apple-id "${APPLE_ID}" \
      --password "${APPLE_APP_SPECIFIC_PASSWORD}" \
      --team-id "${APPLE_TEAM_ID}" \
      --wait \
      --timeout "${NOTARY_TIMEOUT}" \
      --output-format json > "${output}"; then
    echo "notarytool submit failed for ${label}" >&2
    cat "${output}" >&2 || true
    exit 1
  fi
  python3 - "${output}" <<'PY'
import json
import sys
payload = json.load(open(sys.argv[1], encoding="utf-8"))
if isinstance(payload, list):
    payload = payload[-1]
status = payload.get("status") or ""
if status != "Accepted":
    raise SystemExit(f"Notarization status: {status or 'unknown'}")
print(f"Notarization accepted ({payload.get('id', '')})")
PY
}

make_dmg() {
  local app="$1"
  local dmg="$2"
  local stage="${WORK_DIR}/dmg-stage"
  rm -rf "${stage}" "${dmg}"
  mkdir -p "${stage}"
  ditto "${app}" "${stage}/${APP_NAME}.app"
  ln -s /Applications "${stage}/Applications"
  hdiutil create \
    -volname "iODD Drive Tool" \
    -srcfolder "${stage}" \
    -ov \
    -format UDZO \
    -fs HFS+ \
    "${dmg}"
  rm -rf "${stage}"
}

make_icns "${ROOT_DIR}/assets/icon.png" "${APP_DIR}/Contents/Resources/AppIcon.icns"

ZIP_PATH="${DIST_DIR}/iodd-drive-tool-${LABEL}-macos-${ARCH_LABEL}.zip"
DMG_PATH="${DIST_DIR}/iodd-drive-tool-${LABEL}-macos-${ARCH_LABEL}.dmg"

if [[ "${MODE}" == "--unsigned" ]]; then
  zip_app "${APP_DIR}" "${ZIP_PATH}"
  make_dmg "${APP_DIR}" "${DMG_PATH}"
  echo "Unsigned ${ZIP_PATH}"
  echo "Unsigned ${DMG_PATH}"
  exit 0
fi

: "${APPLE_ID:?APPLE_ID is required for notarization}"
: "${APPLE_APP_SPECIFIC_PASSWORD:?APPLE_APP_SPECIFIC_PASSWORD is required for notarization}"
: "${APPLE_TEAM_ID:?APPLE_TEAM_ID is required for notarization}"
if ! security find-identity -v -p codesigning | grep -F "${IDENTITY}" >/dev/null; then
  echo "Signing identity not found: ${IDENTITY}" >&2
  security find-identity -v -p codesigning >&2 || true
  exit 1
fi

sign_app "${APP_DIR}"
NOTARY_ZIP="${WORK_DIR}/notarize.zip"
zip_app "${APP_DIR}" "${NOTARY_ZIP}"
submit_notarization "${NOTARY_ZIP}" "app"
rm -f "${NOTARY_ZIP}"
xcrun stapler staple "${APP_DIR}"
xcrun stapler validate "${APP_DIR}"
zip_app "${APP_DIR}" "${ZIP_PATH}"

make_dmg "${APP_DIR}" "${DMG_PATH}"
echo "Signing ${DMG_PATH}"
codesign --force --timestamp --sign "${IDENTITY}" "${DMG_PATH}"
codesign --verify --verbose=2 "${DMG_PATH}"
submit_notarization "${DMG_PATH}" "dmg"
xcrun stapler staple "${DMG_PATH}"
xcrun stapler validate "${DMG_PATH}"

echo "Signed ${ZIP_PATH}"
echo "Signed ${DMG_PATH}"
