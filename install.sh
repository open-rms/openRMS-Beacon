#!/bin/sh
# openrms-beacon installer for Linux: downloads the release archive for this machine, checks it
# against the release's sha256sums.txt, installs the binary, then runs
#   openrms-beacon service install --yes <your flags>
# Works unattended (ssh, Ansible): it never prompts.
#
#   curl -fsSL <url>/install.sh | sudo sh -s -- --version X.Y.Z --callsign N0CALL-10 \
#       --key-from-env ORMK_KEY
#   sh install.sh --from-file ./openrms-beacon --callsign N0CALL-10      # offline / Ansible copy
#   sh install.sh --user --version X.Y.Z --callsign N0CALL-10            # no root: user service
#
# Own options:
#   --version V      release to install (default: the latest, via the GitHub API; the newest
#                    pre-release while there is no full release)
#   --from-file BIN  install this binary instead of downloading (no checksum: you supplied it)
#   --base-url URL   where releases live (default: GitHub releases of open-rms/openRMS-Beacon);
#                    the archive is fetched from URL/vV/<asset>
#   --bin-dir DIR    where the binary goes (default /usr/local/bin; with --user ~/.local/bin)
#   --no-service     only install the binary
# Everything else is passed to `openrms-beacon service install --yes` (see its --help).
# Exit codes: those of `service install`; 1 for download, checksum or install failures.
set -eu

repo="open-rms/openRMS-Beacon"
base="https://github.com/$repo/releases/download"
version=""
from_file=""
bin_dir=""
user=""
service=1
pass=""

die() {
    echo "install.sh: $*" >&2
    exit 1
}

# Keep pass-through arguments quoted safely in one string for `eval set --`.
quote() {
    printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --version) [ $# -ge 2 ] || die "--version needs a value"; version="${2#v}"; shift 2 ;;
        --from-file) [ $# -ge 2 ] || die "--from-file needs a value"; from_file="$2"; shift 2 ;;
        --base-url) [ $# -ge 2 ] || die "--base-url needs a value"; base="${2%/}"; shift 2 ;;
        --bin-dir) [ $# -ge 2 ] || die "--bin-dir needs a value"; bin_dir="$2"; shift 2 ;;
        --no-service) service=""; shift ;;
        --user) user=1; pass="$pass --user"; shift ;;
        *) pass="$pass $(quote "$1")"; shift ;;
    esac
done

[ "$(uname -s)" = Linux ] || die "this installer is for Linux; see the README for other systems"
if [ -z "$bin_dir" ]; then
    if [ -n "$user" ]; then bin_dir="$HOME/.local/bin"; else bin_dir=/usr/local/bin; fi
fi
mkdir -p "$bin_dir" 2>/dev/null || true
[ -w "$bin_dir" ] || die "can't write $bin_dir: run with sudo, or use --user (or --bin-dir)"

fetch() { # url file
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$1"
    else
        die "need curl or wget"
    fi
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d' ' -f1
    else
        die "need sha256sum or shasum to check the download; refusing to install unchecked"
    fi
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

if [ -n "$from_file" ]; then
    [ -f "$from_file" ] || die "--from-file $from_file: no such file"
    cp "$from_file" "$tmp/openrms-beacon"
else
    case "$(uname -m)" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        armv7l | armv7) arch=armv7 ;;
        *) die "no release build for $(uname -m); build from source (see README)" ;;
    esac
    if [ -z "$version" ]; then
        # releases/latest skips pre-releases (404 while there are only those): then the newest
        # release of any kind. OPENRMS_BEACON_API: another API base (tests).
        api="${OPENRMS_BEACON_API:-https://api.github.com/repos/$repo}"
        fetch "$api/releases/latest" "$tmp/latest.json" 2>/dev/null ||
            fetch "$api/releases?per_page=1" "$tmp/latest.json" ||
            die "couldn't look up the latest release; pass --version"
        version=$(sed -n 's/.*"tag_name": *"v\{0,1\}\([^"]*\)".*/\1/p' "$tmp/latest.json" | head -n 1)
        [ -n "$version" ] || die "couldn't read the latest version; pass --version"
    fi
    asset="openrms-beacon-$version-linux-$arch.tar.gz"
    echo "downloading $asset"
    fetch "$base/v$version/$asset" "$tmp/$asset" || die "download failed: $base/v$version/$asset"
    fetch "$base/v$version/sha256sums.txt" "$tmp/sha256sums.txt" || die "download failed: sha256sums.txt"
    # The line for exactly this file (sha256sum writes "<hash>  <name>" or "<hash> *<name>").
    want=$(awk -v f="$asset" '$2 == f || $2 == "*" f { print $1 }' "$tmp/sha256sums.txt")
    [ -n "$want" ] || die "$asset is not listed in sha256sums.txt"
    got=$(sha256 "$tmp/$asset")
    [ "$got" = "$want" ] || die "checksum mismatch for $asset (got $got, want $want); not installing"
    echo "checksum ok"
    tar -xzf "$tmp/$asset" -C "$tmp"
    mv "$tmp/openrms-beacon-$version-linux-$arch/openrms-beacon" "$tmp/openrms-beacon" ||
        die "the archive has no openrms-beacon binary"
fi

# Rename into place: replacing a running binary must not fail with "text file busy".
cp "$tmp/openrms-beacon" "$bin_dir/.openrms-beacon.new"
chmod 755 "$bin_dir/.openrms-beacon.new"
mv -f "$bin_dir/.openrms-beacon.new" "$bin_dir/openrms-beacon"
echo "installed $bin_dir/openrms-beacon ($("$bin_dir/openrms-beacon" --version))"

[ -n "$service" ] || exit 0
rm -rf "$tmp"
trap - EXIT INT TERM
eval "set -- $pass"
exec "$bin_dir/openrms-beacon" service install --yes "$@"
