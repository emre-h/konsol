#!/bin/sh
# Install or update Konsol from the latest GitHub release:
#   curl -fsSL https://raw.githubusercontent.com/emre-h/konsol/main/install.sh | sh
#
# KONSOL_BIN      folder to install to (default: ~/.local/bin)
# KONSOL_VERSION  release to install, such as v0.1.0 (default: the latest)
set -eu

fail() {
    echo "konsol: $*" >&2
    exit 1
}

fetch() {
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$1"
    else
        fail "curl or wget is needed"
    fi
}

# In a function, so that a download that breaks off runs nothing.
main() {
    case "$(uname -m)" in
        x86_64 | amd64) cpu=x86_64 ;;
        arm64 | aarch64) cpu=aarch64 ;;
        *) fail "there is no download for $(uname -m); build it from source" ;;
    esac
    case "$(uname -s)" in
        Linux) system=unknown-linux-gnu ;;
        Darwin)
            system=apple-darwin
            # A shell under Rosetta calls an Apple processor x86_64.
            [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" != 1 ] || cpu=aarch64
            ;;
        *) fail "there is no download for $(uname -s)" ;;
    esac
    file="konsol-$cpu-$system.tar.gz"
    releases=https://github.com/emre-h/konsol/releases
    if [ -n "${KONSOL_VERSION:-}" ]; then
        from="$releases/download/$KONSOL_VERSION"
    else
        from="$releases/latest/download"
    fi
    from=${KONSOL_DOWNLOAD:-$from}
    bin=${KONSOL_BIN:-$HOME/.local/bin}

    tmp=$(mktemp -d "${TMPDIR:-/tmp}/konsol.XXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    echo "Downloading $file"
    fetch "$from/$file" "$tmp/$file" || fail "cannot download $from/$file"
    fetch "$from/SHA256SUMS" "$tmp/SHA256SUMS" || fail "cannot download the checksums"
    want=$(awk -v file="$file" '$2 == file { print $1 }' "$tmp/SHA256SUMS")
    if command -v sha256sum >/dev/null 2>&1; then
        got=$(sha256sum "$tmp/$file")
    else
        got=$(shasum -a 256 "$tmp/$file")
    fi
    [ -n "$want" ] && [ "$want" = "${got%% *}" ] || fail "the checksum of $file is wrong"

    tar -xzf "$tmp/$file" -C "$tmp" konsol
    version=$("$tmp/konsol" --version) ||
        fail "this build does not run here (Linux needs glibc 2.35 or newer); build it from source"
    mkdir -p "$bin"
    # Renamed into place, so that a running Konsol is not disturbed.
    cp "$tmp/konsol" "$bin/.konsol.new"
    chmod 755 "$bin/.konsol.new"
    mv -f "$bin/.konsol.new" "$bin/konsol"
    echo "Installed $version to $bin/konsol"
    case ":$PATH:" in
        *":$bin:"*) ;;
        *) echo "Add $bin to your PATH to start it with 'konsol'." ;;
    esac
}

main
