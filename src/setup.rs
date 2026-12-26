//! The Muse app's side of the conversation during pairing: takes its commands
//! and says what to answer (SetupController in the SDK's
//! linux/src/musegadget/ble_setup.py). Does no I/O itself; `pair` does.
//!
//! SPDX-License-Identifier: Apache-2.0 (LICENSE-APACHE); © Meta Platforms, Inc. and affiliates.

use serde_json::{json, Map, Value};

use crate::muse::{API_URLS, NOISE_HOST};
use crate::protocol::{self, Assembler, Identity, Session};
use crate::session::random;

const SENSITIVE_ACTIONS: &[&str] =
    &["provision", "provision_v2", "wifi_scan", "ota", "device.ota", "unpair", "set_wifi", "set_auth"];
const PLAINTEXT_STATUSES: &[&str] = &[
    "error_encryption_required",
    "error_pairing_invalid_hello",
    "error_pairing_unavailable",
    "error_pairing_decrypt",
];

/// What to do after a command, in order.
pub enum Out {
    /// A message, to be sent in chunks.
    Send(String),
    /// A status outside of a session, sent as it is.
    Raw(&'static str),
    /// End the connection after this many milliseconds.
    Disconnect(u64),
    /// Something to tell the user.
    Say(&'static str),
    /// The same, with --verbose. Never holds anything secret.
    Log(String),
    /// Check these with Muse, then call `online` and `checked`.
    Provision(u32, Offer),
}

/// What the app hands over: the gadget's tokens, and where they are used.
#[derive(Clone)]
pub struct Offer {
    pub access_token: String,
    pub refresh_token: String,
    pub username: String,
    pub api_url: String,
    pub api_url_v2: String,
    pub noise_host: String,
    pub preferred_vm_id: String,
}

pub struct Setup {
    session: Session,
    sdk_token: String,
    assembler: Assembler,
    plaintext_blocked: bool,
    provisioning: bool,
    /// The app was told "confirmed" and has sent nothing since.
    pub just_confirmed: bool,
    /// The latest answers, as the app does not wait for a check.
    pub online: bool,
    pub network_name: String,
}

impl Setup {
    pub fn new(identity: Identity, sdk_token: String) -> Setup {
        Setup {
            session: Session::new(identity),
            sdk_token,
            assembler: Assembler::default(),
            plaintext_blocked: false,
            provisioning: false,
            just_confirmed: false,
            online: false,
            network_name: String::new(),
        }
    }

    pub fn disconnected(&mut self) {
        self.assembler.reset();
        self.plaintext_blocked = false;
        self.just_confirmed = false;
        self.session.reset();
    }

    /// Takes one write of the app.
    pub fn packet(&mut self, packet: &[u8], now: u64) -> Vec<Out> {
        let mut outs = Vec::new();
        if let Some(message) = self.assembler.feed(packet) {
            self.message(&message, false, now, &mut outs);
        }
        outs
    }

    fn message(&mut self, raw: &[u8], decrypted: bool, now: u64, outs: &mut Vec<Out>) {
        let command = match serde_json::from_slice::<Value>(raw) {
            Ok(command) if command.is_object() => command,
            _ => return self.status("error_invalid_command", 0, now, outs),
        };
        let action = command.get("action").and_then(Value::as_str).unwrap_or("");
        let sensitive = SENSITIVE_ACTIONS.contains(&action);
        self.just_confirmed = false;
        let kind = if decrypted { "encrypted" } else { "plain" };
        if action != "pairing_encrypted" {
            outs.push(Out::Log(format!("got {action:?} ({kind}, {} bytes)", raw.len())));
        }

        if !decrypted && action == "pairing_client_hello" {
            match self.session.handle_hello(&command, &random(), &random(), now) {
                Ok(ready) => {
                    self.plaintext_blocked = true;
                    outs.push(Out::Say("The Muse app has connected."));
                    outs.push(Out::Send(ready.to_string()));
                }
                Err(status) => self.status(status, 0, now, outs),
            }
        } else if !decrypted && action == "pairing_encrypted" {
            match self.session.decrypt(&command, now) {
                Ok(plain) => self.message(plain.as_bytes(), true, now, outs),
                Err(status) => {
                    self.status(status, 0, now, outs);
                    outs.push(Out::Disconnect(300));
                }
            }
        } else if action == "get_device_info" {
            // Public, so always answered; the app asks again before it redoes the handshake.
            outs.push(Out::Send(self.device_info().to_string()));
        } else if !decrypted && self.plaintext_blocked {
            // Ignored: only encrypted commands count from here on.
        } else if !decrypted && sensitive {
            self.status("error_encryption_required", 0, now, outs);
        } else if decrypted && action == "pairing_client_finished" {
            match self.session.handle_client_finished(&command, now) {
                0 => {
                    self.status(protocol::ERROR_DECRYPT, 0, now, outs);
                    outs.push(Out::Disconnect(300));
                }
                generation => {
                    outs.push(Out::Say("Confirmed in the app."));
                    self.status("pairing_confirmed", generation, now, outs);
                    self.just_confirmed = true;
                }
            }
        } else if decrypted && sensitive && !self.session.confirmed(now) {
            self.status("error_pairing_confirm_required", 0, now, outs);
        } else if decrypted && action == "wifi_scan" {
            // This machine is online already, so the one choice is its own
            // connection, marked open so that the app asks for no password.
            let networks = match self.online {
                true => json!([{ "ssid": self.network_name, "rssi": -40, "secure": false }]),
                false => json!([]),
            };
            let message = json!({ "type": "wifi_scan_result", "networks": networks }).to_string();
            if let Some(envelope) = self.session.encrypt_json(&message, 0, now) {
                outs.push(Out::Send(envelope.to_string()));
            }
        } else if decrypted && action == "provision_v2" {
            self.provision(&command, now, outs);
        } else {
            self.status("error_unknown_action", 0, now, outs);
        }
    }

    fn device_info(&self) -> Value {
        let id = &self.session.identity;
        let mut info = Map::new();
        info.insert("type".into(), "device_info".into());
        info.insert("node_id".into(), id.node_id.clone().into());
        info.insert("version".into(), id.firmware_version.clone().into());
        self.session.device_info(&mut info);
        info.insert("build_sha".into(), "".into());
        info.insert("network_ready".into(), self.online.into());
        Value::Object(info)
    }

    fn provision(&mut self, command: &Value, now: u64, outs: &mut Vec<Out>) {
        let text = |key: &str| command.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        let is_text = |key: &str| command.get(key).is_some_and(Value::is_string);
        let offer = Offer {
            access_token: text("access_token"),
            refresh_token: text("refresh_token"),
            username: text("username"),
            api_url: text("api_url"),
            api_url_v2: text("api_url_v2"),
            noise_host: text("noise_host"),
            preferred_vm_id: Some(text("preferred_vm_id"))
                .filter(|id| id.len() <= 64 && id.bytes().all(|b| b.is_ascii_graphic()))
                .unwrap_or_default(),
        };
        let usable = |token: &str| !token.is_empty() && !token.contains(['\r', '\n']);
        // The Wi-Fi network it names is not used: this machine is online already.
        if !is_text("ssid")
            || !is_text("password")
            || !usable(&offer.access_token)
            || !usable(&offer.refresh_token)
            || text("token_type") != "device"
        {
            return self.status("error_missing_credentials", 0, now, outs);
        }
        let api = |url: &str| url.is_empty() || API_URLS.contains(&url);
        if !api(&offer.api_url) || !api(&offer.api_url_v2) || !["", NOISE_HOST].contains(&offer.noise_host.as_str()) {
            outs.push(Out::Say("The app named a server that is not known to be Muse's; refused."));
            return self.status("error_invalid_host", 0, now, outs);
        }
        if self.provisioning {
            return self.status("error_operation_in_progress", 0, now, outs);
        }
        match self.session.mark_provisioning(now) {
            0 => self.status("error_pairing_confirm_required", 0, now, outs),
            generation => {
                self.provisioning = true;
                self.status("wifi_connecting", generation, now, outs);
                outs.push(Out::Provision(generation, offer));
            }
        }
    }

    /// Whether Muse can be reached, checked for an offer.
    pub fn online(&mut self, generation: u32, online: bool, now: u64) -> Vec<Out> {
        let mut outs = Vec::new();
        self.online = online;
        if online {
            self.status("wifi_connected", generation, now, &mut outs);
        } else {
            // It stays open, so that the app can try again.
            self.provisioning = false;
            self.session.extend_provisioning(generation, now);
            outs.push(Out::Say("Muse cannot be reached: check this machine's internet connection."));
            self.status("wifi_failed", generation, now, &mut outs);
        }
        outs
    }

    /// Whether Muse took the offered tokens. `save` stores them, and is called
    /// only if the app is still waiting. Returns true once paired.
    pub fn checked(
        &mut self,
        generation: u32,
        accepted: bool,
        now: u64,
        save: impl FnOnce() -> bool,
    ) -> (bool, Vec<Out>) {
        let mut outs = Vec::new();
        self.provisioning = false;
        let status = if !accepted {
            "auth_failed"
        } else if self.session.is_provisioning(generation, now) && save() {
            "auth_ok"
        } else {
            "error_storage"
        };
        self.status(status, generation, now, &mut outs);
        let paired = status == "auth_ok";
        if !paired {
            outs.push(Out::Disconnect(500));
        }
        (paired, outs)
    }

    fn status(&mut self, status: &'static str, generation: u32, now: u64, outs: &mut Vec<Out>) {
        if let Some(envelope) = self.session.encrypt_status(status, Some(&self.sdk_token), generation, now) {
            outs.push(Out::Log(format!("answering {status}")));
            outs.push(Out::Send(envelope.to_string()));
        } else if generation == 0 && !self.plaintext_blocked && PLAINTEXT_STATUSES.contains(&status) {
            outs.push(Out::Log(format!("answering {status} (plain)")));
            outs.push(Out::Raw(status));
        } else {
            outs.push(Out::Log(format!("not answering {status}: no session")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::tests::{hello, identity};

    fn sent(outs: &[Out]) -> Vec<String> {
        let text = |o: &Out| match o {
            Out::Send(text) => Some(text.clone()),
            Out::Raw(text) => Some(text.to_string()),
            _ => None,
        };
        outs.iter().filter_map(text).collect()
    }

    // The encrypted part is tested against tests/fake_bluez.py.
    #[test]
    fn plaintext_commands() {
        let mut setup = Setup::new(identity(), "token".into());
        let info = sent(&setup.packet(br#"{"action":"get_device_info"}"#, 0));
        let info: Value = serde_json::from_str(&info[0]).unwrap();
        assert_eq!((&info["pairing_policy"], &info["network_ready"]), (&"confirm_app".into(), &false.into()));
        assert_eq!(sent(&setup.packet(br#"{"action":"provision_v2"}"#, 0)), ["error_encryption_required"]);
        assert_eq!(sent(&setup.packet(br#"{"action":"pairing_client_hello"}"#, 0)), ["error_pairing_invalid_hello"]);
        assert!(sent(&setup.packet(b"nonsense", 0)).is_empty());

        assert!(sent(&setup.packet(hello().to_string().as_bytes(), 0))[0].contains("pairing_ready"));
        assert!(sent(&setup.packet(br#"{"action":"wifi_scan"}"#, 0)).is_empty()); // plaintext, after the hello
        assert_eq!(sent(&setup.packet(br#"{"action":"get_device_info"}"#, 0)).len(), 1);
        setup.disconnected();
        assert_eq!(sent(&setup.packet(br#"{"action":"wifi_scan"}"#, 0)), ["error_encryption_required"]);
    }

    #[test]
    fn nothing_is_saved_once_the_app_has_gone() {
        let mut setup = Setup::new(identity(), "token".into());
        let (paired, _) = setup.checked(1, true, 0, || panic!("saved"));
        assert!(!paired);
    }
}
