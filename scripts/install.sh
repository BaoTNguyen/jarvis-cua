#!/usr/bin/env bash
set -euo pipefail

# One-command installer for Jarvis CUA (Linux & macOS)
# Builds `jarvis-live` + `jarvis-mcp`, installs them to ~/.local/bin, and registers
# a native desktop app launcher (.desktop on Linux, ~/Applications/Jarvis CUA.app on macOS).
# Pass `--autostart` on Linux to also launch quietly on login.

AUTOSTART=0
for arg in "$@"; do
  if [ "$arg" = "--autostart" ]; then
    AUTOSTART=1
  fi
done

REPO_DIR="$(cd "$(dirname "$0")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
mkdir -p "$BIN_DIR"

echo "[jarvis-cua] Building release binaries (jarvis-live + jarvis-mcp)..."
(cd "$REPO_DIR" && cargo build -p jarvis-live -p jarvis-mcp --release)

install -m 755 "$REPO_DIR/target/release/jarvis-live" "$BIN_DIR/jarvis-live"
install -m 755 "$REPO_DIR/target/release/jarvis-mcp"  "$BIN_DIR/jarvis-mcp"
echo "[jarvis-cua] Installed binaries -> $BIN_DIR/jarvis-live, $BIN_DIR/jarvis-mcp"

OS="$(uname -s)"
if [ "$OS" = "Linux" ]; then
  APP_DIR="${HOME}/.local/share/applications"
  mkdir -p "$APP_DIR"
  DESKTOP_FILE="$APP_DIR/jarvis-cua.desktop"
  cat > "$DESKTOP_FILE" <<EOF
[Desktop Entry]
Type=Application
Name=Jarvis CUA
Comment=Native Voice & Computer-Use Control Panel + Flame Graph History
Exec=$BIN_DIR/jarvis-live
Path=$REPO_DIR
Terminal=false
Categories=Utility;Development;
StartupWMClass=Jarvis CUA
EOF
  chmod 644 "$DESKTOP_FILE"
  echo "[jarvis-cua] Registered Linux App Launcher -> $DESKTOP_FILE"

  if [ "$AUTOSTART" -eq 1 ]; then
    AUTO_DIR="${HOME}/.config/autostart"
    mkdir -p "$AUTO_DIR"
    cp "$DESKTOP_FILE" "$AUTO_DIR/jarvis-cua.desktop"
    echo "[jarvis-cua] Enabled login autostart -> $AUTO_DIR/jarvis-cua.desktop"
  fi
elif [ "$OS" = "Darwin" ]; then
  APP_BUNDLE="${HOME}/Applications/Jarvis CUA.app"
  mkdir -p "$APP_BUNDLE/Contents/MacOS"
  cat > "$APP_BUNDLE/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Jarvis CUA</string>
  <key>CFBundleIdentifier</key><string>dev.jarvis-cua.live</string>
  <key>CFBundleExecutable</key><string>jarvis-live</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
  ln -sf "$BIN_DIR/jarvis-live" "$APP_BUNDLE/Contents/MacOS/jarvis-live"
  echo "[jarvis-cua] Created macOS App Bundle -> $APP_BUNDLE"
fi

echo ""
echo "[jarvis-cua] Initializing model config (if needed)..."
"$BIN_DIR/jarvis-live" init || true

echo ""
echo "[jarvis-cua] Done! Launch 'Jarvis CUA' from your App Launcher or run: jarvis-live"
echo "[jarvis-cua] To connect any MCP host agent (Claude Code, Cursor, Codex, Antigravity), run:"
echo "  jarvis-live mcp-config"
