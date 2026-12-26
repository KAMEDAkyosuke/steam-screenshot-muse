"""BlueZ, the Muse app and Muse's API for the fake_bluez test: owns org.bluez on the bus in
DBUS_SYSTEM_BUS_ADDRESS, and once the program has registered, pairs with it as the app does.
The app's side is written from the SDK's protocol with `cryptography`, not from the Rust code.

    python3 fake_bluez.py API_PORT
"""

import base64
import hashlib
import json
import os
import sys
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer

import dbus
import dbus.mainloop.glib
import dbus.service
from cryptography.hazmat.primitives import hashes, hmac, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
from gi.repository import GLib

HCI, PHONE = "/org/bluez/hci0", "/org/bluez/hci0/dev_00_00_00_00_00_01"
PROPS = "org.freedesktop.DBus.Properties"
LABEL = "hatch-link ble setup v1"
TOKEN = "mgst_" + "A" * 43
MTU = 185
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SystemBus()
loop = GLib.MainLoop()
failed = []


def b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def unb64(text):
    return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))


def mac(key, data):
    h = hmac.HMAC(key, hashes.SHA256())
    h.update(data)
    return h.finalize()


class Api(BaseHTTPRequestHandler):
    def do_GET(self):
        good = self.path == "/fetch_vms" and self.headers["Authorization"] == "Bearer device:good"
        body = json.dumps({"vm_list": [{"vm_id": "vm-1", "vm_auth_token": "t"}]} if good else {}).encode()
        self.send_response(200 if good else 401)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


class App:
    """The phone: one handshake, then encrypted commands. Runs on the GLib loop, driven by replies."""

    def __init__(self, sender, objects):
        by_uuid = {}
        for path, interfaces in objects.items():
            for props in interfaces.values():
                if "UUID" in props:
                    by_uuid[str(props["UUID"])[:8]] = (path, props)
        assert by_uuid["7fdd3d1c"][1]["Primary"]
        rx, tx = by_uuid["4d593029"], by_uuid["d75dc4ca"]
        assert rx[1]["Service"] == tx[1]["Service"] == by_uuid["7fdd3d1c"][0]
        assert set(rx[1]["Flags"]) == {"write", "write-without-response"} and "notify" in tx[1]["Flags"]
        self.rx = dbus.Interface(bus.get_object(sender, rx[0], introspect=False), "org.bluez.GattCharacteristic1")
        dbus.Interface(bus.get_object(sender, tx[0], introspect=False), "org.bluez.GattCharacteristic1").StartNotify()
        bus.add_signal_receiver(self.notified, "PropertiesChanged", PROPS, sender, tx[0])
        self.chunks, self.talk = [], self.script()
        self.send(next(self.talk))

    def write(self, packet):
        # Without waiting, so that the order of writes matters.
        options = dbus.Dictionary({"device": dbus.ObjectPath(PHONE), "mtu": dbus.UInt16(MTU)}, signature="sv")
        self.rx.WriteValue(dbus.ByteArray(packet), options, reply_handler=lambda: None, error_handler=fail)

    def send(self, message):
        data = json.dumps(message).encode()
        parts = [data[i:i + 40] for i in range(0, len(data), 40)]
        for i, part in enumerate(parts):
            self.write(bytes([0xFE, i, len(parts)]) + part)

    def notified(self, interface, changed, invalidated):
        try:
            packet = bytes(changed["Value"])
            assert len(packet) <= min(MTU - 3, 160)
            if packet[0] != 0xFE:
                message = packet.decode()
            else:
                assert packet[1] == len(self.chunks)
                self.chunks.append(packet[3:])
                if len(self.chunks) < packet[2]:
                    return
                message, self.chunks = json.loads(b"".join(self.chunks)), []
            answer = self.talk.send(message)
            if answer:
                self.send(answer)
        except StopIteration:
            pass
        except Exception as e:
            fail(e)

    def seal(self, command):
        aad = f"{LABEL}|{self.sid}|m2d|{self.sent}".encode()
        sealed = self.tx_key.encrypt(bytes(4) + self.sent.to_bytes(8, "big"), json.dumps(command).encode(), aad)
        out = {"action": "pairing_encrypted", "session_id": self.sid, "counter": str(self.sent),
               "ciphertext": b64(sealed[:-16]), "tag": b64(sealed[-16:])}
        self.sent += 1
        return out

    def open(self, envelope):
        assert envelope["type"] == "pairing_encrypted" and envelope["counter"] == str(self.received), envelope
        aad = f"{LABEL}|{self.sid}|d2m|{self.received}".encode()
        nonce = b"\1\0\0\0" + self.received.to_bytes(8, "big")
        self.received += 1
        return json.loads(self.rx_key.decrypt(nonce, unb64(envelope["ciphertext"]) + unb64(envelope["tag"]), aad))

    def handshake(self, info):
        key = ec.generate_private_key(ec.SECP256R1())
        pub = key.public_key().public_bytes(serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint)
        nonce = os.urandom(16)
        ready = yield {"action": "pairing_client_hello", "version": 5, "pairing_auth": info["pairing_auth"],
                       "pairing_policy": info["pairing_policy"], "mobile_pub": b64(pub), "mobile_nonce": b64(nonce)}
        assert ready["type"] == "pairing_ready", ready
        text = "\n".join([
            "hatch-link-pairing-v5", "version=5", "initiator_role=mobile", "responder_role=link",
            f"device_id={info['device_id']}", f"node_id={info['node_id']}", f"mac={info['mac']}", "model=hatch_link",
            f"firmware_version={info['firmware_version']}", "selected_cipher_suite=p256-hkdf-sha256-aes-gcm-v1",
            "pairing_auth=none", "pairing_auth_epoch=0", "pairing_policy=confirm_app", "confirm_timeout_seconds=0",
            f"mobile_pub={b64(pub)}", f"device_pub={ready['device_pub']}", f"mobile_nonce={b64(nonce)}",
            f"device_nonce={ready['device_nonce']}"])
        digest = hashlib.sha256(text.encode()).digest()
        assert ready["transcript_hash"] == b64(digest)
        peer = ec.EllipticCurvePublicKey.from_encoded_point(ec.SECP256R1(), unb64(ready["device_pub"]))
        shared = key.exchange(ec.ECDH(), peer)
        salt = hashlib.sha256(nonce + unb64(ready["device_nonce"]) + digest).digest()
        secret = mac(mac(salt, shared), LABEL.encode() + b"\1")
        self.tx_key = AESGCM(mac(secret, b"mobile->device\1"))
        self.rx_key = AESGCM(mac(secret, b"device->mobile\1"))
        self.sid, self.sent, self.received = ready["session_id"], 0, 0
        message = self.open((yield self.seal({"action": "pairing_client_finished"})))
        assert message == {"type": "status", "status": "pairing_confirmed", "sdk_token": TOKEN}, message

    def script(self):
        info = yield {"action": "get_device_info"}
        assert info["type"] == "device_info" and info["pairing_policy"] == "confirm_app", info
        assert adapter.props["Alias"] == "MuseGadget" + info["node_id"][-6:].upper()
        assert (yield {"action": "wifi_scan"}) == "error_encryption_required"

        # Only the phone may bond.
        for device, name in (PHONE + "9", "org.freedesktop.DBus.Error.AccessDenied"), (PHONE, None):
            adapter.agent.RequestAuthorization(
                dbus.ObjectPath(device), reply_handler=lambda want=name: want and fail(AssertionError("bonded")),
                error_handler=lambda e, want=name: e.get_dbus_name() == want or fail(e))

        # Tokens Muse refuses: told so, and disconnected.
        yield from self.handshake(info)
        offer = {"action": "provision_v2", "ssid": "x", "password": "", "token_type": "device", "username": "u",
                 "access_token": "device:bad", "refresh_token": "hatch_refresh:r", "preferred_vm_id": "vm-1"}
        bad_host = self.open((yield self.seal({**offer, "api_url_v2": "https://example.com"})))
        assert bad_host["status"] == "error_invalid_host", bad_host
        seen = [self.open((yield self.seal(offer)))["status"]]
        while seen[-1] != "auth_failed":
            seen.append(self.open((yield None))["status"])
        assert seen == ["wifi_connecting", "wifi_connected", "auth_failed"], seen
        info = yield None  # phone.Disconnect() starts it again
        yield from self.handshake(info)
        scan = self.open((yield self.seal({"action": "wifi_scan"})))
        assert [n["ssid"] for n in scan["networks"]] == ["Use current connection"], scan
        seen = [self.open((yield self.seal({**offer, "access_token": "device:good"})))["status"]]
        while seen[-1] != "auth_ok":
            seen.append(self.open((yield None))["status"])
        assert seen == ["wifi_connecting", "wifi_connected", "auth_ok"], seen
        adapter.paired = True


def fail(e):
    import traceback
    traceback.print_exception(e)
    failed.append(e)
    loop.quit()


class Phone(dbus.service.Object):
    @dbus.service.method("org.bluez.Device1")
    def Disconnect(self):
        self.Disconnected("org.bluez.Reason.Local", "Connection terminated by local host")
        self.PropertiesChanged("org.bluez.Device1", {"Connected": dbus.Boolean(False)}, [])
        GLib.timeout_add(300, lambda: adapter.app.send({"action": "get_device_info"}) and False)

    @dbus.service.signal("org.bluez.Device1", signature="ss")
    def Disconnected(self, reason, message):
        pass

    @dbus.service.signal(PROPS, signature="sa{sv}as")
    def PropertiesChanged(self, interface, changed, invalidated):
        pass


class Agents(dbus.service.Object):
    @dbus.service.method("org.bluez.AgentManager1", in_signature="os", sender_keyword="sender")
    def RegisterAgent(self, path, capability, sender):
        assert capability == "NoInputNoOutput"
        adapter.agent = dbus.Interface(bus.get_object(sender, path, introspect=False), "org.bluez.Agent1")

    @dbus.service.method("org.bluez.AgentManager1", in_signature="o")
    def RequestDefaultAgent(self, path):
        pass

    @dbus.service.method("org.bluez.AgentManager1", in_signature="o")
    def UnregisterAgent(self, path):
        adapter.agent = None


class Adapter(dbus.service.Object):
    @dbus.service.method("org.bluez.Adapter1", in_signature="o")
    def RemoveDevice(self, path):
        self.removed.append(str(path))

    props = {"Alias": "deck", "Name": "deck", "Powered": False, "Pairable": False}
    paired, app, agent, removed = False, None, None, []

    @dbus.service.method(PROPS, in_signature="ss", out_signature="v")
    def Get(self, interface, name):
        return self.props[name]

    @dbus.service.method(PROPS, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        return self.props

    @dbus.service.method(PROPS, in_signature="ssv")
    def Set(self, interface, name, value):
        self.props[str(name)] = value

    @dbus.service.method("org.bluez.GattManager1", in_signature="oa{sv}", sender_keyword="sender",
                         async_callbacks=("done", "error"))
    def RegisterApplication(self, path, options, sender, done, error):
        # As BlueZ: it reads the objects before it answers.
        def got(objects):
            self.objects = objects
            done()
        bus.get_object(sender, path, introspect=False).GetManagedObjects(
            dbus_interface="org.freedesktop.DBus.ObjectManager", reply_handler=got, error_handler=fail)

    @dbus.service.method("org.bluez.LEAdvertisingManager1", in_signature="oa{sv}", sender_keyword="sender",
                         async_callbacks=("done", "error"))
    def RegisterAdvertisement(self, path, options, sender, done, error):
        def got(props):
            try:
                assert props["Type"] == "peripheral" and props["LocalName"] == self.props["Alias"], props
                assert [u[:8] for u in props["ServiceUUIDs"]] == ["7fdd3d1c"]
                assert {int(k): bytes(v) for k, v in props["ManufacturerData"].items()} == {0xFFFF: b"\0"}
                assert self.props["Powered"] and self.props["Pairable"] and self.agent
                done()
                self.app = App(sender, self.objects)
            except Exception as e:
                fail(e)
        bus.get_object(sender, path, introspect=False).GetAll(
            "org.bluez.LEAdvertisement1", dbus_interface=PROPS, reply_handler=got, error_handler=fail)

    @dbus.service.method("org.bluez.LEAdvertisingManager1", in_signature="o")
    def UnregisterAdvertisement(self, path):
        pass

    @dbus.service.method("org.bluez.GattManager1", in_signature="o")
    def UnregisterApplication(self, path):
        def check():
            if not self.paired or self.props != {"Alias": "", "Name": "deck", "Powered": False, "Pairable": False} \
                    or self.agent or self.removed != [PHONE]:
                failed.append(self.props)
                print("not paired, or not put back:", self.paired, dict(self.props))
            loop.quit()
        GLib.timeout_add(500, check)


class Root(dbus.service.Object):
    @dbus.service.method("org.freedesktop.DBus.ObjectManager", out_signature="a{oa{sa{sv}}}")
    def GetManagedObjects(self):
        return {dbus.ObjectPath(HCI): {
            "org.bluez.Adapter1": adapter.props,
            "org.bluez.GattManager1": dbus.Dictionary({}, signature="sv"),
            "org.bluez.LEAdvertisingManager1": {"SupportedInstances": dbus.Byte(4)},
        }}


threading.Thread(target=HTTPServer(("127.0.0.1", int(sys.argv[1])), Api).serve_forever, daemon=True).start()
adapter, phone, root, agents = Adapter(bus, HCI), Phone(bus, PHONE), Root(bus, "/"), Agents(bus, "/org/bluez")
name = dbus.service.BusName("org.bluez", bus)
print("ready", flush=True)
loop.run()
print("fake_bluez:", "FAILED" if failed else "ok", flush=True)
sys.exit(1 if failed else 0)
