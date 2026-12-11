#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "Usage: $0 <binary_path> <arch: x86_64|aarch64> <version> [out_dir]" >&2
  exit 1
fi

BIN_PATH="$1"
ARCH="$2"
VERSION="$3"
OUT_DIR="${4:-dist-linux}"

case "$ARCH" in
  x86_64)
    DEB_ARCH="amd64"
    ;;
  aarch64)
    DEB_ARCH="arm64"
    ;;
  *)
    echo "Unsupported Linux architecture: $ARCH (expected x86_64 or aarch64)" >&2
    exit 1
    ;;
esac

if [ ! -f "$BIN_PATH" ]; then
  echo "Binary not found: $BIN_PATH" >&2
  exit 1
fi

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

mkdir -p "$OUT_DIR"

# 1) Generate multi-size hicolor PNG icons from assets/logo.png (compatible with Pillow 9.0+ on Ubuntu 22.04)
ICON_STAGE="${WORK_DIR}/icons"
python3 - "$ICON_STAGE" <<'PY'
import os, sys
from PIL import Image

out_root = sys.argv[1]
src = Image.open("assets/logo.png").convert("RGBA")
resample = getattr(Image, "Resampling", Image).LANCZOS
for sz in (32, 48, 64, 128, 256, 512):
    d = os.path.join(out_root, f"{sz}x{sz}", "apps")
    os.makedirs(d, exist_ok=True)
    resized = src if src.size == (sz, sz) else src.resize((sz, sz), resample)
    resized.save(os.path.join(d, "velo-md.png"), format="PNG", optimize=True)
PY

# 2) Build portable FHS tarball (Ubuntu, Debian, Arch Linux, Fedora — x86_64 & aarch64)
TAR_NAME="Velo-MD-Linux-${ARCH}"
TAR_ROOT="${WORK_DIR}/${TAR_NAME}"
mkdir -p "${TAR_ROOT}/bin" "${TAR_ROOT}/share/applications" "${TAR_ROOT}/share/icons/hicolor"

install -Dm755 "$BIN_PATH" "${TAR_ROOT}/bin/velo-md"
if command -v strip >/dev/null 2>&1; then
  strip --strip-debug "${TAR_ROOT}/bin/velo-md" || true
fi
install -Dm644 packaging/linux/velo-md.desktop "${TAR_ROOT}/share/applications/velo-md.desktop"
install -Dm755 packaging/linux/install.sh "${TAR_ROOT}/install.sh"
cp -a "${ICON_STAGE}/." "${TAR_ROOT}/share/icons/hicolor/"
install -Dm644 LICENSE "${TAR_ROOT}/LICENSE"
install -Dm644 README.md "${TAR_ROOT}/README.md"

tar -C "$WORK_DIR" -czf "${OUT_DIR}/${TAR_NAME}.tar.gz" "$TAR_NAME"

# 3) Build native Debian / Ubuntu .deb package (amd64 & arm64)
DEB_ROOT="${WORK_DIR}/deb-pkg"
mkdir -p \
  "${DEB_ROOT}/DEBIAN" \
  "${DEB_ROOT}/usr/bin" \
  "${DEB_ROOT}/usr/share/applications" \
  "${DEB_ROOT}/usr/share/icons/hicolor" \
  "${DEB_ROOT}/usr/share/doc/velo-md"

install -Dm755 "${TAR_ROOT}/bin/velo-md" "${DEB_ROOT}/usr/bin/velo-md"
install -Dm644 packaging/linux/velo-md.desktop "${DEB_ROOT}/usr/share/applications/velo-md.desktop"
cp -a "${ICON_STAGE}/." "${DEB_ROOT}/usr/share/icons/hicolor/"
install -Dm644 LICENSE "${DEB_ROOT}/usr/share/doc/velo-md/copyright"

INSTALLED_KB="$(du -sk "${DEB_ROOT}/usr" | awk '{print $1}')"

cat > "${DEB_ROOT}/DEBIAN/control" <<EOF
Package: velo-md
Version: ${VERSION}
Section: editors
Priority: optional
Architecture: ${DEB_ARCH}
Installed-Size: ${INSTALLED_KB}
Maintainer: yijinglab <https://github.com/yijinglab/velo-md>
Homepage: https://github.com/yijinglab/velo-md
Depends: libc6 (>= 2.35), libfontconfig1, libfreetype6, libxcb1, libx11-xcb1, libxcb-render0, libxcb-shape0, libxcb-xfixes0, libxkbcommon0, libxkbcommon-x11-0, libssl3, libvulkan1 | mesa-vulkan-drivers
Recommends: xdg-desktop-portal, xdg-utils, wl-clipboard | xclip
Description: High-performance streaming Markdown & Typst math desktop editor
 Velo-MD is a native GPU-accelerated Markdown editor powered by Rust, GPUI,
 Ropey, and Typst with Wayland and X11 support.
EOF

cat > "${DEB_ROOT}/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database /usr/share/applications >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
EOF
chmod 755 "${DEB_ROOT}/DEBIAN/postinst"

cat > "${DEB_ROOT}/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database /usr/share/applications >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
EOF
chmod 755 "${DEB_ROOT}/DEBIAN/postrm"

DEB_FILE="${OUT_DIR}/velo-md_${VERSION}_${DEB_ARCH}.deb"
dpkg-deb --build --root-owner-group "$DEB_ROOT" "$DEB_FILE"

ls -lh "${OUT_DIR}/${TAR_NAME}.tar.gz" "$DEB_FILE"
