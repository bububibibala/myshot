#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT_DIR"

export PATH="$HOME/.cargo/bin:$PATH"

VERSION="$(grep -m1 '^version = ' Cargo.toml | sed -E 's/version = "(.*)"/\1/')"
ARCH="amd64"
DIST_DIR="$ROOT_DIR/dist"

echo "[1/4] Building release binaries (v${VERSION})..."
cargo build --release --workspace

rm -rf "$DIST_DIR"
mkdir -p "$DIST_DIR"

echo "[2/4] Packaging Debian package (.deb)..."
DEB_ROOT="$DIST_DIR/deb-stage"
mkdir -p \
  "$DEB_ROOT/DEBIAN" \
  "$DEB_ROOT/usr/bin" \
  "$DEB_ROOT/usr/share/applications" \
  "$DEB_ROOT/usr/share/icons/hicolor/scalable/apps"

install -m 755 target/release/myshot "$DEB_ROOT/usr/bin/myshot"
install -m 755 target/release/myshot-ui "$DEB_ROOT/usr/bin/myshot-ui"
install -m 644 assets/myshot.svg "$DEB_ROOT/usr/share/icons/hicolor/scalable/apps/myshot.svg"

cat > "$DEB_ROOT/usr/share/applications/myshot.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=MyShot
GenericName=Screenshot Tool
Comment=Lightweight Rust screenshot tool for Ubuntu X11
Exec=/usr/bin/myshot daemon
Icon=myshot
Terminal=false
Categories=Graphics;Utility;
Keywords=screenshot;capture;pin;scroll;
EOF

INSTALLED_SIZE="$(du -sk "$DEB_ROOT/usr" | awk '{print $1}')"

cat > "$DEB_ROOT/DEBIAN/control" <<EOF
Package: myshot
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${ARCH}
Installed-Size: ${INSTALLED_SIZE}
Depends: libc6, libdbus-1-3, libgtk-3-0t64 | libgtk-3-0, libcairo2, libpango-1.0-0, libpangocairo-1.0-0
Recommends: xclip, wl-clipboard, gstreamer1.0-pipewire, gstreamer1.0-tools
Maintainer: MyShot Contributors
Description: Lightweight Ubuntu X11 & GNOME Wayland screenshot tool written in Rust
 MyShot is a fast, low-memory screenshot utility inspired by QQ Screenshot.
 Supports both X11 and Ubuntu GNOME Wayland with automatic session detection.
 Features include smart window/fullscreen detection, freeform capture,
 full annotation toolbar (with CJK text input), manual vertical scrolling
 capture with sticky bar removal, and always-on-top pinned screenshots
 with click-through mode and secondary annotation.
EOF

DEB_FILE="$DIST_DIR/myshot_${VERSION}_${ARCH}.deb"
dpkg-deb --build --root-owner-group "$DEB_ROOT" "$DEB_FILE"
rm -rf "$DEB_ROOT"

echo "[3/4] Packaging portable tarball (.tar.gz)..."
TAR_NAME="myshot-${VERSION}-linux-x86_64"
TAR_STAGE="$DIST_DIR/$TAR_NAME"
mkdir -p "$TAR_STAGE"
install -m 755 target/release/myshot "$TAR_STAGE/myshot"
install -m 755 target/release/myshot-ui "$TAR_STAGE/myshot-ui"
install -m 644 assets/myshot.svg "$TAR_STAGE/myshot.svg"
install -m 644 README.md "$TAR_STAGE/README.md"
install -m 644 LICENSE "$TAR_STAGE/LICENSE"

cat > "$TAR_STAGE/install.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
SRC_DIR="$(cd "$(dirname "$0")" && pwd)"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"
install -m 755 "$SRC_DIR/myshot" "$BIN_DIR/myshot"
install -m 755 "$SRC_DIR/myshot-ui" "$BIN_DIR/myshot-ui"
install -m 644 "$SRC_DIR/myshot.svg" "$ICON_DIR/myshot.svg"

cat > "$APP_DIR/myshot.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=MyShot
GenericName=Screenshot Tool
Comment=Lightweight Rust screenshot tool for Ubuntu X11
Exec=${BIN_DIR}/myshot daemon
Icon=myshot
Terminal=false
Categories=Graphics;Utility;
DESKTOP

echo "MyShot 已安装至 ${BIN_DIR}"
echo "运行方式: ${BIN_DIR}/myshot daemon &"
EOF
chmod +x "$TAR_STAGE/install.sh"

tar -C "$DIST_DIR" -czf "$DIST_DIR/${TAR_NAME}.tar.gz" "$TAR_NAME"
rm -rf "$TAR_STAGE"

echo "[4/4] Generating SHA256SUMS.txt..."
(
  cd "$DIST_DIR"
  sha256sum "myshot_${VERSION}_${ARCH}.deb" "${TAR_NAME}.tar.gz" > SHA256SUMS.txt
)

echo "Done! Release artifacts:"
ls -lh "$DIST_DIR"
