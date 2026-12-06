"""Tests for the Daisy Millennium plugin's Lua backend, run under LuaJIT (the engine Millennium's luavm uses).

    python -m pip install lupa
    python plugins/millennium/tests/test_backend.py            # unit tests (no daisy-daemon needed)
    DAISY_DAEMON=path\\to\\daisy-daemon.exe python ...           # also runs `games`/`accounts` and a detached `run`
                                                                 # of a product that isn't installed (exits at once)

Millennium's modules (millennium, utils, fs, json, logger) are mocked; `utils.exec` runs `cmd.exe /c <cmd>` and
reads stdout to EOF, which is how Millennium's own implementation behaves (so a non-detached spawn would hang here).
"""

import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

import lupa.luajit21 as lupa

BACKEND = Path(__file__).resolve().parent.parent / "backend"


def new_lua():
    lua = lupa.LuaRuntime(unpack_returned_tuples=True)
    lua.execute(f"package.path = [[{BACKEND.as_posix()}/?.lua;]] .. package.path")
    return lua


def lua_to_py(v):
    if lupa.lua_type(v) != "table":
        return v
    keys = list(v.keys())
    if keys and all(isinstance(k, int) for k in keys) and sorted(keys) == list(range(1, len(keys) + 1)):
        return [lua_to_py(v[k]) for k in range(1, len(keys) + 1)]
    return {k: lua_to_py(v[k]) for k in keys}


def py_to_lua(lua, v):
    if isinstance(v, dict):
        return lua.table_from({k: py_to_lua(lua, x) for k, x in v.items()})
    if isinstance(v, list):
        return lua.table_from([py_to_lua(lua, x) for x in v])
    return v


GAMES_OUT = (
    "\x1b[2m2026-12-06T03:44:53.741271Z\x1b[0m \x1b[32m INFO\x1b[0m daisy-daemon command version=\"0.1.0\" command=games\n"
    "  3352  UNO              C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\games\\UNO\r\n"
    "        exe: C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\games\\UNO\\Executables\\Exe\\UNO.exe\r\n"
    "  1843  Tom Clancy's Rainbow Six Siege D:\\Games\\Siege\n"
    "        exe: <no executable found; use run --exe>\n"
)
ACCOUNTS_OUT = (
    "* Some Player              someuser                 1946d051-30a5-4323-821f-72c3e3b3e528\n"
    "  Other                    other_name               00000000-1111-2222-3333-444444444444\n"
)


class CliHelpers(unittest.TestCase):
    def setUp(self):
        self.lua = new_lua()
        self.cli = self.lua.eval('require("daisy_cli")')

    def test_parse_games(self):
        games = lua_to_py(self.cli.parse_games(GAMES_OUT))
        self.assertEqual(
            games,
            [
                {
                    "product_id": 3352,
                    "name": "UNO",
                    "install_dir": r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\UNO",
                    "exe": r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\UNO\Executables\Exe\UNO.exe",
                },
                {"product_id": 1843, "name": "Tom Clancy's Rainbow Six Siege", "install_dir": r"D:\Games\Siege"},
            ],
        )
        self.assertEqual(lua_to_py(self.cli.parse_games("No installed Ubisoft games found.\n")), {})

    def test_parse_accounts(self):
        accounts = lua_to_py(self.cli.parse_accounts(ACCOUNTS_OUT))
        self.assertEqual(accounts[0], {"display_name": "Some Player", "profile_id": "1946d051-30a5-4323-821f-72c3e3b3e528", "default": True})
        self.assertEqual(accounts[1]["display_name"], "Other")
        self.assertFalse(accounts[1]["default"])

    def test_spawn_command_quoting(self):
        exe = r"C:\Program Files (x86)\it's\daisy-daemon.exe"
        cmd = self.cli.detached_spawn_command(exe, self.lua.table_from(["run", "3352"]), r"C:\Program Files (x86)\it's")
        self.assertTrue(cmd.startswith("powershell.exe "))
        self.assertIn(r"-FilePath 'C:\Program Files (x86)\it''s\daisy-daemon.exe'", cmd)
        self.assertIn("-ArgumentList 'run','3352'", cmd)
        self.assertEqual(cmd.count('"'), 2, "only the -Command quotes")

    def test_pid_and_tasklist(self):
        self.assertEqual(self.cli.parse_pid("\r\n29916\r\n"), 29916)
        self.assertIsNone(self.cli.parse_pid("Start-Process : error"))
        out = '"daisy-daemon.exe","4242","Console","1","12,345 K"\r\n'
        self.assertTrue(self.cli.tasklist_has(out, 4242, "DAISY-DAEMON.EXE"))
        self.assertFalse(self.cli.tasklist_has(out, 4242, "notepad.exe"), "recycled PID")
        self.assertFalse(self.cli.tasklist_has("INFO: No tasks are running which match the specified criteria.", 4242))

    def test_merge_library(self):
        installed = self.cli.parse_games(GAMES_OUT)
        catalog = py_to_lua(self.lua, {"products": {
            "3352": {"name": "UNO", "steam_app_id": 470220},
            "720": {"name": "AC Unity", "owned": True, "placeholder": True, "steam_art_appid": 289650},  # legacy key
            "999": {"name": "Not owned"},
        }})
        lib = lua_to_py(self.cli.merge_library(installed, catalog))
        self.assertEqual([(g["product_id"], g["installed"]) for g in lib], [(1843, True), (3352, True), (720, False)])
        self.assertEqual(lib[1]["steam_app_id"], 470220)
        self.assertEqual(lib[2]["steam_app_id"], 289650, "steam_art_appid is still read")
        self.assertTrue(lib[2]["placeholder"])


class MillenniumMocks:
    """Just enough of Millennium's Lua modules for main.lua."""

    def __init__(self, lua, backend_dir, exec_fn):
        self.lua, self.backend_dir, self.exec_fn = lua, backend_dir, exec_fn
        self.logs = []

    def install(self):
        lua, g = self.lua, self.lua.globals()
        mocks = {
            "millennium": {"version": lambda: "test", "ready": lambda: True},
            "utils": {
                "exec": lambda cmd: self.exec_fn(cmd),
                "read_file": lambda p: Path(p).read_text(encoding="utf-8") if Path(p).exists() else None,
                "write_file": lambda p, s: Path(p).write_text(s, encoding="utf-8") and None,
                "getenv": lambda k: os.environ.get(k),
                "get_backend_path": lambda: str(self.backend_dir),
            },
            "fs": {
                "exists": lambda p: os.path.exists(p),
                "join": lambda *parts: os.path.join(*parts),
                "absolute": lambda p: os.path.abspath(p),
                "current_path": lambda: os.getcwd(),
                "create_directories": lambda p: os.makedirs(p, exist_ok=True),
            },
            "json": {
                "encode": lambda v: json.dumps(lua_to_py(v)),
                "decode": lambda s: py_to_lua(lua, json.loads(s)),
            },
            "logger": {
                "info": lambda _self, m: self.logs.append(("info", m)),
                "warn": lambda _self, m: self.logs.append(("warn", m)),
                "error": lambda _self, m: self.logs.append(("error", m)),
            },
        }
        preload = lua.eval("package.preload")
        for name, fns in mocks.items():
            tbl = lua.table_from(fns)
            preload[name] = lua.eval("function(t) return function() return t end end")(tbl)


def real_exec(cmd):
    """Millennium's utils.exec: `cmd.exe /c <cmd>`, stdout piped and read to EOF."""
    p = subprocess.run(f'{os.environ.get("COMSPEC", "cmd.exe")} /c {cmd}', capture_output=True, text=True, timeout=60)
    return p.stdout


class MainLua(unittest.TestCase):
    def load(self, exec_fn, daisy_cfg=None):
        self.tmp = tempfile.TemporaryDirectory()
        bdir = Path(self.tmp.name)
        (bdir / "catalog.json").write_text((BACKEND / "catalog.json").read_text(encoding="utf-8"), encoding="utf-8")
        if daisy_cfg is not None:
            (bdir / "daisy.json").write_text(json.dumps(daisy_cfg), encoding="utf-8")
        lua = new_lua()
        mocks = MillenniumMocks(lua, bdir, exec_fn)
        mocks.install()
        plugin = lua.execute((BACKEND / "main.lua").read_text(encoding="utf-8"))
        plugin.on_load()
        return lua, lua.globals(), mocks, bdir

    def tearDown(self):
        if hasattr(self, "tmp"):
            self.tmp.cleanup()

    def test_library_with_canned_daemon(self):
        fake = Path(tempfile.gettempdir()) / "fake-daisy-daemon.exe"
        fake.write_bytes(b"")
        calls = []

        def exec_fn(cmd):
            calls.append(cmd)
            if cmd.endswith(' games"'):
                return GAMES_OUT
            if cmd.endswith(' accounts"'):
                return ACCOUNTS_OUT
            return ""

        _, g, _, _ = self.load(exec_fn, {"daemon_path": str(fake)})
        lib = json.loads(g.GetLibrary())
        self.assertTrue(lib["ok"])
        self.assertEqual([x["product_id"] for x in lib["games"]], [1843, 3352, 720])
        self.assertEqual(lib["accounts"][0]["display_name"], "Some Player")
        self.assertTrue(any(c.startswith('""') and c.endswith(' games"') for c in calls), calls)

    def test_launch_without_daemon(self):
        lua, g, _, _ = self.load(lambda cmd: "", {"daemon_path": r"C:\nope\daisy-daemon.exe"})
        self.assertFalse(json.loads(g.Launch(None))["ok"], "missing product id")
        r = json.loads(g.Launch(lua.table_from({"product_id": 3352})))
        if not os.environ.get("DAISY_DAEMON") and not os.path.exists(os.path.expandvars(r"%LOCALAPPDATA%\daisy\daisy-daemon.exe")):
            self.assertFalse(r["ok"])
            self.assertIn("not found", r["error"])

    def test_install_stub(self):
        lua, g, _, _ = self.load(lambda cmd: "")
        r = json.loads(g.Install(lua.table_from({"product_id": 720})))
        self.assertFalse(r["ok"])
        self.assertTrue(r["not_implemented"])

    @unittest.skipUnless(os.environ.get("DAISY_DAEMON"), "set DAISY_DAEMON to run against a real daisy-daemon")
    def test_real_daemon_detached_spawn(self):
        lua, g, mocks, _ = self.load(real_exec, {"daemon_path": os.environ["DAISY_DAEMON"]})
        lib = json.loads(g.GetLibrary())
        print("\n  GetLibrary:", json.dumps({**lib, "accounts": f"<{len(lib['accounts'])} account(s)>"}))
        self.assertTrue(lib["ok"])
        # A product that isn't installed: `run` fails fast, so nothing starts, but the spawn path is exercised.
        t0 = time.monotonic()
        r = json.loads(g.Launch(lua.table_from({"product_id": 999999})))
        elapsed = time.monotonic() - t0
        print(f"  Launch(999999): {r} in {elapsed * 1000:.0f} ms")
        self.assertTrue(r["ok"], r)
        self.assertLess(elapsed, 10, "Launch must not wait for the spawned process")
        time.sleep(3)
        st = json.loads(g.GetStatus())
        self.assertFalse(next(p for p in st["products"] if p["product_id"] == 999999)["running"], st)


if __name__ == "__main__":
    unittest.main(verbosity=2)
