#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NO_BUILD=0
for arg in "$@"; do
  if [[ "$arg" == "--no-build" ]]; then
    NO_BUILD=1
  fi
done

if [[ "$NO_BUILD" -eq 0 && -f "$REPO_ROOT/Cargo.toml" ]]; then
  echo "==> Building release binaries (cargo build --release)..."
  (cd "$REPO_ROOT" && cargo build --release)
fi

if [[ -x "$REPO_ROOT/target/release/dji-mic" && -x "$REPO_ROOT/target/release/dji-mic-tray" ]]; then
  BIN_CLI="$REPO_ROOT/target/release/dji-mic"
  BIN_TRAY="$REPO_ROOT/target/release/dji-mic-tray"
elif [[ -x "$REPO_ROOT/bin/dji-mic" && -x "$REPO_ROOT/bin/dji-mic-tray" ]]; then
  BIN_CLI="$REPO_ROOT/bin/dji-mic"
  BIN_TRAY="$REPO_ROOT/bin/dji-mic-tray"
else
  echo "Error: Release binaries not found in $REPO_ROOT/target/release/ or $REPO_ROOT/bin/. Run 'cargo build --release' first." >&2
  exit 1
fi

APP_SHARE="$HOME/.local/share/dji-mic-mini-kde"
mkdir -p "$HOME/.local/bin" \
         "$APP_SHARE/qml" \
         "$APP_SHARE/assets" \
         "$HOME/.local/share/applications" \
         "$HOME/.local/share/knotifications6" \
         "$HOME/.local/share/icons/hicolor/256x256/apps" \
         "$HOME/.local/share/icons/hicolor/64x64/apps" \
         "$HOME/.config/systemd/user"

install -Dm755 "$BIN_CLI" "$HOME/.local/bin/dji-mic"
install -Dm755 "$BIN_TRAY" "$HOME/.local/bin/dji-mic-tray"

install -Dm644 "$REPO_ROOT"/qml/*.qml -t "$APP_SHARE/qml/"
if [[ -f "$REPO_ROOT/70-dji-mic.rules" ]]; then
  install -Dm644 "$REPO_ROOT/70-dji-mic.rules" "$APP_SHARE/70-dji-mic.rules"
fi
rm -f "$APP_SHARE/99-dji-mic.rules"
if [[ -f "$REPO_ROOT/assets/dji-mic-tray.png" ]]; then
  install -Dm644 "$REPO_ROOT/assets/dji-mic-tray.png" "$APP_SHARE/assets/dji-mic-tray.png"
  install -Dm644 "$REPO_ROOT/assets/dji-mic-tray.png" "$HOME/.local/share/icons/hicolor/256x256/apps/dji-mic-tray.png"
  install -Dm644 "$REPO_ROOT/assets/dji-mic-tray.png" "$HOME/.local/share/icons/hicolor/64x64/apps/dji-mic-tray.png"
fi

# Install desktop entry preserving all 14 [Desktop Action] global shortcuts & notifyrc config
install -Dm644 "$REPO_ROOT/packaging/dji-mic-tray.desktop" "$HOME/.local/share/applications/dji-mic-tray.desktop"
# GNOME/systemd app launches don't always include ~/.local/bin in PATH.
sed -i "s|^Exec=dji-mic-tray|Exec=$HOME/.local/bin/dji-mic-tray|g" \
  "$HOME/.local/share/applications/dji-mic-tray.desktop"
install -Dm644 "$REPO_ROOT/packaging/dji-mic-tray.notifyrc" "$HOME/.local/share/knotifications6/dji-mic-tray.notifyrc"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$HOME/.local/share/applications" >/dev/null 2>&1 || true
fi

install -Dm644 "$REPO_ROOT/systemd/dji-mic-tray.service" "$HOME/.config/systemd/user/dji-mic-tray.service"
rm -f "$HOME/.config/systemd/user/default.target.wants/dji-mic-tray.service"

# High-quality Bluetooth LC3plus 48 kHz virtual microphone (PipeWire pipe-tunnel)
PIPE_PATH="$APP_SHARE/dji-mic-48k.pipe"
if [[ ! -p "$PIPE_PATH" ]]; then
  rm -f "$PIPE_PATH"
  mkfifo -m 600 "$PIPE_PATH"
fi
mkdir -p "$HOME/.config/pipewire/pipewire.conf.d"
sed "s|@PIPE_PATH@|$PIPE_PATH|g" "$REPO_ROOT/packaging/60-dji-mic-48k.conf.in" \
  > "$HOME/.config/pipewire/pipewire.conf.d/60-dji-mic-48k.conf"
install -Dm644 "$REPO_ROOT/systemd/dji-mic-bt-audio.service" "$HOME/.config/systemd/user/dji-mic-bt-audio.service"

systemctl --user daemon-reload
systemctl --user enable dji-mic-tray.service >/dev/null 2>&1 || true
systemctl --user restart dji-mic-tray.service
systemctl --user enable dji-mic-bt-audio.service >/dev/null 2>&1 || true
systemctl --user restart dji-mic-bt-audio.service

echo "[OK] Installed release binaries, modular QML UI, desktop shortcuts, notifyrc, and restarted dji-mic-tray.service + dji-mic-bt-audio.service."

VIRTUAL_SOURCE_NAME="DJI Mic Mini 2 (Bluetooth 48 kHz)"
WPCTL_STATUS=""
if command -v wpctl >/dev/null 2>&1; then
  WPCTL_STATUS=$(wpctl status 2>/dev/null || true)
fi
if [[ -n "$WPCTL_STATUS" ]] && grep -Fq "$VIRTUAL_SOURCE_NAME" <<<"$WPCTL_STATUS"; then
  SRC_LINE=$(grep -F "$VIRTUAL_SOURCE_NAME" <<<"$WPCTL_STATUS" | head -n 1 || true)
  SRC_ID=$(awk '{for (i = 1; i <= NF; i++) if ($i ~ /^[0-9]+\.$/) {gsub(/\./, "", $i); print $i; exit}}' <<<"$SRC_LINE")
  if [[ -n "$SRC_ID" ]]; then
    wpctl set-default "$SRC_ID" >/dev/null 2>&1 || true
    echo "[OK] Set default microphone to $VIRTUAL_SOURCE_NAME (node $SRC_ID)."
  fi
else
  echo "Note: restart PipeWire once so the 48 kHz virtual source appears:"
  echo "      systemctl --user restart pipewire pipewire-pulse wireplumber"
  echo "      (then select '$VIRTUAL_SOURCE_NAME' as your input; it will be set as default by the next install run)"
fi
