//! `pair`: makes this machine a Muse gadget, with the Muse app on a phone and
//! this machine's own Bluetooth (the SDK's `musegadget pair`).

use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::api::Api;
use crate::bluetooth::{self, Server};
use crate::bluez_config::Temporary;
use crate::muse::API_URLS;
use crate::pairing::{Pairing, Store};
use crate::protocol::{encode_chunks, Identity};
use crate::setup::{Offer, Out, Setup};

/// How long the machine can be found.
const WINDOW: Duration = Duration::from_secs(600);
/// Time for the app to read the last status.
const FAREWELL: Duration = Duration::from_millis(1500);
/// Between the chunks of a message.
const CHUNK_GAP: Duration = Duration::from_millis(50);
/// Assumed until BlueZ tells the MTU: enough for chunks of full size.
const ASSUMED_MTU: u16 = 163;
/// What the SDK's Linux version calls itself; the app is told this one.
const FIRMWARE_VERSION: &str = "0.1.0";

/// Set by Ctrl-C and the like, so that Bluetooth's settings are put back.
static STOP: AtomicBool = AtomicBool::new(false);

enum Event {
    Bluetooth(bluetooth::Event),
    /// The regular check of the connection.
    Network(bool, Option<String>),
    /// The checks of an offer.
    Online(u32, bool),
    Checked(u32, Offer, Result<(), String>),
}

pub fn run(store: Store, options: &[&str]) -> Result<(), String> {
    let (mut again, mut bluez_config, mut verbose, mut token_file) = (false, false, false, None);
    let mut options = options.iter();
    while let Some(option) = options.next() {
        match *option {
            "--again" => again = true,
            "--bluez-config" => bluez_config = true,
            "--verbose" => verbose = true,
            "--sdk-token" => token_file = Some(*options.next().ok_or("")?),
            _ => return Err(String::new()),
        }
    }
    if let (Ok(pairing), false) = (store.load(), again) {
        return Err(format!("already paired as {}; use `pair --again` to replace this pairing", pairing.node_id()));
    }
    catch_signals();
    let token = match token_file {
        Some("-") => std::io::read_to_string(std::io::stdin()).map_err(|e| format!("stdin: {e}"))?,
        Some(file) => std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?,
        None => ask_token()?,
    };
    let token = token.trim();
    if !valid_sdk_token(token) {
        return Err("this is not an SDK token (mgst_...): make one at https://gadgets.muse.ai/settings/sdk-tokens".into());
    }
    // Dropped after the server, so it is undone last.
    let _config = if bluez_config { Some(Temporary::apply()?) } else { None };
    // Without the battery plugin, nothing asks the phone to bond.
    pair(&store, token, API_URLS[0], !bluez_config, verbose)
}

/// Waits for the app and pairs with it. `api` is the server used unless the
/// app names another of Muse's.
fn pair(store: &Store, sdk_token: &str, api: &str, bonding: bool, verbose: bool) -> Result<(), String> {
    let mac = store.mac()?;
    let suffix: String = mac.replace(':', "").split_off(6);
    let name = format!("MuseGadget{}", suffix.to_uppercase());
    let node_id = format!("gadget-{suffix}");
    let identity = Identity {
        node_id: node_id.clone(),
        device_id: format!("hatch-link:{mac}"),
        mac,
        firmware_version: FIRMWARE_VERSION.to_string(),
    };
    let mut setup = Setup::new(identity, sdk_token.to_string());
    setup.network_name = "Use current connection".to_string();

    let (events, inbox) = mpsc::channel();
    let sender = events.clone();
    let server = Server::open(&name, bonding, move |event| {
        let _ = sender.send(Event::Bluetooth(event));
    })?;
    watch_network(api.to_string(), events.clone());
    println!("Ready for {} minutes (Ctrl-C ends it). On your phone, with Bluetooth on:", WINDOW.as_secs() / 60);
    println!("  1. In the Muse app, turn on \"Allow community devices\" (Settings > Devices > Developer mode).");
    println!("  2. Add a device, and choose {name}.");
    if bonding {
        println!("     If the phone asks to pair over Bluetooth, accept.");
    }
    println!("  3. As its network, choose the one it offers: this machine stays on its own connection.");

    let started = Instant::now();
    let log = |text: &str| {
        if verbose {
            println!("[{:7.2}] {text}", started.elapsed().as_secs_f32());
        }
    };
    let mut end = started + WINDOW;
    let mut result = Err("nothing was paired in time".to_string());
    let (mut phone, mut mtu) = (None::<String>, ASSUMED_MTU);
    // BlueZ ended the connection, and not because it was told to.
    let (mut cut, mut told) = (false, false);
    while Instant::now() < end && !STOP.load(Ordering::Relaxed) {
        let event = match inbox.recv_timeout(Duration::from_millis(200)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let now = started.elapsed().as_millis() as u64;
        let outs = match event {
            Event::Bluetooth(bluetooth::Event::Write { data, device, mtu: new_mtu }) => {
                if phone.as_ref() != Some(&device) {
                    setup.disconnected();
                    phone = Some(device);
                    (cut, told) = (false, false);
                }
                mtu = new_mtu.unwrap_or(mtu);
                match data[..] {
                    [0xFE, i, n, ..] => log(&format!("part {} of {n}, {} bytes (MTU {mtu})", i as u16 + 1, data.len())),
                    _ => log(&format!("{} bytes (MTU {mtu})", data.len())),
                }
                setup.packet(&data, now)
            }
            Event::Bluetooth(bluetooth::Event::Bond { accepted }) => {
                log(if accepted { "bonding with the phone" } else { "refused to bond with another device" });
                continue;
            }
            Event::Bluetooth(bluetooth::Event::Reason { device, reason }) => {
                if phone.as_ref() == Some(&device) {
                    log(&reason);
                    cut = reason == "org.bluez.Reason.Local" && !told;
                }
                continue;
            }
            Event::Bluetooth(bluetooth::Event::Disconnected { device }) => {
                // Other devices, such as controllers, come and go too.
                if phone.as_ref() == Some(&device) {
                    log("disconnected");
                    if result.is_err() {
                        println!("The phone has disconnected; still waiting.");
                        if cut {
                            println!("This machine's own Bluetooth service ended the connection. It does so if the phone");
                            println!("does not accept to pair over Bluetooth. If it did, try `pair --bluez-config`.");
                        } else if setup.just_confirmed {
                            println!("It did so on receiving the SDK token, so the app may not accept that token:");
                            println!("check it at https://gadgets.muse.ai/settings/sdk-tokens, or try a new one.");
                        }
                    }
                    setup.disconnected();
                    (phone, mtu) = (None, ASSUMED_MTU);
                }
                continue;
            }
            Event::Bluetooth(bluetooth::Event::Released) => {
                if result.is_err() {
                    result = Err("Bluetooth was turned off or restarted: pair again".to_string());
                }
                break;
            }
            Event::Network(online, name) => {
                setup.online = online;
                if let Some(name) = name {
                    setup.network_name = name;
                }
                continue;
            }
            Event::Online(generation, online) => setup.online(generation, online, now),
            Event::Checked(generation, offer, checked) => {
                if let Err(e) = &checked {
                    println!("Muse did not take the new pairing: {e}");
                }
                let save = || match save(store, &node_id, &offer, sdk_token) {
                    Ok(()) => true,
                    Err(e) => {
                        println!("{e}");
                        false
                    }
                };
                let (paired, outs) = setup.checked(generation, checked.is_ok(), now, save);
                if paired {
                    result = Ok(offer.username);
                    end = Instant::now() + FAREWELL;
                }
                outs
            }
        };
        for out in outs {
            match out {
                Out::Say(text) => println!("{text}"),
                Out::Log(text) => log(&text),
                Out::Raw(status) => notify(&server, vec![status.into()]),
                Out::Send(text) => notify(&server, encode_chunks(text.as_bytes(), mtu.into()).unwrap_or_default()),
                Out::Disconnect(ms) => {
                    thread::sleep(Duration::from_millis(ms));
                    if let Some(phone) = &phone {
                        told = true;
                        server.disconnect(phone);
                    }
                }
                Out::Provision(generation, offer) => {
                    println!("Checking the pairing with Muse...");
                    let (api, events) = (api.to_string(), events.clone());
                    thread::spawn(move || check(&api, generation, offer, &events));
                }
            }
        }
    }
    drop(server);
    let username = result.map_err(|e| if STOP.load(Ordering::Relaxed) { "stopped; nothing was paired".into() } else { e })?;
    let whose = if username.is_empty() { String::new() } else { format!(" with the Muse of {username}") };
    println!("Paired{whose}, as {node_id}.");
    Ok(())
}

fn notify(server: &Server, packets: Vec<Vec<u8>>) {
    for (i, packet) in packets.into_iter().enumerate() {
        if i > 0 {
            thread::sleep(CHUNK_GAP);
        }
        if let Err(e) = server.notify(packet) {
            println!("WARNING could not answer the phone: {e}");
        }
    }
}

fn save(store: &Store, node_id: &str, offer: &Offer, sdk_token: &str) -> Result<(), String> {
    let pairing = Pairing::new(node_id, offer, sdk_token)?;
    store.save(&store.lock()?, &pairing)
}

/// Checks an offer: is Muse reachable, and does it take the access token?
fn check(api: &str, generation: u32, offer: Offer, events: &Sender<Event>) {
    let online = is_online(api);
    let _ = events.send(Event::Online(generation, online));
    if online {
        let base = if offer.api_url_v2.is_empty() { api } else { &offer.api_url_v2 };
        let checked = match Api::new().fetch_vm(base, &offer.access_token, &offer.preferred_vm_id) {
            Ok(_) => Ok(()),
            Err(crate::api::FetchError::Refused(status)) => Err(format!("fetch_vms: HTTP {status}")),
            Err(crate::api::FetchError::Failed(e)) => Err(e),
        };
        let _ = events.send(Event::Checked(generation, offer, checked));
    }
}

/// Looks every 10 s whether Muse can be reached: the app asks for it, and does
/// not wait for a check.
fn watch_network(api: String, events: Sender<Event>) {
    thread::spawn(move || {
        while events.send(Event::Network(is_online(&api), bluetooth::wifi_name())).is_ok() {
            thread::sleep(Duration::from_secs(10));
        }
    });
}

fn is_online(api: &str) -> bool {
    let (scheme, host) = api.split_once("://").unwrap_or(("https", api));
    let address = if scheme == "https" { format!("{host}:443") } else { host.to_string() };
    address
        .to_socket_addrs()
        .is_ok_and(|mut all| all.any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(5)).is_ok()))
}

/// `mgst_` and 43 base64url characters, the last one canonical, as the SDK checks.
fn valid_sdk_token(token: &str) -> bool {
    token.strip_prefix("mgst_").is_some_and(|body| {
        body.len() == 43
            && body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && b"AEIMQUYcgkosw048".contains(&body.as_bytes()[42])
    })
}

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn catch_signals() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores to an atomic. No SA_RESTART, so that
        // it ends a read from the terminal.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// Reads the SDK token from the terminal without showing it.
fn ask_token() -> Result<String, String> {
    let error = |e: std::io::Error| format!("no terminal to ask for the SDK token ({e}); use --sdk-token FILE");
    let tty = std::fs::File::options().read(true).write(true).open("/dev/tty").map_err(error)?;
    println!("Paste an SDK token from https://gadgets.muse.ai/settings/sdk-tokens and press Enter.");
    println!("It is not shown.");
    let fd = tty.as_raw_fd();
    let mut line = Vec::new();
    // SAFETY: `fd` is open throughout, and the buffers are valid.
    unsafe {
        let mut before: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut before) != 0 {
            return Err(error(std::io::Error::last_os_error()));
        }
        let mut silent = before;
        silent.c_lflag &= !libc::ECHO;
        libc::tcsetattr(fd, libc::TCSAFLUSH, &silent);
        let mut byte = 0u8;
        while libc::read(fd, (&mut byte as *mut u8).cast(), 1) == 1 && byte != b'\n' {
            line.push(byte);
        }
        libc::tcsetattr(fd, libc::TCSAFLUSH, &before);
    }
    if STOP.load(Ordering::Relaxed) {
        return Err("stopped; nothing was paired".to_string());
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::tests::temp_dir;

    const TOKEN: &str = "mgst_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    #[test]
    fn sdk_tokens() {
        assert!(valid_sdk_token(TOKEN));
        assert!(!valid_sdk_token(&TOKEN[1..]));
        assert!(!valid_sdk_token(&format!("{}B", &TOKEN[..47])));
    }

    /// Against tests/fake_bluez.py, which plays BlueZ, the app and Muse
    /// (tests/run.sh starts it on a D-Bus of its own and sets FAKE_API).
    #[test]
    #[ignore]
    fn fake_bluez() {
        let api = std::env::var("FAKE_API").expect("FAKE_API=http://127.0.0.1:port");
        let dir = temp_dir("pair");
        let store = Store::open(dir.join("state"));
        pair(&store, TOKEN, &api, true, true).unwrap();
        let pairing = store.load().unwrap();
        assert_eq!(pairing.access_token(), "device:good");
        assert_eq!(pairing.preferred_vm_id(), "vm-1");
        assert!(pairing.node_id().ends_with(&store.mac().unwrap().replace(':', "")[6..]));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
