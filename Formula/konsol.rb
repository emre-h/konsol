# Written by packaging/brew.sh for each release; do not edit.
class Konsol < Formula
  desc "Terminal workspace and orchestrator for coding agents"
  homepage "https://github.com/emre-h/konsol"
  version "0.1.3.9"
  license "AGPL-3.0-only"

  on_macos do
    on_arm do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.3-build.9/konsol-aarch64-apple-darwin.tar.gz"
      sha256 "46d6e31e1fe078008c143a8589b4768e8e2cf13b8e6786c1c293a3049562f4e3"
    end
    on_intel do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.3-build.9/konsol-x86_64-apple-darwin.tar.gz"
      sha256 "af944bd4a56e17523e16a115eb8d1d40f8e1bdc7d2f6a293ff46c2fc385624f5"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.3-build.9/konsol-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "1b53b164ba6503a81e9626b0f997e353025147f751063b0779c1bbb2f2b4bbd6"
    end
    on_intel do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.3-build.9/konsol-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "390c2253f2ecb64e4a1206142e87aa6dbca435542ec8c3027853535478cded95"
    end
  end

  def install
    bin.install "konsol"
  end

  test do
    assert_match "konsol", shell_output("#{bin}/konsol --version")
  end
end
