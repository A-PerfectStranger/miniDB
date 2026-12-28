#!/usr/bin/env sh
# One-command installer for miniDB
# Usage: curl -fsSL https://raw.githubusercontent.com/A-PerfectStranger/miniDB/main/install.sh | sh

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

if [ "$TAG" = "latest" ]; then
  URL="https://github.com/${REPO}/releases/latest/download/${BIN_NAME}-${TARGET}.tar.gz"
else
  URL="https://github.com/${REPO}/releases/download/${TAG}/${BIN_NAME}-${TARGET}.tar.gz"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "Downloading miniDB for ${TARGET}..."
if curl -fsSL "$URL" -o "${TMP_DIR}/${BIN_NAME}.tar.gz"; then
  tar -xzf "${TMP_DIR}/${BIN_NAME}.tar.gz" -C "$TMP_DIR"
  mkdir -p "$INSTALL_DIR"
  install -m 755 "${TMP_DIR}/${BIN_NAME}" "${INSTALL_DIR}/${BIN_NAME}"
  echo ""
  echo "Successfully installed miniDB to ${INSTALL_DIR}/${BIN_NAME}"
  case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      echo "Add it to your PATH:"
      echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
      ;;
  esac
  echo "Run: minidb database.db"
else
  echo "Prebuilt binary not found for ${TARGET} at ${URL}."
  if command -v cargo >/dev/null 2>&1; then
    echo "Falling back to Cargo build from source..."
    cargo install --git "https://github.com/${REPO}" --locked
  else
    echo "Please install Rust (https://rustup.rs) and run:"
    echo "  cargo install --git https://github.com/${REPO}"
    exit 1
  fi
fi
