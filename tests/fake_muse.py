"""A stand-in for Muse on 127.0.0.1, for the fake_muse test: the API over HTTP, and the VM over
WebSocket with the SDK's own Noise code. Needs the SDK's `musegadget` package.

    python3 fake_muse.py PORT
"""

import base64
import json
import sys
import uuid

from websockets.datastructures import Headers
from websockets.exceptions import ConnectionClosed
from websockets.http11 import Response
from websockets.sync.server import serve

from musegadget.noise import envelope, framing, noise_xx

state = {"access": None, "refresh": "r0", "asleep": False, "revoked": False, "deleted": {"deleted"}}
CHAT = "/chat/stream"


def answer(status, data=None):
    body = b"" if data is None else json.dumps(data).encode()
    return Response(status, "x", Headers({"Content-Length": str(len(body)), "Connection": "close"}), body)


def on_http(conn, request):
    """websockets parses only GET; POSTs come through post()."""
    auth = request.headers.get("Authorization", "")
    if request.path == "/fetch_vms":
        if state["access"] is None or auth != "Bearer " + state["access"]:
            return answer(401)
        return answer(200, {"vm_list": [{"vm_id": "vm one", "vm_auth_token": "vmtoken", "default": True}]})
    assert request.path == "/v1/noise?vm_id=vm%20one", request.path
    assert auth == "Bearer vmtoken"
    if state["asleep"]:
        return answer(503)
    return None


def post(path, headers, body):
    data = json.loads(body)
    if path == "/device_token/refresh":
        assert data == {"device_id": "gadget-1a2b3c"}, data
        if state["revoked"]:
            return 401, None
        assert headers["authorization"] == "Bearer hatch_refresh:" + state["refresh"], headers
        state.update(access="device:a1", refresh="r1")
        return 200, {"access_token": "device:a1", "refresh_token": "hatch_refresh:r1", "expires_in": 14400}
    assert path == "/vm/wake" and data == {"vm_id": "vm one"}, (path, data)
    assert headers["authorization"] == "Bearer " + state["access"]
    state["asleep"] = False
    return 200, {}


def vm(ws):
    try:
        session(ws)
    except ConnectionClosed:
        pass


def session(ws):
    responder = noise_xx.NoiseXXResponder()
    responder.initialize()
    ws.send(responder.read_message1_and_write_message2(ws.recv()))
    responder.read_message3(ws.recv())
    # The responder's pair is (send, receive), as the SDK's tests use it.
    send, recv = responder.split()
    decoder = framing.NoiseFrameDecoder()

    def reply(frame):
        payload = envelope.encode_service_response(envelope.ServiceResponse(envelope.encode_service_frame(frame)))
        for part in framing.encode_noise_frames(payload):
            ws.send(send.encrypt_with_ad(b"", part))

    control, registered, chats = b"", False, {}
    while True:
        data = decoder.decode(recv.decrypt_with_ad(b"", ws.recv()))
        if data is None:
            continue
        request = envelope.decode_service_request(data)
        frame = envelope.decode_service_frame(request.payload)
        sid, kind, value = frame.stream_id, frame.kind, frame.value
        if kind == "request" and value.path == "/api/gadget/control":
            assert request.service == envelope.ServiceType.SERVICE_GADGET
            control_id = sid
            reply(envelope.ServiceFrame.response(sid, envelope.ApplicationResponse(200, end_body=False)))
            continue
        if kind == "body_chunk" and sid not in chats:
            assert sid == control_id
            control += value.data
            size = int.from_bytes(control[:4], "little")
            if len(control) < 4 + size:
                continue
            message = json.loads(control[4:4 + size])
            assert message["method"] == "link.register" and message["params"]["commands_v2"] == {}
            registered = True
            out = json.dumps({"type": "res", "id": message["id"], "ok": True}).encode()
            # A keepalive, then the reply in two parts.
            out = bytes(4) + len(out).to_bytes(4, "little") + out
            for part in (out[:9], out[9:]):
                reply(envelope.ServiceFrame.body_chunk(sid, envelope.BodyChunk(part, False)))
            ws.ping()
            continue
        if kind == "request":
            assert registered and value.verb == "POST" and value.path == CHAT, value
            assert request.service == envelope.ServiceType.SERVICE_DAEMON
            chats[sid] = value.body
        else:
            chats[sid] += value.data
        if not value.end_body:
            continue
        turn = json.loads(chats.pop(sid))
        assert turn["device_id"] == "gadget-1a2b3c" and turn["output_modality"] == "text"
        text = turn["message"]
        if text == "Screenshot":
            assert turn["session_id"] == "steam-screenshots", turn.get("session_id")
            words, image = turn["items"]
            assert words == {"type": "text", "text": text}
            assert (image["type"], image["mime_type"], image["filename"]) == (
                "image", "image/jpeg", "20261215184200_1.jpg")
            want = b"\xff\xd8\xff" + bytes(i * 7 % 251 for i in range(1_500_000))
            assert base64.b64decode(image["data_base64"], validate=True) == want
        elif text in ("game", "delete chat"):
            assert str(uuid.UUID(turn["session_id"])) == turn["session_id"] and "items" not in turn
        else:
            assert turn.get("session_id") in (None, "deleted") and "items" not in turn
        if text == "hang up":
            return
        state["asleep"] = state["asleep"] or text == "sleep next"
        if text == "revoke":
            state.update(access=None, revoked=True)
        status = 404 if turn.get("session_id") in state["deleted"] else 400 if text == "refuse" else 200
        if text == "delete chat":
            state["deleted"].add(turn["session_id"])
        reply(envelope.ServiceFrame.response(sid, envelope.ApplicationResponse(status, body=b"{}", end_body=True)))
        print(f"chat {text!r}: {status}", flush=True)


class Server:
    """Answers POSTs itself, and hands everything else to websockets."""

    def __init__(self, inner):
        self.inner, handler = inner, inner.handler

        def handle(sock, addr):
            import socket
            head = sock.recv(4, socket.MSG_PEEK)
            if head != b"POST":
                return handler(sock, addr)
            f = sock.makefile("rb")
            path = f.readline().split()[1].decode()
            headers = {}
            while (line := f.readline().strip()):
                key, _, value = line.decode().partition(":")
                headers[key.lower()] = value.strip()
            if "content-length" in headers:
                body = f.read(int(headers["content-length"]))
            else:
                body = b""
                while (size := int(f.readline(), 16)):
                    body += f.read(size)
                    f.readline()
                f.readline()
            status, data = post(path, headers, body)
            out = b"" if data is None else json.dumps(data).encode()
            sock.sendall(b"HTTP/1.1 %d x\r\nContent-Length: %d\r\nConnection: close\r\n\r\n" % (status, len(out)) + out)
            sock.close()

        inner.handler = handle


server = serve(vm, "127.0.0.1", int(sys.argv[1]), process_request=on_http)
Server(server)
print("ready", flush=True)
server.serve_forever()
