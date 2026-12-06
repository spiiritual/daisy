// Frida agent: forwards the plaintext of UbiServices HTTP exchanges (Host `*ubiservices.ubi.com` or a
// `/profiles/sessions` path) made by the process it is loaded into (upc.exe only — enforced by sniff_http.py),
// records the demux (dmx.upc.ubisoft.com) stream both ways, and reports where a game ticket (`{"enc":"A128CBC"…` JWE) shows up in any decrypted TLS stream (UbiServices
// or not, e.g. demux), and follows the first CDN_MAX download GETs (`/manifests/`, `/slices*/` paths, any host)
// far enough to see their status, headers and first body bytes. Nothing is logged here: raw bytes go to
// sniff_http.py, which redacts them before anything is written or printed.
//
// Overhead matters: upc.exe has a start-up race (`FATAL Cannot switch modes after logging in` when its sign-in
// finishes before its start-up thread, which also makes HTTPS requests). Slowing that thread's TLS calls with heavy
// hooks made upc.exe abort. So the hot path does native scans only (Memory.scanSync), forwards request heads, follows
// responses only for non-GET requests, and caps every copy.
//
// Taps: Schannel (sspicli.dll InitializeSecurityContext for the server name, EncryptMessage / DecryptMessage for
// plaintext) and WinHTTP (request APIs), whichever upc.exe uses.

if (Process.mainModule.name.toLowerCase() !== 'upc.exe') {
  throw new Error('refusing to run inside ' + Process.mainModule.name);
}

const PS = Process.pointerSize;
const SECBUFFER_DATA = 1;
const HEAD_SCAN = 2048;       // the request line and Host header are in the first record's first bytes
const OUT_CAP = 8192;         // bytes forwarded per outgoing record
const IN_CAP = 65536;         // bytes forwarded per followed response
const FOLLOW_OUT = 2;         // records after a matching request head (a POST body can be its own record)
const FOLLOW_IN = 8;          // response records followed for non-GET requests
const CONTEXT_BYTES = 48;     // bytes before a ticket sighting, for sniff_http.py to name the field (then dropped)
const TICKET_SCAN = 4096;     // max ticket length measured
// demux (dmx.upc.ubisoft.com): every record both ways, so sniff_http.py can rebuild its u32-BE framed protobufs.
// sniff_http.py may prepend `const DMX_HOSTS = [...]` (empty array disables); default is the real server.
const DMX = (typeof DMX_HOSTS !== 'undefined' ? DMX_HOSTS : ['dmx.upc.ubisoft.com']).map((h) => h.toLowerCase());
const DMX_RECORD_CAP = 65536;         // per record
const DMX_TOTAL_CAP = 4 * 1024 * 1024; // per connection and direction; past this (a download?) stop forwarding
// CDN downloads (manifest / slice GETs, any host): the request head and the first bytes of the answer (status,
// headers, body magic) for the first CDN_MAX requests only, so a running download isn't slowed for long.
const CDN_NEEDLES = ['/manifests/', '/slices_v3/', '/slices_v2/', '/slices/'].map(hex);
const CDN_SCAN = 512;          // the request line is at the start of the record
const CDN_MAX = 40;            // requests followed per process
const CDN_IN_CAP = 2048;       // bytes forwarded from each answer: enough for the head and 4 body bytes
let cdnSeen = 0;

function now() { return Date.now() / 1000; }
function hex(s) { return Array.from(s).map((c) => ('0' + c.charCodeAt(0).toString(16)).slice(-2)).join(' '); }

const NEEDLES = ['ubiservices.ubi.com', '/profiles/sessions'].map(hex);
// base64 of `{"enc":"A128CBC` — the header every game-ticket JWE starts with (a public constant, not a secret).
const TICKET = hex('eyJlbmMiOiJBMTI4Q0JD');

function scan(p, n, pattern) {
  try { return Memory.scanSync(p, n, pattern); } catch (e) { return []; }
}
function matches(p, n) {
  const len = Math.min(n, HEAD_SCAN);
  return NEEDLES.some((pat) => scan(p, len, pat).length > 0);
}
function isCdnRequest(p, n) {
  if (cdnSeen >= CDN_MAX) return false;
  const len = Math.min(n, CDN_SCAN);
  return CDN_NEEDLES.some((pat) => scan(p, len, pat).length > 0);
}
function isCdnPath(s) {
  return cdnSeen < CDN_MAX && !!s && /\/(manifests|slices(_v2|_v3)?)\//.test(s);
}

// ───────────────────────────── Schannel ─────────────────────────────

const hosts = new Map();    // ctx id -> TLS target name
const follow = new Map();   // ctx id -> {out, in, inBytes}
const lastReq = new Map();  // ctx id -> first line of the last request seen on it (only for matching ctxs)
const dmx = new Map();      // ctx id -> {out: bytes forwarded, in: bytes forwarded} for demux connections

function forwardDmx(ctx, dir, b) {
  const d = dmx.get(ctx);
  if (d[dir] >= DMX_TOTAL_CAP) return;
  const n = Math.min(b.n, DMX_RECORD_CAP, DMX_TOTAL_CAP - d[dir]);
  d[dir] += n;
  send({ ev: 'dmx', t: now(), ctx, dir, truncated: n < b.n, capped: d[dir] >= DMX_TOTAL_CAP }, b.p.readByteArray(n));
}

function ctxId(ph) {
  if (ph.isNull()) return null;
  return ph.readPointer().toString() + ':' + ph.add(PS).readPointer().toString();
}

// SecBufferDesc { ULONG ulVersion; ULONG cBuffers; PSecBuffer pBuffers }; SecBuffer { ULONG cb; ULONG type; PVOID pv }
function dataBuffers(desc) {
  const out = [];
  if (desc.isNull()) return out;
  const n = desc.add(4).readU32();
  const arr = desc.add(8).readPointer();
  if (arr.isNull()) return out;
  const stride = 8 + PS;
  for (let i = 0; i < n && i < 16; i++) {
    const b = arr.add(i * stride);
    const cb = b.readU32();
    const type = b.add(4).readU32() & 0x0fffffff;  // strip SECBUFFER_READONLY etc.
    const pv = b.add(8).readPointer();
    if (type === SECBUFFER_DATA && cb > 0 && !pv.isNull()) out.push({ p: pv, n: cb });
  }
  return out;
}

function firstLine(p, n) {
  const len = Math.min(n, 256);
  const nl = scan(p, len, '0d 0a');
  return p.readCString(nl.length ? nl[0].address.sub(p).toInt32() : len);  // ASCII request line
}

function onEncrypt(ctx, desc) {
  if (ctx === null) return;
  const isDmx = dmx.has(ctx);
  for (const b of dataBuffers(desc)) {
    if (isDmx) forwardDmx(ctx, 'out', b);
    let f = follow.get(ctx);
    const ubi = matches(b.p, b.n);
    const cdn = !ubi && !isDmx && isCdnRequest(b.p, b.n);
    if (ubi || cdn) {
      const line = firstLine(b.p, b.n);
      const isGet = line.startsWith('GET ') || line.startsWith('HEAD ');
      if (cdn) {
        cdnSeen++;
        f = { out: 0, in: 1, inBytes: 0, cap: CDN_IN_CAP };
      } else {
        f = { out: FOLLOW_OUT, in: isGet ? 0 : FOLLOW_IN, inBytes: 0, cap: IN_CAP };
      }
      follow.set(ctx, f);
      lastReq.set(ctx, line);
      send({ ev: 'tls', t: now(), ctx, host: hosts.get(ctx) || null, dir: 'out', start: true, cdn },
        b.p.readByteArray(Math.min(b.n, OUT_CAP)));
    } else if (f && f.out > 0) {
      f.out--;
      send({ ev: 'tls', t: now(), ctx, dir: 'out' }, b.p.readByteArray(Math.min(b.n, OUT_CAP)));
    }
  }
}

function measureTicket(p, max) {
  // Length of the base64url/JWE run starting at p (rare: only runs on a sighting).
  const bytes = new Uint8Array(p.readByteArray(max));
  let i = 0;
  for (; i < bytes.length; i++) {
    const c = bytes[i];
    const ok = (c >= 48 && c <= 57) || (c >= 65 && c <= 90) || (c >= 97 && c <= 122) || c === 45 || c === 95 || c === 46;
    if (!ok) break;
  }
  return i;
}

function onDecrypt(ctx, desc) {
  if (ctx === null) return;
  const f = follow.get(ctx);
  const isDmx = dmx.has(ctx);
  for (const b of dataBuffers(desc)) {
    if (isDmx) forwardDmx(ctx, 'in', b);
    for (const m of scan(b.p, b.n, TICKET)) {
      const off = m.address.sub(b.p).toInt32();
      const before = Math.min(off, CONTEXT_BYTES);
      send({ ev: 'ticket-seen', t: now(), ctx, host: hosts.get(ctx) || null, last_request: lastReq.get(ctx) || null,
        offset: off, record_len: b.n, length: measureTicket(m.address, Math.min(b.n - off, TICKET_SCAN)) },
        before > 0 ? m.address.sub(before).readByteArray(before) : null);
    }
    if (f && f.in > 0 && f.inBytes < f.cap) {
      f.in--;
      const n = Math.min(b.n, f.cap - f.inBytes);
      f.inBytes += n;
      send({ ev: 'tls', t: now(), ctx, dir: 'in' }, b.p.readByteArray(n));
    }
  }
}

function hookSchannel(m) {
  const enc = m.findExportByName('EncryptMessage');
  const dec = m.findExportByName('DecryptMessage');
  if (enc) Interceptor.attach(enc, { onEnter(args) { onEncrypt(ctxId(args[0]), args[2]); } });
  if (dec) {
    Interceptor.attach(dec, {
      onEnter(args) { this.ctx = ctxId(args[0]); this.desc = args[1]; },
      onLeave(r) { if (r.toInt32() === 0) onDecrypt(this.ctx, this.desc); },  // SEC_E_OK only
    });
  }
  for (const [name, wide] of [['InitializeSecurityContextW', true], ['InitializeSecurityContextA', false]]) {
    const a = m.findExportByName(name);
    if (!a) continue;
    Interceptor.attach(a, {
      onEnter(args) {
        this.target = args[2].isNull() ? null : (wide ? args[2].readUtf16String() : args[2].readCString());
        this.newCtx = args[8];
      },
      onLeave() {
        const id = ctxId(this.newCtx);
        if (id === null || !this.target) return;
        hosts.set(id, this.target);
        if (!dmx.has(id) && DMX.indexOf(this.target.toLowerCase()) >= 0) {
          dmx.set(id, { out: 0, in: 0 });
          send({ ev: 'dmx-open', t: now(), ctx: id, host: this.target });
        }
      },
    });
  }
  return { encrypt: !!enc, decrypt: !!dec };
}

// ───────────────────────────── WinHTTP ─────────────────────────────

const sessions = new Map();  // hSession -> user agent
const connects = new Map();  // hConnect -> {host, port, ua}
const requests = new Map();  // hRequest (only for matching requests) -> {verb, path, host, port, ua, headers: []}

function wstr(p, len) {
  if (p.isNull()) return null;
  const n = len === undefined || len === 0xffffffff || len < 0 ? -1 : len;
  return p.readUtf16String(n);
}
function matchesText(s) {
  return !!s && ['ubiservices.ubi.com', '/profiles/sessions'].some((n) => s.toLowerCase().indexOf(n) >= 0);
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
      if (r.isNull()) return;
      const ubi = matchesText(this.path) || matchesText(c.host);
      const cdn = !ubi && isCdnPath(this.path);
      if (!ubi && !cdn) return;
      if (cdn) cdnSeen++;
      requests.set(r.toString(), {
        verb: this.verb, path: this.path, host: c.host || null, port: c.port || null, ua: c.ua || null,
        secure: (this.flags & 0x00800000) !== 0, headers: [], cdn, sawBody: false,
      });
    },
  });
  // CDN answers: the first 4 body bytes (synchronous reads only; async WinHTTP has no byte count here).
  at('WinHttpReadData', {
    onEnter(args) {
      const q = requests.get(args[0].toString());
      this.q = q && q.cdn && !q.sawBody ? q : null;
      if (this.q) { this.req = args[0].toString(); this.buf = args[1]; this.nread = args[3]; }
    },
    onLeave(r) {
      if (!this.q || r.toInt32() === 0 || this.nread.isNull()) return;
      const n = this.nread.readU32();
      if (n === 0) return;
      this.q.sawBody = true;
      send({ ev: 'winhttp-cdn-body', t: now(), req: this.req, read: n }, this.buf.readByteArray(Math.min(n, 4)));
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
      const n = Math.min(args[4].toUInt32(), OUT_CAP);
      const body = !args[3].isNull() && n > 0 ? args[3].readByteArray(n) : null;
      send({ ev: 'winhttp', t: now(), req: args[0].toString(), verb: q.verb, path: q.path, host: q.host, port: q.port,
        ua: q.ua, secure: q.secure, headers: q.headers.join('\r\n'), total: args[5].toUInt32() }, body);
    },
  });
  at('WinHttpWriteData', {
    onEnter(args) {
      if (!requests.has(args[0].toString())) return;
      const n = Math.min(args[2].toUInt32(), OUT_CAP);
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

const WANT = ['sspicli.dll', 'winhttp.dll'];
const hooked = new Set();
let observer = null;
function install(m) {
  const name = m.name.toLowerCase();
  if (hooked.has(name) || WANT.indexOf(name) < 0) return;
  hooked.add(name);
  if (name === 'sspicli.dll') send({ ev: 'hooked', t: now(), module: name, ...hookSchannel(m) });
  else { hookWinHttp(m); send({ ev: 'hooked', t: now(), module: name }); }
  // Once everything is hooked, stop running JS on every DLL load in the process.
  if (observer !== null && hooked.size === WANT.length) { observer.detach(); observer = null; }
}

for (const m of Process.enumerateModules()) install(m);
if (hooked.size < WANT.length) observer = Process.attachModuleObserver({ onAdded(m) { install(m); } });
send({ ev: 'agent-ready', t: now(), pid: Process.id, arch: Process.arch });
