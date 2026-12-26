class Kestrel < Formula
  desc "Universal Rust coding agent harness with Code Mode, TUI, WASM, and Headless SDK"
  homepage "https://github.com/adeyemiadekunle/kestrel"
  version "0.9.2"
  license "MIT"

  head do
    url "https://github.com/adeyemiadekunle/kestrel.git", branch: "main"
    depends_on "rust" => :build
  end

  on_macos do
    on_arm do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "9787fa71a520122a63f3f347a48cf7329571a62c24aaf72edeedf91828d59fbe"
    end
    on_intel do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "c8a8f3d63b71e4a43d6c53a508b3625efeb9afcbaf792bc66fcbe418f9cf356b"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "47952e1f6cb44807cfd564ffe8d8274707849a1c5aa5c13029f04f5470b092f0"
    end
    on_arm do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "25ab747c28a959c9e1a75d27ff76caebef70105d8268923f1739602fbb53d62e"
    end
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
