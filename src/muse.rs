//! Sending to Muse's chat as a paired gadget. Each send makes its own
//! connection; nothing stays connected in between.

use std::fmt;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};

use crate::api::{Api, FetchError, RefreshError, Vm};
use crate::chats::{self, Chat};
use crate::pairing::{Pairing, Store};
use crate::picture;
use crate::session::{ConnectError, PostError, Session};
use crate::shutdown;

/// The servers the SDK allows; anything else in the record is not used.
pub const API_URLS: [&str; 2] = ["https://api.muse.ai", "https://hatch-api.meta.ai"];
pub const NOISE_HOST: &str = "hatch.metaaivm.com";

pub enum SendError {
    /// Trying again will not help: the file cannot be read, Muse refuses it.
    Permanent(String),
    /// The network or Muse failed; trying again later may work.
    Transient(String),
    /// Muse got the message, but its answer did not arrive.
    Unanswered(String),
    /// Nothing can be sent until the gadget is paired (again).
    Pairing(String),
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            SendError::Permanent(e) | SendError::Transient(e) | SendError::Pairing(e) => f.write_str(e),
            SendError::Unanswered(e) => write!(f, "the message may not have arrived: {e}"),
        }
    }
}

pub struct Client {
    store: Store,
    api: Api,
    chat: Chat,
    display_name: String,
    tls: Arc<rustls::ClientConfig>,
    /// A pairing Muse has ended: not used again.
    revoked: Mutex<Option<Pairing>>,
    /// Tests only: a plain-text server, "127.0.0.1:port", in place of Muse's.
    #[cfg(test)]
    server: Option<String>,
}

impl Client {
    pub fn new(store: Store, chat: Chat) -> Client {
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        // ring, not aws-lc: it needs no C toolchain beyond Alpine's musl-dev.
        // Deprecated only for its lack of post-quantum key exchange.
        #[allow(deprecated)]
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Client {
            store,
            api: Api::new(),
            chat,
            display_name: hostname(),
            tls: Arc::new(tls),
            revoked: Mutex::new(None),
            #[cfg(test)]
            server: None,
        }
    }

    pub fn node_id(&self) -> String {
        self.store.load().map(|p| p.node_id().to_string()).unwrap_or_default()
    }

    /// Checks the pairing, renewing the tokens if needed; returns the VM's ID.
    pub fn check(&self) -> Result<String, SendError> {
        self.vm().map(|(_, vm)| vm.id)
    }

    /// Waits until the record on the disk is a usable one that Muse has not ended.
    pub fn wait_for_new_pairing(&self) {
        while self.usable().is_err() {
            sleep(Duration::from_secs(10));
        }
    }

    fn usable(&self) -> Result<Pairing, SendError> {
        let pairing = self.store.load().map_err(SendError::Pairing)?;
        if self.revoked.lock().unwrap().as_ref() == Some(&pairing) {
            return Err(SendError::Pairing("Muse has ended this pairing: pair again".to_string()));
        }
        Ok(pairing)
    }

    fn api_base(&self, pairing: &Pairing) -> String {
        #[cfg(test)]
        if let Some(server) = &self.server {
            return format!("http://{server}");
        }
        let url = pairing.api_url().trim_end_matches('/');
        API_URLS.iter().find(|&&u| u == url).unwrap_or(&API_URLS[0]).to_string()
    }

    /// Looks up the VM. When the access token is refused, refreshes the
    /// tokens and tries once more.
    fn vm(&self) -> Result<(Pairing, Vm), SendError> {
        let lock = self.store.lock().map_err(SendError::Transient)?;
        let mut pairing = self.usable()?;
        let base = self.api_base(&pairing);
        let fetch = |p: &Pairing| self.api.fetch_vm(&base, p.access_token(), p.preferred_vm_id());
        let status = match fetch(&pairing) {
            Ok(vm) => return Ok((pairing, vm)),
            Err(FetchError::Failed(e)) => return Err(SendError::Transient(e)),
            Err(FetchError::Refused(status)) => status,
        };

        let wait = pairing.refresh_wait();
        if wait > 0 {
            return Err(SendError::Transient(format!(
                "the access token was refused, and the last refresh had no answer: next one in {wait} s"
            )));
        }
        println!("INFO the access token was refused (HTTP {status}); refreshing the tokens");
        let _held = shutdown::hold();
        // Noted first: should this process end before the answer is saved,
        // the next one knows that the refresh token may be used up.
        let before = pairing.clone();
        pairing.note_refresh();
        self.store.save(&lock, &pairing).map_err(SendError::Transient)?;
        let (access, refresh) = match self.api.refresh(&base, pairing.refresh_token(), pairing.node_id()) {
            Ok(tokens) => tokens,
            Err(RefreshError::Unanswered(e)) => return Err(SendError::Transient(e)),
            Err(RefreshError::Unused(e)) => {
                self.store.save(&lock, &before).map_err(SendError::Transient)?;
                return Err(SendError::Transient(e));
            }
            Err(RefreshError::Revoked) => {
                *self.revoked.lock().unwrap() = Some(pairing);
                return Err(SendError::Pairing("Muse has ended this pairing: pair again".to_string()));
            }
        };
        pairing.set_tokens(&access, &refresh);
        self.store.save(&lock, &pairing).map_err(SendError::Transient)?;
        println!("INFO the tokens were refreshed");
        match fetch(&pairing) {
            Ok(vm) => Ok((pairing, vm)),
            Err(FetchError::Failed(e)) => Err(SendError::Transient(e)),
            Err(FetchError::Refused(s)) => {
                Err(SendError::Transient(format!("fetch_vms: HTTP {s}: the new access token was refused too")))
            }
        }
    }

    pub fn send_text(&self, message: &str) -> Result<(), SendError> {
        self.send(json!({ "message": message, "output_modality": "text" }), None)
    }

    /// `game` tells the games apart (steam.rs), for a side chat for each.
    pub fn send_image(&self, path: &Path, message: &str, game: Option<&str>) -> Result<(), SendError> {
        let picture = picture::load(path).map_err(SendError::Permanent)?;
        let image = json!({
            "type": "image",
            "mime_type": picture.mime_type,
            "filename": picture.filename,
            "data_base64": base64::engine::general_purpose::STANDARD.encode(&picture.data),
        });
        // Muse reads only the items of a request that has any, so the text is
        // an item too (the SDK's send_image).
        let mut items = vec![image];
        if !message.trim().is_empty() {
            items.insert(0, json!({ "type": "text", "text": message }));
        }
        self.send(json!({ "message": message, "output_modality": "text", "items": items }), game)
    }

    /// Sends to the chat that is set. With a side chat for each game, what is
    /// from no game goes to the main chat.
    fn send(&self, mut body: Value, game: Option<&str>) -> Result<(), SendError> {
        let refused = |what: &str| Err(SendError::Transient(format!("Muse refused the side chat {what}")));
        match (&self.chat, game) {
            (Chat::Main, _) | (Chat::PerGame, None) => self.post(&mut body, None).map(|_| ()),
            (Chat::Side(id), _) => match self.post(&mut body, Some(id))? {
                Posted::Done => Ok(()),
                Posted::NoChat => refused("(deleted?): set another MUSE_SESSION_ID and restart the service"),
            },
            (Chat::PerGame, Some(game)) => {
                let id = chats::of_game(&self.store, game, None).map_err(SendError::Transient)?;
                if let Posted::Done = self.post(&mut body, Some(&id))? {
                    return Ok(());
                }
                println!("INFO Muse refused the side chat of {game} (deleted?)");
                let id = chats::of_game(&self.store, game, Some(&id)).map_err(SendError::Transient)?;
                match self.post(&mut body, Some(&id))? {
                    Posted::Done => Ok(()),
                    Posted::NoChat => refused(&format!("of {game}, and a new one too")),
                }
            }
        }
    }

    fn post(&self, body: &mut Value, session_id: Option<&str>) -> Result<Posted, SendError> {
        let (pairing, vm) = self.vm()?;
        body["device_id"] = pairing.node_id().into();
        if let Some(id) = session_id {
            body["session_id"] = id.into();
        }
        #[cfg(test)]
        if let Some(server) = &self.server {
            let tcp = connect(server).map_err(SendError::Transient)?;
            return self.post_on(tcp, &format!("ws://{server}"), &pairing, &vm, body);
        }
        let saved = pairing.noise_host();
        if !saved.is_empty() && saved != NOISE_HOST {
            println!("WARNING the pairing's Noise host is not known; using {NOISE_HOST}");
        }
        let tcp = connect(&format!("{NOISE_HOST}:443")).map_err(SendError::Transient)?;
        let name = NOISE_HOST.try_into().expect("a host name");
        let tls = rustls::ClientConnection::new(self.tls.clone(), name)
            .map_err(|e| SendError::Transient(format!("TLS: {e}")))?;
        let stream = rustls::StreamOwned::new(tls, tcp);
        self.post_on(stream, &format!("wss://{NOISE_HOST}"), &pairing, &vm, body)
    }

    fn post_on<S: std::io::Read + std::io::Write>(
        &self,
        stream: S,
        base: &str,
        pairing: &Pairing,
        vm: &Vm,
        body: &Value,
    ) -> Result<Posted, SendError> {
        let mut session = Session::open(stream, base, vm).map_err(|e| match e {
            ConnectError::Upgrade(status) => {
                // The edge has no route to a suspended VM until it is woken.
                if matches!(status, 502..=504) {
                    self.api.wake_vm(&self.api_base(pairing), pairing.access_token(), &vm.id);
                }
                SendError::Transient(format!("cannot reach the Muse VM: HTTP {status}"))
            }
            ConnectError::Failed(e) => SendError::Transient(e),
        })?;
        session.register(pairing.node_id(), &self.display_name).map_err(SendError::Transient)?;
        let (status, answer) = session.post_chat(body).map_err(|e| match e {
            PostError::NotSent(e) => SendError::Transient(e),
            PostError::Unanswered(e) => SendError::Unanswered(e),
        })?;
        session.close();
        if status == 404 && body.get("session_id").is_some() {
            return Ok(Posted::NoChat);
        }
        outcome(status, &answer).map(|()| Posted::Done)
    }
}

enum Posted {
    Done,
    /// Muse makes a side chat for a new ID, but refuses one that was deleted.
    NoChat,
}

/// What Muse's answer to a chat post means.
fn outcome(status: i32, answer: &[u8]) -> Result<(), SendError> {
    if (200..300).contains(&status) {
        return match serde_json::from_slice::<Value>(answer) {
            Ok(Value::Object(_)) => Ok(()),
            _ => Err(SendError::Unanswered("Muse did not acknowledge it".to_string())),
        };
    }
    let text: String = String::from_utf8_lossy(answer).chars().filter(|c| !c.is_control()).take(300).collect();
    let e = format!("Muse answered {status}: {text}");
    Err(match status {
        // About this moment or this session, not about the message.
        401 | 403 | 408 | 425 | 429 | 500.. => SendError::Transient(e),
        _ => SendError::Permanent(e),
    })
}

fn connect(address: &str) -> Result<TcpStream, String> {
    let error = |e: std::io::Error| format!("{address}: {e}");
    let mut last = format!("{address}: no address");
    for addr in address.to_socket_addrs().map_err(error)? {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(10)) {
            Ok(tcp) => {
                tcp.set_read_timeout(Some(Duration::from_secs(20))).map_err(error)?;
                tcp.set_write_timeout(Some(Duration::from_secs(60))).map_err(error)?;
                tcp.set_nodelay(true).map_err(error)?;
                return Ok(tcp);
            }
            Err(e) => last = error(e),
        }
    }
    Err(last)
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Steam".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::tests::{temp_dir, RECORD};

    #[test]
    fn answers() {
        assert!(outcome(200, b"{}").is_ok());
        assert!(matches!(outcome(200, b""), Err(SendError::Unanswered(_))));
        assert!(matches!(outcome(400, b"no"), Err(SendError::Permanent(_))));
        assert!(matches!(outcome(429, b""), Err(SendError::Transient(_))));
        assert!(matches!(outcome(503, b""), Err(SendError::Transient(_))));
    }

    /// An API that answers the requests in order, each with a delay in ms, a
    /// status (0: hangs up instead) and a body. Returns its address, and the
    /// first line of each request as it comes.
    fn api(answers: Vec<(u64, u16, &'static str)>) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (requests, seen) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (delay, status, body) in answers {
                let mut tcp = listener.accept().unwrap().0;
                let (mut data, mut buf) = (Vec::new(), [0u8; 4096]);
                // A POST ends with its JSON body, a GET with an empty line.
                while !data.ends_with(b"}") && !(data.starts_with(b"GET") && data.ends_with(b"\r\n\r\n")) {
                    let n = tcp.read(&mut buf).unwrap();
                    assert_ne!(n, 0);
                    data.extend_from_slice(&buf[..n]);
                }
                let _ = requests.send(String::from_utf8_lossy(&data).lines().next().unwrap().to_string());
                sleep(Duration::from_millis(delay));
                if status != 0 {
                    let length = body.len();
                    let _ = write!(tcp, "HTTP/1.1 {status} x\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}");
                }
            }
        });
        (address, seen)
    }

    const VMS: &str = r#"{"vm_list":[{"vm_id":"v","vm_auth_token":"t"}]}"#;
    const TOKENS: &str = r#"{"access_token":"device:a1","refresh_token":"hatch_refresh:r1"}"#;

    fn client_for(dir: &Path, server: String) -> Client {
        std::fs::write(dir.join("pairing.json"), RECORD).unwrap();
        let mut client = Client::new(Store::open(dir.to_path_buf()), Chat::Main);
        client.server = Some(server);
        client
    }

    #[test]
    fn a_lost_refresh_waits() {
        // No answer, an answer without tokens, and a 5xx: the tokens may have been replaced.
        for lost in [(0, 0, ""), (0, 200, "{}"), (0, 500, "")] {
            let dir = temp_dir("lost");
            let (server, seen) = api(vec![(0, 401, ""), lost, (0, 401, ""), (0, 200, VMS)]);
            let client = client_for(&dir, server);
            assert!(matches!(client.check(), Err(SendError::Transient(_))));
            let pairing = client.store.load().unwrap();
            assert_eq!((pairing.access_token(), pairing.refresh_token()), ("device:a0", "hatch_refresh:r0"));
            assert!(pairing.refresh_wait() > 50);
            // The refresh token is not sent again yet, but the access token is tried.
            assert!(matches!(client.check(), Err(SendError::Transient(_))));
            assert!(client.check().is_ok());
            let paths: Vec<String> = seen.try_iter().map(|r| r.split(' ').nth(1).unwrap().to_string()).collect();
            assert_eq!(paths, ["/fetch_vms", "/device_token/refresh", "/fetch_vms", "/fetch_vms"]);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn an_unused_refresh_goes_again() {
        let dir = temp_dir("unused");
        let answers = vec![(0, 401, ""), (0, 503, ""), (0, 401, ""), (0, 429, ""), (0, 401, ""), (0, 200, TOKENS), (0, 200, VMS)];
        let client = client_for(&dir, api(answers).0);
        for _ in 0..2 {
            assert!(matches!(client.check(), Err(SendError::Transient(_))));
            assert_eq!(client.store.load().unwrap().refresh_wait(), 0);
        }
        assert!(client.check().is_ok());
        assert_eq!(client.store.load().unwrap().refresh_token(), "hatch_refresh:r1");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Runs itself again as a process of its own, and ends that one during a refresh.
    #[test]
    fn a_refresh_is_saved_before_the_end() {
        use std::os::unix::process::ExitStatusExt;
        if let Ok(server) = std::env::var("REFRESH_CHILD") {
            shutdown::install();
            let _ = client_for(Path::new(&std::env::var("REFRESH_DIR").unwrap()), server).check();
            sleep(Duration::from_secs(10)); // the signal ends it here
            return;
        }
        let dir = temp_dir("end");
        let (server, seen) = api(vec![(0, 401, ""), (1000, 200, TOKENS), (0, 200, VMS)]);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "muse::tests::a_refresh_is_saved_before_the_end"])
            .env("REFRESH_CHILD", server)
            .env("REFRESH_DIR", &dir)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        while !seen.recv_timeout(Duration::from_secs(10)).unwrap().contains("refresh") {}
        // SAFETY: the child has not been waited for, so the ID is its own.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
        assert_eq!(Store::open(dir.clone()).load().unwrap().refresh_token(), "hatch_refresh:r1");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Against tests/fake_muse.py, which answers with the SDK's own Noise code
    /// (tests/run.sh starts it and sets FAKE_MUSE).
    #[test]
    #[ignore]
    fn fake_muse() {
        let server = std::env::var("FAKE_MUSE").expect("FAKE_MUSE=127.0.0.1:port");
        let dir = temp_dir("muse");
        let file = dir.join("p.json");
        std::fs::write(&file, RECORD).unwrap();
        let client = |chat: Option<&str>| {
            let mut c = Client::new(Store::open(dir.join("state")), Chat::parse(chat).unwrap());
            c.server = Some(server.clone());
            c
        };
        assert!(matches!(client(None).check(), Err(SendError::Pairing(_))));
        client(None).store.import(&file).unwrap();

        // The server refuses the first access token, so this refreshes.
        let c = client(None);
        assert!(c.check().is_ok_and(|vm| vm == "vm one"));
        assert_eq!(c.usable().ok().unwrap().access_token(), "device:a1");
        c.send_text("hello").map_err(|e| e.to_string()).unwrap();

        // An image over 64 KiB goes in parts, to the side chat.
        let shot = dir.join("20261215184200_1.jpg");
        let mut data = b"\xFF\xD8\xFF".to_vec();
        data.extend((0..1_500_000u32).map(|i| (i * 7 % 251) as u8));
        std::fs::write(&shot, data).unwrap();
        client(Some("steam-screenshots")).send_image(&shot, "Screenshot", Some("app:1")).map_err(|e| e.to_string()).unwrap();

        assert!(matches!(client(Some("deleted")).send_text("hello"), Err(SendError::Transient(_))));

        // A side chat for each game; a new one in place of one that was deleted.
        let games = client(Some("per-game"));
        let send = |text: &str, game| {
            games.send(json!({ "message": text, "output_modality": "text" }), Some(game)).map_err(|e| e.to_string()).unwrap();
            chats::of_game(&games.store, game, None).unwrap()
        };
        let (one, two) = (send("game", "app:1"), send("game", "app:2"));
        assert_ne!(one, two);
        assert_eq!(send("delete chat", "app:1"), one);
        assert_ne!(send("game", "app:1"), one);
        assert_eq!(send("game", "app:2"), two);
        games.send_text("hello").map_err(|e| e.to_string()).unwrap(); // to the main chat

        // Told by the message: refused, no answer, asleep, pairing over.
        assert!(matches!(c.send_text("refuse"), Err(SendError::Permanent(_))));
        assert!(matches!(c.send_text("hang up"), Err(SendError::Unanswered(_))));
        assert!(matches!(c.send_text("sleep next"), Ok(())));
        assert!(matches!(c.send_text("hello"), Err(SendError::Transient(_))));
        c.send_text("hello").map_err(|e| e.to_string()).unwrap(); // it was woken
        c.send_text("revoke").map_err(|e| e.to_string()).unwrap();
        assert!(matches!(c.send_text("hello"), Err(SendError::Pairing(_))));
        assert!(c.usable().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
