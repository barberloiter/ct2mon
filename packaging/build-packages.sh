#!/usr/bin/env bash
set -euo pipefail

PROJECT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
PACKAGING_DIR="${PROJECT_DIR}/packaging"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "${PROJECT_DIR}/Cargo.toml" | head -n1)"
OUT_DIR="${1:-${PROJECT_DIR}/dist}"
ARCH="amd64"
TAR_NAME="ct2mon-${VERSION}-linux-x86_64"
STAGE_DIR="${OUT_DIR}/.stage"
TAR_ROOT="${STAGE_DIR}/${TAR_NAME}"
DEB_ROOT="${STAGE_DIR}/deb"

if [ -z "${VERSION}" ]; then
    echo "Could not read version from Cargo.toml" >&2
    exit 1
fi

mkdir -p "${OUT_DIR}"
rm -rf "${STAGE_DIR}"
mkdir -p "${TAR_ROOT}/share/applications" \
         "${TAR_ROOT}/share/icons/hicolor/scalable/apps" \
         "${DEB_ROOT}/DEBIAN" \
         "${DEB_ROOT}/usr/bin" \
         "${DEB_ROOT}/usr/share/applications" \
         "${DEB_ROOT}/usr/share/icons/hicolor/scalable/apps" \
         "${DEB_ROOT}/usr/share/doc/ct2mon"

echo "==> Building ct2mon ${VERSION}"
cargo build --release --manifest-path "${PROJECT_DIR}/Cargo.toml"

install -m 755 "${PROJECT_DIR}/target/release/ct2mon" "${TAR_ROOT}/ct2mon"
install -m 755 "${PACKAGING_DIR}/ct2mon-launch" "${TAR_ROOT}/ct2mon-launch"
install -m 755 "${PACKAGING_DIR}/install.sh" "${TAR_ROOT}/install.sh"
install -m 644 "${PACKAGING_DIR}/config.example.json" "${TAR_ROOT}/config.example.json"
install -m 644 "${PACKAGING_DIR}/ct2mon.desktop" \
    "${TAR_ROOT}/share/applications/ct2mon.desktop"
install -m 644 "${PACKAGING_DIR}/ct2mon.svg" \
    "${TAR_ROOT}/share/icons/hicolor/scalable/apps/ct2mon.svg"

install -m 755 "${PROJECT_DIR}/target/release/ct2mon" "${DEB_ROOT}/usr/bin/ct2mon"
install -m 755 "${PACKAGING_DIR}/ct2mon-launch" "${DEB_ROOT}/usr/bin/ct2mon-launch"
install -m 644 "${PACKAGING_DIR}/ct2mon.desktop" \
    "${DEB_ROOT}/usr/share/applications/ct2mon.desktop"
install -m 644 "${PACKAGING_DIR}/ct2mon.svg" \
    "${DEB_ROOT}/usr/share/icons/hicolor/scalable/apps/ct2mon.svg"
install -m 644 "${PACKAGING_DIR}/config.example.json" \
    "${DEB_ROOT}/usr/share/doc/ct2mon/config.example.json"

echo "==> Creating tar.gz"
tar -C "${STAGE_DIR}" -czf "${OUT_DIR}/${TAR_NAME}.tar.gz" "${TAR_NAME}"

if command -v dpkg-deb >/dev/null 2>&1; then
    echo "==> Creating .deb"
    INSTALLED_SIZE="$(du -sk "${DEB_ROOT}/usr" | awk '{print $1}')"
    cat > "${DEB_ROOT}/DEBIAN/control" <<EOF
Package: ct2mon
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${ARCH}
Installed-Size: ${INSTALLED_SIZE}
Depends: libc6 (>= 2.39), libgcc-s1
Recommends: iproute2, network-manager
Maintainer: ct2mon <noreply@localhost>
Description: terminal monitor for Linux hardware and token throughput
 ct2mon is a low-overhead TUI that shows CPU, memory, swap, disk,
 network and GPU usage, plus translation token rates from a backend
 exposing GET /stats. Dashboard panels and layout are configured in
 ~/.config/ct2mon/config.json.
EOF
    cat > "${DEB_ROOT}/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t /usr/share/icons/hicolor || true
fi
exit 0
EOF
    cat > "${DEB_ROOT}/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t /usr/share/icons/hicolor || true
fi
exit 0
EOF
    chmod 755 "${DEB_ROOT}/DEBIAN/postinst" "${DEB_ROOT}/DEBIAN/postrm"
    dpkg-deb --build --root-owner-group "${DEB_ROOT}" \
        "${OUT_DIR}/ct2mon_${VERSION}_${ARCH}.deb" >/dev/null
else
    echo "dpkg-deb not found; skipped .deb" >&2
fi

rm -rf "${STAGE_DIR}"
(
    cd "${OUT_DIR}"
    sha256sum *.tar.gz *.deb 2>/dev/null > SHA256SUMS || true
)

echo
echo "Artifacts in ${OUT_DIR}:"
ls -lh "${OUT_DIR}"
