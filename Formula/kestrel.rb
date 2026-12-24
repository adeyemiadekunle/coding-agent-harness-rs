class Kestrel < Formula
  desc "Universal Rust coding agent harness with Code Mode, TUI, WASM, and Headless SDK"
  homepage "https://github.com/adeyemiadekunle/kestrel"
  version "0.9.1"
  license "MIT"

  head do
    url "https://github.com/adeyemiadekunle/kestrel.git", branch: "main"
    depends_on "rust" => :build
  end

  on_macos do
    on_arm do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "3aa2ea194027220abc873e05ec3ff4ab7827bf99ee2db0a315ede68b9cf62a91"
    end
    on_intel do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "6061daab5a1038daf38675f27c0d87bddcca2f4f1e04a01df2eb9ed72dac0810"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "b6d0478a294bbab3a2ce751411ff1d1a73cc8bb35b188e289afeb5c9190390a9"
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
  end

  test do
    assert_match "kestrel", shell_output("#{bin}/kestrel --version")
  end
end
