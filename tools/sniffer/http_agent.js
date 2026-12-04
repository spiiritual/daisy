// Frida agent: forwards the plaintext of UbiServices HTTP exchanges (Host `*ubiservices.ubi.com` or a
// `/profiles/sessions` path) made by the process
// it is loaded into (upc.exe only — enforced by sniff_http.py). Nothing is logged here: raw bytes go to
// sniff_http.py, which redacts them before anything is written or printed.
//
// Two independent taps, so whichever stack upc.exe uses is seen:
//  - Schannel (sspicli.dll EncryptMessage / DecryptMessage): TLS plaintext of any HTTP/1.x client on top of SSPI
//    (WinHTTP, libcurl-with-schannel, hand-rolled). A TLS context is followed once a request on it matches.
//  - WinHTTP (WinHttpOpen / Connect / OpenRequest / AddRequestHeaders / SendRequest / WriteData): the request as
//    the app built it, readable even if the wire protocol were HTTP/2.

if (Process.mainModule.name.toLowerCase() !== 'upc.exe') {
  throw new Error('refusing to run inside ' + Process.mainModule.name);
}

const PS = Process.pointerSize;
const NEEDLES = ['/profiles/sessions', 'ubiservices.ubi.com'];
const SECBUFFER_DATA = 1;
const FOLLOW_OUT = 4;   // TLS records after the matching request line (body may be a separate record)
const FOLLOW_IN = 8;    // TLS records of the response

function now() { return Date.now() / 1000; }

const needleBytes = NEEDLES.map((n) => Array.from(n).map((c) => c.charCodeAt(0)));
function containsOne(bytes, nb) {
  // Only the head of a request can carry the path or Host header.
  const lim = Math.min(bytes.length, 16384) - nb.length;
  outer: for (let i = 0; i <= lim; i++) {
    for (let j = 0; j < nb.length; j++) {
      if (bytes[i + j] !== nb[j]) continue outer;
    }
    return true;
  }
  return false;
}
function contains(bytes) { return needleBytes.some((nb) => containsOne(bytes, nb)); }
function matchesText(s) { return !!s && NEEDLES.some((n) => s.toLowerCase().indexOf(n) >= 0); }

function startsWith(bytes, s) {
  if (bytes.length < s.length) return false;
  for (let i = 0; i < s.length; i++) if (bytes[i] !== s.charCodeAt(i)) return false;
  return true;
}

// ───────────────────────────── Schannel ─────────────────────────────

const follow = new Map();   // ctx id -> {out: remaining, in: remaining}
const sawH2 = new Set();

function ctxId(ph) {
  if (ph.isNull()) return 'null';
  return ph.readPointer().toString() + ':' + ph.add(PS).readPointer().toString();
}

// SecBufferDesc { ULONG ulVersion; ULONG cBuffers; PSecBuffer pBuffers }; SecBuffer { ULONG cb; ULONG type; PVOID pv }
function dataBuffers(desc) {
  const out = [];
  if (desc.isNull()) return out;
  const n = desc.add(4).readU32();
  const arr = desc.add(8).readPointer();
  const stride = 8 + PS;
  for (let i = 0; i < n && i < 16; i++) {
    const b = arr.add(i * stride);
    const cb = b.readU32();
    const type = b.add(4).readU32() & 0x0fffffff;  // strip SECBUFFER_READONLY etc.
    const pv = b.add(8).readPointer();
    if (type === SECBUFFER_DATA && cb > 0 && !pv.isNull()) out.push(pv.readByteArray(cb));
  }
  return out;
}

function onEncrypt(ctx, desc) {
  for (const buf of dataBuffers(desc)) {
    const bytes = new Uint8Array(buf);
    if (!sawH2.has(ctx) && startsWith(bytes, 'PRI * HTTP/2')) {
      sawH2.add(ctx);
      send({ ev: 'http2', t: now(), ctx });  // headers would be HPACK: rely on the WinHTTP tap instead
    }
    let f = follow.get(ctx);
    if (contains(bytes)) {
      f = { out: FOLLOW_OUT + 1, in: FOLLOW_IN };
      follow.set(ctx, f);
      send({ ev: 'tls', t: now(), ctx, dir: 'out', start: true }, buf);
      f.out--;
    } else if (f && f.out > 0) {
      f.out--;
      send({ ev: 'tls', t: now(), ctx, dir: 'out' }, buf);
    }
  }
}

function onDecrypt(ctx, desc) {
  const f = follow.get(ctx);
  if (!f || f.in <= 0) return;
  for (const buf of dataBuffers(desc)) {
    if (f.in <= 0) break;
    f.in--;
    send({ ev: 'tls', t: now(), ctx, dir: 'in' }, buf);
  }
  if (f.in <= 0 && f.out <= 0) follow.delete(ctx);
}

// ───────────────────────────── WinHTTP ─────────────────────────────

const sessions = new Map();  // hSession -> user agent
const connects = new Map();  // hConnect -> {host, port, ua}
const requests = new Map();  // hRequest (only for matching paths) -> {verb, path, host, port, ua, headers: []}

function wstr(p, len) {
  if (p.isNull()) return null;
  const n = len === undefined || len === 0xffffffff || len < 0 ? -1 : len;
  return p.readUtf16String(n);
}

function hookWinHttp(m) {
  const at = (name, cb) => {
    const a = m.findExportByName(name);
    if (a) Interceptor.attach(a, cb);
  };
  at('WinHttpOpen', {
    onEnter(args) { this.ua = wstr(args[0]); },
    onLeave(r) { if (!r.isNull()) sessions.set(r.toString(), this.ua); },
  });
  at('WinHttpConnect', {
    onEnter(args) { this.s = args[0].toString(); this.host = wstr(args[1]); this.port = args[2].toUInt32() & 0xffff; },
    onLeave(r) { if (!r.isNull()) connects.set(r.toString(), { host: this.host, port: this.port, ua: sessions.get(this.s) || null }); },
  });
  at('WinHttpOpenRequest', {
    onEnter(args) { this.c = args[0].toString(); this.verb = wstr(args[1]) || 'GET'; this.path = wstr(args[2]) || '/'; this.flags = args[6].toUInt32(); },
    onLeave(r) {
      const c = connects.get(this.c) || {};
      if (r.isNull() || !(matchesText(this.path) || matchesText(c.host))) return;
      requests.set(r.toString(), {
        verb: this.verb, path: this.path, host: c.host || null, port: c.port || null, ua: c.ua || null,
        secure: (this.flags & 0x00800000) !== 0, headers: [],
      });
    },
  });
  at('WinHttpAddRequestHeaders', {
    onEnter(args) {
      const q = requests.get(args[0].toString());
      if (q) q.headers.push(wstr(args[1], args[2].toUInt32()));
    },
  });
  at('WinHttpSendRequest', {
    onEnter(args) {
      const q = requests.get(args[0].toString());
      if (!q) return;
      const extra = wstr(args[1], args[2].toUInt32());
      if (extra) q.headers.push(extra);
      const n = args[4].toUInt32();
      const body = !args[3].isNull() && n > 0 ? args[3].readByteArray(n) : null;
      send({ ev: 'winhttp', t: now(), req: args[0].toString(), verb: q.verb, path: q.path, host: q.host, port: q.port,
        ua: q.ua, secure: q.secure, headers: q.headers.join('\r\n'), total: args[5].toUInt32() }, body);
    },
  });
  at('WinHttpWriteData', {
    onEnter(args) {
      if (!requests.has(args[0].toString())) return;
      const n = args[2].toUInt32();
      if (n > 0) send({ ev: 'winhttp-data', t: now(), req: args[0].toString() }, args[1].readByteArray(n));
    },
  });
  at('WinHttpCloseHandle', {
    onEnter(args) {
      const k = args[0].toString();
      requests.delete(k); connects.delete(k); sessions.delete(k);
    },
  });
}

// ───────────────────────────── install ─────────────────────────────

const hooked = new Set();
function install(m) {
  const name = m.name.toLowerCase();
  if (hooked.has(name)) return;
  if (name === 'sspicli.dll') {
    hooked.add(name);
    const enc = m.findExportByName('EncryptMessage');
    const dec = m.findExportByName('DecryptMessage');
    if (enc) Interceptor.attach(enc, { onEnter(args) { onEncrypt(ctxId(args[0]), args[2]); } });
    if (dec) {
      Interceptor.attach(dec, {
        onEnter(args) { this.ctx = ctxId(args[0]); this.desc = args[1]; },
        onLeave(r) { if (r.toInt32() === 0) onDecrypt(this.ctx, this.desc); },  // SEC_E_OK only
      });
    }
    send({ ev: 'hooked', t: now(), module: name, encrypt: !!enc, decrypt: !!dec });
  } else if (name === 'winhttp.dll') {
    hooked.add(name);
    hookWinHttp(m);
    send({ ev: 'hooked', t: now(), module: name });
  }
}

for (const m of Process.enumerateModules()) install(m);
Process.attachModuleObserver({ onAdded(m) { install(m); } });
send({ ev: 'agent-ready', t: now(), pid: Process.id, arch: Process.arch });
