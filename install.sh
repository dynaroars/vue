#!/bin/sh
set -eu

INSTALL_DIR="${VUE_INSTALL_DIR:-$HOME/.local/bin}"

SCRIPT_DIR=""
if [ -f "$0" ]; then
    SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
fi

if [ -z "$SCRIPT_DIR" ] || [ ! -f "${SCRIPT_DIR}/Cargo.toml" ]; then
    echo "vue: run install.sh from the vue repository" >&2
    exit 1
fi

if ! command -v cargo >/dev/null 2>&1; then
    echo "vue: cargo not found in PATH" >&2
    exit 1
fi

mkdir -p "$INSTALL_DIR"
TMP="${INSTALL_DIR}/.vue.install.$$"
trap 'rm -f "$TMP"' EXIT

echo "Building vue locally from ${SCRIPT_DIR}..."
(cd "$SCRIPT_DIR" && cargo build --release)
cp "${SCRIPT_DIR}/target/release/vue" "$TMP"
chmod +x "$TMP"
mv "$TMP" "${INSTALL_DIR}/vue"

echo "Installed vue to ${INSTALL_DIR}/vue"
"${INSTALL_DIR}/vue" -v

if [ "$(uname -s)" = "Linux" ]; then
    DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}"
    APP_DIR="${DATA_DIR}/applications"
    ICON_DIR="${DATA_DIR}/icons/hicolor/256x256/apps"
    if [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}${XDG_CURRENT_DESKTOP:-}" ] || [ -d "$APP_DIR" ]; then
        mkdir -p "$APP_DIR" "$ICON_DIR"
        if [ -f "${SCRIPT_DIR}/vue.png" ]; then
            cp "${SCRIPT_DIR}/vue.png" "${ICON_DIR}/vue.png"
            rm -f "${DATA_DIR}/icons/hicolor/scalable/apps/vue.svg"
            ICON_NAME="vue"
        else
            ICON_NAME="application-pdf"
        fi
        cat > "${APP_DIR}/vue.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=vue
GenericName=PDF Viewer
Comment=Minimal Wayland PDF viewer with SyncTeX support
Exec="${INSTALL_DIR}/vue" %f
Icon=${ICON_NAME}
Terminal=false
StartupWMClass=vue
MimeType=application/pdf;
Categories=Office;Viewer;
Keywords=pdf;viewer;synctex;wayland;vue;
EOF
        if command -v gtk-update-icon-cache >/dev/null 2>&1; then
            gtk-update-icon-cache -f -t "${DATA_DIR}/icons/hicolor" 2>/dev/null || true
        fi
        if command -v update-desktop-database >/dev/null 2>&1; then
            update-desktop-database "$APP_DIR" 2>/dev/null || true
        fi
        if command -v kbuildsycoca6 >/dev/null 2>&1; then
            kbuildsycoca6 2>/dev/null || true
        fi
        echo "Installed desktop launcher to ${APP_DIR}/vue.desktop"
    fi
fi

case ":${PATH}:" in
    *":${INSTALL_DIR}:"*)
        echo "Ready! Run: vue [file.pdf]"
        ;;
    *)
        echo ""
        echo "Add ${INSTALL_DIR} to your PATH to run 'vue' directly:"
        echo "  bash/zsh: export PATH=\"\$HOME/.local/bin:\$PATH\""
        echo "  fish:     fish_add_path \$HOME/.local/bin"
        ;;
esac
