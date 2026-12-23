#!/bin/sh
# Pack a built konsol as a Debian package.
# usage: packaging/deb.sh BINARY ARCHITECTURE VERSION OUTPUT.deb
set -eu
binary=$1 arch=$2 version=$3 out=$4
cd "$(dirname "$0")/.." 2>/dev/null
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
chmod 755 "$root"
install -Dm755 "$binary" "$root/usr/bin/konsol"
install -Dm644 README.md "$root/usr/share/doc/konsol/README.md"
install -Dm644 LICENSE "$root/usr/share/doc/konsol/copyright"
# The newest version of the C library that the program asks for.
libc=$(objdump -T "$binary" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -Vu | tail -1)
mkdir "$root/DEBIAN"
cat > "$root/DEBIAN/control" <<EOF
Package: konsol
Version: $version
Section: devel
Priority: optional
Architecture: $arch
Depends: libc6 (>= $libc), libgcc-s1
Recommends: git
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Maintainer: emre-h <emre-h@users.noreply.github.com>
Homepage: https://github.com/emre-h/konsol
Description: terminal workspace and orchestrator for coding agents
 Konsol runs shells and coding agents side by side in one terminal window,
 with projects, a text editor, worktrees and messages between agents.
EOF
dpkg-deb --root-owner-group --build "$root" "$out"
