# Written by packaging/brew.sh for each release; do not edit.
class Konsol < Formula
  desc "Terminal workspace and orchestrator for coding agents"
  homepage "https://github.com/emre-h/konsol"
  version "0.1.3"
  license "AGPL-3.0-only"

  on_macos do
    on_arm do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.3/konsol-aarch64-apple-darwin.tar.gz"
      sha256 "c7d866536e83bb399daccb25c2fe5d72a79ccd854a927a9e8ab594554a8f36e8"
    end
    on_intel do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.3/konsol-x86_64-apple-darwin.tar.gz"
      sha256 "f9b2c168653d4557b95ba7d77593ca24ca17be08c7f01921b9943dc3e3861781"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.3/konsol-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "17b78c3dab35587cd27429be090e4199bf194c6bf3ade0145cbedbed0b396d25"
    end
    on_intel do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.3/konsol-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "7c19101a1abe31d4a248ead6f7a832d433746364d29cf639e55aeebc20e6efe2"
    end
  end

  def install
    bin.install "konsol"
  end

  test do
    assert_match "konsol", shell_output("#{bin}/konsol --version")
  end
end
