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

    def test_encoded_powershell(self):
        import base64
        script = "Write-Output 'Jérôme 🎮 it''s'"
        cmd = self.cli.encoded_powershell(script)
        b64 = cmd.split(" -EncodedCommand ")[1]
        self.assertEqual(base64.b64decode(b64).decode("utf-16-le"), script)
        for s in ["", "a", "ab", "abc", "abcd"]:
            self.assertEqual(self.cli.base64(s), base64.b64encode(s.encode()).decode())
        out = subprocess.run(f"cmd.exe /c {cmd}", capture_output=True, timeout=60).stdout
        self.assertIn(b"it's", out, "PowerShell runs it")

    def test_avatar_fetch_command_with_real_powershell(self):
        import base64, http.server, threading
        png = b"\x89PNG\r\n\x1a\n" + b"\0" * 40
        jpg = b"\xff\xd8\xff\xe0" + b"\0" * 40
        pages = {"aaa-png": (200, "image/png", png), "bbb-jpg": (200, "image/jpeg", jpg), "ccc-html": (200, "text/html", b"<html>nope</html>"),
                 "ddd-404": (404, "text/plain", b"not found"), "eee-big": (200, "image/png", png + b"\0" * 1048576)}

        class H(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                status, ctype, body = pages.get(self.path.split("/")[1], (500, "text/plain", b"?"))
                self.send_response(status); self.send_header("Content-Type", ctype); self.send_header("Content-Length", str(len(body)))
                self.end_headers(); self.wfile.write(body)

            def log_message(self, *a):
                pass

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        self.addCleanup(srv.shutdown)
        self.cli.AVATAR_URL = f"http://127.0.0.1:{srv.server_address[1]}/%s/default_146_146.png"
        with tempfile.TemporaryDirectory() as d:
            def fetch(pid):
                out = os.path.join(d, "it's avatars", pid + ".txt")  # a quote in the path, and a folder to create
                cmd = self.cli.avatar_fetch_command(pid, out)
                self.assertNotIn('"', cmd)
                text = subprocess.run(f"cmd.exe /c {cmd}", capture_output=True, text=True, timeout=60).stdout
                return self.cli.avatar_result(text), (Path(out).read_text() if os.path.exists(out) else None), os.path.exists(out + ".part")

            r, saved, part = fetch("aaa-png")
            self.assertEqual((r, saved, part), ("ok", "data:image/png;base64," + base64.b64encode(png).decode(), False))
            self.assertTrue(self.cli.avatar_data_url_ok(saved))
            r, saved, _ = fetch("bbb-jpg")
            self.assertEqual((r, saved[:23]), ("ok", "data:image/jpeg;base64,"))
            for pid in ("ccc-html", "ddd-404", "eee-big"):
                self.assertEqual(fetch(pid), ("missing", None, False), pid)
            srv.shutdown(); srv.server_close()
            self.assertEqual(fetch("aaa-png"), ("offline", "data:image/png;base64," + base64.b64encode(png).decode(), False),
                             "offline: the earlier copy stays as it was")
            r, _, part = fetch("fff-offline")
            self.assertEqual((r, part), ("offline", False))
        self.assertRaises(Exception, self.cli.avatar_fetch_command, "x'; calc", "C:\\a.txt")
        for bad in ("data:text/html;base64,PGh0bWw+", "data:image/png;base64,AA\"onerror=x", "javascript:alert(1)", None):
            self.assertFalse(self.cli.avatar_data_url_ok(bad), bad)

    def test_job_spawn_command(self):
        import base64
        cmd = self.cli.job_spawn_command(r"C:\Program Files\it's\daisy-daemon.exe",
                                         self.lua.table_from(["install", "720", "--dir", r"D:\Games\Assassin's Creed Unity", "--json"]),
                                         r"C:\Steam\plugins\daisy\backend\data\job-720.jsonl", r"C:\Steam\plugins\daisy\backend\data\job-720.err")
        self.assertNotIn('"', cmd, "nothing for cmd.exe to misparse")
        script = base64.b64decode(cmd.split(" -EncodedCommand ")[1]).decode("utf-16-le")
        self.assertEqual(script,
            "$p = Start-Process -FilePath $env:ComSpec -ArgumentList '/d /s /v:off /c \"\"C:\\Program Files\\it''s\\daisy-daemon.exe\" "
            "\"install\" \"720\" \"--dir\" \"D:\\Games\\Assassin''s Creed Unity\" \"--json\" "
            "> \"C:\\Steam\\plugins\\daisy\\backend\\data\\job-720.jsonl\" 2> \"C:\\Steam\\plugins\\daisy\\backend\\data\\job-720.err\"\"' "
            "-WorkingDirectory 'C:\\Program Files\\it''s' -WindowStyle Hidden -PassThru; [string]$p.Id + ' ' + $p.StartTime.ToFileTimeUtc()")
        with self.assertRaises(Exception):
            self.cli.job_spawn_command("x.exe", self.lua.table_from(["--dir", r"C:\%PATH%"]), "o", "e")

    @staticmethod
    def run_ps(encoded_cmd):
        return subprocess.run(f"cmd.exe /c {encoded_cmd}", capture_output=True, timeout=60).stdout.decode("ascii", "replace")

    def test_ps_quote_curly_quotes_cannot_inject(self):
        # PowerShell closes a '...' string at ' and at U+2018..U+201B too.
        import base64
        payload = "Tom Clancy\u2019s; Write-Output INJECTED; \u2019x"  # naive quoting: a parse error (no command runs)
        exploit = "Tom Clancy\u2019; Write-Output INJECTED; \u2019x"   # naive quoting: runs Write-Output INJECTED
        probe = lambda literal: (
            f"$s = {literal}; Write-Output ('B64:' + [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($s)))")
        # The test is meaningful: escaping only ' lets the curly quote end the string and run the command.
        naive = "'" + exploit.replace("'", "''") + "'"
        out = self.run_ps(self.cli.encoded_powershell(probe(naive)))
        self.assertIn("INJECTED\r\n", out, "the naive quoting really is injectable")
        # ps_quote: each string comes back as one literal, nothing runs.
        for text in (payload, exploit, "a\u2018b\u2019c\u201ad\u201be'f ''g \u2019\u2019"):
            out = self.run_ps(self.cli.encoded_powershell(probe(self.cli.ps_quote(text))))
            self.assertNotIn("INJECTED\r\n", out)
            b64 = next(l[4:] for l in out.splitlines() if l.startswith("B64:"))
            self.assertEqual(base64.b64decode(b64).decode("utf-8"), text, "the literal comes back exactly")
        # Folders with curly quotes are refused before they get anywhere near a command line.
        self.assertIsNone(self.cli.install_dir("D:\\Games\\Tom Clancy\u2019s; Write-Output INJECTED; \u2019x")[0])
        for q in "\u2018\u2019\u201a\u201b":
            self.assertIsNone(self.cli.install_dir(f"D:\\Games\\a{q}b")[0], q)

    def test_pid_start_and_process_check(self):
        self.assertEqual(self.cli.parse_pid_start("\r\n4242 134085123456789012\r\n"), (4242, "134085123456789012"))
        self.assertEqual(self.cli.parse_pid_start("4242\r\n"), None, "no start time: not a job spawn's output")
        start = "134085123456789012"  # past 2^53: kept as a string, compared exactly
        self.assertTrue(self.cli.process_is("cmd 134085123456789012\r\n", "cmd", start))
        self.assertTrue(self.cli.process_is("CMD 134085123456789012", "cmd", start))
        self.assertFalse(self.cli.process_is("cmd 134085123456789013", "cmd", start), "PID reused by a later cmd")
        self.assertFalse(self.cli.process_is("notepad 134085123456789012", "cmd", start))
        self.assertFalse(self.cli.process_is("", "cmd", start), "no such process")
        self.assertFalse(self.cli.process_is("cmd 134085123456789012", "cmd", None), "no recorded start: never ours")
        # The real thing: this test process's own cmd.exe parent isn't needed; use a short-lived cmd.
        p = subprocess.Popen("cmd.exe /c ping -n 20 127.0.0.1 >nul", stdout=subprocess.DEVNULL)
        try:
            out = self.run_ps(self.cli.process_check_command(p.pid))
            name, real = out.split()
            self.assertEqual(name.lower(), "cmd")
            self.assertTrue(self.cli.process_is(out, "cmd", real))
        finally:
            subprocess.run(f"taskkill /PID {p.pid} /T /F", capture_output=True)
            p.wait(timeout=20)

    def test_profile_ids_and_login_spawn(self):
        ok = self.cli.profile_id_ok
        for good in ["1946d051-30a5-4323-821f-72c3e3b3e528", "p1", "ABC-123", "x" * 64]:
            self.assertTrue(ok(good), good)
        for bad in ["", "-json", "--account", "a b", "a;b", "a&b", "a|b", 'a"b', "a'b", "a%b", "a\\b", "a/b", "a.b", "a_b",
                    "a\nb", "p\u00e9", "\u0661\u0662", "x" * 65, None, 42]:
            self.assertFalse(ok(bad), repr(bad))
        self.assertEqual(self.cli.process_name("C:\\x y\\daisy-daemon.exe"), "daisy-daemon")
        self.assertEqual(self.cli.process_name("C:\\x\\UPC.EXE"), "UPC")
        self.assertEqual(self.cli.process_name("C:\\x\\daisy-daemon.cmd"), "cmd")
        script = self.run_ps_decode(self.cli.login_spawn_command("C:\\Program Files\\Daisy's\\daisy-daemon.exe"))
        self.assertIn("Start-Process -FilePath 'C:\\Program Files\\Daisy''s\\daisy-daemon.exe' -ArgumentList 'login'", script)
        self.assertNotIn("Hidden", script, "the sign-in window must be visible")
        self.assertIn("-PassThru; [string]$p.Id + ' ' + $p.StartTime.ToFileTimeUtc()", script)

    @staticmethod
    def run_ps_decode(cmd):
        import base64
        return base64.b64decode(cmd.split("-EncodedCommand ")[1]).decode("utf-16-le")

    def test_read_job_window(self):
        lua = self.lua
        lua.globals().json_decode = lambda s: py_to_lua(lua, json.loads(s))
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "job-720.jsonl")
            prog = lambda n: ev(type="Progress", product_id=720, downloaded=n, download_total=10**9, written=n, bytes_total=10**9,
                                files_done=0, files_total=3, bps=1000)
            lines = [STARTED, ev(type="Phase", product_id=720, phase="downloading")] + [prog(i) for i in range(20000)] + [prog(777777)]
            Path(path).write_bytes(("\n".join(lines) + "\n").encode("ascii"))
            size = os.path.getsize(path)
            text = self.cli.read_job_window(path, 4096, 65536)
            self.assertGreater(size, 2_000_000)
            self.assertLessEqual(len(text), 4096 + 65536, "a bounded read, not the whole file")
            s = lua_to_py(self.cli.job_summary(text, lua.globals().json_decode))
            self.assertEqual(s["started"]["manifest"], "abc123", "InstallStarted comes from the head")
            self.assertEqual(s["progress"]["downloaded"], 777777, "the newest Progress comes from the tail")
            # A small file is read whole.
            Path(path).write_bytes((STARTED + "\n" + prog(5) + "\n").encode("ascii"))
            self.assertEqual(self.cli.read_job_window(path, 4096, 65536), STARTED + "\n" + prog(5) + "\n")
            self.assertIsNone(self.cli.read_job_window(os.path.join(d, "missing.jsonl"), 4096, 65536))

    def test_job_summary(self):
        lua = self.lua
        # Millennium's json.decode stand-in; a torn line raises, which job_summary's pcall must absorb.
        lua.globals().json_decode = lambda s: py_to_lua(lua, json.loads(s))
        text = "\n".join([
            STARTED,
            ev(type="Phase", product_id=720, phase="planning"),
            ev(type="Phase", product_id=720, phase="downloading"),
            *[ev(type="Progress", product_id=720, downloaded=d, download_total=800, written=d * 5, bytes_total=4000,
                 files_done=0, files_total=3, bps=1000) for d in (100, 200, 300)],
            ev(type="FileFailed", product_id=720, path="a.forge", error="sha1 mismatch"),
            ev(type="Warning", product_id=720, message="w1"),
            ev(type="Warning", product_id=720, message="w2"),
            '{"type":"Progress","product_id":720,"downloaded":40',  # torn: still being written
        ])
        s = lua_to_py(self.cli.job_summary(text, lua.globals().json_decode))
        self.assertEqual(s["phase"], "downloading")
        self.assertEqual(s["progress"]["downloaded"], 300, "the torn line is skipped")
        self.assertEqual(s["percent"], 37.5)
        self.assertEqual((s["warning_count"], s["warnings"]), (2, ["w2", "w1"]))
        self.assertEqual((s["failed_files"], s["failures"]), (1, [{"path": "a.forge", "error": "sha1 mismatch"}]))
        self.assertEqual(s["started"]["manifest"], "abc123")
        self.assertNotIn("finished", s)
        done = lua_to_py(self.cli.job_summary(text + "\n" + ev(type="InstallFinished", product_id=720, ok=True, downloaded=800),
                                              lua.globals().json_decode))
        self.assertEqual((done["finished"]["ok"], done["percent"]), (True, 100))
        # Nothing to download (an update with only local changes): progress by bytes written.
        s = lua_to_py(self.cli.job_summary("\n".join([
            ev(type="InstallStarted", product_id=1, bytes_total=1000, download_total=0, files_total=1, update=True),
            ev(type="Progress", product_id=1, downloaded=0, download_total=0, written=250, bytes_total=1000, files_done=0, files_total=1, bps=0),
        ]), lua.globals().json_decode))
        self.assertEqual(s["percent"], 25)
        un = lua_to_py(self.cli.job_summary(ev(type="UninstallFinished", product_id=1, ok=False, removed_files=0, kept_files=0,
                                                 error={"kind": "Disk", "message": "locked"}), lua.globals().json_decode))
        self.assertEqual((un["finished"]["ok"], un["finished"]["error"]["kind"]), (False, "Disk"))
        self.assertEqual(lua_to_py(self.cli.job_summary("", lua.globals().json_decode))["percent"], 0)

    def test_safe_game_name_and_install_dir(self):
        n = self.cli.safe_game_name
        self.assertEqual(n("Tom Clancy's Rainbow Six® Siege"), "Tom Clancy's Rainbow Six Siege")
        self.assertEqual(n('Far Cry: "Primal" <Apex>|?*/\\ %x%'), "Far Cry Primal Apex x")
        self.assertEqual(n("  ...  ", "Ubisoft 720"), "Ubisoft 720")
        self.assertEqual(n("CON"), "CON_")
        self.assertEqual(len(n("x" * 200)), 64)
        d = self.cli.install_dir
        self.assertEqual(d(r" D:/Games/UNO\\ "), r"D:\Games\UNO")
        self.assertEqual(d(r"\\nas\share\games\UNO"), r"\\nas\share\games\UNO")
        self.assertEqual(d(r"D:\Games\Hey!Listen"), r"D:\Games\Hey!Listen", "! is fine: cmd runs with /v:off")
        for bad in ["", "UNO", r"C:\\", "C:", r"\\nas\share", r"C:\a\..\b", r"C:\a\%x%", r"C:\a|b", 'C:\\"a"', r"C:\a:b", "C:\\a\nb"]:
            r = d(bad)
            self.assertIsNone(r[0], bad)
            self.assertTrue(r[1], "says why")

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


class LoadsMainLua(unittest.TestCase):
    """Loads main.lua with mocked Millennium modules in a temporary backend folder."""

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


class MainLua(LoadsMainLua):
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

    def test_avatar_cache(self):
        import base64
        P, Q = "1946d051-30a5-4323-821f-72c3e3b3e528", "22222222-aaaa-4bbb-8ccc-000000000002"
        cdn = {P: "ok", Q: "http 404"}
        fetched = []

        def exec_fn(cmd):
            if "-EncodedCommand" not in cmd:
                return ""
            script = base64.b64decode(cmd.split("-EncodedCommand ")[1]).decode("utf-16-le")
            pid = next(p for p in (P, Q) if f"/{p}/" in script)
            fetched.append(pid)
            out = script.split("$o = '")[1].split("';")[0].replace("''", "'")
            if cdn[pid] == "ok":
                Path(out).parent.mkdir(parents=True, exist_ok=True)
                Path(out).write_text(f"data:image/png;base64,{base64.b64encode(f'png {len(fetched)}'.encode()).decode()}")
            return cdn[pid] + "\r\n"

        lua, g, _, bdir = self.load(exec_fn, {"daemon_path": r"C:\nope\daisy-daemon.exe"})
        clock = [1_800_000_000]
        lua.globals().os.time = lambda *a: clock[0]
        get = lambda p: json.loads(g.GetAvatar(lua.table_from({"profile_id": p})))
        url1 = get(P)["url"]
        self.assertTrue(url1.startswith("data:image/png;base64,"))
        self.assertTrue((bdir / "data" / "avatars" / f"{P}.txt").exists(), "kept on disk")
        clock[0] += 6 * 24 * 3600
        self.assertEqual((get(P)["url"], fetched), (url1, [P]), "within a week: from disk, no download")
        clock[0] += 2 * 24 * 3600
        url2 = get(P)["url"]
        self.assertEqual((url2 != url1, fetched), (True, [P, P]), "a week later: fetched again")

        self.assertEqual(get(Q), {"ok": True, "missing": True})
        self.assertEqual((get(Q), fetched.count(Q)), ({"ok": True, "missing": True}, 1), "no picture: remembered for a day")
        clock[0] += 25 * 3600
        get(Q)
        self.assertEqual(fetched.count(Q), 2)

        # Offline: the old copy (even past its week), and the CDN isn't asked again for 10 minutes.
        cdn[P] = "offline"
        clock[0] += 8 * 24 * 3600
        self.assertEqual(get(P), {"ok": True, "url": url2, "stale": True})
        self.assertEqual((get(P)["url"], fetched.count(P)), (url2, 3))
        clock[0] += 11 * 60
        get(P)
        self.assertEqual(fetched.count(P), 4)

        # A tampered file isn't served; a bad id never reaches a command.
        cdn[P] = "ok"
        clock[0] += 8 * 24 * 3600
        get(P)
        (bdir / "data" / "avatars" / f"{P}.txt").write_text('data:image/png;base64,AA" onerror="x')
        clock[0] += 60
        n = len(fetched)
        self.assertTrue(get(P)["url"].startswith("data:image/png;base64,"), "fetched again instead")
        self.assertEqual(len(fetched), n + 1)
        self.assertFalse(json.loads(g.GetAvatar(lua.table_from({"profile_id": "x; calc"})))["ok"])
        self.assertEqual(len(fetched), n + 1)

    def test_install_defaults_and_bad_folders(self):
        lua, g, _, bdir = self.load(lambda cmd: "", {"daemon_path": r"C:\nope\daisy-daemon.exe"})
        t = lambda **kw: lua.table_from(kw)
        d = json.loads(g.GetInstallDefaults(t(product_id=720, name="Assassin's Creed® Unity")))
        root = os.path.join(os.environ["LOCALAPPDATA"], "daisy", "games")
        self.assertEqual(d, {"ok": True, "dir": os.path.join(root, "Assassin's Creed Unity"), "root": root, "resumable": False})
        for bad in ["", "games\\UNO", "C:\\", "C:\\Games\\%TEMP%", 'C:\\Ga"mes', "C:\\Games\\..\\Windows", "C:\\a:b"]:
            r = json.loads(g.StartInstall(t(product_id=720, install_dir=bad)))
            self.assertFalse(r["ok"], bad)
        self.assertFalse((bdir / "data" / "state.json").exists() and "install_root" in (bdir / "data" / "state.json").read_text(),
                         "a refused folder isn't remembered")


# A stand-in for daisy-daemon: a .cmd that runs fake_daemon.py, started through the real cmd.exe (so the spawn,
# tasklist and taskkill are real, and killing the job's tree kills Python too). `library`/`accounts` answer from files
# next to it; `install`/`uninstall` print the lines of `<cmd>.jsonl` (a line `SLEEP n` waits n seconds) and copy
# `<cmd>.err` to stderr. Every call's arguments are appended to calls.txt.
FAKE_CMD = '@"{python}" "%~dp0fake_daemon.py" %*\r\n'
FAKE_PY = r"""import json, os, subprocess, sys, time
here = os.path.dirname(os.path.abspath(__file__))
args = sys.argv[1:]
with open(os.path.join(here, "calls.txt"), "a") as f:
    f.write(subprocess.list2cmdline(args) + "\n")
cmd = args[0] if args else ""
if cmd == "library":
    sys.stdout.write(open(os.path.join(here, "library.json")).read()); sys.exit(0)
accounts_file = os.path.join(here, "accounts.json")
def load_accounts():
    return json.load(open(accounts_file)) if os.path.exists(accounts_file) else []
def find(sel):
    return next((a for a in load_accounts() if sel in (a["profile_id"], a["display_name"])), None)
if cmd == "accounts":
    accts = load_accounts()
    if len(args) >= 3 and args[1] in ("default", "remove"):
        a = find(args[2])
        if a is None:
            sys.stderr.write("error: no stored account matches\n"); sys.exit(1)
        if args[1] == "default":
            for x in accts:
                x["default"] = x["profile_id"] == a["profile_id"]
        else:
            accts = [x for x in accts if x["profile_id"] != a["profile_id"]]
        json.dump(accts, open(accounts_file, "w"))
        print("ok"); sys.exit(0)
    print(json.dumps(accts)); sys.exit(0)
if cmd == "login":
    # login.json: {"sleep": seconds, "add": account or null}
    plan = json.load(open(os.path.join(here, "login.json")))
    time.sleep(plan.get("sleep", 0))
    if plan.get("add"):
        accts = load_accounts(); accts.append(plan["add"]); json.dump(accts, open(accounts_file, "w"))
    sys.exit(0)
if cmd == "install" and "--dir" in args:
    d = args[args.index("--dir") + 1]
    os.makedirs(os.path.join(d, "Bin"), exist_ok=True)
    open(os.path.join(d, "Bin", "game.exe"), "w").close()
script = os.path.join(here, cmd + ".jsonl")
if not os.path.exists(script):
    sys.exit(2)
for line in open(script).read().splitlines():
    if line.startswith("SLEEP "):
        time.sleep(float(line[6:]))
    elif line:
        print(line, flush=True)
err = os.path.join(here, cmd + ".err")
if os.path.exists(err):
    sys.stderr.write(open(err).read())
"""


def ev(**kw):
    return json.dumps(kw, separators=(",", ":"))


STARTED = ev(type="InstallStarted", product_id=720, manifest="abc123", bytes_total=4000, download_total=800, files_total=3, update=False)


class Jobs(LoadsMainLua):
    """StartInstall / StartUninstall / CancelJob / GetJobStatus with real background processes."""

    def setUp(self):
        self.fake_dir = Path(tempfile.mkdtemp(prefix="daisy-fake-"))
        self.fake = self.fake_dir / "daisy-daemon.cmd"
        self.fake.write_text(FAKE_CMD.format(python=sys.executable), encoding="ascii")
        (self.fake_dir / "fake_daemon.py").write_text(FAKE_PY, encoding="ascii")
        (self.fake_dir / "library.json").write_text(json.dumps({"games": [
            {"product_id": 720, "name": "Assassin's Creed Unity", "owned": True, "installed": False, "platform": "ubisoft",
             "accounts": ["p1"], "steam_app_id": 289650, "start_exe": "Bin\\game.exe"},
        ]}), encoding="ascii")
        self.calls = []

    def tearDown(self):
        super().tearDown()
        import shutil
        shutil.rmtree(self.fake_dir, ignore_errors=True)

    def script(self, cmd, *lines):
        (self.fake_dir / f"{cmd}.jsonl").write_text("\n".join(lines) + "\n", encoding="ascii")

    def exec_fn(self, cmd):
        self.calls.append(cmd)
        return real_exec(cmd)

    def start(self):
        lua, g, mocks, bdir = self.load(self.exec_fn, {"daemon_path": str(self.fake)})
        self.lua, self.g, self.bdir = lua, g, bdir
        self.dir = str(self.fake_dir / "games" / "Assassin's Creed Unity")
        return g

    def t(self, **kw):
        return self.lua.table_from(kw)

    def status(self):
        return json.loads(self.g.GetJobStatus(self.t(product_id=720)))["job"]

    def wait(self, pred, timeout=20):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            s = self.status()
            if s and pred(s):
                return s
            time.sleep(0.3)
        self.fail(f"timed out; last status {self.status()}")

    def state(self):
        return json.loads((self.bdir / "data" / "state.json").read_text())

    def test_install_poll_cancel_resume_finish(self):
        g = self.start()
        self.script("install", STARTED, ev(type="Phase", product_id=720, phase="downloading"),
                    ev(type="Progress", product_id=720, downloaded=400, download_total=800, written=1000, bytes_total=4000,
                       files_done=1, files_total=3, bps=123456),
                    ev(type="Warning", product_id=720, message="HKLM is read-only; not registered with the launcher"),
                    "SLEEP 120", ev(type="InstallFinished", product_id=720, ok=True, downloaded=800))
        t0 = time.monotonic()
        r = json.loads(g.StartInstall(self.t(product_id=720, install_dir=self.dir, start_exe="Bin\\game.exe")))
        elapsed = time.monotonic() - t0
        print(f"\n  StartInstall: {r} in {elapsed * 1000:.0f} ms")
        self.assertTrue(r["ok"], r)
        self.assertLess(elapsed, 10, "StartInstall must not wait for the download")
        self.assertTrue(any("-EncodedCommand" in c for c in self.calls), self.calls)

        s = self.wait(lambda s: s["percent"] == 50)
        self.assertEqual((s["state"], s["kind"], s["phase"], s["running"]), ("running", "install", "downloading", True))
        self.assertEqual((s["downloaded"], s["download_total"], s["files_done"], s["files_total"], s["bps"]), (400, 800, 1, 3, 123456))
        self.assertEqual((s["warning_count"], s["warnings"]), (1, ["HKLM is read-only; not registered with the launcher"]))
        self.assertEqual(s["install_dir"], self.dir)
        args = (self.fake_dir / "calls.txt").read_text()
        self.assertIn(f'install 720 --dir "{self.dir}" --json', args)
        # Starting again while it runs doesn't start a second download.
        again = json.loads(g.StartInstall(self.t(product_id=720, install_dir=self.dir)))
        self.assertTrue(again["already_running"])
        # GetLibrary carries the running job (a reloaded frontend picks the progress up again).
        lib = json.loads(g.GetLibrary())
        self.assertEqual(lib["games"][0]["job"]["percent"], 50)
        self.assertFalse(lib["games"][0]["installed"])

        # Cancel: the process tree is gone, the folder is remembered for a resume.
        c = json.loads(g.CancelJob(self.t(product_id=720)))
        self.assertTrue(c["cancelled"] and c["resumable"], c)
        self.assertEqual(self.status()["state"], "cancelled")
        self.assertFalse(self.status()["running"])
        d = json.loads(g.GetInstallDefaults(self.t(product_id=720, name="Assassin's Creed Unity")))
        self.assertEqual((d["dir"], d["resumable"], d["root"]), (self.dir, True, str(self.fake_dir / "games")))
        self.assertEqual(self.state()["install_root"], str(self.fake_dir / "games"), "the parent folder is remembered")
        self.assertFalse(json.loads(g.CancelJob(self.t(product_id=720)))["cancelled"], "nothing left to cancel")

        # INSTALL again: same folder (resume), runs to the end; the game becomes installed where we put it.
        self.script("install", STARTED, ev(type="Phase", product_id=720, phase="finalizing"),
                    ev(type="Progress", product_id=720, downloaded=800, download_total=800, written=4000, bytes_total=4000,
                       files_done=3, files_total=3, bps=0),
                    ev(type="InstallFinished", product_id=720, ok=True, manifest="abc123", install_dir=self.dir, downloaded=800))
        # A start_exe from the caller is ignored: the executable comes from the cached library ("Bin\\game.exe").
        self.assertTrue(json.loads(g.StartInstall(self.t(product_id=720, install_dir=d["dir"], start_exe="C:\\Windows\\evil.exe")))["ok"])
        s = self.wait(lambda s: s["state"] != "running")
        self.assertEqual((s["state"], s["percent"]), ("finished", 100), s)
        exe = os.path.join(self.dir, "Bin", "game.exe")
        self.assertEqual((s["install_dir"], s["exe"]), (self.dir, exe))
        lib = json.loads(g.GetLibrary())
        game = lib["games"][0]
        self.assertEqual((game["installed"], game["install_dir"], game["exe"]), (True, self.dir, exe))
        self.assertNotIn("job", game)
        self.assertNotIn("pending_dir", self.state()["products"]["720"])
        # PLAY: `run` gets the executable, since the registry doesn't know this folder.
        self.calls.clear()
        r = json.loads(g.Launch(self.t(product_id=720)))
        self.assertTrue(r["ok"], r)
        self.assertTrue(any("'run','720','--exe','" + exe.replace("'", "''") + "'" in c for c in self.calls), self.calls)

    def test_uninstall_locked_then_retry(self):
        g = self.start()
        # An install of ours to uninstall.
        self.script("install", STARTED, ev(type="InstallFinished", product_id=720, ok=True, install_dir=self.dir, downloaded=800))
        g.StartInstall(self.t(product_id=720, install_dir=self.dir, start_exe="Bin\\game.exe"))
        self.wait(lambda s: s["state"] == "finished")

        locked = "1 file(s) could not be deleted (first: Bin\\game.exe); close the game and run uninstall again"
        self.script("uninstall", ev(type="Phase", product_id=720, phase="uninstalling"),
                    ev(type="UninstallFinished", product_id=720, ok=False, removed_files=2, kept_files=0,
                       error={"kind": "Disk", "message": locked}))
        r = json.loads(g.StartUninstall(self.t(product_id=720)))
        self.assertTrue(r["ok"], r)
        s = self.wait(lambda s: s["kind"] == "uninstall" and s["state"] != "running")
        self.assertEqual((s["state"], s["error"]["kind"], s["error"]["message"]), ("failed", "Disk", locked))
        self.assertIn(f'uninstall 720 --dir "{self.dir}" --json', (self.fake_dir / "calls.txt").read_text())
        self.assertTrue(json.loads(g.GetLibrary())["games"][0]["installed"], "still installed: uninstall can be retried")

        self.script("uninstall", ev(type="Phase", product_id=720, phase="uninstalling"),
                    ev(type="UninstallFinished", product_id=720, ok=True, removed_files=3, kept_files=1))
        self.assertTrue(json.loads(g.StartUninstall(self.t(product_id=720)))["ok"])
        s = self.wait(lambda s: s["kind"] == "uninstall" and s["state"] != "running")
        self.assertEqual((s["state"], s["removed_files"], s["kept_files"]), ("finished", 3, 1))
        game = json.loads(g.GetLibrary())["games"][0]
        self.assertFalse(game["installed"])
        self.assertNotIn("install_dir", game)
        p = self.state()["products"]["720"]
        self.assertFalse(any(k in p for k in ("installed", "install_dir", "exe")), p)

    def test_uninstall_without_a_tracked_folder_lets_the_daemon_find_it(self):
        g = self.start()
        self.script("uninstall", ev(type="UninstallFinished", product_id=720, ok=True, removed_files=1, kept_files=0))
        self.assertTrue(json.loads(g.StartUninstall(self.t(product_id=720)))["ok"])
        self.wait(lambda s: s["state"] == "finished")
        self.assertIn("uninstall 720 --json", (self.fake_dir / "calls.txt").read_text())

    def test_reused_pid_is_dead_and_never_killed(self):
        # A stranger: a cmd.exe this plugin didn't start, sitting on the PID recorded for a job.
        stranger = subprocess.Popen("cmd.exe /c ping -n 60 127.0.0.1 >nul", stdout=subprocess.DEVNULL)
        try:
            real_start = subprocess.run(
                ["powershell.exe", "-NoProfile", "-Command", f"(Get-Process -Id {stranger.pid}).StartTime.ToFileTimeUtc()"],
                capture_output=True, text=True, timeout=60).stdout.strip()
            self.assertTrue(real_start.isdigit(), real_start)

            def with_job(start):
                g = self.start()
                (self.bdir / "data").mkdir(exist_ok=True)
                (self.bdir / "data" / "state.json").write_text(json.dumps({"products": {"720": {"pending_dir": self.dir, "job": {
                    "kind": "install", "pid": stranger.pid, "start": start, "started": int(time.time()), "dir": self.dir}}}}))
                return g

            # Same PID, also a cmd, but a different start time: not our job. Dead, and CancelJob kills nothing.
            g = with_job(str(int(real_start) + 1))
            c = json.loads(g.CancelJob(self.t(product_id=720)))
            self.assertFalse(c["cancelled"], c)
            self.assertEqual(self.status()["state"], "failed")
            time.sleep(1)
            self.assertIsNone(stranger.poll(), "the process that reused the PID is still running")
            self.assertFalse(any(c.startswith("taskkill") for c in self.calls), self.calls)
            self.tmp.cleanup()

            # Control: with the right start time it is the job, and CancelJob does stop it.
            g = with_job(real_start)
            self.assertEqual(self.status()["state"], "running")
            self.assertTrue(json.loads(g.CancelJob(self.t(product_id=720)))["cancelled"])
            stranger.wait(timeout=20)
        finally:
            subprocess.run(f"taskkill /PID {stranger.pid} /T /F", capture_output=True)

    def test_daemon_exits_without_finishing(self):
        g = self.start()
        self.script("install", STARTED)
        (self.fake_dir / "install.err").write_text("error: no stored account owns product 720\n", encoding="ascii")
        g.StartInstall(self.t(product_id=720, install_dir=self.dir))
        s = self.wait(lambda s: s["state"] != "running")
        self.assertEqual((s["state"], s["error"]["kind"]), ("failed", "Exited"))
        self.assertIn("no stored account owns product 720", s["error"]["message"])
        self.assertIn("pending_dir", self.state()["products"]["720"], "a failed install can be resumed")

    # ── updates and accounts ──

    P1, P2, P3 = "1946d051-30a5-4323-821f-72c3e3b3e528", "00000000-1111-2222-3333-444444444444", "abcdef12-0000-4000-8000-000000000003"

    def accounts(self, *accts):
        (self.fake_dir / "accounts.json").write_text(json.dumps([
            {"profile_id": p, "user_id": "u", "username": n.lower(), "display_name": n, "default": d} for p, n, d in accts]), encoding="ascii")

    def library(self, *games):
        (self.fake_dir / "library.json").write_text(json.dumps({"games": list(games)}), encoding="ascii")

    def daemon_calls(self):
        p = self.fake_dir / "calls.txt"
        return p.read_text().splitlines() if p.exists() else []

    def test_update_of_a_tracked_install(self):
        self.accounts((self.P1, "One", True), (self.P2, "Two", False))
        g = self.start()
        # An install of ours (the registry doesn't know its folder)...
        self.script("install", STARTED, ev(type="InstallFinished", product_id=720, ok=True, install_dir=self.dir, downloaded=800))
        g.StartInstall(self.t(product_id=720, install_dir=self.dir))
        self.wait(lambda s: s["kind"] == "install" and s["state"] == "finished")
        # ...that daisy-daemon, told about the folder, says is behind the latest build. Both accounts own the game.
        self.library({"product_id": 720, "name": "Assassin's Creed Unity", "owned": True, "installed": True, "platform": "ubisoft",
                      "install_dir": self.dir, "accounts": [self.P1, self.P2], "start_exe": "Bin\\game.exe",
                      "latest_manifest": "B" * 40, "installed_manifest": "A" * 40, "update_available": True})
        game = json.loads(g.GetLibrary())["games"][0]
        self.assertIn(f'library --install "720={self.dir}" --json', self.daemon_calls())
        self.assertEqual((game["installed"], game["update_available"], game["account"]), (True, True, self.P1), "the default account")
        self.assertTrue(json.loads(g.SetGameAccount(self.t(product_id=720, profile_id=self.P2)))["ok"])

        self.script("update", ev(type="InstallStarted", product_id=720, manifest="B" * 40, bytes_total=4000, download_total=800, files_total=3, update=True),
                    ev(type="Phase", product_id=720, phase="downloading"),
                    ev(type="Progress", product_id=720, downloaded=336, download_total=800, written=0, bytes_total=4000, files_done=0, files_total=3, bps=1),
                    "SLEEP 3", ev(type="Phase", product_id=720, phase="finalizing"),
                    ev(type="InstallFinished", product_id=720, ok=True, manifest="B" * 40, install_dir=self.dir, downloaded=800))
        r = json.loads(g.StartUpdate(self.t(product_id=720)))
        self.assertTrue(r["ok"], r)
        s = self.wait(lambda s: s["percent"] == 42)
        self.assertEqual((s["kind"], s["state"], s["phase"], s["update"]), ("update", "running", "downloading", True))
        self.assertIn(f'update 720 --dir "{self.dir}" --account {self.P2} --json', self.daemon_calls())
        # One job at a time.
        self.assertTrue(json.loads(g.StartUpdate(self.t(product_id=720)))["already_running"])
        self.assertIn("updating", json.loads(g.StartInstall(self.t(product_id=720, install_dir=self.dir)))["error"])
        self.assertIn("updating", json.loads(g.StartUninstall(self.t(product_id=720)))["error"])

        s = self.wait(lambda s: s["state"] != "running")
        self.assertEqual((s["state"], s["percent"], s["update_available"]), ("finished", 100, False), s)
        p = self.state()["products"]["720"]
        self.assertEqual((p["installed"], p["install_dir"]), (True, self.dir), "still installed where it was")
        cached = json.loads((self.bdir / "data" / "library.json").read_text())["games"][0]
        self.assertEqual((cached["update_available"], cached["installed_manifest"]), (False, "B" * 40))

    def test_update_lets_the_daemon_find_a_registry_install_and_refuses_uninstalled_games(self):
        self.accounts((self.P1, "One", True))
        self.library({"product_id": 3352, "name": "UNO", "owned": True, "installed": True, "install_dir": "C:\\g\\UNO",
                      "accounts": [self.P1], "update_available": True},
                     {"product_id": 720, "name": "Assassin's Creed Unity", "owned": True, "installed": False, "accounts": [self.P1]})
        g = self.start()
        lib = json.loads(g.GetLibrary())
        self.assertIn("library --json", self.daemon_calls(), "no tracked installs: no --install")
        self.assertEqual([x["account"] for x in lib["games"]], [self.P1, self.P1], "the only owner, without asking")
        self.assertIn("isn't installed", json.loads(g.StartUpdate(self.t(product_id=720)))["error"])
        self.assertFalse(json.loads(g.StartUpdate(self.t(product_id="3352; calc")))["ok"])
        self.script("update", ev(type="InstallFinished", product_id=3352, ok=True, up_to_date=True, install_dir="C:\\g\\UNO", downloaded=0))
        self.assertTrue(json.loads(g.StartUpdate(self.t(product_id=3352)))["ok"])
        s = None
        for _ in range(60):
            s = json.loads(g.GetJobStatus(self.t(product_id=3352)))["job"]
            if s and s["state"] != "running":
                break
            time.sleep(0.3)
        self.assertEqual((s["kind"], s["state"], s["up_to_date"]), ("update", "finished", True), s)
        self.assertIn(f"update 3352 --account {self.P1} --json", self.daemon_calls())

    def test_add_account_set_default_remove(self):
        self.accounts((self.P1, "One", True))
        (self.fake_dir / "login.json").write_text(json.dumps({"sleep": 2, "add": {
            "profile_id": self.P2, "user_id": "u2", "username": "two", "display_name": "Two", "default": False}}), encoding="ascii")
        g = self.start()
        a = json.loads(g.GetAccounts())
        self.assertEqual((a["accounts"], a["adding"]), ([{"profile_id": self.P1, "display_name": "One", "default": True}], False))
        self.assertEqual(json.loads(g.GetLoginStatus())["state"], "none")

        t0 = time.monotonic()
        r = json.loads(g.AddAccount())
        self.assertTrue(r["ok"], r)
        self.assertLess(time.monotonic() - t0, 10, "AddAccount must not wait for the sign-in")
        self.assertEqual(json.loads(g.GetLoginStatus())["state"], "running")
        self.assertTrue(json.loads(g.AddAccount())["already_running"], "one sign-in window at a time")
        self.assertTrue(json.loads(g.GetAccounts())["adding"])
        end = time.monotonic() + 30
        while (st := json.loads(g.GetLoginStatus()))["state"] == "running" and time.monotonic() < end:
            time.sleep(0.3)
        self.assertEqual((st["state"], [x["profile_id"] for x in st["added"]]), ("finished", [self.P2]), st)
        self.assertIn("login", self.daemon_calls())

        # Set Default / Remove: only well-formed ids of stored accounts ever reach the command line.
        before = len(self.daemon_calls())
        for bad in ["", "-json", "--account", f"{self.P2} --json", f"{self.P2}&calc", f'{self.P2}"', "..\\x", "a b", "p\u00e9", "x" * 65, 42, None]:
            for fn in (g.SetDefaultAccount, g.RemoveAccount):
                r = json.loads(fn(self.t(profile_id=bad)))
                self.assertFalse(r["ok"], (fn, bad))
                self.assertEqual(r["error"], "That isn't a Ubisoft profile id.", bad)
        r = json.loads(g.SetDefaultAccount(self.t(profile_id=self.P3)))
        self.assertEqual(r["error"], "No stored account has that profile id.")
        self.assertFalse(any(c.startswith("accounts default") or c.startswith("accounts remove") for c in self.daemon_calls()[before:]))

        r = json.loads(g.SetDefaultAccount(self.t(profile_id=self.P2)))
        self.assertTrue(r["ok"], r)
        self.assertEqual({x["profile_id"]: x["default"] for x in r["accounts"]}, {self.P1: False, self.P2: True})
        self.assertIn(f"accounts default {self.P2}", self.daemon_calls())

        # A game set to play as P1 goes back to the automatic choice once P1 is removed.
        self.library({"product_id": 4000, "name": "Both", "owned": True, "installed": True, "accounts": [self.P1, self.P2]})
        g.GetLibrary()
        self.assertTrue(json.loads(g.SetGameAccount(self.t(product_id=4000, profile_id=self.P1)))["ok"])
        r = json.loads(g.RemoveAccount(self.t(profile_id=self.P1)))
        self.assertTrue(r["ok"], r)
        self.assertEqual([x["profile_id"] for x in r["accounts"]], [self.P2])
        self.assertIn(f"accounts remove {self.P1}", self.daemon_calls())
        self.assertNotIn("account", self.state()["products"]["4000"])

    def test_login_window_closed_without_signing_in(self):
        self.accounts((self.P1, "One", True))
        (self.fake_dir / "login.json").write_text(json.dumps({"sleep": 0, "add": None}), encoding="ascii")
        g = self.start()
        self.assertTrue(json.loads(g.AddAccount())["ok"])
        end = time.monotonic() + 30
        while (st := json.loads(g.GetLoginStatus()))["state"] == "running" and time.monotonic() < end:
            time.sleep(0.3)
        self.assertEqual((st["state"], len(st["added"])), ("finished", 0), "an empty Lua table may encode as {}")
        self.assertEqual(json.loads(g.GetLoginStatus())["state"], "none", "reported once")

    def test_per_game_account_choice_and_account_flag(self):
        self.accounts((self.P1, "One", True), (self.P2, "Two", False), (self.P3, "Three", False))
        self.library({"product_id": 4000, "name": "Both", "owned": True, "installed": True, "install_dir": "C:\\g\\Both", "accounts": [self.P1, self.P2]},
                     {"product_id": 3352, "name": "UNO", "owned": True, "installed": True, "install_dir": "C:\\g\\UNO", "accounts": [self.P3]},
                     {"product_id": 9999, "name": "Nobody's", "owned": False, "installed": True, "install_dir": "C:\\g\\X", "accounts": []})
        g = self.start()
        lib = {x["product_id"]: x for x in json.loads(g.GetLibrary())["games"]}
        self.assertEqual((lib[4000]["account"], lib[3352]["account"], lib[9999].get("account")), (self.P1, self.P3, None))

        # Only an account that owns the game, and only a well-formed id.
        self.assertEqual(json.loads(g.SetGameAccount(self.t(product_id=4000, profile_id=self.P3)))["error"], "That account doesn't own this game.")
        self.assertEqual(json.loads(g.SetGameAccount(self.t(product_id=4000, profile_id="x; calc")))["error"], "That isn't a Ubisoft profile id.")
        r = json.loads(g.SetGameAccount(self.t(product_id=4000, profile_id=self.P2)))
        self.assertEqual((r["ok"], r["account"]), (True, self.P2))
        self.assertEqual(json.loads(g.GetLibrary())["games"][0]["account_choice"], self.P2)

        def launched_with(pid):
            self.calls.clear()
            self.assertTrue(json.loads(g.Launch(self.t(product_id=pid)))["ok"])
            self.assertFalse([c for c in self.calls if "accounts --json" in c], "Launch reads the cached account list")
            return next(c for c in self.calls if "Start-Process" in c)

        self.assertIn(f"'run','4000','--account','{self.P2}'", launched_with(4000), "the chosen account")
        self.assertIn(f"'run','3352','--account','{self.P3}'", launched_with(3352), "the only owner")
        self.assertNotIn("--account", launched_with(9999), "nobody stored owns it: daisy-daemon decides")
        # Removing an account refreshes the cache: the game it was chosen for goes back to the default.
        self.assertTrue(json.loads(g.RemoveAccount(self.t(profile_id=self.P2)))["ok"])
        self.assertIn(f"'run','4000','--account','{self.P1}'", launched_with(4000), "the cache saw the removal")
        self.assertTrue(json.loads(g.RemoveAccount(self.t(profile_id=self.P3)))["ok"])
        self.assertNotIn("--account", launched_with(3352), "its only owner is gone")
        self.accounts((self.P1, "One", True), (self.P2, "Two", False), (self.P3, "Three", False))
        g.GetAccounts()
        self.assertTrue(json.loads(g.SetGameAccount(self.t(product_id=4000, profile_id=self.P2)))["ok"])
        # Back to automatic: the default account (it owns the game).
        self.assertEqual(json.loads(g.SetGameAccount(self.t(product_id=4000, profile_id="")))["account"], self.P1)
        # INSTALL passes the account too.
        g.StartInstall(self.t(product_id=4000, install_dir=str(self.fake_dir / "games" / "Both")))
        time.sleep(1.5)
        self.assertTrue(any(c.startswith("install 4000 --dir") and f"--account {self.P1} --json" in c for c in self.daemon_calls()), self.daemon_calls())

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

        # Real NDJSON through the job pipeline, without downloading or deleting anything: a product nobody owns fails
        # its install at the ownership check, and an uninstall of something not installed fails at once.
        with tempfile.TemporaryDirectory() as games:
            target = os.path.join(games, "Nothing Here")
            r = json.loads(g.StartInstall(lua.table_from({"product_id": 999999, "install_dir": target})))
            self.assertTrue(r["ok"], r)
            for kind, start in (("install", None), ("uninstall", lambda: g.StartUninstall(lua.table_from({"product_id": 999999})))):
                if start:
                    self.assertTrue(json.loads(start())["ok"])
                end = time.monotonic() + 120
                while True:
                    s = json.loads(g.GetJobStatus(lua.table_from({"product_id": 999999})))["job"]
                    if s["state"] != "running" or time.monotonic() > end:
                        break
                    time.sleep(0.5)
                print(f"  {kind} 999999: state={s['state']} phase={s.get('phase')} error={s.get('error')}")
                self.assertEqual((s["kind"], s["state"]), (kind, "failed"), s)
                self.assertNotEqual(s["error"]["kind"], "Exited", "daisy-daemon reported its own InstallFinished/UninstallFinished")
            self.assertFalse(os.path.exists(os.path.join(target, "uplay_install.state")))


if __name__ == "__main__":
    unittest.main(verbosity=2)
