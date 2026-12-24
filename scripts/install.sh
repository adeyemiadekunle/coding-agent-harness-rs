#!/usr/bin/env sh
# Kestrel one-line installer (macOS & Linux)
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/adeyemiadekunle/kestrel/main/scripts/install.sh | sh
# Optional env overrides:
#   KESTREL_VERSION=v0.6.0
#   KESTREL_INSTALL_DIR=$HOME/.local/bin
#   KESTREL_REPO=adeyemiadekunle/kestrel

set -eu

REPO="${KESTREL_REPO:-adeyemiadekunle/kestrel}"
INSTALL_DIR="${KESTREL_INSTALL_DIR:-$HOME/.local/bin}"

say() {
    printf '%s\n' "$*"
}

err() {
    printf 'kestrel installer error: %s\n' "$*" >&2
    exit 1
}

need_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        err "required command '$1' not found in PATH"
    fi
}

detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Darwin)
            case "$arch" in
                arm64|aarch64) printf '%s' "aarch64-apple-darwin" ;;
                x86_64|amd64)  printf '%s' "x86_64-apple-darwin" ;;
                *) err "unsupported macOS architecture: $arch" ;;
            esac
            ;;
        Linux)
            case "$arch" in
                x86_64|amd64)  printf '%s' "x86_64-unknown-linux-gnu" ;;
                arm64|aarch64) printf '%s' "aarch64-unknown-linux-gnu" ;;
                *) err "unsupported Linux architecture for prebuilt binaries: $arch (install via 'cargo install kestrel-code --locked')" ;;
            esac
            ;;
        *)
            err "unsupported OS: $os (for Windows, download kestrel-*.zip from GitHub Releases or run 'cargo install kestrel-code --locked')"
            ;;
    esac
}

resolve_version() {
    if [ -n "${KESTREL_VERSION:-}" ]; then
        case "$KESTREL_VERSION" in
            v*) printf '%s' "$KESTREL_VERSION" ;;
            *)  printf 'v%s' "$KESTREL_VERSION" ;;
        esac
        return
    fi

    # Resolve latest release tag from GitHub redirect without requiring jq.
    latest_url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest")"
    tag="${latest_url##*/}"
    case "$tag" in
        v*) printf '%s' "$tag" ;;
        *)  err "could not determine latest Kestrel release tag (got '$tag'); set KESTREL_VERSION=v0.6.0 explicitly" ;;
    esac
}

verify_sha256() {
    archive_file="$1"
    archive_name="$2"
    sums_file="$3"

    expected="$(awk -v f="$archive_name" '$2 == f || $2 == ("*" f) { print $1; exit }' "$sums_file")"
    if [ -z "$expected" ]; then
        err "no SHA-256 entry found for '$archive_name' in SHA256SUMS.txt"
    fi

    if command -v sha256sum >/dev/null 2>&1; then
        actual="$(sha256sum "$archive_file" | awk '{ print $1 }')"
    elif command -v shasum >/dev/null 2>&1; then
        actual="$(shasum -a 256 "$archive_file" | awk '{ print $1 }')"
    else
        err "neither sha256sum nor shasum found to verify download integrity"
    fi

    if [ "$actual" != "$expected" ]; then
        err "SHA-256 verification failed for ${archive_name} (expected ${expected}, got ${actual})"
    fi
}

main() {
    need_cmd curl
    need_cmd tar
    need_cmd awk
    need_cmd mktemp

    target="$(detect_target)"
    version="$(resolve_version)"
    archive_name="kestrel-${version}-${target}.tar.gz"
    base_url="https://github.com/${REPO}/releases/download/${version}"

    tmp_dir="$(mktemp -d)"
    trap 'rm -rf "$tmp_dir"' EXIT HUP INT TERM

    say "Installing Kestrel ${version} (${target})..."
    curl -fsSL "${base_url}/${archive_name}" -o "${tmp_dir}/${archive_name}" ||
        err "could not download ${archive_name}. Kestrel ${version} may have no ready-made program for this computer: run 'cargo install kestrel-code --locked'"
    curl -fsSL "${base_url}/SHA256SUMS.txt" -o "${tmp_dir}/SHA256SUMS.txt"

    say "Verifying SHA-256 checksum..."
    verify_sha256 "${tmp_dir}/${archive_name}" "$archive_name" "${tmp_dir}/SHA256SUMS.txt"

    tar -xzf "${tmp_dir}/${archive_name}" -C "$tmp_dir"
    bin_src="${tmp_dir}/kestrel-${version}-${target}/kestrel"
    if [ ! -f "$bin_src" ]; then
        err "expected binary not found inside archive at $bin_src"
    fi

    mkdir -p "$INSTALL_DIR"
    cp "$bin_src" "${INSTALL_DIR}/kestrel"
    chmod 755 "${INSTALL_DIR}/kestrel"

    say "Installed kestrel to ${INSTALL_DIR}/kestrel"
    "${INSTALL_DIR}/kestrel" --version || true

    case ":${PATH}:" in
        *":${INSTALL_DIR}:"*) ;;
        *)
            say ""
            say "Add Kestrel to your PATH:"
            say "  export PATH=\"${INSTALL_DIR}:\$PATH\""
            ;;
    esac
}

main "$@"
