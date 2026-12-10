#!/bin/sh
# Instala Midulive para el usuario actual en Linux:
#   ~/.local/bin/midulive, icono y entrada de menú.
# Uso: ./scripts/install-linux.sh [--debug]
set -eu
cd "$(dirname "$0")/.."

PROFILE=release
if [ "${1:-}" = "--debug" ]; then PROFILE=debug; fi

cargo build --profile "$PROFILE"
BIN="target/$PROFILE/midulive"

install_dir="$HOME/.local/bin"
icon_dir="$HOME/.local/share/icons/hicolor/256x256/apps"
apps_dir="$HOME/.local/share/applications"
mkdir -p "$install_dir" "$icon_dir" "$apps_dir"
install -m 755 "$BIN" "$install_dir/midulive"
install -m 644 docs/icon.png "$icon_dir/midulive.png"

cat >"$apps_dir/midulive.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Midulive
Comment=Go live everywhere at once
Exec=$install_dir/midulive
Icon=midulive
Terminal=false
Categories=AudioVideo;Video;
Keywords=stream;obs;rtmp;twitch;youtube;
EOF

if command -v update-desktop-database >/dev/null 2>&1; then
	update-desktop-database "$apps_dir" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
	gtk-update-icon-cache -f -t "$HOME/.local/share/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "Instalado: $install_dir/midulive"
echo "Entrada de menú: $apps_dir/midulive.desktop"
echo "Asegúrate de que $install_dir está en PATH."
