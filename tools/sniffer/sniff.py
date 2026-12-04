"""Record named-pipe traffic of Ubisoft Connect's upc.exe as JSONL.

Attaches ONLY to processes named upc.exe (never the game; anti-cheat):
- processes are listed with a Toolhelp snapshot, which opens no process handles;
- before attaching, the target is opened (query-only) and its image name re-checked, and that
  handle is held through the attach so the pid cannot be reused by another process meanwhile.

  python -I tools/sniffer/sniff.py --out captures/x.jsonl --wait    # attach to each upc.exe as it starts
  python -I tools/sniffer/sniff.py --out captures/x.jsonl --pid N   # attach to one running upc.exe
"""

import argparse
import ctypes
import ctypes.wintypes as wt
import json
import ntpath
import os
import sys
import threading
import time

import frida

HERE = os.path.dirname(os.path.abspath(__file__))
TARGET = "upc.exe"

_k32 = ctypes.WinDLL("kernel32", use_last_error=True)
TH32CS_SNAPPROCESS = 0x2
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
INVALID_HANDLE_VALUE = wt.HANDLE(-1).value


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wt.DWORD),
        ("cntUsage", wt.DWORD),
        ("th32ProcessID", wt.DWORD),
        ("th32DefaultHeapID", ctypes.c_size_t),
        ("th32ModuleID", wt.DWORD),
        ("cntThreads", wt.DWORD),
        ("th32ParentProcessID", wt.DWORD),
        ("pcPriClassBase", ctypes.c_long),
        ("dwFlags", wt.DWORD),
        ("szExeFile", ctypes.c_wchar * 260),
    ]


_k32.CreateToolhelp32Snapshot.restype = wt.HANDLE
_k32.CreateToolhelp32Snapshot.argtypes = [wt.DWORD, wt.DWORD]
_k32.Process32FirstW.argtypes = [wt.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
_k32.Process32NextW.argtypes = [wt.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
_k32.OpenProcess.restype = wt.HANDLE
_k32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
_k32.QueryFullProcessImageNameW.argtypes = [wt.HANDLE, wt.DWORD, wt.LPWSTR, ctypes.POINTER(wt.DWORD)]
_k32.CloseHandle.argtypes = [wt.HANDLE]


def list_processes():
    """[(pid, image name)] from a Toolhelp snapshot — no process is opened."""
    snap = _k32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snap == INVALID_HANDLE_VALUE:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        out = []
        entry = PROCESSENTRY32W()
        entry.dwSize = ctypes.sizeof(PROCESSENTRY32W)
        ok = _k32.Process32FirstW(snap, ctypes.byref(entry))
        while ok:
            out.append((entry.th32ProcessID, entry.szExeFile))
            ok = _k32.Process32NextW(snap, ctypes.byref(entry))
        return out
    finally:
        _k32.CloseHandle(snap)


def hold_process(pid):
    """Open pid query-only and verify its image is upc.exe. Returns the open handle (caller closes it);
    while it is open the pid can't be reused. Raises ValueError for any other process."""
    h = _k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not h:
        raise ValueError(f"cannot open pid {pid}: {ctypes.WinError(ctypes.get_last_error())}")
    buf = ctypes.create_unicode_buffer(1024)
    size = wt.DWORD(len(buf))
    if not _k32.QueryFullProcessImageNameW(h, 0, buf, ctypes.byref(size)):
        _k32.CloseHandle(h)
        raise ValueError(f"cannot read image name of pid {pid}")
    name = ntpath.basename(buf.value)
    if name.lower() != TARGET:
        _k32.CloseHandle(h)
        raise ValueError(f"refusing to attach to {name}")
    return h


def pick_target(procs, pid):
    """procs: [(pid, name)]. Returns a pid whose image is upc.exe, else raises ValueError."""
    if pid is not None:
        for p, name in procs:
            if p == pid:
                if name.lower() != TARGET:
                    raise ValueError(f"refusing to attach to {name}")
                return p
        raise ValueError(f"no process with pid {pid}")
    for p, name in procs:
        if name.lower() == TARGET:
            return p
    raise ValueError("no upc.exe running")


class Recorder:
    def __init__(self, out_path):
        self.out = open(out_path, "a", encoding="utf-8")
        self.lock = threading.Lock()

    def write(self, event):
        with self.lock:
            self.out.write(json.dumps(event) + "\n")
            self.out.flush()

    def on_message(self, message, data):
        if message["type"] == "send":
            event = message["payload"]
            if event.get("ev") == "io":
                event["data"] = (data or b"").hex()
            self.write(event)
        elif message["type"] == "error":
            self.write({"ev": "agent-error", "t": time.time(), "detail": message.get("description")})


def attach(device, pid, recorder, on_detached):
    """Attach to a verified upc.exe. The pid is held open across the attach so it can't be recycled."""
    held = hold_process(pid)
    try:
        session = device.attach(pid)
    finally:
        _k32.CloseHandle(held)
    session.on("detached", lambda reason, crash: on_detached(pid, reason))
    with open(os.path.join(HERE, "agent.js"), encoding="utf-8") as f:
        script = session.create_script(f.read())
    script.on("message", recorder.on_message)
    script.load()
    recorder.write({"ev": "attached", "t": time.time(), "pid": pid})
    print(f"attached {pid}", flush=True)
    return session


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", required=True)
    mode = ap.add_mutually_exclusive_group(required=True)
    mode.add_argument("--pid", type=int)
    mode.add_argument("--wait", action="store_true")
    args = ap.parse_args()

    device = frida.get_local_device()
    recorder = Recorder(args.out)
    done = threading.Event()
    live = set()
    sessions = []  # keep sessions referenced, or their detached handlers are garbage-collected

    def detached(pid, reason):
        recorder.write({"ev": "detached", "t": time.time(), "pid": pid, "reason": reason})
        print(f"detached {pid} ({reason})", flush=True)
        live.discard(pid)
        if args.pid is not None:
            done.set()

    try:
        if args.pid is not None:
            sessions.append(attach(device, pick_target(list_processes(), args.pid), recorder, detached))
            live.add(args.pid)
            done.wait()
        else:
            print("waiting for upc.exe ... (Ctrl+C to stop)", flush=True)
            while True:
                for pid, name in list_processes():
                    if name.lower() == TARGET and pid not in live:
                        live.add(pid)
                        try:
                            sessions.append(attach(device, pid, recorder, detached))
                        except Exception as e:  # process died mid-attach, wrong image, etc. — keep waiting
                            if not isinstance(e, ValueError):
                                live.discard(pid)  # transient: retry; ValueError (not upc.exe / no access): don't
                            recorder.write({"ev": "attach-failed", "t": time.time(), "pid": pid, "detail": str(e)})
                            print(f"attach {pid} failed: {e}", flush=True)
                time.sleep(0.05)
    except KeyboardInterrupt:
        pass
    except ValueError as e:
        print(f"error: {e}", file=sys.stderr)
        sys.exit(2)


if __name__ == "__main__":
    main()
