class Kestrel < Formula
  desc "Universal Rust coding agent harness with Code Mode, TUI, WASM, and Headless SDK"
  homepage "https://github.com/adeyemiadekunle/kestrel"
  version "0.9.0"
  license "MIT"

  head do
    url "https://github.com/adeyemiadekunle/kestrel.git", branch: "main"
    depends_on "rust" => :build
  end

  on_macos do
    on_arm do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "a2c7cc6abf74a6cfdfdabdf7b04c72cc1330ce7541b970ba0bcef1ba7b2e5e19"
    end
    on_intel do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "8e06998e30823c68b66347927148b4e783885a629f3d8969c1789c40fcfb9bb9"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/adeyemiadekunle/kestrel/releases/download/v#{version}/kestrel-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "1611574a51fbefd4f08b92ac84fd4989ee4a39ad5abdf13fa14a9fc53c8ff9bf"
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
