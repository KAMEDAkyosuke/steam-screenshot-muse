# steam-screenshot-muse

**Take a screenshot in a game on your Steam Deck or Steam Machine, and it is sent to your Muse automatically.**

It watches the folder where Steam saves screenshots and sends each new one, with the game's name and the time, to Muse's chat, as a [Muse gadget](https://gadgets.muse.ai). Screenshots taken offline are sent when the connection is back. It runs in the background in both Gaming Mode and Desktop Mode.

It is [steam-screenshot-discord](https://github.com/KAMEDAkyosuke/steam-screenshot-discord) with Muse in place of Discord.

> [!NOTE]
> This is an unofficial tool. It is not affiliated with Valve or Meta. The Muse Gadget SDK it follows can change or stop working without notice.

## Requirements

| | |
|---|---|
| System | SteamOS (Steam Deck, Steam Machine) or another Linux with systemd and podman |
| Steam | The native Steam client; the Flatpak one is found too |
| Bluetooth | For the pairing: an adapter that can act as a peripheral, such as the one in the Steam Machine |
| Muse | The Muse app on a phone, and an SDK token from [gadgets.muse.ai](https://gadgets.muse.ai/settings/sdk-tokens) |

Tried on a Steam Machine with SteamOS 3.9, paired with an iPhone. A Steam Deck and an Android phone have not been tried.

## Install

First make an SDK token at [gadgets.muse.ai](https://gadgets.muse.ai/settings/sdk-tokens), and in the Muse app turn on **Allow community devices** (Settings → Devices → Developer mode).

In Desktop Mode (Steam button → Power → Switch to Desktop), open **Konsole**:

```sh
curl -fsSL https://raw.githubusercontent.com/KAMEDAkyosuke/steam-screenshot-muse/main/install.sh | bash -s -- --side-chat
```

Or, from a checkout: `./install.sh --side-chat`

- `--side-chat` sends to a new side chat, and `--side-chat=per-game` to a side chat for each game. Without either, screenshots go to the main chat.
- `--bluez-config` is needed for an **Android** phone ([below](#pairing)).

The installer builds the tool in a Rust container with podman: this takes a few minutes and downloads about 1 GB, removed afterwards. Then it asks for the SDK token, and the machine can be found as a new gadget for 10 minutes:

1. In the Muse app, add a device and choose **MuseGadgetXXXXXX**, the name the installer shows.
2. If the phone asks to pair over Bluetooth, accept.
3. As its network, choose the one it offers. The machine stays on its own connection, wired or not.

Once paired, it starts the tool as a systemd user service, which starts again with every session. To update, run it again without options.

Go back to Gaming Mode and take a screenshot (Steam + R1 on a Steam Deck).

## Pairing

`steam-screenshot-muse pair` does what the SDK's `musegadget pair` does, over the machine's own Bluetooth. It needs no root, and puts the machine's Bluetooth settings back at the end.

- **iPhone:** iOS may ask to pair over Bluetooth: accept. BlueZ reads the battery level of a phone that connects, which an iPhone allows only once paired, and the connection ends if that is refused. The machine accepts this from the phone being set up only, and forgets the phone at the end. If the machine stays listed in the iPhone's Settings → Bluetooth, remove it there.
- **Android** (not tried, nor is `--bluez-config`): the app writes more at once than Android allows, unless BlueZ limits the MTU; pairing then stops at the network step with "Couldn't connect". With `--bluez-config`, BlueZ runs with other settings while pairing. This needs `sudo`, for which SteamOS has no password until you set one with `passwd`. Nothing in `/etc` is changed, but Bluetooth restarts before and after, so wireless controllers and keyboards drop out for a moment.
- Pair where you trust who is nearby. Anyone in range with the Muse app could pair with the machine while it can be found. Check that the new gadget appears in your own app.
- The SDK token is handed to the app. Only its first 12 characters are kept, in the pairing record, as the SDK does. Do not revoke the token while the gadget is in use: it could not reach Muse until paired again with another. `--sdk-token FILE` reads it from a file (`-`: from stdin).
- If the phone disconnects, the tool says which side ended the connection, where BlueZ tells, and what to try. `pair --verbose` shows each step.
- `pair --again` replaces the pairing. The machine keeps its ID, `gadget-xxxxxx`.

> [!IMPORTANT]
> `~/.local/state/steam-screenshot-muse/pairing.json` holds the gadget's tokens. Whoever has it can act as this gadget. Do not use a copy anywhere else: each token refresh replaces the tokens, and other copies stop working.

Without usable Bluetooth, an ESP32-S3 can do the setup in the machine's place, with the `pair-linux` firmware of [muse-gadget-esp32](https://github.com/KAMEDAkyosuke/muse-gadget-esp32#pair-linux-a-pc). Give its record to `install.sh --pairing FILE`, which **moves** the file into place.

## What is sent

Each screenshot is a message from you in the chat, with the image and a text like:

> Screenshot from HELLDIVERS™ 2, taken 2026-12-15 18:42:00

- Muse reads it as any message, so it may answer each one. `MESSAGE_FORMAT` can say what you want done with the pictures.
- Only screenshots taken after the service first started are sent; older ones are left alone.
- Non-Steam games show the title of their window, so a game started from a launcher, such as Battle.net, has its own name. Outside Game Mode, or if the game has already ended, they show the name of their Steam shortcut.
- With `MUSE_SESSION_ID=per-game`, each game has its own side chat, which starts with its first screenshot. If you delete it in the app, the game's next screenshot starts a new one. Non-Steam games are told apart by the name described above, so a game whose window title changes gets more than one, and outside Game Mode the games of a launcher share one. Screenshots of Steam itself have their own side chat; test messages go to the main chat.
- Screenshots taken by any Steam account on the machine are sent.
- Muse takes images up to 2 MiB. A larger one is sent as a JPEG of lower quality, and scaled down if that is not enough. The file on the machine is not changed.

### When something fails

- While NetworkManager reports no internet connection, screenshots wait in a queue. They are sent in order as soon as the connection is back.
- If the network or Muse fails, it is tried again: after 5 seconds, then at growing intervals up to 5 minutes. A Muse VM that is asleep is woken first.
- If a screenshot was sent whole but Muse's answer did not arrive, it is **not** sent again, so that it does not appear twice. This is logged.
- If Muse has ended the pairing (the gadget was removed in the app), screenshots wait until it is paired again (`pair --again`).
- If Muse refuses a screenshot itself, it is not tried again. This is logged.
- The queue is kept in `~/.local/state/steam-screenshot-muse/queue`, so it survives a restart.

## Settings

The settings are in `~/.config/steam-screenshot-muse/config.env`:

| Setting | Meaning |
|---|---|
| `MESSAGE_FORMAT` | The text sent with each screenshot. `{game}` and `{time}` are replaced. Default: `Screenshot from {game}, taken {time}` |
| `MUSE_SESSION_ID` | The chat to send to. `main` (default): the main chat. `per-game`: a side chat for each game. An ID: that side chat; a new ID (use a UUID, from `uuidgen`) starts a new one, and one whose chat was deleted in the app is refused: set a new one |
| `DELETE_AFTER_SEND` | `1` to delete each screenshot and its thumbnail from the machine once Muse has acknowledged it. Default: `0` |
| `STEAM_DIR` | Steam's data folder, if it is not found by itself |

> [!WARNING]
> With `DELETE_AFTER_SEND=1`, Steam's **Media** view keeps a broken placeholder for each deleted screenshot ([ValveSoftware/steam-for-linux#11772](https://github.com/ValveSoftware/steam-for-linux/issues/11772)).

After editing the file, restart the service:

```
systemctl --user restart steam-screenshot-muse
```

## Commands

```
steam-screenshot-muse run          # watch and send (what the service runs)
steam-screenshot-muse pair         # pair with the Muse app
steam-screenshot-muse import FILE  # take over a pairing record (moves FILE)
steam-screenshot-muse check        # check the pairing; sends nothing to the chat
steam-screenshot-muse test         # send a test message
steam-screenshot-muse send FILE    # send one image now
```

They read the settings from the environment. To run one by hand, load them first:

```
set -a; . ~/.config/steam-screenshot-muse/config.env; set +a
~/.local/bin/steam-screenshot-muse test
```

## Troubleshooting

```
systemctl --user status steam-screenshot-muse
journalctl --user -u steam-screenshot-muse -f
```

On a Linux PC where you do not stay logged in, the service runs only while you are logged in. To keep it running, enable lingering with `loginctl enable-linger`.

## How it works

Steam saves each screenshot as `~/.local/share/Steam/userdata/<account>/760/remote/<appid>/screenshots/<date>_<n>.jpg`. The tool is a small Rust program, built into a static binary, that watches these folders with inotify and keeps a queue. For each screenshot it makes one connection to Muse, as the SDK's `send_image()` does:

1. `GET https://api.muse.ai/fetch_vms` gives the VM. If the access token is refused, both tokens are refreshed first, and the new ones are on the disk before they are used.
2. A WebSocket to `hatch.metaaivm.com`, with a Noise XX session inside.
3. `link.register`, as the paired gadget. It offers no commands: **Muse can run nothing on this machine through it.**
4. `POST /chat/stream` with the text and the image.

| Path | What |
|---|---|
| `src/gamescope.rs` | The title of the running game's window |
| `src/watch.rs`, `src/steam.rs`, `src/queue.rs`, `src/network.rs`, `src/sender.rs` | From steam-screenshot-discord |
| `src/chats.rs` | The chat to send to, and each game's side chat, kept in `~/.local/state/steam-screenshot-muse/side-chats.json` |
| `src/muse.rs` | Sending: VM lookup, token refresh, errors |
| `src/pair.rs` | The `pair` command |
| `src/bluetooth.rs`, `src/bluez_config.rs` | The Bluetooth service, through BlueZ, and BlueZ's settings |
| `src/setup.rs`, `src/protocol.rs` | The app's commands while pairing, and their encryption |
| `src/pairing.rs`, `src/shutdown.rs` | The pairing record; saving renewed tokens before the program ends |
| `src/api.rs`, `src/session.rs`, `src/noise.rs` | The Muse API, the session, Noise and its framing |
| `src/picture.rs` | The 2 MiB limit |

`tests/run.sh` runs all tests in a container, against stand-ins for Muse (with the SDK's own Noise code) and for BlueZ and the app.

## Uninstall

```
curl -fsSL https://raw.githubusercontent.com/KAMEDAkyosuke/steam-screenshot-muse/main/uninstall.sh | bash
```

This removes the tool, its settings, its queue and its pairing. Remove the gadget in the Muse app too.

## License

[MIT](LICENSE), except `src/api.rs`, `src/bluetooth.rs`, `src/noise.rs`, `src/protocol.rs`, `src/session.rs` and `src/setup.rs`: these port code from [muse-gadget-sdk](https://github.com/meta/muse-gadget-sdk), © Meta Platforms, Inc. and affiliates, under the [Apache License 2.0](LICENSE-APACHE).
