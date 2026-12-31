#!/usr/bin/env bash
# Install the ss-oled suite binaries to ~/.local/bin — the ONE defined
# location the systemd unit and the autostart entry point at. Run this after
# every rebuild that should reach the running suite; the repo checkout can
# live anywhere because nothing downstream references its path.
set -euo pipefail

REPO="$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)"
cd "$REPO"

cargo build --release --features "hotkeys sysinfo image weather custom lyrics"

BIN_DIR="${HOME}/.local/bin"
mkdir -p "$BIN_DIR"
for b in ss-oled ss-oled-tray ss-oled-gui; do
    rm -f "$BIN_DIR/$b"                       # also clears stale symlinks
    install -m 0755 "target/release/$b" "$BIN_DIR/$b"
done

# The launcher script resolves the repo from its own location, so it stays a
# symlink INTO the checkout (recreate it if the repo moves).
ln -sfn "$REPO/scripts/ss-oled" "$BIN_DIR/ss-oled-suite"

echo "installed:"
ls -l "$BIN_DIR"/ss-oled "$BIN_DIR"/ss-oled-tray "$BIN_DIR"/ss-oled-gui "$BIN_DIR"/ss-oled-suite
