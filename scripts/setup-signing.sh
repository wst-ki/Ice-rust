#!/usr/bin/env bash
set -euo pipefail

CERT_NAME="${ICE_RUST_SIGN_IDENTITY:-IceRust Dev}"
KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"

if security find-identity -v -p codesigning 2>/dev/null | grep -q "\"${CERT_NAME}\""; then
  echo "Code signing identity '${CERT_NAME}' already exists in your keychain."
  security find-identity -v -p codesigning | grep "\"${CERT_NAME}\""
  exit 0
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

cat > "$TMP_DIR/cert.cnf" <<EOF
[ req ]
default_bits       = 2048
distinguished_name = dn
x509_extensions    = codesign_ext
prompt             = no

[ dn ]
CN = ${CERT_NAME}
O  = IceRust Local Dev

[ codesign_ext ]
basicConstraints = critical,CA:FALSE
keyUsage         = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
subjectKeyIdentifier = hash
EOF

echo "Generating 10-year self-signed code signing certificate '${CERT_NAME}'..."
openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout "$TMP_DIR/key.pem" \
  -out "$TMP_DIR/cert.pem" \
  -days 3650 \
  -config "$TMP_DIR/cert.cnf" 2>/dev/null

# Use legacy-compatible PBE so macOS security import always accepts the PKCS#12 file.
PASS="icerust-tmp-import"
if openssl pkcs12 -help 2>&1 | grep -q -- "-legacy"; then
  openssl pkcs12 -export -legacy \
    -inkey "$TMP_DIR/key.pem" \
    -in "$TMP_DIR/cert.pem" \
    -out "$TMP_DIR/cert.p12" \
    -passout "pass:${PASS}"
else
  openssl pkcs12 -export \
    -inkey "$TMP_DIR/key.pem" \
    -in "$TMP_DIR/cert.pem" \
    -out "$TMP_DIR/cert.p12" \
    -passout "pass:${PASS}"
fi

echo "Importing '${CERT_NAME}' into login keychain (may prompt for login password / Touch ID)..."
security import "$TMP_DIR/cert.p12" \
  -k "$KEYCHAIN" \
  -P "$PASS" \
  -T /usr/bin/codesign \
  -T /usr/bin/security

echo "Setting code-signing trust for '${CERT_NAME}' (macOS will ask for approval)..."
security add-trusted-cert -r trustRoot -p codeSign -k "$KEYCHAIN" "$TMP_DIR/cert.pem"

echo ""
echo "Done! Verified signing identities:"
security find-identity -v -p codesigning | grep "\"${CERT_NAME}\"" || true
echo "Next: run './scripts/bundle.sh release' to sign IceRust.app with '${CERT_NAME}'."
