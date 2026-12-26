//! The pairing service on this machine's own Bluetooth, through BlueZ over
//! D-Bus: a GATT server with one characteristic the app writes to (RX) and one
//! that notifies it (TX), and its advertisement, as the SDK's
//! linux/src/musegadget/ble_server.py. BlueZ lets any user do this.
//!
//! SPDX-License-Identifier: Apache-2.0 (LICENSE-APACHE); © Meta Platforms, Inc. and affiliates.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{fdo, interface, message, MatchRule};

const SERVICE_UUID: &str = "7fdd3d1c-38ea-46cf-8b46-314ecf5f240c";
const RX_UUID: &str = "4d593029-28a2-4a6e-a1f0-3c2d5e8f9b01";
const TX_UUID: &str = "d75dc4ca-7b2b-4e9c-8f0a-1d2e3f4a5b6c";
/// The app reads this entry's byte as "already paired"; 0xFFFF is no company.
const PAIRED_FLAG: u16 = 0xFFFF;

const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const GATT_MANAGER: &str = "org.bluez.GattManager1";
const ADV_MANAGER: &str = "org.bluez.LEAdvertisingManager1";
const CHARACTERISTIC: &str = "org.bluez.GattCharacteristic1";

const APP_PATH: &str = "/muse/screenshot/app";
const SERVICE_PATH: &str = "/muse/screenshot/app/service0";
const RX_PATH: &str = "/muse/screenshot/app/service0/char0";
const TX_PATH: &str = "/muse/screenshot/app/service0/char1";
const ADV_PATH: &str = "/muse/screenshot/advertisement";
const AGENT_PATH: &str = "/muse/screenshot/agent";
const AGENT_MANAGER: &str = "org.bluez.AgentManager1";

pub enum Event {
    /// The app wrote something. BlueZ names the phone and the ATT MTU.
    Write { data: Vec<u8>, device: String, mtu: Option<u16> },
    Disconnected { device: String },
    /// Comes just before it, from BlueZ 5.82 on: who ended the connection.
    Reason { device: String, reason: String },
    /// A device asked to bond, and whether it may.
    Bond { accepted: bool },
    /// BlueZ ended the advertisement: Bluetooth was turned off or restarted.
    Released,
}

type Handler = Arc<dyn Fn(Event) + Send + Sync>;

/// The device that wrote last: the phone.
type Phone = Arc<Mutex<String>>;

struct Service;

#[interface(name = "org.bluez.GattService1")]
impl Service {
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> &str {
        SERVICE_UUID
    }

    #[zbus(property)]
    fn primary(&self) -> bool {
        true
    }
}

struct Rx(Handler, Phone);

// Without tasks of their own, so that writes are handled in order.
#[interface(name = "org.bluez.GattCharacteristic1", spawn = false)]
impl Rx {
    fn write_value(&self, value: Vec<u8>, options: HashMap<String, OwnedValue>) {
        let device = options.get("device").and_then(|v| ObjectPath::try_from(&**v).ok());
        let mtu = options.get("mtu").and_then(|v| u16::try_from(&**v).ok());
        let device = device.map(|d| d.to_string()).unwrap_or_default();
        *self.1.lock().unwrap() = device.clone();
        (self.0)(Event::Write { data: value, device, mtu });
    }

    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> &str {
        RX_UUID
    }

    #[zbus(property)]
    fn service(&self) -> ObjectPath<'_> {
        ObjectPath::from_static_str_unchecked(SERVICE_PATH)
    }

    #[zbus(property)]
    fn flags(&self) -> Vec<&str> {
        vec!["write", "write-without-response"]
    }
}

struct Tx(Arc<Mutex<Vec<u8>>>);

#[interface(name = "org.bluez.GattCharacteristic1", spawn = false)]
impl Tx {
    fn read_value(&self, _options: HashMap<String, OwnedValue>) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }

    fn start_notify(&self) {}

    fn stop_notify(&self) {}

    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> &str {
        TX_UUID
    }

    #[zbus(property)]
    fn service(&self) -> ObjectPath<'_> {
        ObjectPath::from_static_str_unchecked(SERVICE_PATH)
    }

    #[zbus(property)]
    fn flags(&self) -> Vec<&str> {
        vec!["read", "notify"]
    }
}

struct Advertisement {
    name: String,
    handler: Handler,
}

#[interface(name = "org.bluez.LEAdvertisement1")]
impl Advertisement {
    fn release(&self) {
        (self.handler)(Event::Released);
    }

    #[zbus(property)]
    fn type_(&self) -> &str {
        "peripheral"
    }

    #[zbus(property)]
    fn local_name(&self) -> &str {
        &self.name
    }

    #[zbus(property, name = "ServiceUUIDs")]
    fn service_uuids(&self) -> Vec<&str> {
        vec![SERVICE_UUID]
    }

    #[zbus(property)]
    fn manufacturer_data(&self) -> HashMap<u16, Value<'_>> {
        HashMap::from([(PAIRED_FLAG, Value::from(vec![0u8]))])
    }
}

/// Answers BlueZ when a device wants to bond: yes to the phone that is talking
/// to us, no to any other. A phone is asked to bond when BlueZ reads its
/// battery level, and the connection ends if that is refused.
struct Agent(Handler, Phone, Arc<Mutex<Vec<String>>>);

impl Agent {
    fn decide(&self, device: &ObjectPath) -> fdo::Result<()> {
        let accepted = *self.1.lock().unwrap() == device.as_str();
        (self.0)(Event::Bond { accepted });
        if accepted {
            self.2.lock().unwrap().push(device.to_string());
            Ok(())
        } else {
            Err(fdo::Error::AccessDenied("not the phone being paired".to_string()))
        }
    }
}

#[interface(name = "org.bluez.Agent1")]
impl Agent {
    fn request_authorization(&self, device: ObjectPath<'_>) -> fdo::Result<()> {
        self.decide(&device)
    }

    fn request_confirmation(&self, device: ObjectPath<'_>, _passkey: u32) -> fdo::Result<()> {
        self.decide(&device)
    }

    fn authorize_service(&self, _device: ObjectPath<'_>, _uuid: &str) -> fdo::Result<()> {
        Err(fdo::Error::AccessDenied("no services".to_string()))
    }

    fn cancel(&self) {}

    fn release(&self) {}
}

/// The service, on the air until this is dropped.
pub struct Server {
    conn: Connection,
    adapter: String,
    /// The adapter's settings from before.
    alias: String,
    pairable: bool,
    powered: bool,
    value: Arc<Mutex<Vec<u8>>>,
    /// Devices bonded with here; the bonds are removed at the end.
    bonded: Arc<Mutex<Vec<String>>>,
}

fn proxy<'a>(conn: &Connection, path: &'a str, interface: &'a str) -> zbus::Result<Proxy<'a>> {
    Proxy::new(conn, BLUEZ, path, interface)
}

/// The adapters that can serve the app: GATT, and advertising with a free slot.
fn adapters(conn: &Connection) -> zbus::Result<Vec<String>> {
    let objects = proxy(conn, "/", "org.freedesktop.DBus.ObjectManager")?
        .call::<_, _, fdo::ManagedObjects>("GetManagedObjects", &())?;
    let mut usable: Vec<String> = objects
        .iter()
        .filter(|(_, interfaces)| {
            let has = |name: &str| interfaces.keys().any(|i| i.as_str() == name);
            let slots = interfaces
                .iter()
                .find(|(i, _)| i.as_str() == ADV_MANAGER)
                .and_then(|(_, p)| u8::try_from(&**p.get("SupportedInstances")?).ok());
            has(ADAPTER) && has(GATT_MANAGER) && has(ADV_MANAGER) && slots != Some(0)
        })
        .map(|(path, _)| path.to_string())
        .collect();
    usable.sort();
    Ok(usable)
}

impl Server {
    /// Turns Bluetooth on if needed and starts advertising as `name`.
    /// With `bonding`, a phone may bond for the time being.
    pub fn open(name: &str, bonding: bool, handler: impl Fn(Event) + Send + Sync + 'static) -> Result<Server, String> {
        let handler: Handler = Arc::new(handler);
        let conn = Connection::system().map_err(|e| format!("cannot reach the system D-Bus: {e}"))?;
        // An adapter takes a moment to appear after Bluetooth was started.
        let deadline = Instant::now() + Duration::from_secs(10);
        let found = loop {
            let found = adapters(&conn);
            if found.as_ref().is_ok_and(|f| !f.is_empty()) || Instant::now() > deadline {
                break found.map_err(|e| format!("cannot reach BlueZ, the Bluetooth service: {e}"))?;
            }
            thread::sleep(Duration::from_millis(500));
        };
        let mut error = "no Bluetooth adapter that can be used for pairing was found".to_string();
        for path in found {
            match Server::turn_on(&conn, &path) {
                Ok(server) => {
                    server.start(name, bonding, handler).map_err(|e| format!("BlueZ refused the pairing service: {e}"))?;
                    return Ok(server);
                }
                Err(e) => error = format!("Bluetooth does not turn on ({e}): check `rfkill list`"),
            }
        }
        Err(error)
    }

    fn turn_on(conn: &Connection, path: &str) -> zbus::Result<Server> {
        let adapter = proxy(conn, path, ADAPTER)?;
        let alias: String = adapter.get_property("Alias")?;
        let name: String = adapter.get_property("Name")?;
        let powered: bool = adapter.get_property("Powered")?;
        let pairable = adapter.get_property("Pairable")?;
        if !powered {
            adapter.set_property("Powered", true)?;
        }
        Ok(Server {
            conn: conn.clone(),
            adapter: path.to_string(),
            // Without an alias of its own, an adapter shows its name; an empty one goes back to that.
            alias: if alias == name { String::new() } else { alias },
            pairable,
            powered,
            value: Arc::default(),
            bonded: Arc::default(),
        })
    }

    fn start(&self, name: &str, bonding: bool, handler: Handler) -> zbus::Result<()> {
        // The phone reads this name as well as the advertised one.
        let adapter = proxy(&self.conn, &self.adapter, ADAPTER)?;
        adapter.set_property("Alias", name)?;
        adapter.set_property("Pairable", bonding)?;

        let rule = MatchRule::builder()
            .msg_type(message::Type::Signal)
            .sender(BLUEZ)?
            .interface("org.freedesktop.DBus.Properties")?
            .member("PropertiesChanged")?
            .arg(0, DEVICE)?
            .build();
        let changes = MessageIterator::for_match_rule(rule, &self.conn, Some(256))?;
        let on_change = handler.clone();
        thread::spawn(move || {
            for change in changes.flatten() {
                let body = change.body();
                let Ok((_, changed, _)) = body.deserialize::<(String, HashMap<String, Value>, Vec<String>)>() else {
                    continue;
                };
                if let (Some(Value::Bool(false)), Some(path)) = (changed.get("Connected"), change.header().path()) {
                    on_change(Event::Disconnected { device: path.to_string() });
                }
            }
        });

        let rule = MatchRule::builder()
            .msg_type(message::Type::Signal)
            .sender(BLUEZ)?
            .interface(DEVICE)?
            .member("Disconnected")?
            .build();
        let reasons = MessageIterator::for_match_rule(rule, &self.conn, Some(16))?;
        let on_reason = handler.clone();
        thread::spawn(move || {
            for signal in reasons.flatten() {
                let body = signal.body();
                if let (Ok((reason, _)), Some(path)) = (body.deserialize::<(String, String)>(), signal.header().path()) {
                    on_reason(Event::Reason { device: path.to_string(), reason });
                }
            }
        });

        let objects = self.conn.object_server();
        objects.at(SERVICE_PATH, Service)?;
        let phone = Phone::default();
        objects.at(RX_PATH, Rx(handler.clone(), phone.clone()))?;
        if bonding {
            objects.at(AGENT_PATH, Agent(handler.clone(), phone, self.bonded.clone()))?;
            // The default one until it is unregistered; then Steam's is again.
            let agent = ObjectPath::try_from(AGENT_PATH)?;
            let manager = proxy(&self.conn, "/org/bluez", AGENT_MANAGER)?;
            manager.call::<_, _, ()>("RegisterAgent", &(&agent, "NoInputNoOutput"))?;
            manager.call::<_, _, ()>("RequestDefaultAgent", &(&agent,))?;
        }
        objects.at(TX_PATH, Tx(self.value.clone()))?;
        objects.at(APP_PATH, fdo::ObjectManager)?;
        objects.at(ADV_PATH, Advertisement { name: name.to_string(), handler })?;
        let options = HashMap::<&str, Value>::new();
        let app = ObjectPath::try_from(APP_PATH)?;
        proxy(&self.conn, &self.adapter, GATT_MANAGER)?
            .call::<_, _, ()>("RegisterApplication", &(app, &options))?;
        let advertisement = ObjectPath::try_from(ADV_PATH)?;
        proxy(&self.conn, &self.adapter, ADV_MANAGER)?
            .call::<_, _, ()>("RegisterAdvertisement", &(advertisement, &options))
    }

    /// Sends one packet to the app.
    pub fn notify(&self, packet: Vec<u8>) -> zbus::Result<()> {
        *self.value.lock().unwrap() = packet.clone();
        let changed = HashMap::from([("Value", Value::from(packet))]);
        self.conn.emit_signal(
            None::<&str>,
            TX_PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(CHARACTERISTIC, changed, Vec::<&str>::new()),
        )
    }

    pub fn disconnect(&self, device: &str) {
        if let Ok(device) = proxy(&self.conn, device, DEVICE) {
            let _ = device.call::<_, _, ()>("Disconnect", &());
        }
    }
}

impl Drop for Server {
    /// Takes the service off the air and puts the adapter's settings back.
    fn drop(&mut self) {
        for (manager, method, path) in
            [(ADV_MANAGER, "UnregisterAdvertisement", ADV_PATH), (GATT_MANAGER, "UnregisterApplication", APP_PATH)]
        {
            if let (Ok(manager), Ok(path)) = (proxy(&self.conn, &self.adapter, manager), ObjectPath::try_from(path)) {
                let _ = manager.call::<_, _, ()>(method, &(path,));
            }
        }
        if let (Ok(manager), Ok(agent)) =
            (proxy(&self.conn, "/org/bluez", AGENT_MANAGER), ObjectPath::try_from(AGENT_PATH))
        {
            let _ = manager.call::<_, _, ()>("UnregisterAgent", &(agent,)); // fails if there was none
        }
        for device in self.bonded.lock().unwrap().iter() {
            if let (Ok(adapter), Ok(device)) = (proxy(&self.conn, &self.adapter, ADAPTER), ObjectPath::try_from(device.as_str())) {
                let _ = adapter.call::<_, _, ()>("RemoveDevice", &(device,));
            }
        }
        let restored = proxy(&self.conn, &self.adapter, ADAPTER).and_then(|adapter| {
            adapter.set_property("Alias", self.alias.as_str())?;
            adapter.set_property("Pairable", self.pairable)?;
            if !self.powered {
                adapter.set_property("Powered", false)?;
            }
            Ok(())
        });
        if let Err(e) = restored {
            println!("WARNING could not put the Bluetooth settings back: {e}");
        }
    }
}

/// The name of the Wi-Fi network in use, from NetworkManager.
pub fn wifi_name() -> Option<String> {
    const NM: &str = "org.freedesktop.NetworkManager";
    let conn = Connection::system().ok()?;
    let get = |path: &str, interface: &str, name: &str| -> Option<OwnedValue> {
        Proxy::new(&conn, NM, path, interface).ok()?.get_property(name).ok()
    };
    let path = |value: OwnedValue| ObjectPath::try_from(&*value).ok().map(|p| p.to_string());
    let active = path(get("/org/freedesktop/NetworkManager", NM, "PrimaryConnection")?)?;
    // For Wi-Fi, the access point; "/" for others.
    let ap = path(get(&active, "org.freedesktop.NetworkManager.Connection.Active", "SpecificObject")?)?;
    let ssid = Vec::<u8>::try_from(get(&ap, "org.freedesktop.NetworkManager.AccessPoint", "Ssid")?).ok()?;
    String::from_utf8(ssid).ok().filter(|s| !s.is_empty())
}
