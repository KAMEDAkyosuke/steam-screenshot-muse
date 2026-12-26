#!/bin/bash
# Stops steam-screenshot-muse and removes it, its settings, its queue and its
# pairing (the gadget's tokens). The gadget stays listed in the Muse app:
# remove it there.
#
#   curl -fsSL https://raw.githubusercontent.com/KAMEDAkyosuke/steam-screenshot-muse/main/uninstall.sh | bash

set -u

NAME="steam-screenshot-muse"

systemctl --user disable --now "$NAME.service" >/dev/null 2>&1
rm -f "${HOME}/.config/systemd/user/$NAME.service"
systemctl --user daemon-reload >/dev/null 2>&1
rm -f "${HOME}/.local/bin/$NAME"
rm -rf "${HOME}/.local/lib/$NAME"
rm -rf "${XDG_CACHE_HOME:-$HOME/.cache}/$NAME"
rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/$NAME"
rm -rf "${HOME}/.config/$NAME"

echo "$NAME has been removed."
echo "The gadget is still listed in the Muse app (Settings > Devices); remove it there."
