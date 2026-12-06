"""Tests for the Daisy Millennium plugin's Lua backend, run under LuaJIT (the engine Millennium's luavm uses).

    python -m pip install lupa
    python plugins/millennium/tests/test_backend.py            # unit tests (no daisy-daemon needed)
    DAISY_DAEMON=path\\to\\daisy-daemon.exe python ...           # also runs `library --json`/`accounts --json` (signs the
                                                                 # stored accounts in) and a detached `run` of a product
                                                                 # that isn't installed (exits at once)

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


CDN = "https://ubistatic3-a.akamaihd.net/orbit/uplay_launcher_3_0/assets/"

# `daisy-daemon library --json`, as the real daemon printed it for the test account (ids shortened), non-ASCII escaped.
LIBRARY = {
    "games": [
        {"product_id": 635, "name": "Tom Clancy's Rainbow Six\u00ae Siege", "owned": True, "installed": False,
         "app_id": "e3d5ea9e-50bd-43b7-88bf-39794f4e3d40", "steam_app_id": 359550, "platform": "ubisoft",
         "accounts": ["p1"], "publisher": "Ubisoft Montreal", "thumb_image": CDN + "a1f13207.png"},
        {"product_id": 3352, "name": "UNO", "owned": True, "installed": True,
         "install_dir": "C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\games\\UNO",
         "exe": "C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\games\\UNO\\Executables\\Exe\\uno.exe",
         "app_id": "9c1dda73-c659-48be-8aa4-86e7f6392540", "steam_app_id": 470220, "platform": "ubisoft",
         "accounts": ["p1"], "publisher": "Ubisoft", "icon_image": CDN + "5829.ico", "thumb_image": CDN + "7cbe.jpg"},
        {"product_id": 4000, "name": "No Steam Twin", "owned": True, "installed": False, "platform": "ubisoft",
         "accounts": ["p1", "p2"], "publisher": "Ubisoft", "thumb_image": CDN + "thumb.jpg",
         "background_image": CDN + "bg.jpg", "logo_image": CDN + "logo.png", "icon_image": CDN + "icon.ico"},
    ],
    "errors": [{"profile_id": "p3", "display_name": "Expired", "error": "the saved sign-in was refused"}],
}
LIBRARY_OUT = json.dumps(LIBRARY, ensure_ascii=True) + "\r\n"
ACCOUNTS_OUT = json.dumps([
    {"profile_id": "1946d051-30a5-4323-821f-72c3e3b3e528", "user_id": "u1", "username": "someuser", "display_name": "Some Player", "default": True},
    {"profile_id": "00000000-1111-2222-3333-444444444444", "user_id": "u2", "username": "other", "display_name": "Other", "default": False},
]) + "\n"
GAMES_OUT = json.dumps([
    {"product_id": 3352, "name": "UNO", "install_dir": "C:\\g\\UNO", "exe": "C:\\g\\UNO\\UNO.exe"},
]) + "\n"


class CliHelpers(unittest.TestCase):
    def setUp(self):
        self.lua = new_lua()
        self.cli = self.lua.eval('require("daisy_cli")')

    def test_json_payload(self):
        self.assertEqual(self.cli.json_payload(LIBRARY_OUT), LIBRARY_OUT.strip())
        # A stray line before the document (a debug build's log, a warning) is skipped.
        noisy = "2026-12-06T03:44:53Z INFO daisy-daemon command=library\n" + ACCOUNTS_OUT
        self.assertEqual(json.loads(self.cli.json_payload(noisy))[0]["display_name"], "Some Player")
        self.assertIsNone(self.cli.json_payload("error: no accounts\n"))
        self.assertIsNone(self.cli.json_payload(""))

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

    def test_library_games(self):
        games = lua_to_py(self.cli.library_games(py_to_lua(self.lua, LIBRARY["games"]), py_to_lua(self.lua, {"products": {}})))
        self.assertEqual([(g["product_id"], g["installed"], g["owned"]) for g in games], [(635, False, True), (3352, True, True), (4000, False, True)])
        uno = games[1]
        self.assertEqual((uno["steam_app_id"], uno["developer"], uno["app_id"]), (470220, "Ubisoft", "9c1dda73-c659-48be-8aa4-86e7f6392540"))
        self.assertNotIn("art", uno, "Steam art is used when there is a Steam counterpart")
        self.assertTrue(uno["exe"].endswith("uno.exe"))
        # No Steam counterpart: Ubisoft's own images.
        self.assertEqual(games[2]["art"], {"capsule": CDN + "thumb.jpg", "hero": CDN + "bg.jpg", "logo": CDN + "logo.png", "icon": CDN + "icon.ico"})
        self.assertEqual(games[2]["accounts"], ["p1", "p2"])

    def test_catalog_overrides(self):
        catalog = py_to_lua(self.lua, {"products": {
            "635": {"hidden": True},
            "3352": {"name": "UNO™", "art": {"hero": "https://example.com/hero.jpg"}},
            "4000": {"steam_art_appid": 289650, "developer": "Ubisoft Quebec"},  # the old key name
            "9999": {"name": "Not in the library", "owned": True},
        }})
        games = lua_to_py(self.cli.library_games(py_to_lua(self.lua, LIBRARY["games"]), catalog))
        self.assertEqual([g["product_id"] for g in games], [3352, 4000], "hidden dropped; the catalog adds no games")
        self.assertEqual((games[0]["name"], games[0]["art"]), ("UNO™", {"hero": "https://example.com/hero.jpg"}))
        self.assertEqual((games[1]["steam_app_id"], games[1]["developer"]), (289650, "Ubisoft Quebec"))
        self.assertNotIn("art", games[1], "a Steam counterpart from the catalog switches to Steam art")

    def test_installed_as_library(self):
        games = lua_to_py(self.cli.installed_as_library(py_to_lua(self.lua, json.loads(GAMES_OUT))))
        self.assertEqual(games[0]["product_id"], 3352)
        self.assertTrue(games[0]["installed"])
        self.assertFalse(games[0]["owned"])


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

        outputs = {"library --json": LIBRARY_OUT, "accounts --json": ACCOUNTS_OUT, "games --json": GAMES_OUT}

        def exec_fn(cmd):
            calls.append(cmd)
            return next((out for args, out in outputs.items() if cmd.endswith(f' {args}"')), "")

        _, g, mocks, bdir = self.load(exec_fn, {"daemon_path": str(fake)})
        lib = json.loads(g.GetLibrary())
        self.assertTrue(lib["ok"])
        self.assertEqual(lib["source"], "daemon")
        self.assertEqual([x["product_id"] for x in lib["games"]], [635, 3352, 4000])
        self.assertEqual(lib["games"][0]["name"], "Tom Clancy's Rainbow Six® Siege", "\\u escapes decoded")
        self.assertEqual((lib["games"][1]["running"], lib["games"][1]["last_played"]), (False, 0))
        self.assertEqual(lib["accounts"][0], {"display_name": "Some Player", "profile_id": "1946d051-30a5-4323-821f-72c3e3b3e528", "default": True})
        self.assertNotIn("username", lib["accounts"][0], "only what the frontend needs")
        self.assertEqual(lib["errors"][0]["display_name"], "Expired")
        self.assertTrue(any("Expired" in m for _, m in mocks.logs), mocks.logs)
        self.assertTrue(any(c.startswith('""') and c.endswith(' library --json"') for c in calls), calls)
        self.assertTrue((bdir / "data" / "library.json").exists(), "last good library cached")

        # The daemon stops answering `library`: the cached library is used.
        outputs["library --json"] = "error: cannot locate %LOCALAPPDATA%\n"
        lib = json.loads(g.GetLibrary())
        self.assertEqual((lib["source"], [x["product_id"] for x in lib["games"]]), ("cached", [635, 3352, 4000]))

        # No cache either (an older daisy-daemon without `library`): installed games only.
        (bdir / "data" / "library.json").unlink()
        lib = json.loads(g.GetLibrary())
        self.assertEqual(lib["source"], "installed only")
        self.assertEqual([(x["product_id"], x["installed"], x["owned"]) for x in lib["games"]], [(3352, True, False)])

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
        shown = {**lib, "accounts": f"<{len(lib['accounts'])} account(s)>",
                 "games": [{k: v for k, v in x.items() if k in ("product_id", "name", "installed", "owned", "steam_app_id", "platform")} for x in lib["games"]]}
        print("\n  GetLibrary:", json.dumps(shown))
        self.assertTrue(lib["ok"])
        self.assertEqual(lib["source"], "daemon")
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
