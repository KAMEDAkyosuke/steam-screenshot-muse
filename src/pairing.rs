//! The gadget's pairing record, in the SDK's `pairing.json` format, made
//! by `pair` or taken over from muse-gadget-esp32's `pair-linux` firmware:
//!   ~/.local/state/steam-screenshot-muse/pairing.json
//!
//! Every token refresh replaces both tokens, and the server takes only the
//! latest refresh token or the one before it. So there must be one copy of the
//! record only, one process at a time refreshes it (a lock file), and a new
//! pair is on the disk before it is used.

use std::fs::{self, File};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::session::random;
use crate::setup::Offer;

/// Notes kept in the record while a refresh has had no answer.
const UNANSWERED_AT: &str = "refresh_unanswered_at";
const UNANSWERED_COUNT: &str = "refresh_unanswered_count";

#[derive(Clone, PartialEq)]
pub struct Pairing(Value);

impl Pairing {
    /// The record of a new pairing.
    pub fn new(node_id: &str, offer: &Offer, sdk_token: &str) -> Result<Pairing, String> {
        let mut record = json!({
            "access_token": offer.access_token,
            "refresh_token": offer.refresh_token,
            "token_type": "device",
            "username": offer.username,
            "api_url": offer.api_url,
            "api_url_v2": offer.api_url_v2,
            "noise_host": offer.noise_host,
            "access_token_saved_at": now(),
            // The part of it that gadgets.muse.ai shows.
            "sdk_token_hint": sdk_token.get(..12).unwrap_or("none"),
            "node_id": node_id,
        });
        if !offer.preferred_vm_id.is_empty() {
            record["preferred_vm_id"] = offer.preferred_vm_id.as_str().into();
        }
        Pairing::parse(record.to_string().as_bytes())
    }

    fn parse(data: &[u8]) -> Result<Pairing, String> {
        let record: Value = serde_json::from_slice(data).map_err(|_| "not a pairing record")?;
        let pairing = Pairing(record);
        for key in ["access_token", "refresh_token"] {
            let token = pairing.text(key);
            if token.is_empty() || token.contains(['\r', '\n']) {
                return Err(format!("the pairing record has no usable {key}"));
            }
        }
        if !valid_node_id(pairing.node_id()) {
            return Err("the pairing record has no usable node_id".to_string());
        }
        if pairing.text("pairing_flow") == "esp32" {
            return Err("this record is the ESP32's own (pair-esp32); pair with pair-linux instead".to_string());
        }
        Ok(pairing)
    }

    fn text(&self, key: &str) -> &str {
        self.0.get(key).and_then(Value::as_str).unwrap_or("")
    }

    pub fn access_token(&self) -> &str {
        self.text("access_token")
    }

    pub fn refresh_token(&self) -> &str {
        self.text("refresh_token")
    }

    pub fn node_id(&self) -> &str {
        self.text("node_id")
    }

    pub fn api_url(&self) -> &str {
        self.text("api_url_v2")
    }

    pub fn noise_host(&self) -> &str {
        self.text("noise_host")
    }

    pub fn preferred_vm_id(&self) -> &str {
        self.text("preferred_vm_id")
    }

    /// Seconds until the refresh token may be sent again after refreshes that
    /// had no answer: 60 s, doubled for each in a row, up to 30 minutes.
    pub fn refresh_wait(&self) -> u64 {
        let number = |key| self.0.get(key).and_then(Value::as_u64).unwrap_or(0);
        let (at, count) = (number(UNANSWERED_AT), number(UNANSWERED_COUNT));
        if count == 0 {
            return 0;
        }
        let wait = (60u64 << (count - 1).min(5)).min(30 * 60);
        // A clock set back must not hold it for longer than the wait itself.
        (at + wait).saturating_sub(now()).min(wait)
    }

    pub fn note_refresh(&mut self) {
        let count = self.0.get(UNANSWERED_COUNT).and_then(Value::as_u64).unwrap_or(0);
        self.0[UNANSWERED_AT] = now().into();
        self.0[UNANSWERED_COUNT] = (count + 1).into();
    }

    pub fn set_tokens(&mut self, access_token: &str, refresh_token: &str) {
        self.0["access_token"] = access_token.into();
        self.0["refresh_token"] = refresh_token.into();
        self.0["access_token_saved_at"] = now().into();
        if let Some(record) = self.0.as_object_mut() {
            record.remove(UNANSWERED_AT);
            record.remove(UNANSWERED_COUNT);
        }
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `[a-z]+-[0-9a-f]{6}`, as the SDK's NODE_ID_RE.
fn valid_node_id(id: &str) -> bool {
    id.rsplit_once('-').is_some_and(|(name, hex)| {
        !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_lowercase())
            && hex.len() == 6
            && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn valid_mac(mac: &str) -> bool {
    mac.len() == 17
        && mac.split(':').count() == 6
        && mac.split(':').all(|o| o.len() == 2 && o.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

pub struct Store {
    dir: PathBuf,
    path: PathBuf,
}

/// Held while the record is read, refreshed and saved.
pub struct Lock(#[allow(dead_code)] File);

impl Store {
    pub fn open(dir: PathBuf) -> Store {
        let path = dir.join("pairing.json");
        Store { dir, path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn lock(&self) -> Result<Lock, String> {
        let error = |e: std::io::Error| format!("cannot lock {}: {e}", self.dir.display());
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.dir).map_err(error)?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.dir.join("pairing.lock"))
            .map_err(error)?;
        // SAFETY: the descriptor is open for as long as `file` is.
        while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(error(e));
            }
        }
        Ok(Lock(file))
    }

    pub fn load(&self) -> Result<Pairing, String> {
        let data = fs::read(&self.path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "not paired: run `steam-screenshot-muse pair`".to_string(),
            _ => format!("{}: {e}", self.path.display()),
        })?;
        Pairing::parse(&data).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    /// This machine's ID as a gadget, in the form of a MAC address: random, and
    /// kept so that pairing again gives the same gadget.
    pub fn mac(&self) -> Result<String, String> {
        let _lock = self.lock()?;
        let path = self.dir.join("identity.json");
        let saved = fs::read(&path).ok().and_then(|data| serde_json::from_slice::<Value>(&data).ok());
        if let Some(mac) = saved.as_ref().and_then(|v| v["mac"].as_str()).filter(|mac| valid_mac(mac)) {
            return Ok(mac.to_string());
        }
        let mut octets: [u8; 6] = random();
        octets[0] = (octets[0] & 0xFC) | 0x02; // unicast, locally administered
        let mac = octets.map(|b| format!("{b:02x}")).join(":");
        self.write(&path, &json!({ "mac": mac }))?;
        Ok(mac)
    }

    /// Replaces the record; it is on the disk once this returns.
    pub fn save(&self, _lock: &Lock, pairing: &Pairing) -> Result<(), String> {
        self.write(&self.path, &pairing.0)
    }

    /// Replaces a file in the store's folder; hold the lock.
    pub fn write(&self, path: &Path, value: &Value) -> Result<(), String> {
        let tmp = path.with_extension("json.tmp");
        (|| {
            let _ = fs::remove_file(&tmp);
            let mut f = File::options().create_new(true).write(true).mode(0o600).open(&tmp)?;
            f.write_all(value.to_string().as_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp, path)?;
            File::open(&self.dir)?.sync_all()
        })()
        .map_err(|e: std::io::Error| format!("cannot save {}: {e}", path.display()))
    }

    /// Takes over a record made elsewhere, and removes that file: a second
    /// copy would fall behind at the first refresh.
    pub fn import(&self, file: &Path) -> Result<String, String> {
        let data = fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let pairing = Pairing::parse(&data).map_err(|e| format!("{}: {e}", file.display()))?;
        let lock = self.lock()?;
        if fs::canonicalize(file).ok().is_some_and(|f| fs::canonicalize(&self.path).ok() == Some(f)) {
            return Ok(pairing.node_id().to_string());
        }
        self.save(&lock, &pairing)?;
        fs::remove_file(file)
            .map_err(|e| format!("imported, but {} could not be removed ({e}): delete it yourself", file.display()))?;
        Ok(pairing.node_id().to_string())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const RECORD: &str = r#"{"access_token":"device:a0","refresh_token":"hatch_refresh:r0",
        "node_id":"gadget-1a2b3c","api_url_v2":"https://api.muse.ai","noise_host":"hatch.metaaivm.com","username":"u"}"#;

    pub fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ssm-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn records() {
        assert!(Pairing::parse(RECORD.as_bytes()).is_ok());
        assert!(Pairing::parse(b"{}").is_err());
        assert!(Pairing::parse(RECORD.replace("gadget-1a2b3c", "x").as_bytes()).is_err());
        assert!(Pairing::parse(RECORD.replace("\"username\":\"u\"", "\"pairing_flow\":\"esp32\"").as_bytes()).is_err());
    }

    #[test]
    fn import_moves_the_record() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("import");
        let file = dir.join("pc-pairing.json");
        fs::write(&file, RECORD).unwrap();
        let store = Store::open(dir.join("state"));
        assert_eq!(store.import(&file).unwrap(), "gadget-1a2b3c");
        assert!(!file.exists());
        assert_eq!(fs::metadata(store.path()).unwrap().permissions().mode() & 0o777, 0o600);
        // Importing the record in place must not delete it.
        store.import(store.path()).unwrap();
        assert_eq!(store.load().unwrap().access_token(), "device:a0");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_id_is_kept() {
        let dir = temp_dir("mac");
        let store = Store::open(dir.join("state"));
        let mac = store.mac().unwrap();
        assert!(valid_mac(&mac));
        assert_eq!(store.mac().unwrap(), mac);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unanswered_refreshes_wait() {
        let mut p = Pairing::parse(RECORD.as_bytes()).unwrap();
        assert_eq!(p.refresh_wait(), 0);
        p.note_refresh();
        assert!((55..=60).contains(&p.refresh_wait()));
        for _ in 0..80 {
            p.note_refresh();
        }
        assert!((1790..=1800).contains(&p.refresh_wait()));
        p.set_tokens("a1", "r1");
        assert_eq!(p.refresh_wait(), 0);
    }
}
