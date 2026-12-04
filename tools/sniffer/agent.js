// Frida agent: logs named-pipe traffic of the process it is loaded into (upc.exe only — enforced by sniff.py).
// Sends {ev:"open"|"io", ...} messages; io payload bytes travel as the binary data argument of send().

// Second line of defence (sniff.py already verifies the target before attaching): never hook anything but upc.exe.
if (Process.mainModule.name.toLowerCase() !== 'upc.exe') {
  throw new Error('refusing to run inside ' + Process.mainModule.name);
}

const kb = Process.getModuleByName('kernelbase.dll');
const k32 = Process.getModuleByName('kernel32.dll');
const PS = Process.pointerSize;
const FILE_TYPE_PIPE = 3;
const FileNameInfo = 2;
const ERROR_IO_PENDING = 997;
const ERROR_IO_INCOMPLETE = 996;   // GetOverlappedResult(wait=FALSE): still in flight
const ERROR_MORE_DATA = 234;       // message-mode pipe: partial message transferred, rest pending

function exp(name) {
  try { return kb.getExportByName(name); } catch (e) { return k32.getExportByName(name); }
}

const GetFileType = new NativeFunction(exp('GetFileType'), 'uint32', ['pointer']);
const GetFileInformationByHandleEx = new NativeFunction(
  exp('GetFileInformationByHandleEx'), 'int', ['pointer', 'int', 'pointer', 'uint32']);

const names = new Map();    // handle string -> pipe name, or null for non-pipe handles
const pending = new Map();  // OVERLAPPED ptr string -> {handle, buf}

function now() { return Date.now() / 1000; }

function pipeName(h) {
  const k = h.toString();
  if (names.has(k)) return names.get(k);
  let name = null;
  if (GetFileType(h) === FILE_TYPE_PIPE) {
    const size = 1024;
    const info = Memory.alloc(size);
    if (GetFileInformationByHandleEx(h, FileNameInfo, info, size) !== 0) {
      const len = info.readU32();
      name = '\\\\.\\pipe' + info.add(4).readUtf16String(len / 2);
    } else {
      name = '\\\\.\\pipe\\<unknown>';
    }
  }
  names.set(k, name);
  return name;
}

function emitIo(h, dir, buf, n) {
  if (n <= 0) return;
  const pipe = pipeName(h);
  if (pipe === null) return;
  send({ ev: 'io', t: now(), pid: Process.id, handle: h.toString(), pipe: pipe, dir: dir }, buf.readByteArray(n));
}

function hookOpen(fn) {
  Interceptor.attach(exp(fn), {
    onEnter(args) { this.path = args[0].isNull() ? '' : args[0].readUtf16String(); },
    onLeave(retval) {
      if (!this.path.toLowerCase().startsWith('\\\\.\\pipe\\')) return;
      if (retval.equals(ptr(-1))) return;
      names.set(retval.toString(), this.path);
      send({ ev: 'open', t: now(), pid: Process.id, handle: retval.toString(), pipe: this.path });
    },
  });
}
hookOpen('CreateNamedPipeW');
hookOpen('CreateFileW');

Interceptor.attach(exp('WriteFile'), {
  onEnter(args) {
    if (!args[4].isNull()) pending.delete(args[4].toString());  // an OVERLAPPED reused for a write ends any stale read
    emitIo(args[0], 'out', args[1], args[2].toUInt32());
  },
});

// Any call that (re)uses an OVERLAPPED ends whatever read was pending on it, so a stale entry
// can never be matched against a later, unrelated completion.
function forget(ov) { if (!ov.isNull()) pending.delete(ov.toString()); }

Interceptor.attach(exp('ConnectNamedPipe'), {
  onEnter(args) { forget(args[1]); },
});

Interceptor.attach(exp('ReadFile'), {
  onEnter(args) {
    this.h = args[0]; this.buf = args[1]; this.nRead = args[3]; this.ov = args[4];
    // Register before the call: on a completion port another thread may dequeue the completion
    // before this call's onLeave runs.
    if (!this.ov.isNull()) pending.set(this.ov.toString(), { handle: this.h, buf: this.buf });
  },
  onLeave(retval) {
    const ok = retval.toInt32() !== 0;
    if (this.ov.isNull()) {
      if ((ok || this.lastError === ERROR_MORE_DATA) && !this.nRead.isNull()) {
        emitIo(this.h, 'in', this.buf, this.nRead.readU32());
      }
      return;
    }
    if (!ok && this.lastError === ERROR_IO_PENDING) return;  // completion arrives later
    const k = this.ov.toString();
    if (!pending.has(k)) return;  // already completed by another thread
    pending.delete(k);
    if (ok || this.lastError === ERROR_MORE_DATA) {
      // Completed immediately: byte count is in OVERLAPPED.InternalHigh.
      emitIo(this.h, 'in', this.buf, this.ov.add(PS).readPointer().toUInt32());
    }
  },
});

// ok: the wait/dequeue succeeded; err: last error when it didn't.
function complete(ov, n, ok, err) {
  if (ov.isNull()) return;
  const k = ov.toString();
  const p = pending.get(k);
  if (!p) return;
  if (!ok && err === ERROR_IO_INCOMPLETE) return;  // polled, not finished yet
  pending.delete(k);
  if (ok || err === ERROR_MORE_DATA) emitIo(p.handle, 'in', p.buf, n);
}

for (const fn of ['GetOverlappedResult', 'GetOverlappedResultEx']) {
  Interceptor.attach(exp(fn), {
    onEnter(args) { this.ov = args[1]; this.n = args[2]; },
    onLeave(retval) {
      const ok = retval.toInt32() !== 0;
      complete(this.ov, this.n.isNull() ? 0 : this.n.readU32(), ok, this.lastError);
    },
  });
}

Interceptor.attach(exp('GetQueuedCompletionStatus'), {
  onEnter(args) { this.n = args[1]; this.ovOut = args[3]; },
  onLeave(retval) {
    // On failure a non-NULL *lpOverlapped means a failed I/O was dequeued; complete() clears it.
    const ov = this.ovOut.readPointer();
    complete(ov, this.n.readU32(), retval.toInt32() !== 0, this.lastError);
  },
});

Interceptor.attach(exp('GetQueuedCompletionStatusEx'), {
  onEnter(args) { this.entries = args[1]; this.removed = args[3]; },
  onLeave(retval) {
    if (retval.toInt32() === 0) return;
    const count = this.removed.readU32();
    for (let i = 0; i < count; i++) {
      // OVERLAPPED_ENTRY { ULONG_PTR key; LPOVERLAPPED ov; ULONG_PTR internal; DWORD bytes; }
      const e = this.entries.add(i * 4 * PS);
      complete(e.add(PS).readPointer(), e.add(3 * PS).readU32(), true, 0);
    }
  },
});

Interceptor.attach(exp('CloseHandle'), {
  onEnter(args) { names.delete(args[0].toString()); },
});
