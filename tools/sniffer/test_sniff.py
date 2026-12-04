import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
ROOT = os.path.dirname(os.path.dirname(HERE))
FIXTURE = os.path.join(ROOT, "target", "debug", "pipe-fixture.exe")

import sniff  # noqa: E402


class PickTarget(unittest.TestCase):
    def test_refuses_non_upc(self):
        with self.assertRaises(ValueError):
            sniff.pick_target([(10, "RainbowSix.exe")], 10)
        self.assertEqual(sniff.pick_target([(7, "UPC.EXE")], None), 7)

    def test_refuses_when_no_upc_running(self):
        with self.assertRaises(ValueError):
            sniff.pick_target([(10, "RainbowSix.exe"), (11, "steam.exe")], None)


@unittest.skipUnless(os.path.exists(FIXTURE), "build pipe-fixture first: cargo build -p pipe-fixture")
class CapturesFixture(unittest.TestCase):
    def test_captures_fixture_traffic(self):
        with tempfile.TemporaryDirectory() as tmp:
            upc = os.path.join(tmp, "upc.exe")
            shutil.copy(FIXTURE, upc)
            cap = os.path.join(tmp, "cap.jsonl")
            server = subprocess.Popen([upc, "server", "upclite_sniff", "2"], stdout=subprocess.PIPE, text=True)
            try:
                self.assertEqual(server.stdout.readline().strip(), "ready")
                sniffer = subprocess.Popen(
                    [sys.executable, "-I", os.path.join(HERE, "sniff.py"), "--pid", str(server.pid), "--out", cap],
                    stdout=subprocess.PIPE,
                    text=True,
                )
                self.assertTrue(sniffer.stdout.readline().startswith("attached"))
                client = subprocess.run(
                    [FIXTURE, "client", "upclite_sniff", "0a0b", "0c0d0e"], capture_output=True, text=True, timeout=20
                )
                self.assertEqual(client.stdout.split(), ["0b0a", "0e0d0c"])
                server.wait(timeout=20)
                sniffer.wait(timeout=20)
            finally:
                server.kill()
            with open(cap) as f:
                events = [json.loads(line) for line in f]
            io = [e for e in events if e["ev"] == "io"]
            self.assertEqual([e["data"] for e in io if e["dir"] == "in"], ["0a0b", "0c0d0e"])
            self.assertEqual([e["data"] for e in io if e["dir"] == "out"], ["0b0a", "0e0d0c"])
            self.assertTrue(all(e["pipe"].endswith("upclite_sniff") for e in io))

    def test_agent_refuses_inside_other_process(self):
        import frida
        with tempfile.TemporaryDirectory() as tmp:
            other = os.path.join(tmp, "notupc.exe")
            shutil.copy(FIXTURE, other)
            server = subprocess.Popen([other, "server", "upclite_guard", "1"], stdout=subprocess.PIPE, text=True)
            try:
                self.assertEqual(server.stdout.readline().strip(), "ready")
                session = frida.get_local_device().attach(server.pid)
                with open(os.path.join(HERE, "agent.js"), encoding="utf-8") as f:
                    script = session.create_script(f.read())
                errors = []
                script.on("message", lambda m, d: errors.append(m) if m["type"] == "error" else None)
                try:
                    script.load()
                except frida.core.RPCException:
                    pass
                session.detach()
                self.assertTrue(any("refusing" in (m.get("description") or "") for m in errors), errors)
            finally:
                server.kill()
                server.wait()


if __name__ == "__main__":
    unittest.main()
