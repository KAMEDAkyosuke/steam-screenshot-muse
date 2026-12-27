//! Sends new Steam screenshots to Muse, as a Muse gadget.
//!
//! Settings come from the environment; the systemd unit reads them from
//! ~/.config/steam-screenshot-muse/config.env. The pairing (the gadget's
//! tokens) is in ~/.local/state/steam-screenshot-muse/pairing.json.

mod api;
mod bluetooth;
mod bluez_config;
mod gamescope;
mod muse;
mod network;
mod noise;
mod pair;
mod pairing;
mod picture;
mod protocol;
mod queue;
mod sender;
mod session;
mod setup;
mod shutdown;
mod steam;
mod watch;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "\
usage: steam-screenshot-muse [COMMAND]

commands:
  run          watch for new screenshots and send them (the default)
  pair [--again] [--bluez-config] [--verbose] [--sdk-token FILE]
               pair with the Muse app over this machine's Bluetooth; it asks
               for the SDK token, unless a FILE (or - for stdin) has it
                 --again         replace the pairing there is
                 --bluez-config  change BlueZ's settings while pairing, with
                                 sudo: needed for an Android phone
                 --verbose       show each step of the app
  import FILE  take over a pairing record; FILE is removed afterwards
  check        check the pairing with Muse; sends nothing to the chat
  test         send a short text message to the chat
  send FILE    send one image now
  version      print the version

environment:
  MESSAGE_FORMAT     text sent with each screenshot; {game} and {time} are
                     replaced (default: \"Screenshot from {game}, taken {time}\")
  MUSE_SESSION_ID    a side chat to send to, instead of the main chat
                     (letters, digits and dashes; a new ID starts a new chat)
  DELETE_AFTER_SEND  1 to delete a screenshot (and its thumbnail) from this
                     machine once it is sent (default: 0)
  STEAM_DIR          Steam's data folder, if it is not found by itself";

const DEFAULT_FORMAT: &str = "Screenshot from {game}, taken {time}";

pub struct Config {
    pub message_format: String,
    pub delete_after_send: bool,
    pub steam: steam::Steam,
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn valid_session_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.is_empty() => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("steam-screenshot-muse: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Runs a command. An empty error means it was not understood.
fn run(args: &[&str]) -> Result<(), String> {
    match args {
        ["-h" | "--help" | "help"] => {
            println!("{USAGE}");
            return Ok(());
        }
        ["-V" | "--version" | "version"] => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }
    let store = pairing::Store::open(queue::state_dir().ok_or("HOME is not set")?);
    if let ["import", file] = args {
        let node_id = store.import(Path::new(file))?;
        println!("Paired as {node_id}. {file} was moved to {}.", store.path().display());
        return Ok(());
    }

    if let ["pair", options @ ..] = args {
        return pair::run(store, options);
    }

    let session_id = env_value("MUSE_SESSION_ID");
    if session_id.as_deref().is_some_and(|id| !valid_session_id(id)) {
        return Err("MUSE_SESSION_ID must be 1 to 64 letters, digits and dashes".to_string());
    }
    let config = Config {
        message_format: env_value("MESSAGE_FORMAT").unwrap_or_else(|| DEFAULT_FORMAT.to_string()),
        delete_after_send: env_value("DELETE_AFTER_SEND")
            .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")),
        steam: steam::Steam::find(env_value("STEAM_DIR").map(PathBuf::from)),
    };
    shutdown::install();
    let client = muse::Client::new(store, session_id);
    match args {
        [] | ["run"] => watch::run(&config, &client),
        ["check"] => {
            let vm = client.check().map_err(|e| e.to_string())?;
            println!("The pairing works: {} reaches Muse VM {vm}.", client.node_id());
            Ok(())
        }
        ["test"] => {
            client
                .send_text("steam-screenshot-muse is connected. New Steam screenshots will be sent here.")
                .map_err(|e| e.to_string())?;
            println!("Sent a test message.");
            Ok(())
        }
        ["send", file] => {
            let path = std::fs::canonicalize(file).map_err(|e| format!("{file}: {e}"))?;
            send_screenshot(&config, &client, &path, None).map_err(|e| e.to_string())?;
            println!("Sent {file}");
            Ok(())
        }
        _ => Err(String::new()),
    }
}

/// The text sent with a screenshot. `title` is that of the game's window, if known.
pub fn message(config: &Config, path: &Path, title: Option<&str>) -> String {
    let game = title.map_or_else(|| config.steam.game_name(path), str::to_string);
    config
        .message_format
        .replace("{game}", &game)
        .replace("{time}", &steam::shot_time(path))
}

pub fn send_screenshot(config: &Config, client: &muse::Client, path: &Path, title: Option<&str>) -> Result<(), muse::SendError> {
    client.send_image(path, &message(config, path, title))
}
