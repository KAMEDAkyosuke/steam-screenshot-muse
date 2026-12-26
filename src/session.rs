//! One connection to the Muse VM: WebSocket, Noise, link.register, then chat
//! posts. Follows muse-gadget-esp32's chat firmware and the SDK's
//! linux/src/musegadget/link_client.py.
//!
//! SPDX-License-Identifier: Apache-2.0 (LICENSE-APACHE); © Meta Platforms, Inc. and affiliates.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::header::{HeaderValue, AUTHORIZATION, USER_AGENT};
use tungstenite::{Message, WebSocket};

use crate::api::Vm;
use crate::noise::{Handshake, Header, Inbound, Service, Transport};

const CONTROL_STREAM: i64 = 1;
const CHAT_STREAM: i64 = 3;
/// Larger request bodies go in parts, as in the SDK (MAX_INLINE_REQUEST_BYTES,
/// REQUEST_CHUNK_BYTES).
const MAX_INLINE_BODY: usize = 64 * 1024;
const BODY_CHUNK: usize = 16 * 1024;
const MAX_ANSWER: usize = 1024 * 1024;
const REGISTER_TIMEOUT: Duration = Duration::from_secs(30);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);

pub enum ConnectError {
    /// The server answered the WebSocket upgrade with this status.
    Upgrade(u16),
    Failed(String),
}

pub enum PostError {
    /// Muse did not get the whole request.
    NotSent(String),
    /// Muse got the whole request, but its answer did not arrive.
    Unanswered(String),
}

pub struct Session<S: Read + Write> {
    ws: WebSocket<S>,
    transport: Transport,
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("no random numbers");
    bytes
}

/// A chunk ID: any positive int64.
fn chunk_id() -> u64 {
    (u64::from_le_bytes(random()) >> 1) | 1
}

pub fn uuid4() -> String {
    let mut b: [u8; 16] = random();
    b[6] = (b[6] & 0x0F) | 0x40;
    b[8] = (b[8] & 0x3F) | 0x80;
    let hex: String = b.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

fn escape(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

impl<S: Read + Write> Session<S> {
    /// Opens the session on a connected (TLS) stream, whose reads must time out.
    pub fn open(stream: S, base: &str, vm: &Vm) -> Result<Session<S>, ConnectError> {
        let failed = |what: &str, e: String| ConnectError::Failed(format!("{what}: {e}"));
        let mut request = format!("{base}/v1/noise?vm_id={}", escape(&vm.id))
            .into_client_request()
            .map_err(|e| failed("WebSocket", e.to_string()))?;
        let mut bearer = HeaderValue::from_str(&format!("Bearer {}", vm.token))
            .map_err(|_| failed("WebSocket", "bad VM token".to_string()))?;
        bearer.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, bearer);
        request.headers_mut().insert(
            USER_AGENT,
            HeaderValue::from_static(concat!("steam-screenshot-muse/", env!("CARGO_PKG_VERSION"))),
        );
        let (mut ws, _) = tungstenite::client(request, stream).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)) => {
                ConnectError::Upgrade(r.status().as_u16())
            }
            tungstenite::HandshakeError::Failure(e) => failed("WebSocket", e.to_string()),
            _ => failed("WebSocket", "timed out".to_string()),
        })?;

        let deadline = Instant::now() + REGISTER_TIMEOUT;
        let (mut handshake, msg1) = Handshake::start(random());
        ws.send(Message::binary(msg1)).map_err(|e| failed("Noise", e.to_string()))?;
        let msg2 = receive(&mut ws, deadline).map_err(|e| failed("Noise", e))?;
        handshake.read_message2(&msg2).map_err(|e| failed("Noise", format!("{e:?}")))?;
        let (msg3, transport) = handshake.write_message3(random()).map_err(|e| failed("Noise", format!("{e:?}")))?;
        ws.send(Message::binary(msg3)).map_err(|e| failed("Noise", e.to_string()))?;
        Ok(Session { ws, transport })
    }

    fn send(&mut self, messages: Vec<Vec<u8>>) -> Result<(), String> {
        for m in messages {
            self.ws.send(Message::binary(m)).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn next_frame(&mut self, deadline: Instant) -> Result<Inbound, String> {
        loop {
            let message = receive(&mut self.ws, deadline)?;
            if let Some(frame) = self.transport.receive(&message).map_err(|e| format!("Noise: {e:?}"))? {
                return Ok(frame);
            }
        }
    }

    /// Registers as the paired gadget, so that Muse takes the posts as this
    /// device's. It offers no commands: Muse can run nothing here.
    pub fn register(&mut self, node_id: &str, display_name: &str) -> Result<(), String> {
        let open = self.transport.request(
            Service::Gadget,
            CONTROL_STREAM,
            "POST",
            "/api/gadget/control",
            &[],
            &[],
            false,
            chunk_id(),
        );
        self.send(open)?;
        let id = uuid4();
        let request = json!({
            "type": "req",
            "id": id,
            "method": "link.register",
            "params": {
                "node_id": node_id,
                "display_name": display_name,
                "platform": "linux",
                "version": env!("CARGO_PKG_VERSION"),
                "device_family": "gadget",
                "model_id": "steam-screenshot-muse",
                "metadata": { "model_name": "Steam screenshots" },
                "is_wakeup_supported": false,
                "commands_v2": {},
            },
        })
        .to_string();
        // Control messages: a little-endian u32 length, then JSON.
        let mut message = (request.len() as u32).to_le_bytes().to_vec();
        message.extend_from_slice(request.as_bytes());
        let chunk = self.transport.body_chunk(Service::Gadget, CONTROL_STREAM, &message, false, chunk_id());
        self.send(chunk)?;

        let deadline = Instant::now() + REGISTER_TIMEOUT;
        let mut pending: Vec<u8> = Vec::new();
        loop {
            let (data, ended) = match self.next_frame(deadline)? {
                Inbound::Response { stream_id: CONTROL_STREAM, status, body, end_body } => {
                    if !(200..300).contains(&status) {
                        return Err(format!("registering was refused: HTTP {status}"));
                    }
                    (body, end_body)
                }
                Inbound::BodyChunk { stream_id: CONTROL_STREAM, data, end_body } => (data, end_body),
                Inbound::Reset { stream_id: CONTROL_STREAM, code } => {
                    return Err(format!("registering was cut off ({code})"));
                }
                _ => continue,
            };
            pending.extend_from_slice(&data);
            while let Some(len) = pending.first_chunk::<4>().map(|b| u32::from_le_bytes(*b) as usize) {
                if len > MAX_ANSWER {
                    return Err("registering: message too long".to_string());
                }
                if pending.len() < 4 + len {
                    break;
                }
                let reply: Option<Value> = serde_json::from_slice(&pending[4..4 + len]).ok();
                pending.drain(..4 + len);
                let Some(reply) = reply.filter(|r| r.get("id").and_then(Value::as_str) == Some(&id)) else { continue };
                let error = reply.get("error").is_some_and(|e| !e.is_null() && e != &Value::Bool(false));
                if error || reply.get("ok") == Some(&Value::Bool(false)) {
                    return Err("registering was refused".to_string());
                }
                return Ok(());
            }
            if ended {
                return Err("registering: the connection ended".to_string());
            }
        }
    }

    /// Posts a chat turn; returns the HTTP status and the body of the answer.
    pub fn post_chat(&mut self, body: &Value) -> Result<(i32, Vec<u8>), PostError> {
        let body = body.to_string();
        let request_id = uuid4();
        let headers = [
            Header { key: "Content-Type", value: "application/json" },
            Header { key: "x-request-id", value: &request_id },
            Header { key: "x-app-id", value: "musegadget" },
        ];
        let inline = body.len() <= MAX_INLINE_BODY;
        let first: &[u8] = if inline { body.as_bytes() } else { &[] };
        let frames = self.transport.request(
            Service::Daemon,
            CHAT_STREAM,
            "POST",
            "/chat/stream",
            &headers,
            first,
            inline,
            chunk_id(),
        );
        self.send(frames).map_err(PostError::NotSent)?;
        if !inline {
            let count = body.len().div_ceil(BODY_CHUNK);
            for (i, part) in body.as_bytes().chunks(BODY_CHUNK).enumerate() {
                let frames =
                    self.transport.body_chunk(Service::Daemon, CHAT_STREAM, part, i + 1 == count, chunk_id());
                self.send(frames).map_err(PostError::NotSent)?;
            }
        }

        let deadline = Instant::now() + ANSWER_TIMEOUT;
        let mut status = 0;
        let mut answer = Vec::new();
        loop {
            let (data, end) = match self.next_frame(deadline).map_err(PostError::Unanswered)? {
                Inbound::Response { stream_id: CHAT_STREAM, status: s, body, end_body } => {
                    status = s;
                    (body, end_body)
                }
                Inbound::BodyChunk { stream_id: CHAT_STREAM, data, end_body } => (data, end_body),
                Inbound::Reset { stream_id: CHAT_STREAM, code } => {
                    return Err(PostError::Unanswered(format!("Muse cut the request off ({code})")));
                }
                _ => continue,
            };
            answer.extend_from_slice(&data);
            if end || answer.len() > MAX_ANSWER {
                return Ok((status, answer));
            }
        }
    }

    pub fn close(mut self) {
        let _ = self.ws.close(None);
        let _ = self.ws.flush();
    }
}

/// The next binary message. Pings are answered by tungstenite.
fn receive<S: Read + Write>(ws: &mut WebSocket<S>, deadline: Instant) -> Result<Vec<u8>, String> {
    loop {
        if Instant::now() >= deadline {
            return Err("no answer in time".to_string());
        }
        match ws.read() {
            Ok(Message::Binary(data)) => return Ok(data.to_vec()),
            Ok(Message::Close(_)) => return Err("the connection was closed".to_string()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
}
