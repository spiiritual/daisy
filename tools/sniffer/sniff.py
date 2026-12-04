"""Record named-pipe traffic of Ubisoft Connect's upc.exe as JSONL.

Attaches ONLY to processes named upc.exe (never the game; anti-cheat).

  python -I tools/sniffer/sniff.py --out captures/x.jsonl --wait    # attach to each upc.exe as it starts
  python -I tools/sniffer/sniff.py --out captures/x.jsonl --pid N   # attach to one running upc.exe
"""

import argparse
import json
import os
import sys
import threading
import time

import frida

HERE = os.path.dirname(os.path.abspath(__file__))
TARGET = "upc.exe"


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
    session = device.attach(pid)
    with open(os.path.join(HERE, "agent.js"), encoding="utf-8") as f:
        script = session.create_script(f.read())
    script.on("message", recorder.on_message)
    script.load()
    session.on("detached", lambda reason, crash: on_detached(pid, reason))
    recorder.write({"ev": "attached", "t": time.time(), "pid": pid})
    print(f"attached {pid}", flush=True)
    return session


def procs(device):
    return [(p.pid, p.name) for p in device.enumerate_processes()]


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
            sessions.append(attach(device, pick_target(procs(device), args.pid), recorder, detached))
            live.add(args.pid)
            done.wait()
        else:
            print("waiting for upc.exe ... (Ctrl+C to stop)", flush=True)
            while True:
                for pid, name in procs(device):
                    if name.lower() == TARGET and pid not in live:
                        live.add(pid)
                        try:
                            sessions.append(attach(device, pick_target([(pid, name)], pid), recorder, detached))
                        except (frida.ProcessNotFoundError, frida.TransportError) as e:
                            live.discard(pid)
                            print(f"attach {pid} failed: {e}", flush=True)
                time.sleep(0.05)
    except KeyboardInterrupt:
        pass
    except ValueError as e:
        print(f"error: {e}", file=sys.stderr)
        sys.exit(2)


if __name__ == "__main__":
    main()
