#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
MODE="user"
PREFIX=""
UNINSTALL=0

usage() {
    cat <<EOF
Usage: ./install.sh [--system] [--prefix DIR] [--uninstall]

  (no option)     install for the current user under ~/.local
  --system        install system-wide under /usr/local (requires root)
  --prefix DIR    install under a custom prefix (binary in DIR/bin)
  --uninstall     remove the installed binary, desktop entry and icon
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --system) MODE="system" ;;
        --prefix)
            shift
            [ "$#" -gt 0 ] || { echo "missing value for --prefix" >&2; exit 2; }
            PREFIX="$1"
            ;;
        --uninstall) UNINSTALL=1 ;;
        -h|--help) usage; exit 0 ;;
        *)
            echo "unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

if [ "$(uname -s)" != "Linux" ]; then
    echo "ct2mon only supports Linux." >&2
    exit 1
fi
if [ "$(uname -m)" != "x86_64" ]; then
    echo "This package is built for x86_64; current machine is $(uname -m)." >&2
    exit 1
fi

if [ "$MODE" = "system" ]; then
    if [ -z "$PREFIX" ]; then
        PREFIX="/usr/local"
    fi
    if [ "$(id -u)" -ne 0 ] && [ "$UNINSTALL" -eq 0 ]; then
        echo "System install requires root. Re-run with sudo." >&2
        exit 1
    fi
    DATA_DIR="/usr/share"
else
    if [ -z "$PREFIX" ]; then
        PREFIX="${HOME}/.local"
    fi
    DATA_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}"
fi

BIN_DIR="${PREFIX}/bin"
APP_DIR="${DATA_DIR}/applications"
ICON_DIR="${DATA_DIR}/icons/hicolor/scalable/apps"
CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/ct2mon"
CONFIG_FILE="${CONFIG_DIR}/config.json"

if [ "$UNINSTALL" -eq 1 ]; then
    rm -f "${BIN_DIR}/ct2mon"
    rm -f "${BIN_DIR}/ct2mon-launch"
    rm -f "${APP_DIR}/ct2mon.desktop"
    rm -f "${ICON_DIR}/ct2mon.svg"
    echo "Removed ct2mon from ${PREFIX}."
    echo "The user config was kept at ${CONFIG_FILE}."
    exit 0
fi

[ -x "${SCRIPT_DIR}/ct2mon" ] || {
    echo "ct2mon binary not found next to install.sh." >&2
    exit 1
}

install -d "${BIN_DIR}" "${APP_DIR}" "${ICON_DIR}"
install -m 755 "${SCRIPT_DIR}/ct2mon" "${BIN_DIR}/ct2mon"
install -m 755 "${SCRIPT_DIR}/ct2mon-launch" "${BIN_DIR}/ct2mon-launch"
install -m 644 "${SCRIPT_DIR}/share/applications/ct2mon.desktop" "${APP_DIR}/ct2mon.desktop"
install -m 644 "${SCRIPT_DIR}/share/icons/hicolor/scalable/apps/ct2mon.svg" "${ICON_DIR}/ct2mon.svg"

# Make the desktop launcher work even when ~/.local/bin is not on the session PATH.
sed -i "s|^Exec=.*|Exec=${BIN_DIR}/ct2mon-launch|" "${APP_DIR}/ct2mon.desktop"

if [ -n "${HOME:-}" ] && [ "${HOME}" != "/root" ]; then
    install -d "${CONFIG_DIR}"
    if [ ! -f "${CONFIG_FILE}" ]; then
        install -m 600 "${SCRIPT_DIR}/config.example.json" "${CONFIG_FILE}"
        echo "Created default config: ${CONFIG_FILE}"
    fi
fi

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q "${APP_DIR}" 2>/dev/null || true
fi
if command -v kbuildsycoca6 >/dev/null 2>&1; then
    kbuildsycoca6 --noincremental >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t "${DATA_DIR}/icons/hicolor" 2>/dev/null || true
fi

echo "Installed ct2mon to ${BIN_DIR}/ct2mon"
case ":${PATH}:" in
    *":${BIN_DIR}:"*) ;;
    *) echo "Add ${BIN_DIR} to PATH, or run ${BIN_DIR}/ct2mon directly." ;;
esac
echo "Launch it with: ct2mon"
