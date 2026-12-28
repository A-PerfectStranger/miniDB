#!/usr/bin/env sh
# One-command installer for miniDB
# Review this file before running it with sh install.sh.

set -eu

REPO="A-PerfectStranger/miniDB"
BIN_NAME="minidb"
INSTALL_DIR="${MINIDB_INSTALL_DIR:-$HOME/.local/bin}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Linux)  PLATFORM="unknown-linux-gnu" ;;
  Darwin) PLATFORM="apple-darwin" ;;
  *)
    echo "Unsupported OS: $OS"
    echo "You can still build from source with: cargo install --git https://github.com/$REPO"
    exit 1
    ;;
esac

case "$ARCH" in
  x86_64|amd64)   TARGET_ARCH="x86_64" ;;
  arm64|aarch64)  TARGET_ARCH="aarch64" ;;
  *)
    echo "Unsupported architecture: $ARCH"
    echo "You can still build from source with: cargo install --git https://github.com/$REPO"
    exit 1
    ;;
esac

TARGET="${TARGET_ARCH}-${PLATFORM}"
TAG="${MINIDB_VERSION:-latest}"

case "$TAG" in
  *[!A-Za-z0-9._-]*|.|..) echo "Invalid release tag" >&2; exit 1 ;;
esac

if [ "$TAG" = "latest" ]; then
  URL="https://github.com/${REPO}/releases/latest/download/${BIN_NAME}-${TARGET}.tar.gz"
else
  URL="https://github.com/${REPO}/releases/download/${TAG}/${BIN_NAME}-${TARGET}.tar.gz"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

ARCHIVE="${TMP_DIR}/${BIN_NAME}.tar.gz"
echo "Downloading miniDB for ${TARGET}..."
curl --proto '=https' --proto-redir '=https' -fsSL "$URL" -o "$ARCHIVE"

# A digest from an independent channel can be pinned with MINIDB_SHA256.
EXPECTED="${MINIDB_SHA256:-}"
if [ -z "$EXPECTED" ]; then
  curl --proto '=https' --proto-redir '=https' -fsSL "${URL}.sha256" -o "$ARCHIVE.sha256"
  EXPECTED="$(awk 'NR == 1 {print $1; exit}' "$ARCHIVE.sha256")"
fi

case "$EXPECTED" in
  *[!0-9a-fA-F]*) echo "Invalid SHA-256 digest" >&2; exit 1 ;;
esac
if [ "${#EXPECTED}" -ne 64 ]; then
  echo "Invalid SHA-256 digest" >&2
  exit 1
fi
if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum < "$ARCHIVE")"
else
  ACTUAL="$(shasum -a 256 < "$ARCHIVE")"
fi
if [ "${ACTUAL%% *}" != "$(printf '%s' "$EXPECTED" | tr 'A-F' 'a-f')" ]; then
  echo "SHA-256 mismatch. Installation aborted." >&2
  exit 1
fi

# Copy only the executable contents, ignoring archive paths and permissions.
tar -xOzf "$ARCHIVE" "$BIN_NAME" > "$TMP_DIR/$BIN_NAME"
test -s "$TMP_DIR/$BIN_NAME"
mkdir -p "$INSTALL_DIR"
install -m 755 "$TMP_DIR/$BIN_NAME" "$INSTALL_DIR/$BIN_NAME"
echo "Installed miniDB to $INSTALL_DIR/$BIN_NAME"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *) echo "Add $INSTALL_DIR to your PATH to run minidb." ;;
esac
