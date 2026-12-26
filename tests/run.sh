#!/bin/sh
# All tests, with the fake Muse and the fake BlueZ, inside rust:alpine (it installs packages):
#
#   podman run --rm -v "$PWD:/src:ro" docker.io/library/rust:alpine sh /src/tests/run.sh
#
# On a Mac, Apple's `container` takes the same arguments. To make the next run
# faster, keep /target, /venv and /usr/local/cargo/registry in volumes.
set -eu
SDK="git+https://github.com/meta/muse-gadget-sdk@1c26f960#subdirectory=linux"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/target}" FAKE_MUSE=127.0.0.1:8765 FAKE_API=http://127.0.0.1:8766
apk add -q musl-dev git python3 py3-pip py3-cryptography py3-dbus py3-gobject3 dbus
cd /src
cargo test --locked --no-run &
build=$!
[ -x /venv/bin/python ] || python3 -m venv --system-site-packages /venv
/venv/bin/python -c "import musegadget" 2>/dev/null || /venv/bin/pip install -q "$SDK"
wait "$build"
/venv/bin/python tests/fake_muse.py 8765 &
muse=$!
# A D-Bus of its own in place of the system's.
cat >/tmp/bus.conf <<X
<busconfig><listen>unix:path=/tmp/bus</listen><auth>EXTERNAL</auth><policy context="default">
<allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy></busconfig>
X
export DBUS_SYSTEM_BUS_ADDRESS=unix:path=/tmp/bus
dbus-daemon --config-file=/tmp/bus.conf --nofork &
bus=$!
sleep 1
/venv/bin/python tests/fake_bluez.py 8766 &
bluez=$!
# Else they keep the output open.
trap 'kill "$muse" "$bus" "$bluez" 2>/dev/null' EXIT
sleep 2
timeout 120 cargo test --locked -- --include-ignored
wait "$bluez"
