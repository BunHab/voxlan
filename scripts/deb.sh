#!/usr/bin/env bash
# Rune's packages don't say what they need, so this adds it: scripts/deb.sh <in.deb> <out.deb>
set -euo pipefail
dir=$(mktemp -d)
dpkg-deb -R "$1" "$dir"
sed -i -e 's/^Maintainer:.*/Maintainer: BunHab <BunHab@users.noreply.github.com>/' \
  -e 's/^Section:.*/Section: sound/' \
  -e 's/^Description:.*/Description: Use your phone as a wireless mic and webcam/' "$dir/DEBIAN/control"
cat >> "$dir/DEBIAN/control" <<END
Depends: libc6, libxkbcommon0, libxkbcommon-x11-0, libpulse0, pulseaudio-utils
Recommends: libvulkan1, mesa-vulkan-drivers, pkexec | policykit-1, curl, libavcodec62 | libavcodec61 | libavcodec60 | libavcodec59 | libavcodec58
Suggests: v4l2loopback-dkms, adb
Homepage: https://github.com/BunHab/voxlan
END
dpkg-deb -b --root-owner-group "$dir" "$2"
rm -r "$dir"
