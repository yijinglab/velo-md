#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MODE="user"
ACTION="install"

for arg in "$@"; do
  case "$arg" in
    --system)
      MODE="system"
      ;;
    --user)
      MODE="user"
      ;;
    --uninstall)
      ACTION="uninstall"
      ;;
    -h|--help)
      cat <<'EOF'
Velo-MD Linux Installer

Usage:
  ./install.sh                  Install for current user (~/.local)
  sudo ./install.sh --system    Install system-wide (/usr/local)
  ./install.sh --uninstall      Uninstall user installation
  sudo ./install.sh --system --uninstall
                                Uninstall system-wide installation
EOF
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 1
      ;;
  esac
done

if [ "$MODE" = "system" ]; then
  PREFIX="/usr/local"
else
  PREFIX="${HOME}/.local"
fi

BIN_DIR="${PREFIX}/bin"
APP_DIR="${PREFIX}/share/applications"
ICON_ROOT="${PREFIX}/share/icons/hicolor"

refresh_caches() {
  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
  fi
  if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "$ICON_ROOT" >/dev/null 2>&1 || true
  fi
}

if [ "$ACTION" = "uninstall" ]; then
  rm -f "${BIN_DIR}/velo-md" "${APP_DIR}/velo-md.desktop"
  for sz in 32 48 64 128 256 512; do
    rm -f "${ICON_ROOT}/${sz}x${sz}/apps/velo-md.png"
  done
  refresh_caches
  echo "Uninstalled Velo-MD from ${PREFIX}"
  exit 0
fi

install -Dm755 "${SCRIPT_DIR}/bin/velo-md" "${BIN_DIR}/velo-md"
install -Dm644 "${SCRIPT_DIR}/share/applications/velo-md.desktop" "${APP_DIR}/velo-md.desktop"

for sz in 32 48 64 128 256 512; do
  src_icon="${SCRIPT_DIR}/share/icons/hicolor/${sz}x${sz}/apps/velo-md.png"
  if [ -f "$src_icon" ]; then
    install -Dm644 "$src_icon" "${ICON_ROOT}/${sz}x${sz}/apps/velo-md.png"
  fi
done

refresh_caches

echo "Installed Velo-MD to ${BIN_DIR}/velo-md"
if [ "$MODE" = "user" ]; then
  case ":${PATH}:" in
    *":${BIN_DIR}:"*) ;;
    *)
      echo "Note: add ${BIN_DIR} to your PATH to launch 'velo-md' from terminal."
      ;;
  esac
fi
