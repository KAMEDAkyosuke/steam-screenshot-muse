#!/bin/bash
# Builds steam-screenshot-muse (in a Rust container, with podman), installs
# it into ~/.local, pairs it with the Muse app over this machine's Bluetooth
# and starts it as a systemd user service.
#
#   curl -fsSL https://raw.githubusercontent.com/KAMEDAkyosuke/steam-screenshot-muse/main/install.sh | bash
#   curl -fsSL .../install.sh | bash -s -- --side-chat
#   or, from a checkout:  ./install.sh [OPTIONS]
#
# --side-chat       send to a new side chat instead of the main chat.
# --side-chat=per-game
#                   send to a side chat for each game.
# --bluez-config    for an Android phone: change BlueZ's settings while
#                   pairing, with sudo.
# --sdk-token FILE  read the SDK token from FILE instead of asking for it.
# --pairing FILE    do not pair, but use a pairing record made with
#                   muse-gadget-esp32's pair-linux firmware. It is MOVED into
#                   place, not copied.
#
# Run it again to update; the pairing and the settings are kept.

set -euo pipefail

NAME="steam-screenshot-muse"
REPO_RAW="https://raw.githubusercontent.com/KAMEDAkyosuke/$NAME/main"
PREFIX="${HOME}/.local"
LIB="$PREFIX/lib/$NAME"
# The unit file reads its settings from here (%h/.config/...), so this ignores
# XDG_CONFIG_HOME.
CONFIG_DIR="${HOME}/.config/$NAME"
CONFIG="$CONFIG_DIR/config.env"
UNIT_DIR="${HOME}/.config/systemd/user"

usage() { echo "usage: install.sh [--side-chat[=per-game]] [--bluez-config] [--sdk-token FILE] [--pairing FILE]" >&2; }
die() { echo "$NAME: $*" >&2; exit 1; }

pairing=""
pair_options=()
side_chat=""
while (($#)); do
    case "$1" in
        --pairing) [[ $# -ge 2 ]] || { usage; exit 2; }; pairing="$2"; shift 2 ;;
        --pairing=*) pairing="${1#*=}"; shift ;;
        --side-chat) side_chat=one; shift ;;
        --side-chat=per-game) side_chat=per-game; shift ;;
        --bluez-config) pair_options+=("$1"); shift ;;
        --sdk-token) [[ $# -ge 2 ]] || { usage; exit 2; }; pair_options+=("$1" "$2"); shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) usage; exit 2 ;;
    esac
done

for c in podman systemctl curl sha256sum; do
    command -v "$c" >/dev/null || die "$c is required"
done

# --- the pairing --------------------------------------------------------------
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/$NAME"
pair=0
if [[ -z "$pairing" && ! -f "$STATE_DIR/pairing.json" ]]; then
    pair=1
    # Better now than after the build.
    if [[ " ${pair_options[*]} " != *" --sdk-token "* ]] && ! { : </dev/tty; } 2>/dev/null; then
        die "not paired, and no terminal to ask for the SDK token: run again with --sdk-token FILE"
    fi
fi
[[ -z "$pairing" || -f "$pairing" ]] || die "no such file: $pairing"

# --- files -------------------------------------------------------------------
# Use the files next to this script only when it runs from a checkout, not
# when piped from curl (the current directory could contain anything).
src_dir=""
if [[ -n "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]}" ]]; then
    src_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fi
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
# The program's sources, built here into bin/steam-screenshot-muse.
SOURCES=(
    "Cargo.toml"
    "Cargo.lock"
    "src/gamescope.rs"
    "src/main.rs"
    "src/api.rs"
    "src/bluetooth.rs"
    "src/bluez_config.rs"
    "src/chats.rs"
    "src/muse.rs"
    "src/network.rs"
    "src/noise.rs"
    "src/pair.rs"
    "src/pairing.rs"
    "src/picture.rs"
    "src/protocol.rs"
    "src/queue.rs"
    "src/sender.rs"
    "src/session.rs"
    "src/setup.rs"
    "src/shutdown.rs"
    "src/steam.rs"
    "src/watch.rs"
)
for f in "${SOURCES[@]}" "lib/build.sh" "$NAME.service"; do
    mkdir -p "$tmp/$(dirname "$f")"
    if [[ -n "$src_dir" && -f "$src_dir/$f" ]]; then
        cp "$src_dir/$f" "$tmp/$f"
    else
        curl -fsSL "$REPO_RAW/$f" -o "$tmp/$f"
    fi
done
install -D -m 755 "$tmp/lib/build.sh" "$LIB/build.sh"

# The program is built only when its sources changed.
want="$(cd "$tmp" && sha256sum "${SOURCES[@]}" | sha256sum | cut -d" " -f1)"
if [[ -x "$LIB/$NAME" && "$(cat "$LIB/BUILD_VERSION" 2>/dev/null)" == "$want" ]]; then
    echo "The program is up to date."
else
    echo "Building the program. This takes a few minutes and downloads about 1 GB (removed afterwards)."
    "$LIB/build.sh" "$tmp" "$LIB" || die "the program could not be built"
    echo "$want" >"$LIB/BUILD_VERSION"
fi
mkdir -p "$PREFIX/bin"
ln -sf "$LIB/$NAME" "$PREFIX/bin/$NAME"
install -D -m 644 "$tmp/$NAME.service" "$UNIT_DIR/$NAME.service"

mkdir -p "$CONFIG_DIR"
if [[ ! -f "$CONFIG" ]]; then
    cat >"$CONFIG" <<EOF
# Settings of $NAME. After editing, run:
#   systemctl --user restart $NAME

# Text sent with each screenshot; {game} and {time} are replaced. Muse reads
# it as your message, so it can also say what to do with the picture.
#MESSAGE_FORMAT="Screenshot from {game}, taken {time}"

# The chat to send to:
#   main      the main chat
#   per-game  a side chat for each game
#   a UUID    that side chat; a new one starts a new side chat with the first
#             message
#MUSE_SESSION_ID=main

# 1 to delete each screenshot (and its thumbnail) from this machine once it
# has been sent. Steam's Media view then keeps a broken placeholder for it,
# even after a restart: https://github.com/ValveSoftware/steam-for-linux/issues/11772
#DELETE_AFTER_SEND=0

# Steam's data folder, if it is not found by itself.
#STEAM_DIR=$HOME/.local/share/Steam
EOF
fi
if [[ -n "$side_chat" ]]; then
    # The last one counts, as for systemd.
    current="$(sed -n 's/^MUSE_SESSION_ID=//p' "$CONFIG" | tail -n 1 | tr -d "\"' ")"
    case "${current,,}" in
        ""|main) current=main ;;
        per-game) current=per-game ;;
        *) current=one ;;
    esac
    if [[ "$current" == "$side_chat" ]]; then
        echo "Keeping the side chat setting in $CONFIG."
    else
        [[ "$side_chat" == per-game ]] && value=per-game || value="$(cat /proc/sys/kernel/random/uuid)"
        # The old setting stays as a comment. $a\ ends the last line, if it is not ended.
        sed -i --follow-symlinks -e 's/^MUSE_SESSION_ID=/#&/' -e '$a\' "$CONFIG"
        printf 'MUSE_SESSION_ID=%s\n' "$value" >>"$CONFIG"
    fi
fi

if [[ -n "$pairing" ]]; then
    "$PREFIX/bin/$NAME" import "$pairing" || die "the pairing record could not be used"
elif ((pair)); then
    "$PREFIX/bin/$NAME" pair "${pair_options[@]}" ||
        die "not paired. The program is installed: run this again to try again"
fi
# Asks Muse for the gadget's VM; sends nothing to the chat.
"$PREFIX/bin/$NAME" check || echo "WARNING: Muse could not be reached with this pairing (see above)." >&2

# --- service -----------------------------------------------------------------
systemctl --user daemon-reload
systemctl --user enable "$NAME.service" >/dev/null
systemctl --user restart "$NAME.service"
sleep 1
if ! systemctl --user is-active --quiet "$NAME.service"; then
    journalctl --user -u "$NAME.service" -n 20 --no-pager >&2 || true
    die "the service did not start"
fi

echo
echo "Installed $NAME $("$PREFIX/bin/$NAME" version). It is running and starts with your session."
echo "New Steam screenshots will be sent to Muse."
echo
echo "To send a test message:  (set -a; . $CONFIG; set +a; $PREFIX/bin/$NAME test)"
echo "To see what it does:     journalctl --user -u $NAME -f"
