# Written by packaging/brew.sh for each release; do not edit.
class Konsol < Formula
  desc "Terminal workspace and orchestrator for coding agents"
  homepage "https://github.com/emre-h/konsol"
  version "0.1.1"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.1/konsol-aarch64-apple-darwin.tar.gz"
      sha256 "52bf4ef68e481dffa073428c5dd63e1370be53df6e6334130ae3dcce814a3696"
    end
    on_intel do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.1/konsol-x86_64-apple-darwin.tar.gz"
      sha256 "a021e2326c395d3fa933c2a943f9313b2ffc8fa454e2497362ad173f4224e08b"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.1/konsol-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "314ba2d64fbd191e761ec73a3733907815b30be42084c8cbddabf169af4958df"
    end
    on_intel do
      url "https://github.com/emre-h/konsol/releases/download/v0.1.1/konsol-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "f186fa59a782dec8753d0d27f4dab2d83affa115f948a0861dc58e75e5b7b097"
    end
  end

  def install
    bin.install "konsol"
  end

  test do
    assert_match "konsol", shell_output("#{bin}/konsol --version")
  end
end
