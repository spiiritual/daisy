// Frida agent: logs named-pipe traffic of the process it is loaded into (upc.exe only — enforced by sniff.py).
// Sends {ev:"open"|"io", ...} messages; io payload bytes travel as the binary data argument of send().

const kb = Process.getModuleByName('kernelbase.dll');
const k32 = Process.getModuleByName('kernel32.dll');
const PS = Process.pointerSize;
const FILE_TYPE_PIPE = 3;
const FileNameInfo = 2;
const ERROR_IO_PENDING = 997;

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
  onEnter(args) { emitIo(args[0], 'out', args[1], args[2].toUInt32()); },
});

Interceptor.attach(exp('ReadFile'), {
  onEnter(args) {
    this.h = args[0]; this.buf = args[1]; this.nRead = args[3]; this.ov = args[4];
  },
  onLeave(retval) {
    if (this.ov.isNull()) {
      if (retval.toInt32() !== 0 && !this.nRead.isNull()) emitIo(this.h, 'in', this.buf, this.nRead.readU32());
      return;
    }
    if (retval.toInt32() !== 0) {
      // Overlapped read that completed immediately: byte count is in OVERLAPPED.InternalHigh.
      emitIo(this.h, 'in', this.buf, this.ov.add(PS).readPointer().toUInt32());
    } else if (this.lastError === ERROR_IO_PENDING) {
      pending.set(this.ov.toString(), { handle: this.h, buf: this.buf });
    }
  },
});

function complete(ov, n) {
  const p = pending.get(ov.toString());
  if (!p) return;
  pending.delete(ov.toString());
  emitIo(p.handle, 'in', p.buf, n);
}

for (const fn of ['GetOverlappedResult', 'GetOverlappedResultEx']) {
  Interceptor.attach(exp(fn), {
    onEnter(args) { this.ov = args[1]; this.n = args[2]; },
    onLeave(retval) { if (retval.toInt32() !== 0) complete(this.ov, this.n.readU32()); },
  });
}

Interceptor.attach(exp('GetQueuedCompletionStatus'), {
  onEnter(args) { this.n = args[1]; this.ovOut = args[3]; },
  onLeave(retval) {
    if (retval.toInt32() === 0) return;
    const ov = this.ovOut.readPointer();
    if (!ov.isNull()) complete(ov, this.n.readU32());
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
      complete(e.add(PS).readPointer(), e.add(3 * PS).readU32());
    }
  },
});

Interceptor.attach(exp('CloseHandle'), {
  onEnter(args) { names.delete(args[0].toString()); },
});
