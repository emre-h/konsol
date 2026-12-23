#!/bin/sh
# Print the Homebrew formula of a release.
# usage: packaging/brew.sh TAG SHA256SUMS > Formula/konsol.rb
set -eu
tag=$1 sums=$2
# v0.1.1-build.12 is newer than v0.1.1, so it becomes 0.1.1.12.
version=$(echo "${tag#v}" | sed 's/-build\././')

asset() {
    file="konsol-$1.tar.gz"
    sum=$(awk -v file="$file" '$2 == file { print $1 }' "$sums")
    [ -n "$sum" ] || {
        echo "no checksum of $file in $sums" >&2
        exit 1
    }
    echo "      url \"https://github.com/emre-h/konsol/releases/download/$tag/$file\""
    echo "      sha256 \"$sum\""
}

# Not inside the text below, where a failure would go unnoticed.
mac_arm=$(asset aarch64-apple-darwin)
mac_intel=$(asset x86_64-apple-darwin)
linux_arm=$(asset aarch64-unknown-linux-gnu)
linux_intel=$(asset x86_64-unknown-linux-gnu)

cat <<EOF
# Written by packaging/brew.sh for each release; do not edit.
class Konsol < Formula
  desc "Terminal workspace and orchestrator for coding agents"
  homepage "https://github.com/emre-h/konsol"
  version "$version"
  license "AGPL-3.0-only"

  on_macos do
    on_arm do
$mac_arm
    end
    on_intel do
$mac_intel
    end
  end

  on_linux do
    on_arm do
$linux_arm
    end
    on_intel do
$linux_intel
    end
  end

  def install
    bin.install "konsol"
  end

  test do
    assert_match "konsol", shell_output("#{bin}/konsol --version")
  end
end
EOF
