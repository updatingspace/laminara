#!/bin/sh
# Run in this directory with the Linux x86-64 release binary and an output path.
set -eu
binary=${1:?Provide the verified Linux release}
out=${2:?Provide the output directory}
version=$(cat ../../UNIVERSE_VERSION)
revision=1
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
mkdir -p "$out" "$root/DEBIAN"
install -Dm755 "$binary" "$root/usr/lib/updating-universe/UpdatingUniverse-linux"
install -Dm755 updating-universe "$root/usr/bin/updating-universe"
install -Dm644 updating-universe.desktop "$root/usr/share/applications/updating-universe.desktop"
install -Dm644 updating-universe.svg "$root/usr/share/icons/hicolor/scalable/apps/updating-universe.svg"
install -Dm644 ../../LICENSE "$root/usr/share/doc/updating-universe/copyright"
cat > "$root/DEBIAN/control" <<CONTROL
Package: updating-universe
Version: $version-$revision
Architecture: amd64
Maintainer: Updating Universe <43579963+m4tveevm@users.noreply.github.com>
Section: games
Priority: optional
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Depends: libc6 (>= 2.39), libgcc-s1, libfontconfig1, libdbus-1-3, libxkbcommon0, libxkbcommon-x11-0, libx11-6, libx11-xcb1, libxcb1, libxcursor1, libxi6, libxrandr2, libwayland-client0, libwayland-cursor0, xdg-utils, ca-certificates
Homepage: https://universe.updspace.com/download
Description: Updating Universe desktop launcher
 Launch the game and manage updates for the current desktop user.
CONTROL
dpkg-deb --root-owner-group -Zxz -z4 --build "$root" "$out/updating-universe_${version}-${revision}_amd64.deb"
