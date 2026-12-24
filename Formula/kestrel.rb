class Kestrel < Formula
  desc "Universal Rust coding agent harness with Code Mode, TUI, WASM, and Headless SDK"
  homepage "https://github.com/adeyemiadekunle/kestrel"
  version "0.8.0"
  license "MIT"

  head do
    url "https://github.com/adeyemiadekunle/kestrel.git", branch: "main"
    depends_on "rust" => :build
  end

  on_macos do
    on_arm do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "fe308be8688fd42406ef8c0b2ebbb36216590e927948a9d6282345d2508eb901"
    end
    on_intel do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "dd2303ec02f7a79f24b1ec084181d3bc7e5ccb4c06e77a490bc42ed5b6f16d25"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "748e04ae358aaea13852589418ee57418c1f7f259f21b373b797d389f0b40ff4"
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
