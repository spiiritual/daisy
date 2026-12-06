import json
import os
import shutil
import ssl
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import sniff_http  # noqa: E402

TICKET_HEAD = "0123456789ab"
TICKET_TAIL = "fedcba9876543210" * 20  # must never appear in any output
TICKET = TICKET_HEAD + TICKET_TAIL
BODY_SECRET = "BODYSECRETVALUE"
RESP_SECRET = "RESPONSESECRETTICKET"
GAME_TICKET = "eyJlbmMiOiJBMTI4Q0JD" + "GAMETICKETSECRETTAIL" * 30  # starts like a real game-ticket JWE
EMAIL = "person@example.com"

REQUEST = (
    "POST /v3/profiles/sessions?foo=SECRETQUERY HTTP/1.1\r\n"
    "Host: public-ubiservices.ubi.com\r\n"
    f"Authorization: steam t={TICKET}\r\n"
    "Ubi-AppId: e3d5ea9e-50bd-43b7-88bf-39794f4e3d40\r\n"
    "Ubi-RequestedPlatformType: uplay\r\n"
    "Ubi-SessionId: SESSIONSECRET\r\n"
    "Content-Type: application/json; charset=UTF-8\r\n"
    "User-Agent: Massgate\r\n"
).encode()
BODY = json.dumps({"rememberMe": True, "ticket": BODY_SECRET, "email": EMAIL, "count": 3}).encode()


def request(body=BODY):
    return REQUEST + f"Content-Length: {len(body)}\r\n\r\n".encode() + body


def assert_no_secrets(tc, text):
    for s in (TICKET_TAIL, BODY_SECRET, RESP_SECRET, EMAIL, "SESSIONSECRET", "SECRETQUERY", "GAMETICKETSECRETTAIL"):
        tc.assertNotIn(s, text)


class Redaction(unittest.TestCase):
    def test_request(self):
        r = sniff_http.redact_request(request())
        assert_no_secrets(self, json.dumps(r))
        self.assertEqual((r["method"], r["path"], r["query_keys"]), ("POST", "/v3/profiles/sessions", ["foo"]))
        self.assertEqual(r["authorization"], {"scheme": "steam", "param": "t", "prefix": TICKET_HEAD,
                                              "length": len(TICKET), "charset": "hex"})
        self.assertEqual(r["headers"]["Ubi-AppId"], "e3d5ea9e-50bd-43b7-88bf-39794f4e3d40")
        self.assertEqual(r["headers"]["Ubi-RequestedPlatformType"], "uplay")
        self.assertEqual(r["headers"]["User-Agent"], "Massgate")
        self.assertIn("Ubi-SessionId", r["header_names"])
        self.assertNotIn("Ubi-SessionId", r["headers"])
        self.assertEqual(r["body"]["json"], {"rememberMe": True, "ticket": f"<str len={len(BODY_SECRET)}>",
                                             "email": f"<str len={len(EMAIL)}>", "count": 3})
        self.assertNotIn("incomplete", r)

    def test_path_ids(self):
        r = sniff_http.redact_request(
            b"GET /v1/profiles/11111111-2222-3333-4444-555555555555/applications/e3d5ea9e-50bd-43b7-88bf-39794f4e3d40"
            b"?x=1 HTTP/1.1\r\nHost: public-ubiservices.ubi.com\r\n\r\n")
        self.assertEqual(r["path"], "/v1/profiles/<uuid>/applications/e3d5ea9e-50bd-43b7-88bf-39794f4e3d40")
        self.assertNotIn("11111111", json.dumps(r))

    def test_authorization_variants(self):
        a = sniff_http.redact_authorization("Ubi_v1 t=eyJhbGciOi.JIUzI1NiJ9")
        self.assertEqual((a["scheme"], a["param"], a["prefix"]), ("Ubi_v1", "t", "eyJhbGciOi.J"))
        a = sniff_http.redact_authorization("Basic QUJDREVGR0hJSktMTU5PUA==")
        self.assertEqual((a["scheme"], a["prefix"], a["charset"]), ("Basic", "QUJDREVGR0hJ", "base64"))
        self.assertNotIn("param", a)

    def test_response_keeps_error_message_only(self):
        body = json.dumps({"errorCode": 1, "message": "The operation is not allowed.", "ticket": RESP_SECRET,
                           "nameOnPlatform": "Someone", "httpCode": 403}).encode()
        raw = (b"HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nSet-Cookie: a=b\r\n"
               b"Content-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
        r = sniff_http.redact_response(raw)
        assert_no_secrets(self, json.dumps(r))
        self.assertNotIn("Someone", json.dumps(r))
        self.assertEqual(r["status"], 403)
        self.assertEqual(r["body"]["json"]["message"], "The operation is not allowed.")
        self.assertEqual(r["body"]["json"]["errorCode"], 1)

    def test_chunked_response(self):
        raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{\"a\":\r\n2\r\n1}\r\n0\r\n\r\n"
        self.assertEqual(sniff_http.redact_response(raw)["body"]["json"], {"a": 1})

    def test_winhttp_rebuild(self):
        ev = {"verb": "POST", "path": "/v3/profiles/sessions", "host": "public-ubiservices.ubi.com", "port": 443,
              "ua": "UA/1", "secure": True, "total": len(BODY),
              "headers": f"Authorization: steam t={TICKET}\r\nUbi-AppId: x\r\nContent-Type: application/json"}
        r = sniff_http.winhttp_request(ev, BODY)
        assert_no_secrets(self, json.dumps(r))
        self.assertEqual(r["headers"]["Host"], "public-ubiservices.ubi.com")
        self.assertEqual(r["headers"]["User-Agent"], "UA/1")
        self.assertEqual(r["authorization"]["prefix"], TICKET_HEAD)
        self.assertEqual(r["body"]["json"]["rememberMe"], True)


class TicketSighting(unittest.TestCase):
    EV = {"ctx": "c", "host": "dmx.example", "offset": 40, "record_len": 900, "length": 684,
          "last_request": "POST /v1/profiles/11111111-2222-3333-4444-555555555555/x?y=SECRETQUERY HTTP/1.1"}

    def test_json_key(self):
        before = b'{"sessionKey":"BODYSECRETVALUE","ticket":"'
        r = sniff_http.ticket_sighting(self.EV, before)
        self.assertEqual((r["json_key"], r["length"], r["host"]), ("ticket", 684, "dmx.example"))
        self.assertEqual(r["last_request"], "POST /v1/profiles/<uuid>/x")
        assert_no_secrets(self, json.dumps(r))

    def test_protobuf_field(self):
        # ...BODYSECRETVALUE bytes, then field 8 (wire type 2) with varint length 684, then the ticket.
        before = b"BODYSECRETVALUE" + bytes([8 << 3 | 2]) + bytes([0xAC, 0x05])
        r = sniff_http.ticket_sighting({**self.EV, "last_request": None}, before)
        self.assertEqual((r["proto_field"], r["proto_len"]), (8, 684))
        self.assertNotIn("last_request", r)
        assert_no_secrets(self, json.dumps(r))


def pb_varint(v):
    out = b""
    while True:
        b, v = v & 0x7F, v >> 7
        out += bytes([b | (0x80 if v else 0)])
        if not v:
            return out


def pb(*fields):
    """Tiny protobuf encoder: (num, int) -> varint, (num, bytes/str) -> length-delimited."""
    out = b""
    for num, v in fields:
        if isinstance(v, int):
            out += pb_varint(num << 3) + pb_varint(v)
        else:
            v = v.encode() if isinstance(v, str) else v
            out += pb_varint(num << 3 | 2) + pb_varint(len(v)) + v
    return out


def be32(msg):
    return len(msg).to_bytes(4, "big") + msg


FAKE_UUID = "11111111-2222-3333-4444-555555555555"
FAKE_CDKEY = "ABCD-EFGH-JKLM-NPQR"
FAKE_USER = "FIVE4i_SOMEONE"
FAKE_STEAMID = 76561190000000001


class Demux(unittest.TestCase):
    def frames(self):
        hello = pb((1, 7), (2, pb((1, "ownership_service"), (2, "1.2.0"), (3, 42))))
        ticket = pb((1, pb((1, 9), (2, GAME_TICKET))), (3, EMAIL), (4, FAKE_UUID), (5, FAKE_CDKEY), (6, FAKE_USER),
                    (7, FAKE_STEAMID), (8, BODY_SECRET), (9, "0123456789abcdef0123"))
        return hello, ticket

    def test_reassembles_split_frames_and_redacts(self):
        out = []
        d = sniff_http.DmxAssembler(out.append)
        hello, ticket = self.frames()
        stream = be32(hello) + be32(ticket)
        for i in range(0, len(stream), 3):  # worst case: 3-byte records, splitting length prefixes too
            d.feed("c", "in", stream[i:i + 3])
        self.assertEqual([e["len"] for e in out], [len(hello), len(ticket)])
        self.assertEqual(out[0]["pb"], [[1, 7], [2, [[1, "ownership_service"], [2, "1.2.0"], [3, 42]]]])
        self.assertEqual(out[1]["pb"], [
            [1, [[1, 9], [2, f"<jwe len={len(GAME_TICKET)}>"]]],
            [3, f"<email len={len(EMAIL)}>"], [4, "<uuid>"], [5, "<cdkey>"], [6, f"<str len={len(FAKE_USER)}>"],
            [7, "<int64>"], [8, f"<str len={len(BODY_SECRET)}>"], [9, "<hex len=20>"]])
        text = json.dumps(out) + "\n".join(sniff_http.render_pb(out[1]["pb"]))
        assert_no_secrets(self, text)
        for secret in (FAKE_UUID, FAKE_CDKEY, FAKE_USER, str(FAKE_STEAMID), "eyJlbmMi"):
            self.assertNotIn(secret, text)
        self.assertEqual(d.bufs[("c", "in")], b"")

    def test_directions_are_independent(self):
        out = []
        d = sniff_http.DmxAssembler(out.append)
        a, b = be32(pb((1, 1))), be32(pb((1, 2)))
        d.feed("c", "out", a[:3])
        d.feed("c", "in", b)
        d.feed("c", "out", a[3:])
        self.assertEqual([(e["dir"], e["pb"]) for e in out], [("in", [[1, 2]]), ("out", [[1, 1]])])

    def test_opaque_and_desync(self):
        out = []
        d = sniff_http.DmxAssembler(out.append)
        d.feed("c", "in", be32(bytes([0xFF, 0xFF, 0xFF])))  # not protobuf
        self.assertTrue(out[0]["opaque"])
        self.assertNotIn("pb", out[0])
        d.feed("c", "in", b"HTTP/1.1 200 OK\r\n")  # not a demux stream at all
        d.feed("c", "in", be32(pb((1, 1))))
        self.assertEqual(out[1]["ev"], "dmx-desync")
        self.assertEqual(len(out), 2, "nothing more is decoded on a desynced stream")

    def test_blob_that_happens_to_parse_is_not_trusted(self):
        # A binary value that parses as protobuf with silly field numbers must not be shown as a tree of numbers.
        blob = pb_varint(900 << 3) + pb_varint(123456)
        tree = sniff_http.decode_frame(pb((1, blob)))
        self.assertEqual(tree, [[1, "<bytes>"]])

    def test_decodes_u32be_framed_channel_payloads(self):
        # Demux channel data (outer 2.1.2) carries its own u32-BE framed protobuf, e.g. ownership_service traffic.
        req = pb((1, 7), (2, pb((1, 1843), (2, GAME_TICKET), (3, FAKE_UUID))))
        rsp = pb((1, 7), (2, pb((1, 1), (2, GAME_TICKET))))
        out = []
        d = sniff_http.DmxAssembler(out.append)
        def channel_frame(payload):  # outer demux frame: 2 {1 {1: connection id 2, 2: payload}}
            return be32(pb((2, pb((1, pb((1, 2), (2, payload)))))))

        d.feed("c", "out", channel_frame(be32(req)))
        d.feed("c", "in", channel_frame(be32(rsp) + be32(pb((1, 3)))))
        self.assertEqual(out[0]["pb"], [[2, [[1, [[1, 2], [2, {"be32": [
            [[1, 7], [2, [[1, 1843], [2, f"<jwe len={len(GAME_TICKET)}>"], [3, "<uuid>"]]]]]}]]]]]])
        self.assertEqual(out[1]["pb"][0][1][0][1][1][1]["be32"], [
            [[1, 7], [2, [[1, 1], [2, f"<jwe len={len(GAME_TICKET)}>"]]]], [[1, 3]]])
        rendered = "\n".join(sniff_http.render_pb(out[1]["pb"]))
        self.assertIn("[u32-BE frame 1]", rendered)
        text = json.dumps(out) + rendered
        assert_no_secrets(self, text)
        self.assertNotIn(FAKE_UUID, text)

    def test_binary_is_not_shown_as_a_string(self):
        # A 16-byte payload starting with a u32 length is ASCII but not text (this was "<str len=16>").
        self.assertEqual(sniff_http.redact_str(b"\x00\x00\x00\x0cABCDEFGHIJKL"), "<bytes len=16>")
        self.assertIsNone(sniff_http.decode_framed(b"\x00\x00\x00\x0cABCDEFGHIJKL"))  # tiles, but not protobuf

    def test_download_service_paths_are_kept(self):
        # download_service UrlReq.relative_file_path values: content hashes, kept verbatim.
        for path in ("manifests/EBF2F9215AEBC10E0247A0BD1E12D00050DD1225.manifest",
                     "manifests/EBF2F9215AEBC10E0247A0BD1E12D00050DD1225.metadata",
                     "slices_v3/A/0123456789ABCDEF0123456789ABCDEF01234567",
                     "slices_v2/0123456789abcdef0123456789abcdef01234567", "slices/x/y"):
            self.assertEqual(sniff_http.redact_str(path.encode()), path)
        # Not those: traversal, other roots, and secrets still go the usual way.
        self.assertEqual(sniff_http.redact_str(b"manifests/../SECRET"), "<str len=19>")
        self.assertEqual(sniff_http.redact_str(b"slices_v4/ABC"), "<str len=13>")
        self.assertEqual(sniff_http.redact_str(GAME_TICKET.encode()), f"<jwe len={len(GAME_TICKET)}>")
        self.assertEqual(sniff_http.redact_str(b"EBF2F9215AEBC10E0247A0BD1E12D00050DD1225"), "<hex len=40>")

    def test_cdn_urls_keep_host_and_path_but_not_the_token(self):
        token = "exp=1765000000~acl=%2f*~hmac=" + "ab12" * 16
        url = (f"https://UPLAYPC-S-UBISOFT.cdn.example.com:8443/uplaypc/downloads/3352/"
               f"manifests/EBF2F9215AEBC10E0247A0BD1E12D00050DD1225.manifest?__token__={token}&sig=SECRETQUERY")
        r = sniff_http.redact_str(url.encode())
        self.assertEqual(r, "https://uplaypc-s-ubisoft.cdn.example.com:8443/uplaypc/downloads/3352/manifests/"
                            f"EBF2F9215AEBC10E0247A0BD1E12D00050DD1225.manifest<query len={len(url) - url.index('?')}>")
        self.assertNotIn("SECRETQUERY", r)
        self.assertNotIn("hmac", r)
        # A token in the path is reduced to its length; UUIDs are hidden; long hex hashes and short names stay.
        r = sniff_http.redact_str(f"http://cdn.example/{token}/{FAKE_UUID}/slices_v3/b/{'c' * 40}".encode())
        self.assertEqual(r, f"http://cdn.example/<seg len={len(token)}>/<uuid>/slices_v3/b/{'c' * 40}")
        self.assertEqual(sniff_http.redact_str(b"https://cdn.example"), "https://cdn.example")
        # Not URLs: userinfo is not kept.
        self.assertEqual(sniff_http.redact_str(b"https://user:pw@cdn.example/x"), "<email len=29>")

    def test_download_url_response_in_a_channel_frame(self):
        # UrlRsp {1 url_responses {1 result 0, 2 download_urls {1 urls ...}}, 2 ttl_seconds}
        url = "https://cdn.example/dl/manifests/" + "A" * 40 + ".manifest?t=" + TICKET
        rsp = pb((1, 9), (3, pb((1, pb((2, pb((1, url), (1, url))))), (2, 3600))))
        tree = sniff_http.decode_frame(pb((1, rsp)))
        text = json.dumps(tree)
        self.assertIn("https://cdn.example/dl/manifests/" + "A" * 40 + ".manifest<query len=", text)
        self.assertIn("3600", text)
        assert_no_secrets(self, text)

    def test_cdn_request_and_response(self):
        req = (f"GET /dl/3352/slices_v3/1/{'D' * 40}?sig={TICKET} HTTP/1.1\r\nHost: cdn.example\r\n"
               f"Cookie: SESSIONSECRET\r\n\r\n").encode()
        r = sniff_http.redact_request(req)
        self.assertEqual((r["path"], r["query_keys"], r["download"]), (f"/dl/3352/slices_v3/1/{'D' * 40}", ["sig"], True))
        assert_no_secrets(self, json.dumps(r))
        # The answer is emitted as soon as its head is in (the agent forwards only its start), with the body magic.
        out = []
        a = sniff_http.Assembler(out.append)
        a.feed("c", "out", req, start=True)
        a.feed("c", "in", b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\nContent-Type: application/octet-stream\r\n\r\n"
                          b"\x28\xb5\x2f\xfd\x00\x58" + b"\x00" * 100)
        self.assertEqual([m["kind"] for m in out], ["request", "response"])
        resp = out[1]
        self.assertEqual((resp["status"], resp["headers"]["Content-Length"], resp["download"]), (200, "1048576", True))
        self.assertEqual(resp["body"], {"length": 106, "magic": "28b52ffd"})
        # A following UbiServices request on the same connection is no longer a download.
        a.feed("c", "out", request(), start=True)
        a.feed("c", "in", b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
        self.assertNotIn("download", out[-1])
        self.assertEqual(out[-1]["body"]["json"], {})

    def test_agent_source_sets_hosts(self):
        src = sniff_http.agent_source(["dmx.example"])
        self.assertTrue(src.startswith('const DMX_HOSTS = ["dmx.example"];\n'))


class Assembly(unittest.TestCase):
    def test_split_records(self):
        out = []
        a = sniff_http.Assembler(out.append)
        raw = request()
        a.feed("c1", "out", raw[:40], start=True)
        a.feed("c1", "out", raw[40:-5])
        self.assertEqual(out, [])
        a.feed("c1", "out", raw[-5:])
        a.feed("c1", "out", b"garbage after the request is ignored")
        a.feed("c1", "in", b"\x17stray")  # not a response start
        resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"
        a.feed("c1", "in", resp[:10])
        a.feed("c1", "in", resp[10:])
        self.assertEqual([m["kind"] for m in out], ["request", "response"])
        self.assertEqual(out[0]["authorization"]["length"], len(TICKET))
        self.assertEqual(out[1]["status"], 200)
        self.assertEqual(a.bufs, {})

    def test_flush_marks_incomplete(self):
        out = []
        a = sniff_http.Assembler(out.append)
        a.feed("c", "out", request()[:-3], start=True)
        a.flush()
        self.assertTrue(out[0]["incomplete"])
        assert_no_secrets(self, json.dumps(out))


OPENSSL = next((p for p in (r"C:\Program Files\Git\usr\bin\openssl.exe", r"C:\Program Files\Git\mingw64\bin\openssl.exe")
                if os.path.exists(p)), shutil.which("openssl"))

CHILD = r"""
import ctypes, sys
from ctypes import wintypes as wt
w = ctypes.WinDLL('winhttp', use_last_error=True)
w.WinHttpOpen.restype = w.WinHttpConnect.restype = w.WinHttpOpenRequest.restype = ctypes.c_void_p
w.WinHttpOpen.argtypes = [wt.LPCWSTR, wt.DWORD, wt.LPCWSTR, wt.LPCWSTR, wt.DWORD]
w.WinHttpConnect.argtypes = [ctypes.c_void_p, wt.LPCWSTR, wt.WORD, wt.DWORD]
w.WinHttpOpenRequest.argtypes = [ctypes.c_void_p, wt.LPCWSTR, wt.LPCWSTR, wt.LPCWSTR, wt.LPCWSTR, ctypes.c_void_p, wt.DWORD]
w.WinHttpSetOption.argtypes = [ctypes.c_void_p, wt.DWORD, ctypes.c_void_p, wt.DWORD]
w.WinHttpAddRequestHeaders.argtypes = [ctypes.c_void_p, wt.LPCWSTR, wt.DWORD, wt.DWORD]
w.WinHttpSendRequest.argtypes = [ctypes.c_void_p, wt.LPCWSTR, wt.DWORD, ctypes.c_void_p, wt.DWORD, wt.DWORD, ctypes.c_size_t]
w.WinHttpReceiveResponse.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
w.WinHttpReadData.argtypes = [ctypes.c_void_p, ctypes.c_void_p, wt.DWORD, ctypes.POINTER(wt.DWORD)]
w.WinHttpCloseHandle.argtypes = [ctypes.c_void_p]
print('ready', flush=True)
sys.stdin.readline()
port, ticket, body = int(sys.argv[1]), sys.argv[2], sys.argv[3].encode()
s = w.WinHttpOpen('TestAgent/1.0', 1, None, None, 0)
c = w.WinHttpConnect(s, '127.0.0.1', port, 0)
r = w.WinHttpOpenRequest(c, 'POST', '/v3/profiles/sessions', None, None, None, 0x00800000)
flags = wt.DWORD(0x100 | 0x200 | 0x1000 | 0x2000)
assert w.WinHttpSetOption(r, 31, ctypes.byref(flags), 4), ctypes.get_last_error()
assert w.WinHttpAddRequestHeaders(r, 'Authorization: steam t=' + ticket, 0xffffffff, 0x20000000), ctypes.get_last_error()
buf = ctypes.create_string_buffer(body, len(body))
hdr = 'Ubi-AppId: e3d5ea9e-50bd-43b7-88bf-39794f4e3d40\r\nUbi-RequestedPlatformType: uplay\r\nContent-Type: application/json; charset=UTF-8'
assert w.WinHttpSendRequest(r, hdr, 0xffffffff, buf, len(body), len(body), 0), ctypes.get_last_error()
assert w.WinHttpReceiveResponse(r, None), ctypes.get_last_error()
n = wt.DWORD(); out = ctypes.create_string_buffer(4096)
while w.WinHttpReadData(r, out, 4096, ctypes.byref(n)) and n.value: pass
for h in (r, c, s): w.WinHttpCloseHandle(h)
print('done', flush=True)
"""


@unittest.skipUnless(OPENSSL, "needs openssl to make a throwaway TLS certificate")
class EndToEnd(unittest.TestCase):
    """A copy of python.exe named upc.exe makes a real WinHTTP+Schannel TLS POST; the sniffer must see it, redacted."""

    def test_captures_winhttp_tls_request(self):
        with tempfile.TemporaryDirectory() as tmp:
            key, crt = os.path.join(tmp, "k.pem"), os.path.join(tmp, "c.pem")
            subprocess.run([OPENSSL, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", key, "-out", crt,
                            "-days", "1", "-subj", "/CN=localhost"], check=True, capture_output=True)
            seen = {}

            class H(BaseHTTPRequestHandler):
                protocol_version = "HTTP/1.1"

                def do_POST(self):
                    seen["auth"] = self.headers.get("Authorization")
                    self.rfile.read(int(self.headers.get("Content-Length", 0)))
                    body = json.dumps({"errorCode": 1, "message": "The operation is not allowed.",
                                       "ticket": RESP_SECRET, "gameTicket": GAME_TICKET}).encode()
                    self.send_response(403)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.send_header("Connection", "close")
                    self.close_connection = True
                    self.end_headers()
                    self.wfile.write(body)

                def log_message(self, *a):
                    pass

            httpd = HTTPServer(("127.0.0.1", 0), H)
            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            ctx.load_cert_chain(crt, key)
            httpd.socket = ctx.wrap_socket(httpd.socket, server_side=True)
            threading.Thread(target=httpd.serve_forever, daemon=True).start()

            base = os.path.dirname(sys.executable)
            app = os.path.join(tmp, "app")
            os.mkdir(app)
            for f in os.listdir(base):
                if f.lower().endswith(".dll"):
                    shutil.copy(os.path.join(base, f), app)
            upc = os.path.join(app, "upc.exe")
            shutil.copy(sys.executable, upc)
            script = os.path.join(tmp, "child.py")
            with open(script, "w") as f:
                f.write(CHILD)
            env = dict(os.environ, PYTHONHOME=sys.base_prefix)
            child = subprocess.Popen([upc, script, str(httpd.server_address[1]), TICKET, BODY.decode()],
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=env)
            cap = os.path.join(tmp, "cap.jsonl")
            try:
                self.assertEqual(child.stdout.readline().strip(), "ready")
                sniffer = subprocess.Popen([sys.executable, "-I", os.path.join(HERE, "sniff_http.py"), "--pid",
                                            str(child.pid), "--out", cap, "--dmx-host", "127.0.0.1"], stdout=subprocess.PIPE, text=True)
                self.assertTrue(sniffer.stdout.readline().startswith("attached"))
                child.stdin.write("go\n")
                child.stdin.flush()
                self.assertEqual(child.stdout.readline().strip(), "done")
                child.stdin.close()
                child.wait(timeout=20)
                printed = sniffer.communicate(timeout=20)[0]
            finally:
                child.kill()
                child.wait()
                child.stdout.close()
                httpd.shutdown()
                httpd.server_close()
            self.assertEqual(seen["auth"], "steam t=" + TICKET)  # the request really carried the secret
            with open(cap, encoding="utf-8") as f:
                text = f.read()
            assert_no_secrets(self, text)
            assert_no_secrets(self, printed)
            events = [json.loads(line) for line in text.splitlines()]
            hooked = {e["module"] for e in events if e["ev"] == "hooked"}
            self.assertEqual(hooked, {"winhttp.dll", "sspicli.dll"}, events)
            reqs = {e["via"]: e for e in events if e.get("kind") == "request"}
            self.assertEqual(set(reqs), {"winhttp", "tls"}, events)
            for r in reqs.values():
                self.assertEqual(r["path"], "/v3/profiles/sessions")
                self.assertEqual(r["authorization"]["prefix"], TICKET_HEAD)
                self.assertEqual(r["authorization"]["length"], len(TICKET))
                self.assertEqual(r["headers"]["Ubi-AppId"], "e3d5ea9e-50bd-43b7-88bf-39794f4e3d40")
                self.assertEqual(r["body"]["json"]["rememberMe"], True)
            self.assertEqual(reqs["tls"]["headers"]["User-Agent"], "TestAgent/1.0")
            rsp = [e for e in events if e.get("kind") == "response"]
            self.assertEqual(len(rsp), 1, events)
            self.assertEqual(rsp[0]["status"], 403)
            self.assertEqual(rsp[0]["body"]["json"]["message"], "The operation is not allowed.")
            self.assertTrue(rsp[0]["tls_host"].startswith("127.0.0.1"), rsp[0])
            seen_t = [e for e in events if e["ev"] == "ticket-seen"]
            self.assertEqual(len(seen_t), 1, events)
            self.assertEqual(seen_t[0]["json_key"], "gameTicket")
            self.assertEqual(seen_t[0]["length"], len(GAME_TICKET))
            self.assertEqual(seen_t[0]["last_request"], "POST /v3/profiles/sessions")
            self.assertTrue(seen_t[0]["host"].startswith("127.0.0.1"), seen_t[0])
            # Treating this TLS server as demux: its records are forwarded both ways; HTTP isn't u32-framed, so each
            # direction desyncs on its first bytes (and nothing of it is decoded or written).
            self.assertTrue(any(e["ev"] == "dmx-open" for e in events), events)
            self.assertEqual({e["dir"] for e in events if e["ev"] == "dmx-desync"}, {"in", "out"}, events)


class AgentGuard(unittest.TestCase):
    def test_refuses_non_upc_targets(self):
        with self.assertRaises(ValueError):
            sniff_http.pick_target([(10, "RainbowSix.exe")], 10)

    def test_agent_refuses_inside_other_process(self):
        import frida
        child = subprocess.Popen([sys.executable, "-I", "-c", "import sys; print('ready', flush=True); sys.stdin.read()"],
                                 stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        try:
            self.assertEqual(child.stdout.readline().strip(), "ready")
            session = frida.get_local_device().attach(child.pid)
            with open(sniff_http.AGENT, encoding="utf-8") as f:
                script = session.create_script(f.read())
            msgs = []
            script.on("message", lambda m, d: msgs.append(m))
            try:
                script.load()
            except frida.core.RPCException:
                pass
            session.detach()
            self.assertTrue(any("refusing" in (m.get("description") or "") for m in msgs), msgs)
            self.assertFalse(any(m.get("payload", {}).get("ev") == "hooked" for m in msgs if m["type"] == "send"))
        finally:
            child.kill()
            child.wait()
            child.stdout.close()
            child.stdin.close()


if __name__ == "__main__":
    unittest.main()
