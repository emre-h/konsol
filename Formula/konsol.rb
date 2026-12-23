# Written by packaging/brew.sh for each release; do not edit.
class Konsol < Formula
  desc "Terminal workspace and orchestrator for coding agents"
  homepage "https://github.com/emre-h/konsol"
  version "0.1.2.7"
  license "AGPL-3.0-only"

  on_macos do
    on_arm do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.2-build.7/konsol-aarch64-apple-darwin.tar.gz"
      sha256 "5ef33faf1b6051955d7890eb16927b67bf1d52049d1bede5f27ac32102103f6d"
    end
    on_intel do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.2-build.7/konsol-x86_64-apple-darwin.tar.gz"
      sha256 "98a565a55101d02dbe49794643a08fadca6152eabbb0d510b645db613a8540ff"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.2-build.7/konsol-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "3644c6a7b0e253ab78fe29699678e13e21974fa974f10f4d27b4169e7c4b6c71"
    end
    on_intel do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.2-build.7/konsol-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "97c2ba6bb0d1d09575ea35ab1c5aaa51b0ea79cef2b69e6e4c1c1497d6a52a61"
    end
  end

  def install
    bin.install "konsol"
  end

  test do
    assert_match "konsol", shell_output("#{bin}/konsol --version")
  end
end
