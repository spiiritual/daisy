"""Record the shape of upc.exe's UbiServices requests (sign-in and everything after it), redacted, as JSONL.

Same safety rules as sniff.py (it reuses its process checks): attaches ONLY to processes named upc.exe,
never the game. The agent (http_agent.js) forwards only exchanges with a `*ubiservices.ubi.com` Host or a
`/profiles/sessions` path; this script redacts them before anything is written or printed:

- request: method, path (query values dropped, ids other than public app/space ids replaced by `<uuid>`),
  every header name; full values only for non-secret headers
  (Ubi-AppId, Ubi-RequestedPlatformType, Content-Type, User-Agent, ...); `Authorization` as scheme + first
  12 characters of the credential + its length; JSON body as keys with value types/lengths (secrets never shown);
- response (followed for non-GET requests only, to keep upc.exe's start-up timing intact): status line, header
  names, JSON body summarised the same way (error `message`/`errorCode` kept);
- ticket-seen: wherever a game-ticket JWE (`{"enc":"A128CBC"…`) appears in ANY decrypted TLS stream (UbiServices,
  demux, ...): the TLS server name, the last UbiServices request on that connection, the ticket's length, and the
  JSON key / protobuf field holding it. Never the ticket itself;
- dmx: every u32-BE framed protobuf message on TLS connections to dmx.upc.ubisoft.com (Ubisoft's demux), both ways,
  decoded schema-less with only small integers and identifier-like names (service names, versions) kept; tickets,
  ids, emails, keys and any other string or blob are reduced to their length. download_service paths
  (`manifests/<SHA1>.manifest`, `slices_v3/...`: content hashes) are kept as-is, and URLs keep scheme, host and path
  with the query (the signed token) reduced to its length;
- downloads: the first CDN manifest/slice GETs (path redacted like those URLs, query keys only), their response
  status and headers, and the first 4 bytes of the body (`magic`: how slices are stored).

  10-second download_service capture: start this with --wait, start a UNO install or "Verify files" in Ubisoft
  Connect, stop after ~10 s.

  python -I tools/sniffer/sniff_http.py --out captures/http.jsonl --wait    # attach to each upc.exe as it starts
  python -I tools/sniffer/sniff_http.py --out captures/http.jsonl --pid N   # attach to one running upc.exe
"""

import argparse
import json
import os
import re
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

from decode import decode_pb, split_frames  # noqa: E402
from sniff import TARGET, _k32, hold_process, list_processes, pick_target  # noqa: E402

AGENT = os.path.join(HERE, "http_agent.js")

# Headers whose values are safe and useful to see in full.
SHOW_HEADERS = {
    "ubi-appid", "ubi-requestedplatformtype", "content-type", "user-agent", "host", "content-length",
    "accept", "accept-encoding", "accept-language", "ubi-localecode", "connection", "transfer-encoding",
    "content-encoding", "expect", "cache-control", "pragma",
}
# JSON keys whose (short, scalar) values are safe to keep: they say what kind of request/answer it is.
SHOW_JSON_KEYS = {
    "rememberme", "platformtype", "environment", "errorcode", "httpcode", "message", "moreinfo",
    "spaceid", "appid", "applicationid", "type", "platform", "version",
}
SECRET_KEY = re.compile(r"ticket|token|password|passwd|secret|key|session|email|auth|code|nonce|signature|cookie|"
                        r"credential|otp|mfa|2fa|phone|name|userid|profileid|ip", re.I)
CRED_PREFIX = 12
# Public application / space ids; any other UUID in a path (profile, user, session ids) is hidden.
PUBLIC_IDS = {
    "f68a4bb5-608a-4ff2-8123-be8ef797e0a6",  # Ubisoft Connect app
    "e3d5ea9e-50bd-43b7-88bf-39794f4e3d40",  # Rainbow Six Siege app
    "e17be87d-2996-4f3b-97c4-19bb2dae2933",  # Ubisoft Connect space
}
UUID = re.compile(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
MAX_BUF = 256 * 1024


def redact_authorization(value):
    """'steam t=ABCDEF…' -> {'scheme': 'steam', 'param': 't', 'prefix': first 12 chars, 'length': n}."""
    value = value.strip()
    scheme, _, cred = value.partition(" ")
    cred = cred.strip()
    out = {"scheme": scheme}
    param, eq, rest = cred.partition("=")
    if eq and re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]{0,15}", param):
        out["param"] = param
        cred = rest
    out["prefix"] = cred[:CRED_PREFIX]
    out["length"] = len(cred)
    if cred and re.fullmatch(r"[0-9a-fA-F]+", cred):
        out["charset"] = "hex"
    elif cred and re.fullmatch(r"[A-Za-z0-9+/]+=*", cred):
        out["charset"] = "base64"
    elif cred and re.fullmatch(r"[A-Za-z0-9_-]+=*", cred):
        out["charset"] = "base64url"
    return out


def redact_path(path):
    return UUID.sub(lambda m: m.group(0) if m.group(0).lower() in PUBLIC_IDS else "<uuid>", path)


def summarize_json(v, key=None):
    """Structure of a JSON value with scalar values hidden unless the key is known-safe."""
    if isinstance(v, dict):
        return {k: summarize_json(x, k) for k, x in v.items()}
    if isinstance(v, list):
        return [summarize_json(x, key) for x in v[:5]] + ([f"<+{len(v) - 5} more>"] if len(v) > 5 else [])
    safe = key is not None and key.lower() in SHOW_JSON_KEYS
    if isinstance(v, bool) or v is None:
        return v
    if isinstance(v, (int, float)):
        return v if safe or not (key and SECRET_KEY.search(key)) else "<num>"
    s = str(v)
    if safe and len(s) <= 200 and "@" not in s:
        return s
    return f"<str len={len(s)}>"


def summarize_body(body, content_type):
    if not body:
        return {"length": 0}
    out = {"length": len(body)}
    try:
        out["json"] = summarize_json(json.loads(body.decode("utf-8")))
        return out
    except (ValueError, UnicodeDecodeError):
        pass
    if "x-www-form-urlencoded" in (content_type or ""):
        out["form_keys"] = [p.split("=", 1)[0] for p in body.decode("latin-1").split("&") if p]
    else:
        out["opaque"] = True
    return out


def _headers(lines):
    names, shown, auth, raw = [], {}, None, {}
    for line in lines:
        if ":" not in line:
            continue
        k, v = line.split(":", 1)
        k, v = k.strip(), v.strip()
        names.append(k)
        raw[k.lower()] = v
        if k.lower() == "authorization":
            auth = redact_authorization(v)
        elif k.lower() in SHOW_HEADERS:
            shown[k] = v
    return names, shown, auth, raw


def split_message(data):
    """(head lines, body, complete?) for one HTTP/1.x message, or None if the head isn't complete yet."""
    i = data.find(b"\r\n\r\n")
    if i < 0:
        return None
    head = data[:i].decode("latin-1").split("\r\n")
    rest = data[i + 4:]
    hdr = {}
    for line in head[1:]:
        if ":" in line:
            k, v = line.split(":", 1)
            hdr[k.strip().lower()] = v.strip()
    if "chunked" in hdr.get("transfer-encoding", "").lower():
        body, pos = b"", 0
        while True:
            j = rest.find(b"\r\n", pos)
            if j < 0:
                return head, body, False
            try:
                n = int(rest[pos:j].split(b";")[0], 16)
            except ValueError:
                return head, body, False
            if n == 0:
                return head, body, True
            if len(rest) < j + 2 + n:
                return head, body + rest[j + 2:], False
            body += rest[j + 2:j + 2 + n]
            pos = j + 2 + n + 2
    n = int(hdr.get("content-length", "0") or 0)
    return head, rest[:n], len(rest) >= n


def redact_request(data):
    """Raw HTTP/1.x request bytes -> redacted dict (never contains credential or body values)."""
    parts = split_message(data)
    if parts is None:
        return {"kind": "request", "incomplete": True, "bytes": len(data)}
    head, body, complete = parts
    method, _, rest = head[0].partition(" ")
    target, _, version = rest.rpartition(" ")
    path, _, query = target.partition("?")
    names, shown, auth, raw = _headers(head[1:])
    download = bool(DOWNLOAD_REQUEST.search(path))
    out = {"kind": "request", "method": method, "path": redact_url_path(path) if download else redact_path(path),
           "version": version, "header_names": names, "headers": shown}
    if download:
        out["download"] = True
    if query:
        out["query_keys"] = [p.split("=", 1)[0] for p in query.split("&") if p]
    if auth is not None:
        out["authorization"] = auth
    out["body"] = summarize_body(body, raw.get("content-type"))
    if not complete:
        out["incomplete"] = True
    return out


def redact_response(data, download=False):
    """`download`: the answer to a CDN manifest/slice GET; its body is game content, so its first 4 bytes are kept
    (`magic`: zstd frames start 28b52ffd, zlib 78xx) to show how slices are stored."""
    parts = split_message(data)
    if parts is None:
        return {"kind": "response", "incomplete": True, "bytes": len(data)}
    head, body, complete = parts
    version, _, rest = head[0].partition(" ")
    code, _, reason = rest.partition(" ")
    names, shown, _, raw = _headers(head[1:])
    out = {"kind": "response", "status": int(code) if code.isdigit() else code, "reason": reason,
           "header_names": names, "headers": shown}
    if download:
        out["download"] = True
        out["body"] = {"length": len(body), "magic": body[:4].hex()}
    elif raw.get("content-encoding", "identity").lower() not in ("identity", ""):
        out["body"] = {"length": len(body), "encoded": raw["content-encoding"]}
    else:
        out["body"] = summarize_body(body, raw.get("content-type"))
    if not complete:
        out["incomplete"] = True
    return out


def winhttp_request(ev, body):
    """Rebuild the request a WinHTTP SendRequest event describes, then redact it like a wire request."""
    lines = [f"{ev.get('verb') or 'GET'} {ev.get('path') or '/'} HTTP/1.1"]
    have = {l.split(":", 1)[0].strip().lower() for l in (ev.get("headers") or "").split("\r\n") if ":" in l}
    if ev.get("host") and "host" not in have:
        lines.append(f"Host: {ev['host']}" + (f":{ev['port']}" if ev.get("port") not in (None, 443, 80) else ""))
    if ev.get("ua") and "user-agent" not in have:
        lines.append(f"User-Agent: {ev['ua']}")
    lines += [l for l in (ev.get("headers") or "").split("\r\n") if l.strip()]
    body = body or b""
    if "content-length" not in have:
        lines.append(f"Content-Length: {len(body)}")
    out = redact_request(("\r\n".join(lines) + "\r\n\r\n").encode("latin-1", "replace") + body)
    out["via"] = "winhttp"
    out["secure"] = ev.get("secure")
    if ev.get("total") and ev["total"] != len(body):
        out["body"]["declared_total"] = ev["total"]
    return out


def _varint_at(b, i):
    """(value, next index) of a protobuf varint at b[i], or None."""
    v = shift = 0
    while i < len(b) and shift < 35:
        c = b[i]
        v |= (c & 0x7F) << shift
        i += 1
        shift += 7
        if c < 0x80:
            return v, i
    return None


def ticket_sighting(ev, before):
    """A game-ticket sighting from the agent, reduced to where it was: TLS server, the request on that connection
    (path redacted), the ticket's length, and the JSON key or protobuf field that holds it. `before` (bytes just
    before the ticket) is only used to name that field; none of it is returned."""
    out = {"ev": "ticket-seen", "t": ev.get("t"), "ctx": ev.get("ctx"), "host": ev.get("host"),
           "length": ev.get("length"), "offset": ev.get("offset"), "record_len": ev.get("record_len")}
    line = ev.get("last_request")
    if line:
        method, _, rest = line.partition(" ")
        target = rest.rsplit(" ", 1)[0]
        out["last_request"] = f"{method} {redact_path(target.split('?', 1)[0])}"
    before = before or b""
    m = re.search(rb'"([A-Za-z0-9_]{1,40})"\s*:\s*"$', before)
    if m:
        out["json_key"] = m.group(1).decode()
    else:
        # Protobuf: <tag><varint length> right before the string. Try each start that ends exactly at the ticket.
        for start in range(max(0, len(before) - 6), len(before) - 1):
            tag = _varint_at(before, start)
            if not tag or tag[0] & 7 != 2:
                continue
            ln = _varint_at(before, tag[1])
            if ln and ln[1] == len(before):
                out["proto_field"] = tag[0] >> 3
                out["proto_len"] = ln[0]
                break
    return out


# ───────────────────────────── demux (dmx.upc.ubisoft.com) ─────────────────────────────

DMX_MAX_FRAME = 8 * 1024 * 1024
# Kept as-is: lowercase identifiers with a separator (service/method names; usernames with capitals are not),
# version numbers, and a few plain words demux is known to use.
NAME = re.compile(r"[a-z][a-z0-9_.:/-]{0,47}")
VERSION = re.compile(r"[0-9]+(\.[0-9]+){1,3}")
PLAIN_NAMES = {"ubiservices", "ownership", "friends", "utility", "party", "store", "download", "chat", "presence",
               "uplay", "steam", "prod", "pc", "windows", "win32", "win64", "denuvo", "playtime", "achievements"}
CDKEY = re.compile(r"[A-Z0-9]{4,5}(-[A-Z0-9]{4,5}){2,}")
HEXISH = re.compile(r"[0-9a-fA-F]{16,}")

# ───────────────────────────── download service / CDN ─────────────────────────────
# download_service UrlReq paths are content hashes (`manifests/<SHA1>.manifest`, `slices_v3/<x>/<SLICEID>`), not
# secrets: kept as-is so a capture shows the exact layout. The signed part of a CDN URL is its query (dropped, only
# its length kept); path segments that don't look like names or hashes are reduced to their length too, in case a
# CDN puts a token in the path.
DOWNLOAD_PATH = re.compile(r"(manifests|slices(_v2|_v3)?)/[0-9A-Za-z/._-]{1,120}")
URL = re.compile(r"(https?)://([A-Za-z0-9.-]{1,253})(:[0-9]{1,5})?(/[^?#\s]*)?([?#].*)?", re.S)
SAFE_SEGMENT = re.compile(r"[0-9A-Za-z._-]{1,32}|[0-9a-fA-F]{32,64}(\.[a-z]{1,12})?")
DOWNLOAD_REQUEST = re.compile(r"/(manifests|slices(_v2|_v3)?)/")


def redact_url_path(path):
    """A CDN path with non-public UUIDs hidden and any segment that isn't a short name or a hex hash -> `<seg len=N>`."""
    segs = redact_path(path).split("/")
    return "/".join(s if s in ("", "<uuid>") or SAFE_SEGMENT.fullmatch(s) and s not in (".", "..") else f"<seg len={len(s)}>"
                    for s in segs)


def redact_url(s):
    """`https://host/path?signed-query` -> scheme, host, port and redacted path; the query/fragment as its length."""
    m = URL.fullmatch(s)
    scheme, host, port, path, query = m.groups()
    out = f"{scheme}://{host.lower()}{port or ''}{redact_url_path(path or '')}"
    if query:
        out += f"<query len={len(query)}>"
    return out


def redact_str(b):
    """A protobuf string/bytes value -> itself only if it is a short identifier-like name, else a description."""
    n = len(b)
    try:
        s = b.decode("ascii")
    except UnicodeDecodeError:
        return f"<bytes len={n}>"
    if not s.isprintable():  # NULs and control bytes are ASCII too: binary, not a string
        return f"<bytes len={n}>"
    if DOWNLOAD_PATH.fullmatch(s) and ".." not in s.split("/"):
        return s  # e.g. "manifests/EBF2F9215AEBC10E0247A0BD1E12D00050DD1225.manifest"
    if URL.fullmatch(s):
        return redact_url(s)  # e.g. "https://cdn.example/x/manifests/EBF2….manifest<query len=180>"
    if s.startswith(("eyJ", "ewog")) or s.count(".") >= 2 and n >= 100:
        return f"<jwe len={n}>"
    if UUID.fullmatch(s):
        return "<uuid>"
    if "@" in s:
        return f"<email len={n}>"
    if CDKEY.fullmatch(s):
        return "<cdkey>"
    if HEXISH.fullmatch(s):
        return f"<hex len={n}>"
    if NAME.fullmatch(s) and any(c in s for c in "_.:/") or VERSION.fullmatch(s) or s in PLAIN_NAMES:
        return s  # e.g. "ownership_service", "client.configuration", "1.2.0"
    return f"<str len={n}>"


def _plausible(fields):
    """Reject accidental parses of opaque blobs (ciphertext, keys) as protobuf."""
    return all(1 <= num <= 64 and wire in (0, 2) for num, wire, _ in fields)


def redact_pb(fields):
    """decode_pb output -> JSON-friendly [[field, value], ...] with secrets reduced to descriptions."""
    out = []
    for num, wire, value in fields:
        if isinstance(value, list):
            out.append([num, redact_pb(value) if _plausible(value) else "<bytes>"])
        elif isinstance(value, (bytes, bytearray)):
            framed = decode_framed(bytes(value))
            out.append([num, {"be32": framed} if framed is not None else redact_str(bytes(value))])
        elif wire == 0 and value < 2 ** 32:
            out.append([num, value])
        else:
            out.append([num, "<int64>" if wire == 0 else f"<fixed{64 if wire == 1 else 32}>"])
    return out


def decode_framed(b):
    """A bytes value that is itself one or more u32-BE length-prefixed protobuf messages (demux channel payloads,
    e.g. `ownership_service` requests) -> [redacted tree per message], else None."""
    if len(b) < 4:
        return None
    frames = split_frames(b, "be32")
    if not frames:
        return None
    trees = []
    for f in frames:
        fields = decode_pb(f) if f else []
        if fields is None or not _plausible(fields):
            return None
        trees.append(redact_pb(fields))
    return trees


def render_pb(tree, indent="  "):
    lines = []
    for num, value in tree:
        if isinstance(value, dict):
            for i, inner in enumerate(value["be32"]):
                lines.append(f"{indent}{num} [u32-BE frame {i}] {{")
                lines.extend(render_pb(inner, indent + "  "))
                lines.append(f"{indent}}}")
        elif isinstance(value, list):
            lines.append(f"{indent}{num} {{")
            lines.extend(render_pb(value, indent + "  "))
            lines.append(f"{indent}}}")
        else:
            lines.append(f"{indent}{num}: {value}")
    return lines


def decode_frame(frame):
    fields = decode_pb(frame) if frame else []
    if fields is None or not _plausible(fields):
        return None
    return redact_pb(fields)


class DmxAssembler:
    """Rebuilds u32-BE length-prefixed frames per (connection, direction) from the agent's TLS records and emits
    each one decoded and redacted. Raw bytes are held only until their frame is complete."""

    def __init__(self, emit):
        self.emit = emit
        self.bufs = {}
        self.dead = set()

    def feed(self, ctx, direction, data):
        k = (ctx, direction)
        if k in self.dead:
            return
        buf = self.bufs.get(k, b"") + data
        while len(buf) >= 4:
            n = int.from_bytes(buf[:4], "big")
            if n > DMX_MAX_FRAME:
                self.emit({"ev": "dmx-desync", "ctx": ctx, "dir": direction, "claimed": n})
                self.dead.add(k)
                self.bufs.pop(k, None)
                return
            if len(buf) < 4 + n:
                break
            frame, buf = buf[4:4 + n], buf[4 + n:]
            tree = decode_frame(frame)
            ev = {"ev": "dmx", "ctx": ctx, "dir": direction, "len": n}
            if tree is None:
                ev["opaque"] = True
            else:
                ev["pb"] = tree
            self.emit(ev)
        self.bufs[k] = buf


class Assembler:
    """Collects the agent's raw TLS plaintext per (context, direction) and emits redacted messages.
    Raw bytes live only in memory here and are dropped as soon as a message is redacted."""

    def __init__(self, emit):
        self.emit = emit
        self.bufs = {}
        self.done = set()
        self.hosts = {}
        self.download = set()  # ctxs whose last request was a CDN manifest/slice GET

    def feed(self, ctx, direction, data, start=False):
        k = (ctx, direction)
        if start:
            self.flush(ctx, direction)
            self.done.discard(k)
            if direction == "out":
                self.bufs.pop((ctx, "in"), None)
                self.done.discard((ctx, "in"))
                self.download.discard(ctx)
        if k in self.done:
            return
        buf = self.bufs.get(k, b"") + data
        if direction == "in" and not buf.startswith(b"HTTP/"):
            return  # not the start of a response (e.g. a stray record); wait for one
        buf = buf[:MAX_BUF]
        self.bufs[k] = buf
        parts = split_message(buf)
        # A download response is emitted as soon as its head is in: the agent forwards only its first bytes.
        if parts is not None and (parts[2] or direction == "in" and ctx in self.download):
            self._emit(ctx, direction, buf)
            self.done.add(k)

    def _emit(self, ctx, direction, buf):
        self.bufs.pop((ctx, direction), None)
        if direction == "out":
            msg = redact_request(buf)
            if msg.get("download"):
                self.download.add(ctx)
        else:
            msg = redact_response(buf, download=ctx in self.download)
        msg.update({"via": "tls", "ctx": ctx, "tls_host": self.hosts.get(ctx)})
        self.emit(msg)

    def flush(self, ctx=None, direction=None):
        for k in list(self.bufs):
            if (ctx is None or k[0] == ctx) and (direction is None or k[1] == direction):
                self._emit(k[0], k[1], self.bufs[k])


class Recorder:
    def __init__(self, out_path):
        self.out = open(out_path, "a", encoding="utf-8")
        self.lock = threading.RLock()
        self.tls = Assembler(lambda msg: self.write({"ev": "http", **msg}))
        self.dmx = DmxAssembler(self.write)

    def write(self, event):
        event.setdefault("t", time.time())
        with self.lock:
            self.out.write(json.dumps(event) + "\n")
            self.out.flush()
            if event.get("kind") in ("request", "response"):
                print(json.dumps(event, indent=1), flush=True)
            elif event.get("ev") == "dmx":
                what = "opaque" if event.get("opaque") else ""
                print(f"dmx {event['dir']:>3} {event['len']} bytes {what}", flush=True)
                if event.get("pb"):
                    lines = render_pb(event["pb"])
                    if len(lines) > 200:  # e.g. the ownership list; the JSONL has all of it
                        lines = lines[:200] + [f"  ... {len(lines) - 200} more lines in the JSONL"]
                    print("\n".join(lines), flush=True)
            elif event.get("ev") in ("ticket-seen", "dmx-open", "dmx-desync"):
                print(json.dumps(event), flush=True)

    def on_message(self, message, data):
        if message["type"] == "error":
            self.write({"ev": "agent-error", "detail": message.get("description")})
            return
        if message["type"] != "send":
            return
        ev = message["payload"]
        kind = ev.get("ev")
        data = data or b""
        with self.lock:
            if kind == "dmx":
                self.dmx.feed(ev["ctx"], ev["dir"], data)
                if ev.get("capped"):
                    self.write({"ev": "dmx-capped", "ctx": ev["ctx"], "dir": ev["dir"]})
                return
            if kind == "tls":
                self.tls.feed(ev["ctx"], ev["dir"], data, ev.get("start", False))
                if ev.get("start") and ev.get("host"):
                    self.tls.hosts[ev["ctx"]] = ev["host"]
                return
        if kind == "ticket-seen":
            self.write(ticket_sighting(ev, data))
        elif kind == "winhttp":
            self.write({"ev": "http", **winhttp_request(ev, data), "pid": ev.get("pid")})
        elif kind == "winhttp-data":
            self.write({"ev": "http-data", "req": ev.get("req"), "body": summarize_body(data, None)})
        elif kind == "winhttp-cdn-body":  # first bytes of a CDN manifest/slice body (game content, not a secret)
            self.write({"ev": "http-cdn-body", "req": ev.get("req"), "read": ev.get("read"), "magic": data[:4].hex()})
        else:  # hooked / agent-ready / http2: metadata only
            self.write(ev)

    def flush(self):
        """Write whatever partial messages are still buffered (redacted, marked incomplete)."""
        with self.lock:
            self.tls.flush()


def agent_source(dmx_hosts):
    with open(AGENT, encoding="utf-8") as f:
        return f"const DMX_HOSTS = {json.dumps(list(dmx_hosts))};\n" + f.read()


def attach(device, pid, recorder, on_detached, dmx_hosts=("dmx.upc.ubisoft.com",)):
    held = hold_process(pid)
    try:
        session = device.attach(pid)
    finally:
        _k32.CloseHandle(held)
    session.on("detached", lambda reason, crash: on_detached(pid, reason))
    script = session.create_script(agent_source(dmx_hosts))
    script.on("message", recorder.on_message)
    script.load()
    recorder.write({"ev": "attached", "pid": pid})
    print(f"attached {pid}", flush=True)
    return session


def main():
    import frida

    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", required=True)
    mode = ap.add_mutually_exclusive_group(required=True)
    mode.add_argument("--pid", type=int)
    mode.add_argument("--wait", action="store_true")
    ap.add_argument("--no-dmx", action="store_true", help="don't record the demux stream")
    ap.add_argument("--dmx-host", action="append", help=argparse.SUPPRESS)  # tests: treat this TLS host as demux
    args = ap.parse_args()
    dmx_hosts = [] if args.no_dmx else (args.dmx_host or ["dmx.upc.ubisoft.com"])

    device = frida.get_local_device()
    recorder = Recorder(args.out)
    done = threading.Event()
    live = set()
    sessions = []

    def detached(pid, reason):
        recorder.flush()
        recorder.write({"ev": "detached", "pid": pid, "reason": reason})
        print(f"detached {pid} ({reason})", flush=True)
        live.discard(pid)
        if args.pid is not None:
            done.set()

    try:
        if args.pid is not None:
            sessions.append(attach(device, pick_target(list_processes(), args.pid), recorder, detached, dmx_hosts))
            live.add(args.pid)
            done.wait()
        else:
            print(f"waiting for {TARGET} ... (Ctrl+C to stop)", flush=True)
            while True:
                for pid, name in list_processes():
                    if name.lower() == TARGET and pid not in live:
                        live.add(pid)
                        try:
                            sessions.append(attach(device, pid, recorder, detached, dmx_hosts))
                        except Exception as e:
                            if not isinstance(e, ValueError):
                                live.discard(pid)
                            recorder.write({"ev": "attach-failed", "pid": pid, "detail": str(e)})
                            print(f"attach {pid} failed: {e}", flush=True)
                time.sleep(0.05)
    except KeyboardInterrupt:
        recorder.flush()
    except ValueError as e:
        print(f"error: {e}", file=sys.stderr)
        sys.exit(2)


if __name__ == "__main__":
    main()
