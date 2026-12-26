#!/usr/bin/env sh
# Stamp release version and SHA-256 checksums from SHA256SUMS.txt into Formula/kestrel.rb.
# Usage:
#   ./scripts/update-formula.sh 0.6.0 path/to/SHA256SUMS.txt

set -eu

if [ "$#" -ne 2 ]; then
    printf 'Usage: %s <version-without-v> <SHA256SUMS.txt>\n' "$0" >&2
    exit 1
fi

VERSION="${1#v}"
SUMS_FILE="$2"
FORMULA_PATH="Formula/kestrel.rb"

if [ ! -f "$SUMS_FILE" ]; then
    printf 'error: checksum file not found: %s\n' "$SUMS_FILE" >&2
    exit 1
fi

extract_sha() {
    target="$1"
    file="kestrel-v${VERSION}-${target}.tar.gz"
    sha="$(awk -v f="$file" '$2 == f || $2 == ("*" f) { print $1; exit }' "$SUMS_FILE")"
    if [ -z "$sha" ]; then
        printf 'error: missing checksum for %s in %s\n' "$file" "$SUMS_FILE" >&2
        exit 1
    fi
    printf '%s' "$sha"
}

SHA_MAC_ARM="$(extract_sha aarch64-apple-darwin)"
SHA_MAC_X64="$(extract_sha x86_64-apple-darwin)"
SHA_LINUX_X64="$(extract_sha x86_64-unknown-linux-gnu)"

# Releases up to 0.9.1 have no program for Linux on ARM.
LINUX_ARM=""
if grep -q "kestrel-v${VERSION}-aarch64-unknown-linux-gnu.tar.gz" "$SUMS_FILE"; then
    SHA_LINUX_ARM="$(extract_sha aarch64-unknown-linux-gnu)"
    LINUX_ARM="
    on_arm do
      url \"https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-aarch64-unknown-linux-gnu.tar.gz\"
      sha256 \"${SHA_LINUX_ARM}\"
    end"
fi

cat > "$FORMULA_PATH" <<EOF
class Kestrel < Formula
  desc "Universal Rust coding agent harness with Code Mode, TUI, WASM, and Headless SDK"
  homepage "https://github.com/adeyemiadekunle/kestrel"
  version "${VERSION}"
  license "MIT"

  head do
    url "https://github.com/adeyemiadekunle/kestrel.git", branch: "main"
    depends_on "rust" => :build
  end

  on_macos do
    on_arm do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "${SHA_MAC_ARM}"
    end
    on_intel do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "${SHA_MAC_X64}"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "${SHA_LINUX_X64}"
    end${LINUX_ARM}
  end

  def install
    if build.head?
      system "cargo", "install", *std_cargo_args
      doc.install "README.md", "CHANGELOG.md", "kestrel.example.toml"
    else
      src_dir = Dir.glob("kestrel-v#{version}-*").find { |p| File.directory?(p) } || "."
      bin.install "#{src_dir}/kestrel"
      doc.install "#{src_dir}/README.md", "#{src_dir}/CHANGELOG.md", "#{src_dir}/kestrel.example.toml"
    end
    # Older versions cannot do this.
    if build.head? || version >= "0.10.0"
      generate_completions_from_executable(bin/"kestrel", "completions")
    end
  end

  test do
    assert_match "kestrel", shell_output("#{bin}/kestrel --version")
  end
end
EOF

printf 'Updated %s for v%s\n' "$FORMULA_PATH" "$VERSION"
