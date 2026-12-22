class Kestrel < Formula
  desc "Universal Rust coding agent harness with Code Mode, TUI, WASM, and Headless SDK"
  homepage "https://github.com/adeyemiadekunle/coding-agent-harness-rs"
  version "0.6.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/adeyemiadekunle/coding-agent-harness-rs/releases/download/v#{version}/kestrel-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_SHA256_AARCH64_APPLE_DARWIN"
    end
    on_intel do
      url "https://github.com/adeyemiadekunle/coding-agent-harness-rs/releases/download/v#{version}/kestrel-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_SHA256_X86_64_APPLE_DARWIN"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/adeyemiadekunle/coding-agent-harness-rs/releases/download/v#{version}/kestrel-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_SHA256_X86_64_UNKNOWN_LINUX_GNU"
    end
  end

  def install
    bin.install "kestrel"
    doc.install "README.md", "CHANGELOG.md", "kestrel.example.toml"
  end

  test do
    assert_match "kestrel", shell_output("#{bin}/kestrel --version")
  end
end
