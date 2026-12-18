#!/bin/sh
# Installs Yard's command-line tools (yard, yard-controller, yard-fake, yard-conformance) from a
# GitHub release into ~/.local/bin: the tarball for this machine, checked against the release's
# SHA256SUMS before anything is unpacked. It never uses sudo, and changes nothing outside that
# directory.
#
#   sh install.sh [--version vX.Y.Z] [--dir DIR]
#
# Without --version, the latest release, which is never a pre-release (v0.1.0-rc.1): one of those is
# installed only by name. Each release carries this script as install.sh.
# YARD_RELEASE_URL, for testing, is where releases' files are instead (<url>/<version>/<file>).
set -eu

REPO=captjt/yard
version=""
dir="$HOME/.local/bin"

die() {
	echo "install.sh: $*" >&2
	exit 1
}

while [ $# -gt 0 ]; do
	case $1 in
	--version)
		[ $# -ge 2 ] || die "--version needs a value, such as v0.1.0"
		version=$2
		shift 2
		;;
	--dir)
		[ $# -ge 2 ] || die "--dir needs a directory"
		dir=$2
		shift 2
		;;
	-h | --help)
		sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'
		exit 0
		;;
	*) die "unknown argument $1 (try --help)" ;;
	esac
done

command -v curl >/dev/null || die "curl isn't installed"
command -v tar >/dev/null || die "tar isn't installed"
if command -v sha256sum >/dev/null; then
	sha256() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null; then
	sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
	die "neither sha256sum nor shasum is installed, so the download can't be checked"
fi

case $(uname -s) in
Linux) os=linux ;;
Darwin) os=darwin ;;
*) die "no release for $(uname -s): Linux and macOS only" ;;
esac
case $(uname -m) in
x86_64 | amd64) arch=amd64 ;;
arm64 | aarch64) arch=arm64 ;;
*) die "no release for $(uname -m): amd64 and arm64 only" ;;
esac

if [ -z "$version" ] && [ -z "${YARD_RELEASE_URL:-}" ]; then
	# GitHub's latest release is the newest that isn't a pre-release. With none, it sends the list
	# of releases instead; the newest of those, if any, is a pre-release, taken only by name.
	latest=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest") || die "couldn't reach github.com for the latest release"
	case $latest in
	*/releases/tag/*) version=${latest##*/} ;;
	*)
		newest=$(curl -fsSL "https://api.github.com/repos/$REPO/releases?per_page=1" 2>/dev/null |
			tr ',' '\n' | tr '{' '\n' | sed -n 's/^ *"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1) || true
		[ -n "$newest" ] || die "Yard has no release yet (https://github.com/$REPO/releases)"
		die "Yard has no stable release yet; the newest is the pre-release $newest. Install it by name: --version $newest"
		;;
	esac
fi
[ -n "$version" ] || die "with YARD_RELEASE_URL, give --version"
case $version in
v[0-9]*.[0-9]*.[0-9]*) ;;
*) die "version $version isn't vX.Y.Z" ;;
esac

name="yard-${version#v}-$os-$arch"
base="${YARD_RELEASE_URL:-https://github.com/$REPO/releases/download}/$version"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

echo "install.sh: Yard $version for $os/$arch"
curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" || die "$version has no SHA256SUMS"
curl -fsSL -o "$tmp/$name.tar.gz" "$base/$name.tar.gz" || die "$version has no $name.tar.gz"
want=$(awk -v f="$name.tar.gz" '$2 == f { print $1 }' "$tmp/SHA256SUMS")
[ -n "$want" ] || die "SHA256SUMS doesn't list $name.tar.gz"
[ "$(sha256 "$tmp/$name.tar.gz")" = "$want" ] || die "$name.tar.gz doesn't match SHA256SUMS: nothing installed"

tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
mkdir -p "$dir"
for b in "$tmp/$name"/*; do
	# The binaries: the tarball's LICENSE and THIRD-PARTY-NOTICES stay with the release.
	case $(basename "$b") in LICENSE | THIRD-PARTY-NOTICES) continue ;; esac
	install -m 0755 "$b" "$dir/"
	echo "install.sh: $dir/$(basename "$b")"
done
case ":$PATH:" in
*":$dir:"*) ;;
*) echo "install.sh: $dir isn't on your PATH yet: add it in your shell's profile" ;;
esac
