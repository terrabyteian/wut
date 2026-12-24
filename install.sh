#!/usr/bin/env sh
# Installer. Downloads the release archive for this machine's OS/arch from
# GitHub Releases, verifies it against the release's SHA256SUMS, and places
# the binary in ~/.local/bin.
#
# Default (latest release):
#   curl -fsSL https://raw.githubusercontent.com/terrabyteian/wut/master/install.sh | sh
#
# Specific version:
#   curl -fsSL https://raw.githubusercontent.com/terrabyteian/wut/master/install.sh | WUT_VERSION=v0.1.0 sh
#
# Override the install location with WUT_INSTALL_DIR.
set -eu

# --- Project config ---------------------------------------------------------
REPO="terrabyteian/wut"
BINARY="wut"
# ---------------------------------------------------------------------------

# Everything runs from main, called on the last line, so a `curl | sh` that is
# cut off mid-download is a syntax error instead of a half-run install.
main() {

VERSION="${WUT_VERSION:-}"
INSTALL_DIR="${WUT_INSTALL_DIR:-$HOME/.local/bin}"

# ---------------------------------------------------------------------------
# Detect OS / architecture
# ---------------------------------------------------------------------------
OS="$(uname -s)"
case "$OS" in
  Darwin) OS="darwin" ;;
  Linux)  OS="linux"  ;;
  *)
    echo "error: unsupported OS: $OS" >&2
    exit 1
    ;;
esac

ARCH="$(uname -m)"
case "$ARCH" in
  x86_64)           ARCH="x86_64" ;;
  aarch64 | arm64)  ARCH="arm64"  ;;
  *)
    echo "error: unsupported architecture: $ARCH" >&2
    exit 1
    ;;
esac

# Only darwin-arm64 is shipped for macOS. An x86_64 shell running under
# Rosetta on Apple Silicon reports x86_64 here but runs the arm64 build
# natively; a real Intel Mac cannot run it at all (Rosetta only translates
# the other way).
if [ "$OS" = "darwin" ] && [ "$ARCH" = "x86_64" ]; then
  if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = "1" ]; then
    ARCH="arm64"
  else
    echo "error: no darwin-x86_64 build is available (Apple Silicon only)." >&2
    exit 1
  fi
fi

# ---------------------------------------------------------------------------
# Resolve version (env override or latest from GitHub API)
# ---------------------------------------------------------------------------
if [ -z "$VERSION" ]; then
  printf "==> Fetching latest release... "
  VERSION="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
    | grep '"tag_name"' \
    | sed 's/.*"tag_name": *"\([^"]*\)".*/\1/')"
  echo "$VERSION"
fi
[ -n "$VERSION" ] || { echo "error: could not determine latest release" >&2; exit 1; }

# Normalise: ensure leading 'v'.
case "$VERSION" in
  v*) ;;
  *)  VERSION="v${VERSION}" ;;
esac

echo "==> Installing ${BINARY} ${VERSION} (${OS}-${ARCH})"

# ---------------------------------------------------------------------------
# Download
# ---------------------------------------------------------------------------
ARCHIVE="${BINARY}-${VERSION}-${OS}-${ARCH}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
URL="${BASE_URL}/${ARCHIVE}"
SUMS="SHA256SUMS"
SUMS_URL="${BASE_URL}/${SUMS}"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "==> Downloading ${URL}"
curl -fsSL "$URL" -o "${TMP}/${ARCHIVE}"

# ---------------------------------------------------------------------------
# Verify the archive against the release's SHA256SUMS before unpacking.
#
# - SHA256SUMS present: the archive must be listed in it with a matching hash,
#   otherwise abort. A checksum file that exists but does not match is always
#   fatal.
# - Any failure fetching it (missing, network error, 5xx, ...) is fatal, so a
#   flaky or blocked request cannot quietly skip verification.
# ---------------------------------------------------------------------------
echo "==> Downloading ${SUMS_URL}"
SUMS_STATUS="$(curl -sSL -o "${TMP}/${SUMS}" -w '%{http_code}' "$SUMS_URL")" || {
  echo "error: could not download ${SUMS_URL}" >&2
  exit 1
}

case "$SUMS_STATUS" in
  200)
    if command -v sha256sum >/dev/null 2>&1; then
      ACTUAL="$(sha256sum "${TMP}/${ARCHIVE}" | awk '{ print $1 }')"
    elif command -v shasum >/dev/null 2>&1; then
      ACTUAL="$(shasum -a 256 "${TMP}/${ARCHIVE}" | awk '{ print $1 }')"
    else
      echo "error: cannot verify ${ARCHIVE}: neither 'sha256sum' nor 'shasum' is installed." >&2
      echo "       Install one (coreutils or perl) and re-run; nothing was installed." >&2
      exit 1
    fi
    # Lines are "<hash>  <file>"; a leading '*' on the name marks binary mode.
    EXPECTED="$(awk -v f="$ARCHIVE" '$2 == f || $2 == "*" f { print $1; exit }' "${TMP}/${SUMS}")"
    if [ -z "$EXPECTED" ]; then
      echo "error: ${SUMS} for ${VERSION} has no entry for ${ARCHIVE}; nothing was installed." >&2
      exit 1
    fi
    if [ "$ACTUAL" != "$EXPECTED" ]; then
      echo "error: checksum mismatch for ${ARCHIVE}" >&2
      echo "       expected: ${EXPECTED}" >&2
      echo "       actual:   ${ACTUAL}" >&2
      echo "       The download is corrupt or has been tampered with; nothing was installed." >&2
      exit 1
    fi
    echo "==> Verified SHA-256 checksum"
    ;;
  *)
    echo "error: could not download ${SUMS_URL} (HTTP ${SUMS_STATUS})" >&2
    exit 1
    ;;
esac

tar -xzf "${TMP}/${ARCHIVE}" -C "$TMP"

# ---------------------------------------------------------------------------
# Install
# ---------------------------------------------------------------------------
mkdir -p "$INSTALL_DIR" 2>/dev/null || sudo mkdir -p "$INSTALL_DIR"

if [ -w "$INSTALL_DIR" ]; then
  SUDO=""
else
  echo "==> ${INSTALL_DIR} is not writable — using sudo"
  SUDO="sudo"
fi

# Stage inside INSTALL_DIR so the final step is a same-filesystem rename().
# Copying over the existing binary would reuse its inode, and macOS caches a
# binary's code signature per inode: the kernel would check the new bytes
# against the old cached hash and SIGKILL it at exec as "Code Signature
# Invalid". A rename gives the new binary its own inode.
STAGE="${INSTALL_DIR}/.${BINARY}.new.$$"
trap 'rm -rf "$TMP"; $SUDO rm -f "$STAGE"' EXIT

$SUDO cp "${TMP}/${BINARY}" "$STAGE"
$SUDO chmod 755 "$STAGE"

# Run it before it replaces a working install: a libc mismatch only shows up
# at exec.
INSTALLED="$("$STAGE" --version)" || {
  echo "error: the ${BINARY} ${VERSION} binary does not run on this system; nothing was installed." >&2
  if [ "$OS" = "linux" ]; then
    echo "       The Linux builds need glibc 2.30 or newer (Alpine/musl is not supported)." >&2
  fi
  exit 1
}
$SUDO mv -f "$STAGE" "${INSTALL_DIR}/${BINARY}"

echo "==> Installed: ${INSTALL_DIR}/${BINARY} (${INSTALLED})"

# Warn if the install dir isn't on PATH (common for ~/.local/bin on a fresh setup).
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo "==> note: ${INSTALL_DIR} is not on your PATH — add it with:"
    echo "         export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac

}

main "$@"
