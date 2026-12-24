#!/bin/sh
# Builds the .deb and .tar.gz from target/release/shuttle. Usage: linux.sh VERSION
set -eu
version=$1
cd "$(dirname "$0")/.."
work=$(mktemp -d)
root=$work/debian/shuttle
install -Dm755 target/release/shuttle "$root/usr/bin/shuttle"
install -Dm644 packaging/shuttle.desktop "$root/usr/share/applications/shuttle.desktop"
install -Dm644 assets/logo/app-256.png "$root/usr/share/icons/hicolor/256x256/apps/shuttle.png"
install -Dm644 assets/logo/logo.svg "$root/usr/share/icons/hicolor/scalable/apps/shuttle.svg"
install -Dm644 assets/fonts/OFL.txt "$root/usr/share/doc/shuttle/OFL.txt"

# The libraries the program links to; the graphics ones are loaded at run time.
printf 'Source: shuttle\n\nPackage: shuttle\nArchitecture: amd64\n' > "$work/debian/control"
libs=$(cd "$work" && dpkg-shlibdeps -O --ignore-missing-info debian/shuttle/usr/bin/shuttle | sed 's/^shlibs:Depends=//')
mkdir "$root/DEBIAN"
cat > "$root/DEBIAN/control" <<END
Package: shuttle
Version: $version
Architecture: amd64
Maintainer: vcmkrtchyan <8212532+vcmkrtchyan@users.noreply.github.com>
Section: net
Priority: optional
Homepage: https://github.com/vcmkrtchyan/shuttle
Depends: $libs, libvulkan1
Recommends: mesa-vulkan-drivers, xdg-desktop-portal
Description: A simple desktop SSH client
 Terminal tabs, a file panel and server stats over one SSH connection.
END
mkdir -p dist
dpkg-deb --root-owner-group --build "$root" "dist/Shuttle-$version-linux-x64.deb"

dir=$work/shuttle-$version
mkdir "$dir"
cp target/release/shuttle packaging/shuttle.desktop assets/fonts/OFL.txt "$dir"
cp assets/logo/app-256.png "$dir/shuttle.png"
tar -C "$work" -czf "dist/Shuttle-$version-linux-x64.tar.gz" "shuttle-$version"
rm -rf "$work"
