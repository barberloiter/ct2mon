#!/usr/bin/env bash
# Build distribution artifacts for ct2mon: AppImage, .deb and .rpm.
set -euo pipefail

PROJECT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
PACKAGING_DIR="${PROJECT_DIR}/packaging"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "${PROJECT_DIR}/Cargo.toml" | head -n1)"
OUT_DIR="${1:-${PROJECT_DIR}/dist}"
ARCH="amd64"
APPIMAGE_ARCH="x86_64"
APPIMAGE_NAME="ct2mon-${VERSION}-${APPIMAGE_ARCH}.AppImage"
DEB_NAME="ct2mon_${VERSION}_${ARCH}.deb"
RPM_NAME="ct2mon-${VERSION}-1.${APPIMAGE_ARCH}.rpm"

STAGE_DIR="${OUT_DIR}/.stage"
APP_DIR="${STAGE_DIR}/AppDir"
DEB_ROOT="${STAGE_DIR}/deb"
RPM_TOPDIR="${STAGE_DIR}/rpmbuild"

if [ -z "${VERSION}" ]; then
    echo "Could not read version from Cargo.toml" >&2
    exit 1
fi

mkdir -p "${OUT_DIR}"
rm -rf "${STAGE_DIR}"
mkdir -p "${OUT_DIR}" "${STAGE_DIR}"

# Remove the legacy .tar.gz artifact so dist/ only holds the supported formats.
rm -f "${OUT_DIR}"/ct2mon-*-linux-x86_64.tar.gz

# Drop artifacts of other versions: dist/ must contain exactly the packages of
# ${VERSION}, otherwise an upload would ship stale binaries.
find "${OUT_DIR}" -maxdepth 1 -type f \
    \( -name '*.AppImage' -o -name '*.deb' -o -name '*.rpm' \) \
    ! -name "${APPIMAGE_NAME}" ! -name "${DEB_NAME}" ! -name "${RPM_NAME}" -delete

echo "==> Building ct2mon ${VERSION}"
cargo build --release --manifest-path "${PROJECT_DIR}/Cargo.toml"

install -m 755 "${PROJECT_DIR}/target/release/ct2mon" "${STAGE_DIR}/ct2mon"
install -m 755 "${PACKAGING_DIR}/ct2mon-launch" "${STAGE_DIR}/ct2mon-launch"
install -m 644 "${PACKAGING_DIR}/config.example.json" "${STAGE_DIR}/config.example.json"
install -m 644 "${PACKAGING_DIR}/ct2mon.desktop" "${STAGE_DIR}/ct2mon.desktop"
install -m 644 "${PACKAGING_DIR}/ct2mon.svg" "${STAGE_DIR}/ct2mon.svg"

# ---------------------------------------------------------------------------
# AppImage (AppDir + appimagetool)
# ---------------------------------------------------------------------------
build_appimage() {
    rm -rf "${APP_DIR}"
    mkdir -p "${APP_DIR}/usr/bin" \
             "${APP_DIR}/usr/share/applications" \
             "${APP_DIR}/usr/share/icons/hicolor/scalable/apps" \
             "${APP_DIR}/usr/share/doc/ct2mon"

    install -m 755 "${STAGE_DIR}/ct2mon" "${APP_DIR}/ct2mon"
    install -m 755 "${STAGE_DIR}/ct2mon-launch" "${APP_DIR}/ct2mon-launch"
    install -m 644 "${STAGE_DIR}/ct2mon.desktop" "${APP_DIR}/ct2mon.desktop"
    install -m 644 "${STAGE_DIR}/ct2mon.svg" "${APP_DIR}/ct2mon.svg"
    # appimagetool requires a raster .DirIcon: an SVG one is reported as an
    # error and will be refused in a future release. Render a PNG from the
    # scalable icon when a converter is available. The output file must carry a
    # .png name, otherwise converters guess the format from .DirIcon and just
    # copy the SVG.
    if command -v rsvg-convert >/dev/null 2>&1; then
        rsvg-convert -w 256 -h 256 -o "${APP_DIR}/ct2mon.png" "${STAGE_DIR}/ct2mon.svg"
    elif command -v convert >/dev/null 2>&1; then
        convert -background none -density 96 -resize 256x256 \
            "${STAGE_DIR}/ct2mon.svg" "${APP_DIR}/ct2mon.png"
    elif command -v inkscape >/dev/null 2>&1; then
        inkscape -w 256 -h 256 -o "${APP_DIR}/ct2mon.png" "${STAGE_DIR}/ct2mon.svg"
    else
        echo "no SVG rasteriser found; AppImage .DirIcon will stay an SVG" >&2
    fi
    if [ -f "${APP_DIR}/ct2mon.png" ]; then
        cp "${APP_DIR}/ct2mon.png" "${APP_DIR}/.DirIcon"
    else
        cp "${STAGE_DIR}/ct2mon.svg" "${APP_DIR}/.DirIcon"
    fi

    install -m 755 "${STAGE_DIR}/ct2mon" "${APP_DIR}/usr/bin/ct2mon"
    install -m 755 "${STAGE_DIR}/ct2mon-launch" "${APP_DIR}/usr/bin/ct2mon-launch"
    install -m 644 "${STAGE_DIR}/ct2mon.desktop" \
        "${APP_DIR}/usr/share/applications/ct2mon.desktop"
    install -m 644 "${STAGE_DIR}/ct2mon.svg" \
        "${APP_DIR}/usr/share/icons/hicolor/scalable/apps/ct2mon.svg"
    install -m 644 "${STAGE_DIR}/config.example.json" \
        "${APP_DIR}/usr/share/doc/ct2mon/config.example.json"

    cat > "${APP_DIR}/AppRun" <<'EOF'
#!/bin/sh
set -eu
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ "$#" -gt 0 ]; then
    exec "$HERE/ct2mon" "$@"
fi
exec "$HERE/ct2mon-launch"
EOF
    chmod 755 "${APP_DIR}/AppRun"

    local tool=""
    local cache_dir="${XDG_CACHE_HOME:-${HOME}/.cache}/ct2mon-build-tools"
    # appimagetool downloads its runtime payload from a GitHub release on every
    # run, which fails whenever that CDN is unreachable. A cached runtime is
    # passed with --runtime-file instead, so packaging stays reproducible.
    local runtime_args=()
    local runtime="${cache_dir}/runtime-x86_64"
    if [ ! -f "${runtime}" ]; then
        mkdir -p "${cache_dir}"
        if command -v curl >/dev/null 2>&1; then
            curl -fL --retry 3 -o "${runtime}" \
                "https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-x86_64" \
                || rm -f "${runtime}"
        fi
    fi
    if [ -f "${runtime}" ]; then
        runtime_args=(--runtime-file "${runtime}")
    else
        echo "no type2 runtime available; appimagetool will try to download it" >&2
    fi

    if command -v appimagetool >/dev/null 2>&1; then
        tool="$(command -v appimagetool)"
    else
        local cached="${cache_dir}/appimagetool-x86_64.AppImage"
        if [ ! -x "${cached}" ]; then
            echo "==> appimagetool not found; downloading it to ${cached}" >&2
            mkdir -p "${cache_dir}"
            if command -v curl >/dev/null 2>&1; then
                curl -fL --retry 3 -o "${cached}" \
                    "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage"
            elif command -v wget >/dev/null 2>&1; then
                wget -O "${cached}" \
                    "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage"
            else
                echo "appimagetool missing and neither curl nor wget is available; skipped AppImage" >&2
                echo "Install appimagetool manually and re-run, or use: sudo apt install appimagetool" >&2
                return 0
            fi
            chmod +x "${cached}"
        fi
        tool="${cached}"
    fi

    echo "==> Creating ${APPIMAGE_NAME}"
    ARCH="${APPIMAGE_ARCH}" "${tool}" --no-appstream "${runtime_args[@]}" \
        "${APP_DIR}" "${OUT_DIR}/${APPIMAGE_NAME}"
    chmod 755 "${OUT_DIR}/${APPIMAGE_NAME}"
}

if ! build_appimage; then
    echo "AppImage build failed; continuing with .deb and .rpm" >&2
fi

# ---------------------------------------------------------------------------
# .deb
# ---------------------------------------------------------------------------
if command -v dpkg-deb >/dev/null 2>&1; then
    echo "==> Creating ${DEB_NAME}"
    mkdir -p "${DEB_ROOT}/DEBIAN" \
             "${DEB_ROOT}/usr/bin" \
             "${DEB_ROOT}/usr/share/applications" \
             "${DEB_ROOT}/usr/share/icons/hicolor/scalable/apps" \
             "${DEB_ROOT}/usr/share/doc/ct2mon"

    install -m 755 "${STAGE_DIR}/ct2mon" "${DEB_ROOT}/usr/bin/ct2mon"
    install -m 755 "${STAGE_DIR}/ct2mon-launch" "${DEB_ROOT}/usr/bin/ct2mon-launch"
    install -m 644 "${STAGE_DIR}/ct2mon.desktop" \
        "${DEB_ROOT}/usr/share/applications/ct2mon.desktop"
    install -m 644 "${STAGE_DIR}/ct2mon.svg" \
        "${DEB_ROOT}/usr/share/icons/hicolor/scalable/apps/ct2mon.svg"
    install -m 644 "${STAGE_DIR}/config.example.json" \
        "${DEB_ROOT}/usr/share/doc/ct2mon/config.example.json"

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
 exposing GET /stats. Dashboard modules and layout are configured in
 ~/.config/ct2mon/config.json, or selected on the command line
 (ct2mon cpu, ct2mon token, ...).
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
        "${OUT_DIR}/${DEB_NAME}" >/dev/null
else
    echo "dpkg-deb not found; skipped .deb" >&2
    echo "Install it with: sudo apt install dpkg" >&2
fi

# ---------------------------------------------------------------------------
# .rpm (rpmbuild)
# ---------------------------------------------------------------------------
if command -v rpmbuild >/dev/null 2>&1; then
    echo "==> Creating ${RPM_NAME}"
    mkdir -p "${RPM_TOPDIR}/SOURCES" "${RPM_TOPDIR}/SPECS" \
             "${RPM_TOPDIR}/BUILD" "${RPM_TOPDIR}/BUILDROOT" \
             "${RPM_TOPDIR}/RPMS" "${RPM_TOPDIR}/SRPMS"

    install -m 755 "${STAGE_DIR}/ct2mon" "${RPM_TOPDIR}/SOURCES/ct2mon"
    install -m 755 "${STAGE_DIR}/ct2mon-launch" "${RPM_TOPDIR}/SOURCES/ct2mon-launch"
    install -m 644 "${STAGE_DIR}/ct2mon.desktop" "${RPM_TOPDIR}/SOURCES/ct2mon.desktop"
    install -m 644 "${STAGE_DIR}/ct2mon.svg" "${RPM_TOPDIR}/SOURCES/ct2mon.svg"
    install -m 644 "${STAGE_DIR}/config.example.json" \
        "${RPM_TOPDIR}/SOURCES/config.example.json"

    cat > "${RPM_TOPDIR}/SPECS/ct2mon.spec" <<EOF
Name:           ct2mon
Version:        ${VERSION}
Release:        1
Summary:        Terminal monitor for Linux hardware and token throughput
License:        MIT
BuildArch:      ${APPIMAGE_ARCH}
AutoReqProv:    no
Requires:       glibc >= 2.39
Requires:       libgcc
Recommends:     iproute
Recommends:     NetworkManager
Packager:       ct2mon <noreply@localhost>

%description
ct2mon is a low-overhead TUI that shows CPU, memory, swap, disk, network and
GPU usage, plus translation token rates from a backend exposing GET /stats.
Dashboard modules and their rows are configured in
~/.config/ct2mon/config.json, or selected on the command line
(ct2mon cpu, ct2mon token, ...).

%prep

%build

%install
install -Dm755 %{_sourcedir}/ct2mon %{buildroot}%{_bindir}/ct2mon
install -Dm755 %{_sourcedir}/ct2mon-launch %{buildroot}%{_bindir}/ct2mon-launch
install -Dm644 %{_sourcedir}/ct2mon.desktop %{buildroot}%{_datadir}/applications/ct2mon.desktop
install -Dm644 %{_sourcedir}/ct2mon.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/ct2mon.svg
install -Dm644 %{_sourcedir}/config.example.json %{buildroot}%{_docdir}/ct2mon/config.example.json

%post
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q %{_datadir}/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t %{_datadir}/icons/hicolor || true
fi

%postun
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q %{_datadir}/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t %{_datadir}/icons/hicolor || true
fi

%files
%{_bindir}/ct2mon
%{_bindir}/ct2mon-launch
%{_datadir}/applications/ct2mon.desktop
%{_datadir}/icons/hicolor/scalable/apps/ct2mon.svg
%{_docdir}/ct2mon/config.example.json
EOF

    rpmbuild --define "_topdir ${RPM_TOPDIR}" -bb \
        "${RPM_TOPDIR}/SPECS/ct2mon.spec" >/dev/null
    find "${RPM_TOPDIR}/RPMS" -name '*.rpm' -exec cp -f {} "${OUT_DIR}/${RPM_NAME}" \;
else
    echo "rpmbuild not found; skipped .rpm" >&2
    echo "Install it with: sudo apt install rpm" >&2
fi

rm -rf "${STAGE_DIR}"
(
    cd "${OUT_DIR}"
    sha256sum *.AppImage *.deb *.rpm 2>/dev/null > SHA256SUMS || true
)

echo
echo "Artifacts in ${OUT_DIR}:"
ls -lh "${OUT_DIR}"
