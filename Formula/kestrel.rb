class Kestrel < Formula
  desc "Universal Rust coding agent harness with Code Mode, TUI, WASM, and Headless SDK"
  homepage "https://github.com/adeyemiadekunle/coding-agent-harness-rs"
  license "MIT"
  head "https://github.com/adeyemiadekunle/coding-agent-harness-rs.git", branch: "main"

  # Prebuilt binary URLs and verified SHA-256 checksums are stamped automatically by
  # .github/workflows/release.yml (scripts/update-formula.sh) whenever a v*.*.* tag
  # is released. Until the first release tag is published, install from source via:
  #   brew install --HEAD adeyemiadekunle/coding-agent-harness-rs/kestrel
  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
    doc.install "README.md", "CHANGELOG.md", "kestrel.example.toml"
  end

  test do
    assert_match "kestrel", shell_output("#{bin}/kestrel --version")
  end
end
