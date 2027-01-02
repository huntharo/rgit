#!/usr/bin/env bash
set -euo pipefail
set +x

# Fail-closed macOS Developer ID signing and notarization for a single target
# archive. Runs exclusively inside the protected `apple-signing` environment.
#
# Required environment variables:
#   CSC_LINK              Base64-encoded Developer ID Application .p12
#   CSC_KEY_PASSWORD      Password for the .p12 archive
#   APPLE_API_KEY_BASE64  Base64-encoded App Store Connect .p8 key
#   APPLE_API_KEY_ID      App Store Connect API key ID
#   APPLE_API_ISSUER      App Store Connect API issuer UUID
#   APPLE_TEAM_ID         Expected Apple Team ID (e.g. T44CNHC4UH)
#   APPLE_IDENTITY        Expected Developer ID Application identity
#   TARGET                Rust target triple (aarch64-apple-darwin or x86_64-apple-darwin)
#   PACKAGE_NAME          Release package name (e.g. rgit)
#   BINARY_NAME           Executable filename inside the archive (e.g. rgit)
#   VERSION               Release SemVer (without leading 'v')
#   SIGNING_INPUT_DIR     Directory containing <pkg>-<target>-signing-input.tgz and .sha256
#   OUT_DIR               Directory where the final signed .tar.gz will be written

: "${CSC_LINK:?CSC_LINK is required}"
: "${CSC_KEY_PASSWORD:?CSC_KEY_PASSWORD is required}"
: "${APPLE_API_KEY_BASE64:?APPLE_API_KEY_BASE64 is required}"
: "${APPLE_API_KEY_ID:?APPLE_API_KEY_ID is required}"
: "${APPLE_API_ISSUER:?APPLE_API_ISSUER is required}"
: "${APPLE_TEAM_ID:?APPLE_TEAM_ID is required}"
: "${APPLE_IDENTITY:?APPLE_IDENTITY is required}"
: "${TARGET:?TARGET is required}"
: "${PACKAGE_NAME:?PACKAGE_NAME is required}"
: "${BINARY_NAME:?BINARY_NAME is required}"
: "${VERSION:?VERSION is required}"
: "${SIGNING_INPUT_DIR:?SIGNING_INPUT_DIR is required}"
: "${OUT_DIR:?OUT_DIR is required}"

case "$TARGET" in
  aarch64-apple-darwin) expected_arch="arm64" ;;
  x86_64-apple-darwin) expected_arch="x86_64" ;;
  *)
    echo "Unsupported macOS target: $TARGET" >&2
    exit 1
    ;;
esac

archive_stem="${PACKAGE_NAME}-${TARGET}"
input_tgz="${SIGNING_INPUT_DIR}/${archive_stem}-signing-input.tgz"
input_sha="${input_tgz}.sha256"

test -f "$input_tgz"
test -f "$input_sha"

(
  cd "$SIGNING_INPUT_DIR"
  shasum -a 256 --check "${archive_stem}-signing-input.tgz.sha256"
)

workdir="$(mktemp -d "${RUNNER_TEMP:-/tmp}/macos-sign.XXXXXX")"
keychain="${workdir}/release-signing.keychain-db"
certificate="${workdir}/developer-id.p12"
api_key="${workdir}/AuthKey_${APPLE_API_KEY_ID}.p8"
keychain_password="$(openssl rand -hex 32)"
existing_keychains=()
keychain_list_modified=false

while IFS= read -r kc_line; do
  kc_trimmed="$(printf '%s' "$kc_line" | sed -e 's/^[[:space:]]*"//' -e 's/"[[:space:]]*$//')"
  if [[ -n "$kc_trimmed" ]]; then
    existing_keychains+=("$kc_trimmed")
  fi
done < <(security list-keychains -d user)

cleanup() {
  if [[ "$keychain_list_modified" == true ]]; then
    if [[ ${#existing_keychains[@]} -gt 0 ]]; then
      security list-keychains -d user -s "${existing_keychains[@]}" >/dev/null 2>&1 || true
    else
      security list-keychains -d user -s >/dev/null 2>&1 || true
    fi
  fi
  security delete-keychain "$keychain" >/dev/null 2>&1 || true
  rm -rf "$workdir"
}
trap cleanup EXIT

stage_dir="${workdir}/stage"
mkdir -p "$stage_dir" "$OUT_DIR"
tar -C "$stage_dir" -xzf "$input_tgz"

pkg_root="${stage_dir}/${PACKAGE_NAME}-${VERSION}-${TARGET}"
binary_path="${pkg_root}/${BINARY_NAME}"
if [[ ! -f "$binary_path" ]]; then
  echo "Expected binary not found in signing input: $binary_path" >&2
  exit 1
fi

actual_arch="$(lipo -archs "$binary_path")"
if [[ "$actual_arch" != "$expected_arch" ]]; then
  echo "Architecture mismatch for $binary_path: expected '$expected_arch', got '$actual_arch'" >&2
  exit 1
fi

# Decode and import the Developer ID Application certificate into an ephemeral keychain.
cert_b64="${CSC_LINK#data:application/x-pkcs12;base64,}"
printf '%s' "$cert_b64" | tr -d '[:space:]' | base64 --decode > "$certificate"
chmod 600 "$certificate"

security create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings -lut 21600 "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"
security list-keychains -d user -s "$keychain" "${existing_keychains[@]}"
keychain_list_modified=true
security import "$certificate" \
  -k "$keychain" \
  -P "$CSC_KEY_PASSWORD" \
  -T /usr/bin/codesign
security set-key-partition-list \
  -S apple-tool:,apple:,codesign: \
  -s \
  -k "$keychain_password" \
  "$keychain"
security find-identity -v -p codesigning "$keychain" | grep -F "\"${APPLE_IDENTITY}\""

# Sign with hardened runtime and RFC 3161 secure timestamp.
codesign \
  --force \
  --keychain "$keychain" \
  --options runtime \
  --timestamp \
  --sign "$APPLE_IDENTITY" \
  "$binary_path"

codesign --verify --all-architectures --strict --verbose=2 "$binary_path"
codesign_info="${workdir}/codesign.txt"
codesign --display --verbose=4 "$binary_path" 2> "$codesign_info"
grep -Fx "Authority=${APPLE_IDENTITY}" "$codesign_info"
grep -Fx "TeamIdentifier=${APPLE_TEAM_ID}" "$codesign_info"
grep -q "Timestamp=" "$codesign_info"

# Notarize the signed binary with Apple's notary service using the App Store Connect .p8 key.
# Mach-O CLI executables cannot hold a stapled ticket, but submitting a zip registers
# the binary's CDHash with Apple so Gatekeeper trusts it when downloaded via browser/Homebrew.
printf '%s' "$APPLE_API_KEY_BASE64" | tr -d '[:space:]' | base64 --decode > "$api_key"
chmod 600 "$api_key"

notary_zip="${workdir}/${PACKAGE_NAME}-${VERSION}-${TARGET}-notary.zip"
ditto -c -k --keepParent "$binary_path" "$notary_zip"

notary_result="${workdir}/notary-result.json"
if ! xcrun notarytool submit "$notary_zip" \
  --key "$api_key" \
  --key-id "$APPLE_API_KEY_ID" \
  --issuer "$APPLE_API_ISSUER" \
  --wait \
  --timeout 15m \
  --output-format json > "$notary_result"; then
  echo "notarytool submit failed:" >&2
  cat "$notary_result" >&2 || true
  exit 1
fi

notary_status="$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1])).get("status", ""))' "$notary_result")"
notary_id="$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1])).get("id", ""))' "$notary_result")"
echo "Apple notarization submission ${notary_id}: status=${notary_status}"

if [[ "$notary_status" != "Accepted" ]]; then
  echo "Apple notarization did not succeed (status=${notary_status}). Fetching notary log..." >&2
  if [[ -n "$notary_id" ]]; then
    xcrun notarytool log "$notary_id" \
      --key "$api_key" \
      --key-id "$APPLE_API_KEY_ID" \
      --issuer "$APPLE_API_ISSUER" >&2 || true
  fi
  exit 1
fi

# Package the signed & notarized binary into the final release tarball and re-verify it.
final_tarball="${OUT_DIR}/${PACKAGE_NAME}-${VERSION}-${TARGET}.tar.gz"
COPYFILE_DISABLE=1 tar -C "$stage_dir" -czf "$final_tarball" "${PACKAGE_NAME}-${VERSION}-${TARGET}"

verify_dir="${workdir}/verify"
mkdir -p "$verify_dir"
tar -C "$verify_dir" -xzf "$final_tarball"
verified_bin="${verify_dir}/${PACKAGE_NAME}-${VERSION}-${TARGET}/${BINARY_NAME}"
codesign --verify --all-architectures --strict --verbose=2 "$verified_bin"
test "$(lipo -archs "$verified_bin")" = "$expected_arch"

echo "Signed, notarized, and verified ${final_tarball}"
