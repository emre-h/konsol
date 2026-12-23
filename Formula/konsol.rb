# Written by packaging/brew.sh for each release; do not edit.
class Konsol < Formula
  desc "Terminal workspace and orchestrator for coding agents"
  homepage "https://github.com/emre-h/konsol"
  version "0.1.2"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.2/konsol-aarch64-apple-darwin.tar.gz"
      sha256 "bec015956ed94aaed70beb8534896790aa301a41efe1ff78499d1b4d0e2fcbc9"
    end
    on_intel do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.2/konsol-x86_64-apple-darwin.tar.gz"
      sha256 "d21cf00dda6a83a735fa1708885d1f83f62000199483a77efb0eb7988e7b8e09"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.2/konsol-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "d1f6081bfe55990df3a5d8ab5ebc53e241eda75ad5c49ee708f8b2cc95353849"
    end
    on_intel do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.2/konsol-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "5bd515ae5cdf0903af852176df351284f17897654a639f83a7faadf4c4c3c251"
    end
  end

  def install
    bin.install "konsol"
  end

  test do
    assert_match "konsol", shell_output("#{bin}/konsol --version")
  end
end
