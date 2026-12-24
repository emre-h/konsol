# Written by packaging/brew.sh for each release; do not edit.
class Konsol < Formula
  desc "Terminal workspace and orchestrator for coding agents"
  homepage "https://github.com/emre-h/konsol"
  version "0.1.3.10"
  license "AGPL-3.0-only"

  on_macos do
    on_arm do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.3-build.10/konsol-aarch64-apple-darwin.tar.gz"
      sha256 "622981db8fecfa7653f8d27b51f3cec8714ab0cf71ce988ec5e5d05f44d247a6"
    end
    on_intel do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.3-build.10/konsol-x86_64-apple-darwin.tar.gz"
      sha256 "c106e918da9ff2e5763c6a3eaf4068de63771f49941400b2c13fb9628a88fe0f"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.3-build.10/konsol-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "bb6f6a9044f0fbca41c15be60b1b16f9462b0517cbc4625a7d8a1e48a827ae06"
    end
    on_intel do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.3-build.10/konsol-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "9512bca11cf19481a9e500216bac4c890bfc1e7df534c55662d99575216d2917"
    end
  end

  def install
    bin.install "konsol"
  end

  test do
    assert_match "konsol", shell_output("#{bin}/konsol --version")
  end
end
