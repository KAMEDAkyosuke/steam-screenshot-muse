//! The Muse API calls a paired gadget makes, as the SDK does
//! (linux/src/musegadget/muse_api.py, esp32/main/vm_api.c): look up the VM,
//! wake it, and refresh the device tokens.
//!
//! SPDX-License-Identifier: Apache-2.0 (LICENSE-APACHE); © Meta Platforms, Inc. and affiliates.

use std::time::Duration;

use serde_json::Value;

const USER_AGENT: &str = concat!("steam-screenshot-muse/", env!("CARGO_PKG_VERSION"));

pub struct Api {
    agent: ureq::Agent,
}

pub struct Vm {
    pub id: String,
    pub token: String,
}

pub enum FetchError {
    /// 401 or 403: refresh the tokens first.
    Refused(u16),
    Failed(String),
}

pub enum RefreshError {
    /// 401: the pairing is over.
    Revoked,
    /// The server did not use the refresh token.
    Unused(String),
    /// The server may have replaced the tokens, but the new ones did not arrive.
    Unanswered(String),
}

impl Api {
    pub fn new() -> Api {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // A redirect must not carry a token elsewhere.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .into();
        Api { agent }
    }

    pub fn fetch_vm(&self, base: &str, access_token: &str, preferred: &str) -> Result<Vm, FetchError> {
        let mut resp = self
            .agent
            .get(format!("{base}/fetch_vms"))
            .header("Authorization", format!("Bearer {access_token}"))
            .header("X-API-Version", "1.0.0")
            .header("User-Agent", USER_AGENT)
            .call()
            .map_err(|e| FetchError::Failed(format!("fetch_vms: {e}")))?;
        match resp.status().as_u16() {
            200 => {}
            status @ (401 | 403) => return Err(FetchError::Refused(status)),
            status => return Err(FetchError::Failed(format!("fetch_vms: HTTP {status}"))),
        }
        let body = resp.body_mut().read_to_string().map_err(|e| FetchError::Failed(format!("fetch_vms: {e}")))?;
        pick(&body, preferred).map_err(FetchError::Failed)
    }

    /// Asks for a suspended VM to be started. Only tried: the next attempt to
    /// connect shows whether it helped.
    pub fn wake_vm(&self, base: &str, access_token: &str, vm_id: &str) {
        let result = self
            .agent
            .post(format!("{base}/vm/wake"))
            .header("Authorization", format!("Bearer {access_token}"))
            .header("X-API-Version", "1.0.0")
            .header("Content-Type", "application/json")
            .header("User-Agent", USER_AGENT)
            .send(serde_json::json!({ "vm_id": vm_id }).to_string());
        match result {
            Ok(r) => println!("INFO asked Muse to wake the VM: HTTP {}", r.status().as_u16()),
            Err(e) => println!("WARNING could not ask Muse to wake the VM: {e}"),
        }
    }

    /// Replaces both tokens; returns the new (access, refresh) pair.
    pub fn refresh(&self, base: &str, refresh_token: &str, node_id: &str) -> Result<(String, String), RefreshError> {
        // The access token is never sent here, and the raw refresh token is
        // what follows the last ':' (see the SDK's refresh_device_token).
        let raw = refresh_token.rsplit(':').next().unwrap_or("");
        let result = self
            .agent
            .post(format!("{base}/device_token/refresh"))
            .header("Authorization", format!("Bearer hatch_refresh:{raw}"))
            .header("Content-Type", "application/json")
            .header("User-Agent", USER_AGENT)
            .send(serde_json::json!({ "device_id": node_id }).to_string());
        let mut resp = result.map_err(|e| match e {
            // Not connected, so not sent. Any other error may have come later.
            ureq::Error::HostNotFound
            | ureq::Error::ConnectionFailed
            | ureq::Error::Timeout(ureq::Timeout::Resolve | ureq::Timeout::Connect) => {
                RefreshError::Unused(format!("refresh: {e}"))
            }
            e => RefreshError::Unanswered(format!("refresh: {e}")),
        })?;
        match resp.status().as_u16() {
            200..=299 => {}
            401 => return Err(RefreshError::Revoked),
            status @ (300..=499 | 503) => return Err(RefreshError::Unused(format!("refresh: HTTP {status}"))),
            status => return Err(RefreshError::Unanswered(format!("refresh: HTTP {status}"))),
        }
        let body = resp.body_mut().read_to_string().map_err(|e| RefreshError::Unanswered(format!("refresh: {e}")))?;
        tokens(&body).ok_or_else(|| RefreshError::Unanswered("refresh: the answer has no tokens".to_string()))
    }
}

fn tokens(body: &str) -> Option<(String, String)> {
    let data: Value = serde_json::from_str(body).ok()?;
    let data = data.get("payload").filter(|p| p.is_object()).unwrap_or(&data);
    let take = |key: &str| {
        let token = data.get(key)?.as_str()?;
        (!token.is_empty() && !token.contains(['\r', '\n'])).then(|| token.to_string())
    };
    Some((take("access_token")?, take("refresh_token")?))
}

/// The VM's ID, else the first host label of its URL (muse_api.vm_session_id).
fn vm_id(entry: &Value) -> Option<String> {
    if let Some(id) = entry.get("vm_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return Some(id.to_string());
    }
    let url = ["vm_ws_url", "vm_url"].iter().find_map(|k| entry.get(k)?.as_str())?;
    let (label, _) = url.split_once("://")?.1.split_once('.')?;
    (!label.is_empty() && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')).then(|| label.to_string())
}

/// The VM the app used at pairing, else the default one, else the first.
fn pick(body: &str, preferred: &str) -> Result<Vm, String> {
    let data: Value = serde_json::from_str(body).map_err(|_| "fetch_vms: not JSON")?;
    let list = data.get("vm_list").and_then(Value::as_array).ok_or_else(|| {
        let title = data.get("error_title").and_then(Value::as_str).unwrap_or("no vm_list");
        format!("fetch_vms: {title}")
    })?;
    let vms: Vec<(Vm, bool)> = list
        .iter()
        .filter_map(|e| {
            let token = e.get("vm_auth_token")?.as_str().filter(|t| !t.is_empty() && !t.contains(['\r', '\n']))?;
            let default = e.get("default").and_then(Value::as_bool).unwrap_or(false);
            Some((Vm { id: vm_id(e)?, token: token.to_string() }, default))
        })
        .collect();
    let index = vms
        .iter()
        .position(|(vm, _)| !preferred.is_empty() && vm.id == preferred)
        .or_else(|| vms.iter().position(|(_, default)| *default))
        .unwrap_or(0);
    vms.into_iter().nth(index).map(|(vm, _)| vm).ok_or_else(|| "fetch_vms: no VM for this gadget".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_a_vm() {
        let body = r#"{"vm_list":[{"vm_id":"a","vm_auth_token":"1"},{"vm_ws_url":"wss://b.x.y","vm_auth_token":"2","default":true},{"vm_id":"c"}]}"#;
        assert_eq!(pick(body, "").ok().unwrap().id, "b");
        assert_eq!(pick(body, "a").ok().unwrap().id, "a");
        assert_eq!(pick(body, "c").ok().unwrap().id, "b"); // it has no token
        assert!(pick(r#"{"vm_list":[]}"#, "").is_err());
    }

    #[test]
    fn reads_tokens() {
        let pair = Some(("a".to_string(), "r".to_string()));
        assert_eq!(tokens(r#"{"access_token":"a","refresh_token":"r"}"#), pair);
        assert_eq!(tokens(r#"{"payload":{"access_token":"a","refresh_token":"r"}}"#), pair);
        assert_eq!(tokens(r#"{"access_token":"a"}"#), None);
    }
}
