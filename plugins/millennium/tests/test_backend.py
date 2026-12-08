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
import re
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

import lupa.luajit21 as lupa

BACKEND = Path(__file__).resolve().parent.parent / "backend"

# Run from pwsh 7, the Windows PowerShell 5.1 children would inherit pwsh's module path and fail to load
# Get-FileHash & co. Steam never passes one, so neither do the tests: 5.1 then builds its own default.
if any(("\\powershell\\" in p or "microsoft.powershell_" in p) and "windowspowershell" not in p
       for p in os.environ.get("PSModulePath", "").lower().split(";")):
    os.environ.pop("PSModulePath")


def new_lua(ffi=True):
    """A LuaJIT state with backend/ on package.path; `ffi=False` makes `require("ffi")` fail (a VM without the FFI)."""
    lua = lupa.LuaRuntime(unpack_returned_tuples=True)
    lua.execute(f"package.path = [[{BACKEND.as_posix()}/?.lua;]] .. package.path")
    if not ffi:
        lua.execute("package.loaded.ffi = nil; package.preload.ffi = function() error('no FFI in this VM') end")
    return lua


def ps_decode(cmd):
    """The script in an `-EncodedCommand` command line (else the line itself)."""
    import base64
    if "-EncodedCommand " not in cmd:
        return cmd
    return base64.b64decode(cmd.split("-EncodedCommand ")[1]).decode("utf-16-le")


def argv_quote(s):
    """daisy_cli.argv_quote in Python: one argument as CommandLineToArgvW splits it back."""
    if s and not any(c in s for c in ' \t\n\v"'):
        return s
    out, bs = '"', 0
    for c in s:
        if c == "\\":
            bs += 1
        else:
            out += "\\" * (bs * 2 + 1 if c == '"' else bs) + c
            bs = 0
    return out + "\\" * (bs * 2) + '"'


def ps_q(s):
    """daisy_cli.ps_quote in Python."""
    for q in ("'", "‘", "’", "‚", "‛"):
        s = s.replace(q, q + q)
    return "'" + s + "'"


def ps_args(*args):
    """What spawn_command / run_wait_command put after Start-Process: ONE string of argv-quoted arguments."""
    return "-ArgumentList " + ps_q(" ".join(argv_quote(str(a)) for a in args))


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

    def test_spawn_command(self):
        exe = "C:\\Program Files (x86)\\it's \u2019\\daisy-daemon.exe"
        cmd = self.cli.spawn_command(exe, self.lua.table_from(["run", "3352", "--exe", "D:\\a'b", "--dir", "D:\\Games\\Tom Clancy's \u2018x\u2019\\"]))
        self.assertTrue(cmd.startswith("powershell.exe ") and '"' not in cmd, "nothing for cmd.exe to misparse")
        # ONE -ArgumentList string, quoted for CommandLineToArgvW (Windows PowerShell 5.1 joins a list unquoted).
        self.assertEqual(ps_decode(cmd),
            "$p = Start-Process -FilePath 'C:\\Program Files (x86)\\it''s \u2019\u2019\\daisy-daemon.exe' "
            "-ArgumentList 'run 3352 --exe D:\\a''b --dir \"D:\\Games\\Tom Clancy''s \u2018\u2018x\u2019\u2019\\\\\"' "
            "-WorkingDirectory 'C:\\Program Files (x86)\\it''s \u2019\u2019' "
            "-WindowStyle Hidden -PassThru; [string]$p.Id + ' ' + $p.StartTime.ToFileTimeUtc()")
        self.assertEqual(self.cli.argv_line(self.lua.table_from(["a", "", 'say "hi"', "C:\\x y\\", "\\\\srv\\s"])),
                         'a "" "say \\"hi\\"" "C:\\x y\\\\" \\\\srv\\s')
        login = ps_decode(self.cli.spawn_command("C:\\Daisy's\\daisy-daemon.exe", self.lua.table_from(["login"]), True))
        self.assertIn("-FilePath 'C:\\Daisy''s\\daisy-daemon.exe' -ArgumentList 'login'", login)
        self.assertNotIn("Hidden", login, "the sign-in window must be visible")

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
                if self.path.startswith("/ggg-302/"):  # redirects aren't followed, even to a good picture
                    status, ctype, body = 302, "text/html", b"moved"
                    self.send_response(status); self.send_header("Location", "/aaa-png/default_146_146.png")
                else:
                    self.send_response(status)
                self.send_header("Content-Type", ctype); self.send_header("Content-Length", str(len(body)))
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
            for pid in ("ccc-html", "ddd-404", "eee-big", "ggg-302"):
                self.assertEqual(fetch(pid), ("missing", None, False), pid)
            self.assertIn("Tls12", base64.b64decode(self.cli.avatar_fetch_command("aaa-png", "x").split("-EncodedCommand ")[1]).decode("utf-16-le"))
            srv.shutdown(); srv.server_close()
            self.assertEqual(fetch("aaa-png"), ("offline", "data:image/png;base64," + base64.b64encode(png).decode(), False),
                             "offline: the earlier copy stays as it was")
            r, _, part = fetch("fff-offline")
            self.assertEqual((r, part), ("offline", False))
        self.assertRaises(Exception, self.cli.avatar_fetch_command, "x'; calc", "C:\\a.txt")
        for bad in ("data:text/html;base64,PGh0bWw+", "data:image/png;base64,AA\"onerror=x", "javascript:alert(1)", None):
            self.assertFalse(self.cli.avatar_data_url_ok(bad), bad)

    def test_job_spawn_command(self):
        cmd = self.cli.job_spawn_command(r"C:\Program Files\it's\daisy-daemon.exe",
                                         self.lua.table_from(["install", "720", "--dir", r"D:\Games\Assassin's Creed Unity", "--json"]),
                                         r"C:\Steam\plugins\daisy\backend\data\job-720.jsonl", r"C:\Steam\plugins\daisy\backend\data\job-720.err")
        self.assertNotIn('"', cmd, "nothing for cmd.exe to misparse")
        self.assertEqual(ps_decode(cmd),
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

    def test_profile_ids_and_process_names(self):
        ok = self.cli.profile_id_ok
        for good in ["1946d051-30a5-4323-821f-72c3e3b3e528", "p1", "ABC-123", "x" * 64]:
            self.assertTrue(ok(good), good)
        for bad in ["", "-json", "--account", "a b", "a;b", "a&b", "a|b", 'a"b', "a'b", "a%b", "a\\b", "a/b", "a.b", "a_b",
                    "a\nb", "p\u00e9", "\u0661\u0662", "x" * 65, None, 42]:
            self.assertFalse(ok(bad), repr(bad))
        self.assertEqual(self.cli.process_name("C:\\x y\\daisy-daemon.exe"), "daisy-daemon")
        self.assertEqual(self.cli.process_name("C:\\x\\UPC.EXE"), "UPC")
        self.assertEqual(self.cli.process_name("C:\\x\\daisy-daemon.cmd"), "cmd")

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


class FrontendBackendContract(unittest.TestCase):
    """Millennium 3.6.3 calls main.lua's functions with the frontend object's values as positional arguments, in its
    keys' sorted order. Every `backend('X', { keys })` in index.js must therefore meet `function X(...)` binding exactly
    those keys, sorted, through call_args."""

    def exported(self):
        lua = (BACKEND / "main.lua").read_text(encoding="utf-8")
        out = {}
        for m in re.finditer(r"^function (\w+)\((.*?)\)\n(.*?)(?=^function |\Z)", lua, re.S | re.M):
            name, params, body = m.groups()
            c = re.search(r"call_args\(\{([^}]*)\}", body)
            out[name] = (params, [s.strip().strip('"') for s in c.group(1).split(",")] if c else None)
        return out

    def test_every_frontend_call_matches_the_backends_parameters(self):
        js = (BACKEND.parent / "frontend" / "index.js").read_text(encoding="utf-8")
        exported = self.exported()
        calls = re.findall(r"backend\('(\w+)'(?:,\s*\{([^}]*)\})?", js)
        calls += [(m, "profile_id: id") for m in re.findall(r"accountAction\('(\w+)'", js)]  # accountAction sends { profile_id }
        self.assertGreater(len(calls), 20)
        for method, obj in calls:
            keys = sorted(re.findall(r"(\w+)\s*:", obj or ""))
            self.assertIn(method, exported, f"the frontend calls {method}, which main.lua doesn't export")
            params, names = exported[method]
            if keys:
                self.assertEqual((params, names), ("...", keys), f"{method}: the frontend sends {keys}")
        for name, (params, names) in exported.items():
            if names is None:
                self.assertEqual(params, "", f"{name} takes arguments only through call_args")
            else:
                self.assertEqual(params, "...", name)
                self.assertEqual(names, sorted(names), f"{name}: call_args names must be in sorted order")

    def test_the_live_findings_this_is_built_on(self):
        # What Millennium 3.6.3 did in the live client (GetInstallDefaults, probed over CDP): keys sorted whatever the JS
        # order, a lone key's value passed bare, null kept in place, undefined dropped. call_args reads exactly that.
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        lua = new_lua()
        MillenniumMocks(lua, Path(d.name), lambda cmd: "").install()
        g = lua.globals()
        lua.execute((BACKEND / "main.lua").read_text(encoding="utf-8"))
        name_first = json.loads(g.GetInstallDefaults("Zed Probe", 1843))
        self.assertTrue(name_first["dir"].endswith("Zed Probe"), name_first)
        self.assertTrue(json.loads(g.GetInstallDefaults(None, 1843))["dir"].endswith("Ubisoft 1843"))
        self.assertFalse(json.loads(g.GetInstallDefaults(1843, "Zed Probe"))["ok"], "the old, unsorted reading")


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

    def load(self, exec_fn, daisy_cfg=None, plugin_version=None, ffi=True, prepare=None, steam_layout=False):
        """main.lua in a temporary backend folder; with `plugin_version`, inside a plugin folder (<tmp>/daisy/backend,
        <tmp>/daisy/plugin.json at that version; with `steam_layout`, <tmp>/Steam/millennium/plugins/daisy, Steam's
        folder being self.steam_dir). `prepare(lua)` runs before main.lua; the plugin table (on_load, on_unload) is
        self.plugin."""
        self.tmp = tempfile.TemporaryDirectory()
        bdir = Path(self.tmp.name)
        if plugin_version is not None:
            self.steam_dir = bdir / "Steam"
            self.plugin_dir = (self.steam_dir / "millennium" / "plugins" if steam_layout else bdir) / "daisy"
            bdir = self.plugin_dir / "backend"
            bdir.mkdir(parents=True)
            (self.plugin_dir / "plugin.json").write_text(json.dumps({"name": "daisy", "version": plugin_version}), encoding="utf-8")
        (bdir / "catalog.json").write_text((BACKEND / "catalog.json").read_text(encoding="utf-8"), encoding="utf-8")
        if daisy_cfg is not None:
            (bdir / "daisy.json").write_text(json.dumps(daisy_cfg), encoding="utf-8")
        lua = new_lua(ffi)
        mocks = MillenniumMocks(lua, bdir, exec_fn)
        mocks.install()
        if prepare:
            prepare(lua)
        plugin = lua.execute((BACKEND / "main.lua").read_text(encoding="utf-8"))
        self.plugin = plugin
        plugin.on_load()
        return lua, lua.globals(), mocks, bdir

    def tearDown(self):
        if hasattr(self, "tmp"):
            self.tmp.cleanup()

    @staticmethod
    def millennium(fn, **kwargs):
        """Call exported `fn` the way Millennium 3.6.3 does for `callServerMethod(plugin, fn, kwargs)` (checked in the
        live client): the object's values as positional arguments in its keys' sorted order, `null` (None) keeping its
        place. Returns the decoded JSON answer."""
        return json.loads(fn(*[kwargs[k] for k in sorted(kwargs)]))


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
# process check and taskkill are real, and killing the job's tree kills Python too). `library`/`accounts` answer from files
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
    if len(args) >= 3 and args[1] == "prefer":
        # prefs.json: {"<steam id, or ''>": {"<product id>": "<profile id>"}}; prefer.fail makes a change fail,
        # prefer.unknown makes it an older daisy-daemon without `accounts prefer`.
        if os.path.exists(os.path.join(here, "prefer.unknown")):
            sys.stderr.write("error: unrecognized subcommand 'prefer'\n"); sys.exit(2)
        rest, sid = args[2:], ""
        if "--steam-id" in rest:
            i = rest.index("--steam-id"); sid = rest[i + 1]; del rest[i:i + 2]
        pf = os.path.join(here, "prefs.json")
        prefs = json.load(open(pf)) if os.path.exists(pf) else {}
        mine = prefs.setdefault(sid, {})
        if rest == ["--list", "--json"]:
            print(json.dumps({"ok": True, "preferences": [{"product_id": int(k), "profile_id": v} for k, v in mine.items()]})); sys.exit(0)
        if os.path.exists(os.path.join(here, "prefer.fail")):
            sys.stderr.write("error: could not save the preference\n"); sys.exit(1)
        if len(rest) != 2 or not rest[0].isdigit():
            sys.stderr.write("error: bad arguments\n"); sys.exit(2)
        if rest[1] == "--clear":
            mine.pop(rest[0], None)
        elif find(rest[1]) is None:
            sys.stderr.write("error: no stored account matches\n"); sys.exit(1)
        else:
            mine[rest[0]] = rest[1]
        json.dump(prefs, open(pf, "w")); print("ok"); sys.exit(0)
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
        self.calls.append(ps_decode(cmd))
        return real_exec(cmd)

    def start(self):
        lua, g, mocks, bdir = self.load(self.exec_fn, {"daemon_path": str(self.fake)})
        self.lua, self.g, self.bdir, self.mocks = lua, g, bdir, mocks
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
        self.assertTrue(any("Start-Process" in c for c in self.calls), self.calls)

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
        # PLAY: `run` gets the executable and the install folder, since the registry doesn't know this folder.
        self.calls.clear()
        r = json.loads(g.Launch(self.t(product_id=720)))
        self.assertTrue(r["ok"], r)
        self.assertTrue(any(ps_args("run", 720, "--exe", exe, "--dir", self.dir) in c for c in self.calls), self.calls)
        p = self.state()["products"]["720"]
        self.assertEqual((p["pid"], p["start"].isdigit()), (r["pid"], True), "PID + start time, like every spawn")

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

        self.assertIn(ps_args("run", 4000, "--account", self.P2), launched_with(4000), "the chosen account")
        uno = launched_with(3352)
        self.assertIn(ps_args("run", 3352, "--account", self.P3), uno, "the only owner")
        self.assertNotIn("--dir", uno, "not our install: daisy-daemon finds it (no --exe, no --dir)")
        self.assertNotIn("--account", launched_with(9999), "nobody stored owns it: daisy-daemon decides")
        # Removing an account refreshes the cache: the game it was chosen for goes back to the default.
        self.assertTrue(json.loads(g.RemoveAccount(self.t(profile_id=self.P2)))["ok"])
        self.assertIn(ps_args("run", 4000, "--account", self.P1), launched_with(4000), "the cache saw the removal")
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

    def prefs(self):
        p = self.fake_dir / "prefs.json"
        return json.loads(p.read_text()) if p.exists() else {}

    def test_steam_owned_game_account_goes_to_accounts_prefer(self):
        sid = "76561198000000001"
        self.accounts((self.P1, "One", True), (self.P2, "Two", False), (self.P3, "Three", False))
        self.library({"product_id": 1843, "name": "Siege", "owned": True, "installed": False, "steam_app_id": 359550, "accounts": [self.P1, self.P2]},
                     {"product_id": 3352, "name": "UNO", "owned": True, "installed": True, "steam_app_id": 470220, "accounts": [self.P3]},
                     {"product_id": 4000, "name": "No Twin", "owned": True, "installed": False, "accounts": [self.P1, self.P2]})
        g = self.start()
        lib = {x["product_id"]: x for x in json.loads(g.GetLibrary())["games"]}
        # The deduplicated game's metadata: 2+ owners, so who `listen` plays it as (automatic: the default owner).
        self.assertEqual((lib[1843]["steam_account"], lib[1843].get("steam_account_choice")), (self.P1, None))
        self.assertNotIn("steam_account", lib[3352], "one owner: no picker")
        self.assertNotIn("steam_account", lib[4000], "no Steam twin")
        self.assertEqual(self.daemon_calls().count("accounts prefer --list --json"), 1, "asked once, without a SteamID yet")

        # The frontend's SteamID64: digits only, as a string.
        for bad in ["", "0", "0123", "7656x", "1" * 21, "18446744073709551616", "1 & calc", "76561198000000001\n", 76561198000000001, None]:
            r = json.loads(g.SetSteamUser(self.t(steam_id=bad)))
            self.assertFalse(r["ok"], bad)
        self.assertEqual(json.loads(g.SetSteamUser(self.t(steam_id="18446744073709551615")))["steam_id"], "18446744073709551615")
        self.assertEqual(json.loads(g.SetSteamUser(self.t(steam_id=sid)))["steam_id"], sid)
        self.assertEqual(self.state()["steam_id"], sid)

        # Refused before anything runs: bad ids, an account that doesn't own it or isn't stored.
        before = len(self.daemon_calls())
        for args, why in (({"product_id": 1843, "profile_id": "x; calc"}, "That isn't a Ubisoft profile id."),
                          ({"product_id": 1843, "profile_id": f'{self.P2}"&calc'}, "That isn't a Ubisoft profile id."),
                          ({"product_id": 1843, "profile_id": "--clear"}, "That isn't a Ubisoft profile id."),
                          ({"product_id": 1843, "profile_id": self.P3}, "That account doesn't own this game."),
                          ({"product_id": 1843, "profile_id": "abcdef12-0000-4000-8000-00000000ffff"}, "No stored account has that profile id."),
                          ({"product_id": "1843 --clear", "profile_id": self.P2}, None), ({"product_id": 0, "profile_id": self.P2}, None),
                          ({"product_id": 2 ** 31, "profile_id": self.P2}, None), ({"profile_id": self.P2}, None)):
            r = json.loads(g.SetSteamGameAccount(self.t(**args)))
            self.assertFalse(r["ok"], args)
            if why:
                self.assertEqual(r["error"], why, args)
        self.assertFalse([c for c in self.daemon_calls()[before:] if "prefer" in c and "--list" not in c])

        r = json.loads(g.SetSteamGameAccount(self.t(product_id=1843, profile_id=self.P2)))
        self.assertEqual((r["ok"], r["account"], r["account_choice"]), (True, self.P2, self.P2))
        self.assertIn(f"accounts prefer 1843 {self.P2} --steam-id {sid}", self.daemon_calls())
        self.assertEqual(self.prefs()[sid], {"1843": self.P2})
        self.assertEqual(self.state()["products"]["1843"]["steam_account"], self.P2)
        lib = {x["product_id"]: x for x in json.loads(g.GetLibrary())["games"]}
        self.assertEqual((lib[1843]["steam_account"], lib[1843]["steam_account_choice"]), (self.P2, self.P2))
        self.assertIn(f"accounts prefer --list --steam-id {sid} --json", self.daemon_calls())

        # daisy-daemon refuses: an error, and nothing changes here.
        (self.fake_dir / "prefer.fail").write_text("")
        r = json.loads(g.SetSteamGameAccount(self.t(product_id=1843, profile_id=self.P1)))
        self.assertFalse(r["ok"])
        self.assertIn("daisy-daemon didn't save it", r["error"])
        self.assertEqual(self.state()["products"]["1843"]["steam_account"], self.P2)
        (self.fake_dir / "prefer.fail").unlink()

        # Back to automatic.
        r = json.loads(g.SetSteamGameAccount(self.t(product_id=1843, profile_id="")))
        self.assertEqual((r["ok"], r["account"], r.get("account_choice")), (True, self.P1, None))
        self.assertIn(f"accounts prefer 1843 --clear --steam-id {sid}", self.daemon_calls())
        self.assertEqual(self.prefs()[sid], {})

        # daisy-daemon's list is the truth: a preference saved elsewhere (another Steam session) shows up here.
        (self.fake_dir / "prefs.json").write_text(json.dumps({**self.prefs(), sid: {"1843": self.P2}}))
        lib = {x["product_id"]: x for x in json.loads(g.GetLibrary())["games"]}
        self.assertEqual(lib[1843]["steam_account_choice"], self.P2)
        self.assertEqual(self.state()["products"]["1843"]["steam_account"], self.P2)

        # Removing the account it names clears the preference, in daisy-daemon too.
        self.assertTrue(json.loads(g.RemoveAccount(self.t(profile_id=self.P2)))["ok"])
        self.assertIn(f"accounts prefer 1843 --clear --steam-id {sid}", self.daemon_calls()[-3:])
        self.assertEqual(self.prefs()[sid], {})
        self.assertNotIn("steam_account", self.state()["products"]["1843"])
        lib = {x["product_id"]: x for x in json.loads(g.GetLibrary())["games"]}
        self.assertNotIn("steam_account", lib[1843], "one owner left: no picker")

    def test_every_call_the_way_millennium_makes_it(self):
        # Millennium 3.6.3 hands main.lua positional arguments in sorted key order, so a backend reading only
        # `args.<key>` saw nothing: INSTALL failed, the picker reset to automatic and the install folder lost its name.
        m, sid = self.millennium, "76561198000000001"
        self.accounts((self.P1, "One", True), (self.P2, "Two", False))
        self.library({"product_id": 720, "name": "Assassin's Creed Unity", "owned": True, "installed": False, "accounts": [self.P1],
                      "start_exe": "Bin\\game.exe"},
                     {"product_id": 4000, "name": "Both", "owned": True, "installed": True, "install_dir": "C:\\g\\Both", "accounts": [self.P1, self.P2]},
                     {"product_id": 1843, "name": "Siege", "owned": True, "installed": False, "steam_app_id": 359550, "accounts": [self.P1, self.P2]})
        g = self.start()
        g.GetLibrary()
        # (name, product_id)
        d = m(g.GetInstallDefaults, product_id=720, name="Assassin's Creed® Unity")
        self.assertEqual(d["dir"], os.path.join(d["root"], "Assassin's Creed Unity"))
        d = m(g.GetInstallDefaults, product_id=720, name=None)  # (a JS undefined is sent as null)
        self.assertEqual(d["dir"], os.path.join(d["root"], "Ubisoft 720"))
        # (product_id, profile_id): the chosen account is kept, "" goes back to automatic.
        r = m(g.SetGameAccount, product_id=4000, profile_id=self.P2)
        self.assertEqual((r["ok"], r["account"], r["account_choice"]), (True, self.P2, self.P2))
        self.assertEqual(self.state()["products"]["4000"]["account"], self.P2)
        r = m(g.SetGameAccount, product_id=4000, profile_id="")
        self.assertEqual((r["ok"], r["account"], r.get("account_choice")), (True, self.P1, None))
        self.assertEqual(m(g.SetGameAccount, product_id=4000, profile_id="x; calc")["error"], "That isn't a Ubisoft profile id.")
        # (steam_id), then (product_id, profile_id) for a Steam-owned game.
        self.assertEqual(m(g.SetSteamUser, steam_id=sid)["steam_id"], sid)
        self.assertFalse(m(g.SetSteamUser, steam_id="1 & calc")["ok"])
        r = m(g.SetSteamGameAccount, product_id=1843, profile_id=self.P2)
        self.assertEqual((r["ok"], r["account_choice"]), (True, self.P2), r)
        self.assertIn(f"accounts prefer 1843 {self.P2} --steam-id {sid}", self.daemon_calls())
        # (product_id) alone: the bare value.
        self.assertIsNone(m(g.GetJobStatus, product_id=720).get("job"))
        self.assertEqual(m(g.Stop, product_id=4000), {"ok": True, "stopped": False})
        self.assertFalse(m(g.CancelJob, product_id=720)["cancelled"])
        self.assertEqual(m(g.StartUpdate, product_id=720)["error"], "This game isn't installed. Click INSTALL instead.")
        # (install_dir, product_id)
        self.script("install", STARTED, "SLEEP 120")
        r = m(g.StartInstall, product_id=720, install_dir=self.dir)
        self.assertTrue(r["ok"], r)
        self.assertEqual(r["install_dir"], self.dir)
        self.wait(lambda s: s["state"] == "running")
        self.assertTrue(m(g.CancelJob, product_id=720)["cancelled"])
        self.assertIn(f'install 720 --dir "{self.dir}" --account {self.P1} --json', (self.fake_dir / "calls.txt").read_text())
        self.assertFalse(m(g.StartInstall, product_id=720, install_dir="games\\relative")["ok"])
        # (profile_id)
        self.assertTrue(m(g.SetDefaultAccount, profile_id=self.P2)["ok"])
        self.assertIn(f"accounts default {self.P2}", self.daemon_calls())
        self.assertEqual(m(g.RemoveAccount, profile_id="..\\x")["error"], "That isn't a Ubisoft profile id.")
        self.assertTrue(m(g.RemoveAccount, profile_id=self.P1)["ok"])
        self.assertIn(f"accounts remove {self.P1}", self.daemon_calls())
        # (message)
        self.assertTrue(m(g.Log, message="hello from the frontend")["ok"])
        self.assertIn(("info", "[daisy] [frontend] hello from the frontend"), self.mocks.logs)

    def test_steam_owned_game_with_a_daemon_without_accounts_prefer(self):
        # An older daisy-daemon (no `accounts prefer`): the picker still shows the automatic choice, saving fails cleanly.
        self.accounts((self.P1, "One", True), (self.P2, "Two", False))
        self.library({"product_id": 1843, "name": "Siege", "owned": True, "installed": False, "steam_app_id": 359550, "accounts": [self.P1, self.P2]})
        (self.fake_dir / "prefer.unknown").write_text("")
        g = self.start()
        lib = json.loads(g.GetLibrary())
        self.assertTrue(lib["ok"])
        self.assertEqual(lib["games"][0]["steam_account"], self.P1)
        r = json.loads(g.SetSteamGameAccount(self.t(product_id=1843, profile_id=self.P2)))
        self.assertFalse(r["ok"])
        self.assertIn("daisy-daemon didn't save it: error: unrecognized subcommand", r["error"])
        saved = self.bdir / "data" / "state.json"
        self.assertFalse(saved.exists() and "steam_account" in saved.read_text(), "nothing saved")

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


# ── Replace Ubisoft Connect ─────────────────────────────────────────────────────────────────────────────────────────

RUNTIME_SETUP = BACKEND / "runtime_setup.ps1"


def setup_status_output(active, ready=True, extra_log=True):
    """What `daisy-daemon setup --status --json` prints (a tracing line first, as the debug build does)."""
    st = {"runtime_dir": "C:\\Program Files\\Daisy\\runtime", "runtime_ready": ready, "source": "cdn", "version": "1.2.3",
          "files": [], "registry_key": "HKLM\\SOFTWARE\\WOW6432Node\\Ubisoft\\Launcher\\InstallDir",
          "install_dir": "C:\\Program Files\\Daisy\\runtime" if active else "C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher",
          "active": active, "backup_path": "C:\\Program Files\\Daisy\\runtime-backup.json", "backup_present": active, "backup_original": None}
    log = "2026-12-08T02:54:04Z  INFO daisy_daemon: daisy-daemon command version=\"0.1.0\" command=setup Status Auto\r\n" if extra_log else ""
    return log + json.dumps({"ok": True, "status": st}) + "\r\n"


# ── Direct spawns through LuaJIT's FFI (win32.lua) ──────────────────────────────────────────────────────────────────

FAKE_EXE_CS = r"""
using System; using System.IO; using System.Text;
public static class FakeDaemon {
    public static int Main(string[] args) {
        string log = Environment.GetEnvironmentVariable("FAKE_ARGV_LOG");
        if (log != null) {
            var parts = new string[args.Length];
            for (int i = 0; i < args.Length; i++) parts[i] = "b" + Convert.ToBase64String(Encoding.UTF8.GetBytes(args[i]));
            File.AppendAllText(log, "[" + string.Join(",", parts) + "]\n");
        }
        if (args.Length > 0 && args[0] == "accounts") { Console.WriteLine(Environment.GetEnvironmentVariable("FAKE_ACCOUNTS_JSON") ?? "[]"); return 0; }
        if (args.Length > 0 && args[0] == "setup") { Console.WriteLine(Environment.GetEnvironmentVariable("FAKE_SETUP_JSON") ?? "{}"); return 0; }
        if (args.Length > 0 && args[0] == "library") { Console.WriteLine("{\"games\":[]}"); return 0; }
        if (args.Length > 0 && args[0] == "run") System.Threading.Thread.Sleep(60000);
        return 0;
    }
}
"""


def compile_cs(src, exe):
    """Compile C# `src` into console program `exe` (PowerShell's Add-Type; paths through the environment)."""
    cs = Path(exe).with_suffix(".cs")
    cs.write_text(src)
    p = subprocess.run(PS + ["-Command", "Add-Type -TypeDefinition ([IO.File]::ReadAllText($env:FAKE_SRC)) -OutputAssembly $env:FAKE_EXE -OutputType ConsoleApplication"],
                       capture_output=True, text=True, timeout=120, env={**os.environ, "FAKE_SRC": str(cs), "FAKE_EXE": str(exe)})
    assert Path(exe).exists(), p.stderr


def command_line_to_argv(line):
    """Windows' own split of a command line (shell32 CommandLineToArgvW)."""
    import ctypes
    from ctypes import wintypes
    f = ctypes.windll.shell32.CommandLineToArgvW
    f.argtypes, f.restype = [wintypes.LPCWSTR, ctypes.POINTER(ctypes.c_int)], ctypes.POINTER(wintypes.LPWSTR)
    n = ctypes.c_int()
    argv = f(line, ctypes.byref(n))
    try:
        return [argv[i] for i in range(n.value)]
    finally:
        ctypes.windll.kernel32.LocalFree(argv)


# Arguments no shell may reinterpret: spaces, quotes, backslashes before quotes and at the end, cmd / PowerShell
# metacharacters, curly quotes, non-ASCII, an empty string.
ARGV_CASES = ["plain", "with space", 'a"b', '"quoted"', "trail\\", "C:\\Program Files\\x\\", 'back\\\\"slash', "a\\b\\\\c",
              "&calc", "a & b | c > d", "Hey!Listen", "%PATH%", "^caret", "$(calc)", "'single'", "Tom Clancy\u2019s",
              "\u2018\u201a\u201b", "J\u00e9r\u00f4me \U0001F3AE", "", "  ", "tab\there", "--account"]


class Win32Spawn(unittest.TestCase):
    """win32.lua for real: CreateProcessW from this process (the Lua VM here is python.exe), the argv a real child
    sees, PID + creation time, timing, and main.lua's Launch with and without the FFI."""

    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.dir = Path(cls.tmp.name) / "it's & \u2018co\u2019 ! (x86)"
        cls.dir.mkdir()
        cls.exe = cls.dir / "daisy-daemon.exe"
        compile_cs(FAKE_EXE_CS, cls.exe)
        cls.log = cls.dir / "argv.log"
        cls.env_before = os.environ.get("FAKE_ARGV_LOG")
        os.environ["FAKE_ARGV_LOG"] = str(cls.log)  # spawned children inherit this process's environment

    @classmethod
    def tearDownClass(cls):
        if cls.env_before is None:
            os.environ.pop("FAKE_ARGV_LOG", None)
        else:
            os.environ["FAKE_ARGV_LOG"] = cls.env_before
        time.sleep(0.5)  # the killed stand-ins let go of their folder
        cls.tmp.cleanup()

    def setUp(self):
        self.lua = new_lua()
        self.cli = self.lua.eval('require("daisy_cli")')
        self.w = self.lua.eval('require("win32")')
        self.assertTrue(self.w.available, "LuaJIT's FFI is there under lupa")
        self.pids = []

    def tearDown(self):
        for pid in self.pids:  # only what these tests started
            subprocess.run(f"taskkill /PID {pid} /T /F", capture_output=True)
            wait_for_exit(pid, 10000)

    def spawn(self, exe, args, visible=False):
        t0 = time.perf_counter()
        pid, start = self.w.spawn(str(exe), self.lua.table_from(args), visible)
        ms = (time.perf_counter() - t0) * 1000
        if pid:
            self.pids.append(pid)
        return pid, start, ms

    def argv_logged(self, first, timeout=20, want=None):
        """The argv of the newest logged call whose first argument is `first` (once it is `want`, if given)."""
        import base64
        end, last = time.monotonic() + timeout, None
        while time.monotonic() < end:
            calls = [[base64.b64decode(x[1:]).decode("utf-8") for x in line[1:-1].split(",") if x]
                     for line in (self.log.read_text().splitlines() if self.log.exists() else [])]
            calls = [c for c in calls if c and c[0] == first]
            if calls:
                last = calls[-1]
                if want is None or last == want:
                    return last
            time.sleep(0.05)
        if last is not None:
            return last
        self.fail("the child never wrote its argv")

    def test_quoting_matches_command_line_to_argv(self):
        line = self.cli.command_line("C:\\Program Files (x86)\\it's\\daisy-daemon.exe", self.lua.table_from(ARGV_CASES))
        self.assertEqual(command_line_to_argv(line), ["C:\\Program Files (x86)\\it's\\daisy-daemon.exe"] + ARGV_CASES)
        self.assertEqual(self.cli.argv_quote("run"), "run", "simple arguments stay bare")
        self.assertEqual(self.cli.argv_quote('a\\"b'), '"a\\\\\\"b"')
        for bad in ('C:\\a"b.exe', "", "C:\\a\0b.exe"):
            self.assertRaises(Exception, self.cli.command_line, bad, self.lua.table_from([]))
        self.assertRaises(Exception, self.cli.command_line, "C:\\x.exe", self.lua.table_from(["a\0b"]))

    def test_children_see_exactly_the_arguments(self):
        # A .NET child (the CLR's own parser) ...
        self.log.unlink(missing_ok=True)
        pid, start, _ = self.spawn(self.exe, ["echo"] + ARGV_CASES)
        self.assertTrue(pid and start, (pid, start))
        self.assertEqual(self.argv_logged("echo"), ["echo"] + ARGV_CASES)
        # ... and a Python child (the UCRT's parser), whose -c program is itself an argument full of quotes.
        prog = "import json, os, sys; open(os.environ['FAKE_ARGV_LOG'] + '.py', 'w', encoding='utf-8').write(json.dumps(sys.argv[1:]))"
        pid, start, _ = self.spawn(sys.executable, ["-c", prog] + ARGV_CASES)
        self.assertTrue(pid, start)
        target = Path(str(self.log) + ".py")
        end = time.monotonic() + 30
        while not target.exists() and time.monotonic() < end:
            time.sleep(0.05)
        time.sleep(0.2)
        self.assertEqual(json.loads(target.read_text(encoding="utf-8")), ARGV_CASES)

    def test_fast_spawn_and_exact_pid_start_check(self):
        pid, start, ms = self.spawn(self.exe, ["run", "3352"])
        print(f"\n  CreateProcessW spawn: {ms:.2f} ms (pid {pid}, start {start})")
        self.assertTrue(pid and start.isdigit(), (pid, start))
        self.assertLess(ms, 50)
        # The FFI's start time is PowerShell's StartTime.ToFileTimeUtc(): states from either path stay valid.
        ps = subprocess.run(f"cmd.exe /c {self.cli.process_check_command(pid)}", capture_output=True, text=True, timeout=60).stdout
        self.assertEqual(ps.split(), ["daisy-daemon", start])
        t0 = time.perf_counter()
        for _ in range(100):
            self.assertTrue(self.w.process_is(pid, "daisy-daemon", start))
        check_ms = (time.perf_counter() - t0) * 10
        print(f"  FFI liveness check: {check_ms:.3f} ms each")
        self.assertLess(check_ms, 5)
        self.assertTrue(self.w.process_is(pid, "DAISY-DAEMON", start), "names compare case-insensitively")
        self.assertFalse(self.w.process_is(pid, "daisy-daemon", str(int(start) + 1)), "same PID, other start: not ours")
        self.assertFalse(self.w.process_is(pid, "cmd", start), "same PID and start, other name: not ours")
        self.assertFalse(self.w.process_is(pid, "daisy-daemon", None))
        self.assertFalse(self.w.process_is(pid, "daisy-daemon", ""))
        subprocess.run(f"taskkill /PID {pid} /T /F", capture_output=True)
        end = time.monotonic() + 10
        while self.w.process_is(pid, "daisy-daemon", start) and time.monotonic() < end:
            time.sleep(0.05)
        self.assertFalse(self.w.process_is(pid, "daisy-daemon", start), "exited")
        self.assertIsNone(self.w.process_info(pid))
        for bad in (0, -1, 1.5, "x", 4294967295):
            self.assertIsNone(self.w.process_info(bad), bad)

    def test_only_exe_files_and_clean_failures(self):
        for exe, why in ((self.dir / "daisy-daemon.cmd", "not an .exe"), (self.dir / "x.bat", "not an .exe"),
                         (self.dir / "missing.exe", "CreateProcessW failed (error 2)")):
            pid, err = self.w.spawn(str(exe), self.lua.table_from(["run"]), False)
            self.assertEqual((pid, err), (None, why))
        pid, err = self.w.spawn(str(self.exe), self.lua.table_from(["a\0b"]), False)
        self.assertIsNone(pid)
        self.assertIn("NUL", err)

    def test_no_ffi_means_not_available(self):
        w = new_lua(ffi=False).eval('require("win32")')
        self.assertFalse(w.available)

    def launch(self, ffi, product=None):
        """main.lua's Launch of product 3352 with the stand-in daemon; returns (ms, result, calls, globals).
        `product`: its state.json entry beforehand (an install of our own)."""
        calls = []

        def exec_fn(cmd):
            calls.append(ps_decode(cmd))
            return real_exec(cmd)

        def prepare(lua):
            if product is not None:
                (Path(loader.tmp.name) / "data").mkdir()
                (Path(loader.tmp.name) / "data" / "state.json").write_text(json.dumps({"products": {"3352": product}}), encoding="utf-8")

        loader = LoadsMainLua()
        lua, g, _, bdir = loader.load(exec_fn, {"daemon_path": str(self.exe)}, ffi=ffi, prepare=prepare)
        self.addCleanup(loader.tearDown)
        self.assertTrue(json.loads(g.GetAccounts())["ok"])  # the account list Launch reads is cached now
        calls.clear()
        t0 = time.perf_counter()
        r = json.loads(g.Launch(lua.table_from({"product_id": 3352})))
        ms = (time.perf_counter() - t0) * 1000
        self.assertTrue(r["ok"], r)
        self.pids.append(r["pid"])
        return ms, r, calls, g, lua

    def test_launch_with_and_without_ffi(self):
        self.log.unlink(missing_ok=True)
        ffi_ms, r, calls, g, lua = self.launch(ffi=True)
        self.assertEqual(calls, [], "no shell, no PowerShell")
        self.assertEqual(self.argv_logged("run"), ["run", "3352"])
        st = {p["product_id"]: p for p in json.loads(g.GetStatus())["products"]}
        self.assertTrue(st[3352]["running"])
        self.assertEqual(calls, [], "the liveness check is the FFI's too")
        self.assertTrue(json.loads(g.Stop(lua.table_from({"product_id": 3352})))["stopped"])
        self.assertFalse({p["product_id"]: p for p in json.loads(g.GetStatus())["products"]}[3352]["running"])

        ps_ms, r2, calls, g, lua = self.launch(ffi=False)
        self.assertTrue(any("Start-Process" in c for c in calls), "PowerShell fallback")
        self.assertTrue({p["product_id"]: p for p in json.loads(g.GetStatus())["products"]}[3352]["running"])
        print(f"\n  Launch (click PLAY -> backend returns): PowerShell {ps_ms:.0f} ms, CreateProcessW {ffi_ms:.1f} ms")
        self.assertLess(ffi_ms, 50)
        self.assertGreater(ps_ms, ffi_ms)

    def test_ancestor_walk_finds_steam_the_way_it_finds_us(self):
        # Here Lua runs inside python.exe; in Steam inside millennium.luavm64.exe, a child of steam.exe.
        self.assertEqual(self.w.ancestor("python")[0], os.getpid())
        self.assertEqual(self.w.process_info(os.getpid())[2], os.getppid(), "parent PID")
        pid, start, _ = self.spawn(self.exe, ["run"])
        t0 = time.perf_counter()
        self.assertEqual(self.w.ancestor("PYTHON", pid)[0], os.getpid(), "the child's parent, case-insensitively")
        walk_ms = (time.perf_counter() - t0) * 1000
        print(f"\n  FFI ancestor walk (child -> python.exe): {walk_ms:.3f} ms")
        self.assertLess(walk_ms, 5)
        self.assertEqual(self.w.ancestor("daisy-daemon", pid), (pid, start))
        self.assertIsNone(self.w.ancestor("steam-not-here", pid))
        self.assertIsNone(self.w.ancestor("python", 4294967295), "no such process")
        sp = self.w.steam_pid()
        self.assertTrue(sp is None or self.w.process_info(sp)[0].lower() == "steam", sp)

    def test_run_waits_only_so_long(self):
        t0 = time.perf_counter()
        self.assertEqual(self.w.run(str(self.exe), self.lua.table_from(["listen", "--stop"]), 10000), 0)
        print(f"\n  FFI run + wait (listen --stop, .NET stand-in): {(time.perf_counter() - t0) * 1000:.0f} ms")
        self.assertEqual(self.argv_logged("listen"), ["listen", "--stop"])
        t0 = time.perf_counter()
        code, why, pid = self.w.run(str(self.exe), self.lua.table_from(["run"]), 200)
        self.pids.append(pid)
        self.assertLess(time.perf_counter() - t0, 2)
        self.assertEqual((code, why), (None, "still running after 200 ms"))
        self.assertEqual(self.w.run(str(self.dir / "daisy-daemon.cmd"), self.lua.table_from([]), 100), (None, "not an .exe"))

    def test_run_wait_command_without_the_ffi(self):
        self.log.unlink(missing_ok=True)
        out = real_exec(self.cli.run_wait_command(str(self.exe), self.lua.table_from(["listen", "--stop"]), 10000))
        self.assertEqual(self.cli.run_wait_exit_code(out), 0, out)
        self.assertEqual(self.argv_logged("listen"), ["listen", "--stop"])
        t0 = time.perf_counter()
        out = real_exec(self.cli.run_wait_command(str(self.exe), self.lua.table_from(["run"]), 500)).split()
        self.assertEqual(out[0], "timeout", out)
        self.pids.append(int(out[1]))
        self.assertLess(time.perf_counter() - t0, 10, "PowerShell start-up + 0.5 s, never the child's 60 s")
        self.assertIsNone(self.cli.run_wait_exit_code(" ".join(out)))

    def test_powershell_fallback_children_see_exactly_the_arguments(self):
        # Real Windows PowerShell 5.1 (Start-Process, the path without the FFI): a list given to -ArgumentList is
        # joined with spaces and nothing re-quoted, so a game folder with a space arrives split in two ...
        self.log.unlink(missing_ok=True)
        game = "C:\\Users\\x\\AppData\\Local\\daisy\\games\\Tom Clancy's Rainbow Six\u00ae Siege\\"
        naive = (f"Start-Process -FilePath {ps_q(str(self.exe))} -ArgumentList 'naive','--dir',{ps_q(game)} -WindowStyle Hidden "
                 "-Wait")
        subprocess.run(PS + ["-Command", naive], capture_output=True, timeout=60)
        self.assertEqual(self.argv_logged("naive"), ["naive", "--dir", "C:\\Users\\x\\AppData\\Local\\daisy\\games\\Tom",
                                                     "Clancy's", "Rainbow", "Six\u00ae", "Siege\\"], "the bug, for real")
        # ... while spawn_command / run_wait_command hand over one CommandLineToArgvW-quoted string: exact argv.
        args = ["echo", "--dir", game] + ARGV_CASES
        out = real_exec(self.cli.spawn_command(str(self.exe), self.lua.table_from(args)))
        pid, start = self.cli.parse_pid_start(out)
        self.assertTrue(pid and start, out)
        self.assertEqual(self.argv_logged("echo", want=args), args)
        args = ["waited", "--exe", game + "Bin\\game.exe"] + ARGV_CASES
        out = real_exec(self.cli.run_wait_command(str(self.exe), self.lua.table_from(args), 20000))
        self.assertEqual(self.cli.run_wait_exit_code(out), 0, out)
        self.assertEqual(self.argv_logged("waited", want=args), args)
        # main.lua's Launch without the FFI, of a game Daisy installed into such a folder: run / --exe / --dir intact.
        exe = game + "Bin\\RainbowSix.exe"
        _, r, calls, _, _ = self.launch(ffi=False, product={"installed": True, "exe": exe, "install_dir": game})
        self.assertTrue(any("Start-Process" in c for c in calls), "the PowerShell fallback")
        self.assertEqual(self.argv_logged("run", want=["run", "3352", "--exe", exe, "--dir", game]),
                         ["run", "3352", "--exe", exe, "--dir", game])

    def test_declarations_already_there_dont_turn_the_ffi_off(self):
        lua = new_lua()
        lua.execute("""local ffi = require("ffi")
            ffi.cdef("typedef struct { uint32_t lo, hi; } daisy_FILETIME;")
            ffi.cdef("uint32_t __stdcall GetCurrentProcessId(void);")
            ffi.cdef("int __stdcall CloseHandle(void *h);")""")
        w = lua.eval('require("win32")')
        self.assertTrue(w.available and w.can_walk)
        self.assertEqual(w.ancestor("python")[0], os.getpid())
        pid, start = w.spawn(str(self.exe), lua.table_from(["listen", "--stop"]), False)
        self.assertTrue(pid and start)
        wait_for_exit(pid, 10000)

    def test_process_info_never_leaks_a_handle(self):
        import ctypes
        k32 = ctypes.WinDLL("kernel32")
        count = ctypes.c_ulong()

        def handles():
            k32.GetProcessHandleCount(ctypes.c_void_p(-1), ctypes.byref(count))
            return count.value

        lua = new_lua()
        w = lua.eval('require("win32")')
        lua.eval('require("daisy_cli")').process_name = lua.eval("function() error('boom') end")  # throws mid-query
        w.process_info(os.getpid())
        before = handles()
        for _ in range(500):
            self.assertIsNone(w.process_info(os.getpid()))
        self.assertLess(handles() - before, 20, "OpenProcess handles are closed even when the query throws")

    def test_listener_end_to_end(self):
        """on_load with the switch on and an account: `listen --watch-pid <steam>` through CreateProcessW, no shell;
        on_unload: `listen --stop`, waited for. With the switch off: neither."""
        status = setup_status_output(True, extra_log=False).strip()
        accounts = json.dumps([{"profile_id": "1111aaaa-0000-0000-0000-000000000001", "display_name": "One", "default": True}])
        for k, v in (("FAKE_SETUP_JSON", status), ("FAKE_ACCOUNTS_JSON", accounts)):
            self.addCleanup(lambda k=k, old=os.environ.get(k): os.environ.pop(k, None) if old is None else os.environ.__setitem__(k, old))
            os.environ[k] = v
        steam = os.getpid()  # stands in for steam.exe
        calls = []

        def exec_fn(cmd):
            calls.append(ps_decode(cmd))
            return real_exec(cmd)

        def prepare(lua):
            lua.eval("require('win32')").steam_pid = lambda: steam

        self.log.unlink(missing_ok=True)
        loader = LoadsMainLua()
        loader.load(exec_fn, {"daemon_path": str(self.exe)}, prepare=prepare)
        self.addCleanup(loader.tearDown)
        start = ["listen", "--watch-pid", str(steam)]
        self.assertEqual(self.argv_logged("listen", want=start), start)
        self.assertFalse(any("Start-Process" in c for c in calls), "no PowerShell")
        self.assertEqual(sum(" setup --status --json" in c for c in calls), 1)
        t0 = time.perf_counter()
        loader.plugin.on_unload()
        print(f"\n  on_unload (listen --stop through CreateProcessW, waited for): {(time.perf_counter() - t0) * 1000:.0f} ms")
        self.assertEqual(self.argv_logged("listen", want=["listen", "--stop"]), ["listen", "--stop"])
        self.assertFalse(any("--watch-pid" in c or "--stop" in c for c in calls), "neither went through cmd.exe")
        self.assertEqual(sum(c.endswith(' listen --status"') for c in calls), 1, "asked once whether one runs")

        # Switch off: load asks one question and starts nothing; unload runs nothing.
        os.environ["FAKE_SETUP_JSON"] = setup_status_output(False, extra_log=False).strip()
        self.log.unlink(missing_ok=True)
        calls.clear()
        loader2 = LoadsMainLua()
        loader2.load(exec_fn, {"daemon_path": str(self.exe)}, prepare=prepare)
        self.addCleanup(loader2.tearDown)
        loader2.plugin.on_unload()
        time.sleep(0.5)
        logged = self.log.read_text().splitlines() if self.log.exists() else []
        self.assertEqual(len(logged), 1, "only `setup --status --json`")
        self.assertEqual(len(calls), 1)

    def test_launch_refuses_an_argument_cmd_or_powershell_would_misread(self):
        loader = LoadsMainLua()
        lua, g, _, bdir = loader.load(lambda c: real_exec(c), {"daemon_path": str(self.exe)})
        self.addCleanup(loader.tearDown)
        (bdir / "data").mkdir(exist_ok=True)
        (bdir / "data" / "state.json").write_text(json.dumps({"products": {"720": {"installed": True, "exe": "C:\\g\\%TEMP%\\x.exe"}}}))
        r = json.loads(g.Launch(lua.table_from({"product_id": 720})))
        self.assertFalse(r["ok"])
        self.assertIn("not allowed", r["error"])


class FakeSpawns(LoadsMainLua):
    """main.lua with every command faked: Start-Process hands out PIDs FIRST_PID+1.. (a `cmd` that runs until
    killed or `self.alive` is cleared), Get-Process and taskkill act on them, `answer(cmd)` answers the rest."""

    FIRST_PID = 0

    def setUp(self):
        self.calls, self.alive, self.spawns = [], set(), []
        self.clock = [1_800_000_000]

    @property
    def spawned(self):
        return len(self.spawns)

    def answer(self, cmd):
        return ""

    def exec_fn(self, cmd):
        self.calls.append(cmd)
        script = ps_decode(cmd)
        if "Start-Process" in script:
            self.spawns.append(script)
            pid = self.FIRST_PID + self.spawned
            self.alive.add(pid)
            return f"{pid} 133000000000000000\r\n"
        if "Get-Process -Id" in script:
            return "cmd 133000000000000000\r\n" if int(script.split("Get-Process -Id ")[1].split()[0]) in self.alive else ""
        if script.startswith("taskkill"):
            self.alive.discard(int(script.split()[2]))
            return ""
        return self.answer(cmd)

    def load(self, *a, **kw):
        # Fake PIDs: process checks must go through the faked PowerShell, not the real FFI.
        lua, g, mocks, bdir = super().load(*a, ffi=False, **kw)
        lua.globals().os.time = lambda *a: self.clock[0]
        self.lua, self.g, self.bdir = lua, g, bdir
        return lua, g, mocks, bdir

    def j(self, s):
        return json.loads(s)

    def lua_table(self, **kw):
        return self.lua.table_from(kw)


class RuntimeLua(FakeSpawns):
    """GetRuntimeStatus / SetRuntimeEnabled / GetRuntimeJobStatus in main.lua."""

    FIRST_PID = 7000

    def setUp(self):
        super().setUp()
        self.active, self.ready, self.status_out = False, True, None

    def answer(self, cmd):
        if " setup --status --json" in cmd:
            return self.status_out if self.status_out is not None else setup_status_output(self.active, self.ready)
        return ""

    def start(self, daemon_dir=None):
        lua, g, mocks, bdir = self.load(self.exec_fn, {"daemon_path": r"C:\nope\daisy-daemon.exe"}, plugin_version="0.1.0")
        (bdir / "runtime_setup.ps1").write_text("# stand-in")
        exe = Path(daemon_dir) / "daisy-daemon.exe" if daemon_dir else self.plugin_dir / "bin" / "daisy-daemon.exe"
        exe.parent.mkdir(parents=True, exist_ok=True)
        exe.write_bytes(b"")
        if daemon_dir:
            (bdir / "daisy.json").write_text(json.dumps({"daemon_path": str(exe)}))
        self.exe = exe
        return g

    def job_file(self, **job):
        (self.bdir / "data").mkdir(exist_ok=True)
        (self.bdir / "data" / "runtime-job.json").write_text(json.dumps(job))

    def finish(self):
        self.alive.clear()
        return self.j(self.g.GetRuntimeJobStatus())

    def test_status_comes_from_setup_status(self):
        g = self.start()
        self.assertEqual(self.j(g.GetRuntimeStatus()), {"ok": True, "active": False, "ready": True})
        self.active = True
        self.assertEqual(self.j(g.GetRuntimeStatus()), {"ok": True, "active": True, "ready": True})
        self.ready = False
        r = self.j(g.GetRuntimeStatus())
        self.assertTrue(r["active"] and not r["ready"])
        self.assertIn("Turn this off and on again", r["problem"])
        self.assertTrue(any(c.endswith(' setup --status --json"') for c in self.calls), "read-only status, no elevation")
        self.assertEqual(self.spawned, 0)
        self.status_out = json.dumps({"ok": False, "error": {"kind": "registry", "message": "reading HKLM failed"}})
        r = self.j(g.GetRuntimeStatus())
        self.assertFalse(r["ok"])
        self.assertIn("reading HKLM failed", r["error"])
        self.status_out = "error: unknown command setup\r\n"
        self.assertFalse(self.j(g.GetRuntimeStatus())["ok"])

    def test_turning_on_waits_for_approval_then_reads_the_new_state(self):
        g = self.start()
        r = self.j(g.SetRuntimeEnabled(self.lua_table(enabled=True)))
        self.assertEqual((r["ok"], r["started"], r["action"]), (True, True, "enable"))
        spawn = self.spawns[-1]
        for part in ("-File", str(self.bdir / "runtime_setup.ps1"), "-Daemon", str(self.exe), "-Action", '"enable"',
                     "-JobFile", str(self.bdir / "data" / "runtime-job.json"), "-WindowStyle Hidden"):
            self.assertIn(part, spawn)
        self.assertNotIn("RunAs", spawn, "the script elevates daisy-daemon itself; Steam's side is never elevated")
        # The UAC prompt is open.
        self.job_file(action="enable", state="waiting")
        self.assertEqual(self.j(g.GetRuntimeJobStatus()), {"ok": True, "state": "running", "action": "enable", "phase": "approval"})
        st = self.j(g.GetRuntimeStatus())
        self.assertEqual(st["job"], {"state": "running", "action": "enable", "phase": "approval"}, "a reopened panel knows")
        # Flipping again meanwhile starts nothing new.
        self.assertTrue(self.j(g.SetRuntimeEnabled(self.lua_table(enabled=True)))["already_running"])
        self.assertEqual(self.spawned, 1)
        # Approved: setup runs.
        self.job_file(action="enable", state="running")
        self.assertEqual(self.j(g.GetRuntimeJobStatus())["phase"], "working")
        # Done.
        self.job_file(action="enable", state="finished", exit_code=0)
        self.active = True
        r = self.finish()
        self.assertEqual((r["state"], r["succeeded"], r["action"], r["status"]["active"]), ("finished", True, "enable", True))
        self.assertEqual(self.j(g.GetRuntimeJobStatus()), {"ok": True, "state": "none"})

    def test_turning_off_runs_restore(self):
        self.active = True
        g = self.start()
        r = self.j(g.SetRuntimeEnabled(self.lua_table(enabled=False)))
        self.assertEqual(r["action"], "restore")
        self.assertIn('"restore"', self.spawns[-1])
        self.job_file(action="restore", state="finished", exit_code=0)
        self.active = False
        r = self.finish()
        self.assertEqual((r["succeeded"], r["status"]["active"]), (True, False))

    def test_a_declined_uac_prompt_or_a_failure_changes_nothing(self):
        g = self.start()
        cases = [({"state": "cancelled"}, {"cancelled": True}),
                 ({"state": "finished", "exit_code": 3}, {"error": "exit code 3"}),
                 ({"state": "error", "error": "daisy-daemon isn't at C:\\x\n\u0007"}, {"error": "daisy-daemon isn't at C:\\x"}),
                 ({"state": "waiting"}, {"error": "without saying how it went"}),  # the script died at the prompt
                 (None, {"error": "without saying how it went"}),
                 ({"state": "finished", "exit_code": "0; calc"}, {"error": "exit code nil"})]
        for job, want in cases:
            self.job_file(action="enable", state="finished", exit_code=0)  # a stale success from an earlier run
            r = self.j(g.SetRuntimeEnabled(self.lua_table(enabled=True)))
            self.assertTrue(r["started"], r)
            jf = self.bdir / "data" / "runtime-job.json"
            self.assertEqual(json.loads(jf.read_text()), {}, "an earlier outcome is wiped before each run")
            if job is not None:
                self.job_file(action="enable", **job)
            r = self.finish()
            self.assertEqual((r["state"], r["succeeded"], r["status"]["active"]), ("finished", False, False), job)
            for k, v in want.items():
                if k == "error":
                    self.assertIn(v, r["error"], job)
                    self.assertNotIn("\u0007", r["error"])
                else:
                    self.assertEqual(r[k], v, job)
            if "cancelled" in want:
                self.assertNotIn("error", r)

    def test_a_stuck_step_is_given_up(self):
        g = self.start()
        g.SetRuntimeEnabled(self.lua_table(enabled=True))
        self.job_file(action="enable", state="running")
        self.clock[0] += 21 * 60
        r = self.j(g.GetRuntimeJobStatus())
        self.assertEqual((r["state"], r["succeeded"]), ("finished", False))
        self.assertIn("too long", r["error"])
        self.assertTrue(any(c.startswith("taskkill /PID 7001") for c in self.calls))

    def test_only_true_or_false_however_millennium_passes_it(self):
        g = self.start()
        t = self.lua.table_from
        # Millennium 3.6.3 turns `{ enabled: true }` into the bare value; a table (the tests, another Millennium) too.
        for good, action in ((True, "enable"), ("true", "enable"), (False, "restore"), ("false", "restore"),
                             (t({"enabled": True}), "enable"), (t({"enabled": False}), "restore"), (t({"enabled": "false"}), "restore"),
                             (t([True]), "enable"), (t([False]), "restore")):
            r = self.j(g.SetRuntimeEnabled(good))
            self.assertEqual((r["ok"], r.get("action")), (True, action), good)
            self.alive.clear()  # that administrator step is over
        spawned = self.spawned
        for bad in ((), (None,), (1,), (0,), ("enable",), ("",), ("True",), ("yes",), (t({}),), (t({"enabled": 1}),),
                    (t({"enabled": "maybe"}),), (t({"enabled": t([True])}),), (t({"enabled": None}),), (t([None]),)):
            r = self.j(g.SetRuntimeEnabled(*bad))
            self.assertFalse(r["ok"], bad)
            self.assertIn("must be true or false", r["error"])
        self.assertEqual(self.spawned, spawned, "nothing started for a refused value")

    def test_no_command_injection_through_the_daemon_path(self):
        import base64
        with tempfile.TemporaryDirectory() as d:
            odd = Path(d) / "it's & ‘co’ $(calc) ; x"
            g = self.start(daemon_dir=odd)
            r = self.j(g.SetRuntimeEnabled(self.lua_table(enabled=True)))
            self.assertTrue(r["started"], r)
            outer = self.calls[-1]
            self.assertNotIn('"', outer.split("-EncodedCommand ")[0] if "-EncodedCommand " in outer else "", "nothing for cmd.exe")
            # The path is one cmd-quoted argument inside a ps_quoted -ArgumentList string: curly quotes doubled.
            self.assertIn("‘‘co’’", self.spawns[-1])
            self.assertIn("it''s", self.spawns[-1])
        self.tmp.cleanup()
        with tempfile.TemporaryDirectory() as d:
            self.calls.clear()
            g = self.start(daemon_dir=Path(d) / "100%PATH%")
            spawned = self.spawned
            r = self.j(g.SetRuntimeEnabled(self.lua_table(enabled=True)))
            self.assertFalse(r["ok"])
            self.assertIn("can't take", r["error"])
            self.assertEqual(self.spawned, spawned)


# <Steam>\config\loginusers.vdf as Steam writes it (tabs, one user per block), plus what a parser must survive: a
# comment, an escaped quote, a key in another case, an older MostRecent user and a malformed id.
LOGINUSERS = """// written by Steam
"users"
{
\t"76561198000000002"
\t{
\t\t"AccountName"\t\t"older"
\t\t"PersonaName"\t\t"Older"
\t\t"MostRecent"\t\t"1"
\t\t"Timestamp"\t\t"1700000000"
\t}
\t"76561198000000003"
\t{
\t\t"AccountName"\t\t"me"
\t\t"PersonaName"\t\t"Me \\"the\\" {player}"
\t\t"RememberPassword"\t\t"1"
\t\t"mostrecent"\t\t"1"
\t\t"Timestamp"\t\t"1800000000"
\t}
\t"76561198000000004"
\t{
\t\t"AccountName"\t\t"not recent"
\t\t"MostRecent"\t\t"0"
\t\t"Timestamp"\t\t"1900000000"
\t}
\t"0765"
\t{
\t\t"MostRecent"\t\t"1"
\t\t"Timestamp"\t\t"2000000000"
\t}
}
"""


class SteamUserAndPreferences(unittest.TestCase):
    """daisy_cli's SteamID64 (loginusers.vdf, --steam-id) and `accounts prefer` helpers."""

    def setUp(self):
        self.lua = new_lua()
        self.cli = self.lua.eval('require("daisy_cli")')

    def test_steam_id_validation(self):
        for good in ("76561198000000003", "1", "18446744073709551615", "9" * 19):
            self.assertTrue(self.cli.steam_id_ok(good), good)
        for bad in ("", "0", "0123", "18446744073709551616", "99999999999999999999", "1" * 21, "7656119800000000x",
                    "1 --stop", "1\n", " 1", "-1", "1.5", 76561198000000003, None, "\u0661\u0662"):
            self.assertFalse(self.cli.steam_id_ok(bad), bad)

    def test_loginusers_most_recent_user(self):
        self.assertEqual(self.cli.loginusers_steam_id(LOGINUSERS), "76561198000000003", "MostRecent, newest Timestamp, any key case")
        one = '"users" { "76561198000000002" { "MostRecent" "1" } "76561198000000004" { "MostRecent" "0" } }'
        self.assertEqual(self.cli.loginusers_steam_id(one), "76561198000000002", "no Timestamp needed")
        self.assertEqual(self.cli.loginusers_steam_id('"Users"\r\n{\r\n"5"\r\n{\r\n"MostRecent" "1"\r\n}\r\n}\r\n'), "5")
        for text in (None, "", "garbage", '"users" { "76561198000000003" { "MostRecent" "1" }', '"users" "x"',
                     '"users" { "76561198000000003" { "MostRecent" "0" } }', '"users" { "0765" { "MostRecent" "1" } }',
                     '"users" { "76561198000000003" "1" }', '"other" { "76561198000000003" { "MostRecent" "1" } }',
                     '"users" { "76561198000000003" { "MostRecent" "1" } } }', '"users" { "a" "b" "c" }',
                     '"users" ' + "{ " * 40 + "}" * 40):
            self.assertIsNone(self.cli.loginusers_steam_id(text), text)
        vdf = lua_to_py(self.cli.parse_vdf(LOGINUSERS))
        self.assertEqual(vdf["users"]["76561198000000003"]["PersonaName"], 'Me "the" {player}')

    def test_listen_and_setup_get_the_steam_id(self):
        cli, sid = self.cli, "76561198000000003"
        self.assertEqual(lua_to_py(cli.listen_args(4242, sid)), ["listen", "--watch-pid", "4242", "--steam-id", sid])
        for bad in (None, "", "0123", "1 --stop", 76561198000000003, "1" * 21):
            self.assertEqual(lua_to_py(cli.listen_args(4242, bad)), ["listen", "--watch-pid", "4242"], "left out, never fatal")
        script = ps_decode(cli.runtime_setup_spawn_command("C:\\b\\r.ps1", "C:\\d.exe", "restore", "C:\\j", "C:\\o", "C:\\e", 4242, sid))
        self.assertIn(f'"-ListenWatchPid" "4242" "-ListenSteamId" "{sid}"', script)
        for bad in ("1 & calc", "x", None):
            script = ps_decode(cli.runtime_setup_spawn_command("C:\\b\\r.ps1", "C:\\d.exe", "restore", "C:\\j", "C:\\o", "C:\\e", 4242, bad))
            self.assertNotIn("-ListenSteamId", script)
        script = ps_decode(cli.runtime_setup_spawn_command("C:\\b\\r.ps1", "C:\\d.exe", "restore", "C:\\j", "C:\\o", "C:\\e", None, sid))
        self.assertNotIn("-ListenSteamId", script, "only with a listener to restart")

    def test_accounts_prefer_arguments(self):
        cli, sid, p = self.cli, "76561198000000003", "1946d051-30a5-4323-821f-72c3e3b3e528"
        self.assertEqual(lua_to_py(cli.prefer_args(1843, p, sid)), ["accounts", "prefer", "1843", p, "--steam-id", sid])
        self.assertEqual(lua_to_py(cli.prefer_args("1843", p)), ["accounts", "prefer", "1843", p])
        self.assertEqual(lua_to_py(cli.prefer_args(1843, None, sid)), ["accounts", "prefer", "1843", "--clear", "--steam-id", sid])
        self.assertEqual(lua_to_py(cli.prefer_args(1843, p, "bad id")), ["accounts", "prefer", "1843", p])
        for bad in (0, -1, 1.5, "1843 --clear", "x", 2 ** 31, None):
            self.assertRaises(Exception, cli.prefer_args, bad, p, sid)
        for bad in ("", "--clear", "-x", "a b", "a&b", 'a"b', "p\u00e9", "x" * 65, 42):
            self.assertRaises(Exception, cli.prefer_args, 1843, bad, sid)
        self.assertEqual(lua_to_py(cli.prefer_list_args(sid)), ["accounts", "prefer", "--list", "--steam-id", sid, "--json"])
        self.assertEqual(lua_to_py(cli.prefer_list_args(None)), ["accounts", "prefer", "--list", "--json"])

    def test_accounts_prefer_list_answers(self):
        p, q = "1946d051-30a5-4323-821f-72c3e3b3e528", "00000000-1111-2222-3333-444444444444"
        want = {1843: p, 635: q}
        for data in ([{"product_id": 1843, "profile_id": p}, {"product_id": "635", "profile_id": q}],
                     {"1843": p, "635": q}, {"1843": {"profile_id": p}, "635": {"profile_id": q}},
                     {"ok": True, "preferences": [{"product_id": 1843, "profile_id": p}, {"product_id": 635, "profile_id": q}]},
                     {"ok": True, "steam_id": "76561198000000003", "preferences": {"1843": p, "635": q}}):
            self.assertEqual(lua_to_py(self.cli.prefer_list(py_to_lua(self.lua, data))), want, data)
        # Malformed pairs are dropped; an error or a non-table is no answer at all.
        bad = [{"product_id": 0, "profile_id": p}, {"product_id": 1843, "profile_id": "a b"}, {"product_id": "x", "profile_id": p}, "junk",
               {"product_id": 635, "profile_id": q}]
        self.assertEqual(lua_to_py(self.cli.prefer_list(py_to_lua(self.lua, bad))), {635: q})
        self.assertFalse(lua_to_py(self.cli.prefer_list(py_to_lua(self.lua, {"ok": True, "preferences": []}))))
        self.assertIsNone(self.cli.prefer_list(py_to_lua(self.lua, {"ok": False, "error": {"message": "x"}})))
        for data in (None, "x", 3):
            self.assertIsNone(self.cli.prefer_list(data))


class ListenerLua(FakeSpawns):
    """The dormant listener (`daisy-daemon listen`): runs only while Replace Ubisoft Connect is on AND an account is
    signed in; started / stopped on load, unload, the switch and sign-in / remove, never polled. (No FFI here: Steam's
    PID comes from the PowerShell fallback, starts from Start-Process, stops through cmd.exe.)"""

    FIRST_PID = 9000
    STEAM_PID = 4242
    P1, P2 = "1111aaaa-0000-0000-0000-000000000001", "2222bbbb-0000-0000-0000-000000000002"

    def setUp(self):
        super().setUp()
        self.active, self.accounts, self.steam = False, [], str(self.STEAM_PID)
        self.listening, self.stop_scripts = False, []  # what `listen --status` reports; the stops run
        self.serving = None  # `listen --status` while listening: None → "dormant", else e.g. "active 720"
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        self.exe = Path(d.name) / "daisy-daemon.exe"
        self.exe.write_bytes(b"")

    def exec_fn(self, cmd):
        script = ps_decode(cmd)
        if ps_args("listen", "--stop") in script:  # run_wait_command: `listen --stop`, waited for at most 2 s
            self.calls.append(cmd)
            self.stop_scripts.append(script)
            self.listening = False
            return "exit 0\r\n"
        if " --watch-pid " in script:
            self.listening = True
        return super().exec_fn(cmd)

    def answer(self, cmd):
        script = ps_decode(cmd)
        if "Win32_Process" in script:
            return self.steam + "\r\n" if self.steam else ""
        if cmd.endswith(' listen --status"'):
            return "2026-12-08T02:54:04Z  INFO daisy_daemon: listen\r\n" + ((self.serving or "dormant") if self.listening else "not running") + "\r\n"
        if cmd.endswith(' setup --status --json"'):
            return setup_status_output(self.active)
        if cmd.endswith(' accounts --json"'):
            return json.dumps([{"profile_id": p, "display_name": p, "default": i == 0} for i, p in enumerate(self.accounts)])
        if " accounts remove " in cmd:
            self.accounts.remove(cmd.rstrip('"').split()[-1])
        return ""

    def start(self, loginusers=None):
        """Loads main.lua; `loginusers`: the text of <Steam>\\config\\loginusers.vdf (the plugin then sits in Steam's
        folder the way Millennium installs it)."""
        def prepare(lua):
            if loginusers is not None:
                (self.steam_dir / "config").mkdir(parents=True)
                (self.steam_dir / "config" / "loginusers.vdf").write_text(loginusers, encoding="utf-8")
        lua, g, mocks, bdir = self.load(self.exec_fn, {"daemon_path": str(self.exe)}, plugin_version="0.1.0",
                                        prepare=prepare, steam_layout=loginusers is not None)
        (bdir / "runtime_setup.ps1").write_text("# stand-in")
        self.mocks = mocks
        return g

    def starts(self):
        return [s for s in self.spawns if "-ArgumentList 'listen --watch-pid " in s]

    def stops(self):
        return self.stop_scripts

    def asked(self, what):
        return sum(c.endswith(f' {what}"') for c in self.calls)

    def test_load_starts_it_only_when_on_and_signed_in(self):
        for active in (False, True):
            for n in (0, 1, 2):
                with self.subTest(active=active, accounts=n):
                    self.setUp()
                    self.active, self.accounts = active, [self.P1, self.P2][:n]
                    self.start()
                    want = active and n > 0
                    self.assertEqual(len(self.starts()), 1 if want else 0)
                    self.assertEqual(self.stops(), [], "loading never stops anything")
                    self.assertEqual(self.asked("setup --status --json"), 1)
                    self.assertEqual(self.asked("accounts --json"), 1 if active else 0, "switch off: nothing else asked")
                    if want:
                        s = self.starts()[0]
                        self.assertIn(ps_args("listen", "--watch-pid", self.STEAM_PID), s)
                        self.assertIn("-WindowStyle Hidden", s)
                        self.assertIn(self.ps_path(self.exe), s)
                    self.plugin.on_unload()
                    self.assertEqual(len(self.stops()), 1 if want else 0, "unload stops only a listener it started")
                    self.tmp.cleanup()

    @staticmethod
    def ps_path(p):
        return "'" + str(p).replace("'", "''") + "'"

    def test_the_steam_user_goes_to_listen(self):
        me, other = "76561198000000003", "76561198000000009"
        self.active, self.accounts = True, [self.P1]
        g = self.start(loginusers=LOGINUSERS)
        self.assertEqual(len(self.starts()), 1)
        self.assertIn(ps_args("listen", "--watch-pid", self.STEAM_PID, "--steam-id", me), self.starts()[0],
                      "the most recent user in loginusers.vdf")
        # The frontend reports the same user: nothing to do.
        r = self.j(g.SetSteamUser(self.lua_table(steam_id=me)))
        self.assertEqual((r["ok"], r["listener_restarted"]), (True, False))
        self.assertEqual((len(self.starts()), len(self.stops())), (1, 0))
        # Another user (Steam switched accounts): the dormant listener starts again for them.
        r = self.j(g.SetSteamUser(self.lua_table(steam_id=other)))
        self.assertTrue(r["listener_restarted"])
        self.assertEqual((len(self.starts()), len(self.stops())), (2, 1))
        self.assertIn(f" --steam-id {other}'", self.starts()[-1])
        # One serving a game is never stopped under it.
        self.serving = "active 1843"
        r = self.j(g.SetSteamUser(self.lua_table(steam_id=me)))
        self.assertEqual((r["ok"], r["listener_restarted"]), (True, False))
        self.assertEqual((len(self.starts()), len(self.stops())), (2, 1))
        self.serving = None
        # Switching Replace Ubisoft Connect off hands the script the SteamID with the PID (the frontend's, now).
        self.j(g.SetRuntimeEnabled(self.lua_table(enabled=False)))
        self.assertIn(f'"-ListenWatchPid" "{self.STEAM_PID}" "-ListenSteamId" "{me}"', self.spawns[-1])
        # Bad ids are refused and change nothing.
        for bad in ("", "0", "abc", "1" * 21, "1 --stop", 76561198000000003, None):
            self.assertFalse(self.j(g.SetSteamUser(self.lua_table(steam_id=bad)))["ok"], bad)

    def test_no_steam_user_means_no_steam_id(self):
        # No readable loginusers.vdf (missing, malformed, nobody MostRecent) and no frontend: `listen` without --steam-id.
        for text in (None, '"users" { "76561198000000003" { "MostRecent" "1" }', '"users" { "76561198000000003" { "MostRecent" "0" } }',
                     '"users" { "0123" { "MostRecent" "1" } }'):
            with self.subTest(text=text):
                self.setUp()
                self.active, self.accounts = True, [self.P1]
                self.start(loginusers=text)
                self.assertEqual(len(self.starts()), 1, "never blocked by a missing SteamID")
                self.assertNotIn("--steam-id", self.starts()[0])
                self.plugin.on_unload()
                self.tmp.cleanup()

    def test_nothing_without_steam_or_a_status(self):
        self.active, self.accounts, self.steam = True, [self.P1], ""
        self.start()
        self.assertEqual(self.starts(), [])
        self.assertTrue(any("Steam's process wasn't found" in m for lvl, m in self.mocks.logs if lvl == "warn"))
        self.tmp.cleanup()
        # A status daisy-daemon can't read counts as off.
        self.setUp()
        self.accounts = [self.P1]
        self.answer = lambda cmd: "error: unknown command\r\n"
        self.start()
        self.assertEqual(self.starts(), [])

    def test_the_switch(self):
        self.active, self.accounts = True, [self.P1]
        g = self.start()
        self.assertEqual(len(self.starts()), 1)
        # Off: stopped at once, before the administrator step has even run.
        r = self.j(g.SetRuntimeEnabled(self.lua_table(enabled=False)))
        self.assertEqual(r["action"], "restore")
        self.assertEqual(len(self.stops()), 1)
        self.assertIn(ps_args("listen", "--stop"), self.stops()[0])
        self.assertIn(".WaitForExit(2000)", self.stops()[0], "never waits long (Steam may be shutting down)")
        self.assertIn("Start-Process", ps_decode(self.calls[-1]))
        self.assertIn(ps_args("listen", "--stop"), ps_decode(self.calls[-2]), "stopped before the restore step is started")
        # The script gets Steam's PID, to start the listener again itself if the restore doesn't happen.
        self.assertIn("-ListenWatchPid", self.spawns[-1])
        self.assertIn(str(self.STEAM_PID), self.spawns[-1])
        self.job_file(action="restore", state="finished", exit_code=0)
        self.active = False
        self.assertTrue(self.finish()["succeeded"])
        self.assertEqual((len(self.starts()), len(self.stops())), (1, 1), "off and stopped: nothing more")
        # On again: nothing until setup has succeeded, then started.
        self.j(g.SetRuntimeEnabled(self.lua_table(enabled=True)))
        self.assertEqual(len(self.starts()), 1)
        self.job_file(action="enable", state="finished", exit_code=0)
        self.active = True
        self.assertTrue(self.finish()["succeeded"])
        self.assertEqual(len(self.starts()), 2)
        # Off, but the UAC prompt is declined: it stays on, so the listener comes back.
        self.j(g.SetRuntimeEnabled(self.lua_table(enabled=False)))
        self.assertEqual(len(self.stops()), 2)
        self.job_file(action="restore", state="cancelled")
        self.assertTrue(self.finish()["cancelled"])
        self.assertEqual(len(self.starts()), 3)
        # A failed enable while it was off starts nothing.
        self.j(g.SetRuntimeEnabled(self.lua_table(enabled=False)))
        self.job_file(action="restore", state="finished", exit_code=0)
        self.active = False
        self.finish()
        self.j(g.SetRuntimeEnabled(self.lua_table(enabled=True)))
        self.job_file(action="enable", state="finished", exit_code=5)
        self.assertFalse(self.finish()["succeeded"])
        self.assertEqual(len(self.starts()), 3)

    def test_reconciled_with_listen_status(self):
        # One already runs (an earlier VM of this plugin started it): not started twice, but stopped on unload.
        self.active, self.accounts, self.listening = True, [self.P1], True
        g = self.start()
        self.assertEqual(self.starts(), [])
        self.assertEqual(self.asked("listen --status"), 1)
        # It exited on its own: the next event starts it again.
        self.listening = False
        self.sign_in(g, self.P2)
        self.assertEqual(len(self.starts()), 1)
        self.plugin.on_unload()
        self.assertEqual(len(self.stops()), 1)
        self.tmp.cleanup()
        # A stray one while it isn't wanted (switch off) is stopped at the next event.
        self.setUp()
        self.accounts, self.listening = [self.P1], True
        g = self.start()
        self.assertEqual((self.starts(), self.stops()), ([], []), "loading only starts")
        self.j(g.SetRuntimeEnabled(self.lua_table(enabled=True)))
        self.job_file(action="enable", state="finished", exit_code=4)
        self.assertFalse(self.finish()["succeeded"])
        self.assertEqual((len(self.starts()), len(self.stops())), (0, 1))
        self.assertFalse(self.listening)

    def test_without_a_listener_the_switch_off_hands_the_script_no_pid(self):
        self.active = True
        g = self.start()
        self.j(g.SetRuntimeEnabled(self.lua_table(enabled=False)))
        self.assertNotIn("-ListenWatchPid", self.spawns[-1])
        self.assertEqual(len(self.stops()), 1, "turning off always stops")

    def test_turning_it_on_with_nobody_signed_in_starts_nothing(self):
        g = self.start()
        self.j(g.SetRuntimeEnabled(self.lua_table(enabled=True)))
        self.job_file(action="enable", state="finished", exit_code=0)
        self.active = True
        self.assertTrue(self.finish()["succeeded"])
        self.assertEqual((self.starts(), self.stops()), ([], []))

    def sign_in(self, g, profile_id):
        self.assertTrue(self.j(g.AddAccount())["ok"])
        if profile_id:
            self.accounts.append(profile_id)
        self.alive.clear()  # the sign-in window closed
        return self.j(g.GetLoginStatus())

    def test_accounts(self):
        self.active = True
        g = self.start()
        self.assertEqual(self.starts(), [], "on, but nobody signed in")
        self.assertFalse(self.sign_in(g, None)["added"])
        self.assertEqual(self.starts(), [], "the window closed without a sign-in")
        self.assertEqual([a["profile_id"] for a in self.sign_in(g, self.P1)["added"]], [self.P1])
        self.assertEqual(len(self.starts()), 1, "first account signed in: started")
        self.sign_in(g, self.P2)
        self.assertEqual(len(self.starts()), 1, "already running")
        self.assertTrue(self.j(g.RemoveAccount(self.lua_table(profile_id=self.P1)))["ok"])
        self.assertEqual(self.stops(), [], "one account is left")
        self.assertTrue(self.j(g.RemoveAccount(self.lua_table(profile_id=self.P2)))["ok"])
        self.assertEqual(len(self.stops()), 1, "last account removed: stopped")
        self.plugin.on_unload()
        self.assertEqual(len(self.stops()), 1, "already stopped")

    def test_signing_in_while_the_switch_is_off_starts_nothing(self):
        g = self.start()
        self.sign_in(g, self.P1)
        self.assertEqual(self.starts(), [])
        self.assertTrue(self.j(g.RemoveAccount(self.lua_table(profile_id=self.P1)))["ok"])
        self.plugin.on_unload()
        self.assertEqual(self.starts(), [])

    def job_file(self, **job):
        (self.bdir / "data").mkdir(exist_ok=True)
        (self.bdir / "data" / "runtime-job.json").write_text(json.dumps(job))

    def finish(self):
        self.alive.clear()
        return self.j(self.g.GetRuntimeJobStatus())

    def test_cli_helpers(self):
        cli = new_lua().eval('require("daisy_cli")')
        self.assertEqual(lua_to_py(cli.listen_args(4242)), ["listen", "--watch-pid", "4242"])
        self.assertEqual(lua_to_py(cli.listen_args("4242")), ["listen", "--watch-pid", "4242"])
        for bad in (0, -1, 1.5, "x", "4242 --stop", 2 ** 32, None):
            self.assertRaises(Exception, cli.listen_args, bad)
        self.assertEqual(lua_to_py(cli.listen_stop_args()), ["listen", "--stop"])
        for text, want in (("dormant", "dormant"), (" Dormant \r\n", "dormant"), ("active 3352", "active"),
                           ("paused 1234", "paused"), ("not running", "not running"),
                           ("2026-12-08T02:54:04Z  INFO daisy_daemon: listen\r\nactive 720\r\n", "active"),
                           ("error: unexpected argument '--status'", None), ("", None), (None, None),
                           ("paused x", None), ("active", None), ("dormant yes", None),
                           ("paused", "paused"), (" PAUSED \r\n", "paused"), ("paused 12,34", "paused"), ("paused 1,2,3", "paused"),
                           ("paused 12,", None), ("paused ,12", None), ("paused 12,,34", None), ("paused 12,x", None),
                           ("paused 12, 34", None), ("paused,12", None)):
            self.assertEqual(cli.listen_state(text), want, text)
        for text, want in (("exit 0\r\n", 0), ("exit 3", 3), ("exit -1", -1), ("timeout 4242", None), ("", None)):
            self.assertEqual(cli.run_wait_exit_code(text), want, text)
        script = ps_decode(cli.runtime_setup_spawn_command("C:\\b\\runtime_setup.ps1", "C:\\d.exe", "restore", "C:\\j", "C:\\o", "C:\\e", 4242))
        self.assertIn('"-ListenWatchPid" "4242"', script)
        self.assertNotIn("-ListenWatchPid", ps_decode(cli.runtime_setup_spawn_command("C:\\b\\r.ps1", "C:\\d.exe", "restore", "C:\\j", "C:\\o", "C:\\e")))
        self.assertRaises(Exception, cli.runtime_setup_spawn_command, "C:\\r.ps1", "C:\\d.exe", "enable", "C:\\j", "C:\\o", "C:\\e", 4242)
        self.assertRaises(Exception, cli.runtime_setup_spawn_command, "C:\\r.ps1", "C:\\d.exe", "restore", "C:\\j", "C:\\o", "C:\\e", "1 & calc")
        for active, n, want in ((True, 1, True), (True, 0, False), (False, 3, False), (None, 1, False), (True, None, False)):
            self.assertEqual(cli.listener_wanted(active, n), want, (active, n))
        for bad in ("steam.exe; calc", "a'b", "", "-x"):
            self.assertRaises(Exception, cli.ancestor_command, bad)
        # The fallback walks up from PowerShell: PowerShell → cmd.exe → this python.exe.
        out = real_exec(cli.ancestor_command("python.exe")).split()
        self.assertEqual(out, [str(os.getpid())])
        self.assertEqual(real_exec(cli.ancestor_command("steam-not-here.exe")).strip(), "")


FAKE_DAEMON_CS = r"""
using System; using System.IO;
public static class FakeDaemon {
    public static int Main(string[] args) {
        File.WriteAllText(Environment.GetEnvironmentVariable("FAKE_DAEMON_ARGS"), string.Join("|", args));
        System.Threading.Thread.Sleep(int.Parse(Environment.GetEnvironmentVariable("FAKE_DAEMON_SLEEP_MS") ?? "0"));
        return int.Parse(Environment.GetEnvironmentVariable("FAKE_DAEMON_EXIT") ?? "0");
    }
}
"""


class RuntimeSetupScript(unittest.TestCase):
    """The real runtime_setup.ps1, with a compiled stand-in daisy-daemon and no UAC prompt (DAISY_RUNTIME_SETUP_TEST)."""

    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.dir = Path(cls.tmp.name) / "it's & co (x86)"  # a quote, an ampersand and parentheses in the path
        cls.dir.mkdir()
        cls.exe = cls.dir / "daisy-daemon.exe"
        src = Path(cls.tmp.name) / "fake.cs"
        src.write_text(FAKE_DAEMON_CS)
        # (-Command folds trailing arguments into the command text, so the paths go in through the environment.)
        p = subprocess.run(PS + ["-Command", "Add-Type -TypeDefinition ([IO.File]::ReadAllText($env:FAKE_SRC)) -OutputAssembly $env:FAKE_EXE -OutputType ConsoleApplication"],
                           capture_output=True, text=True, timeout=120, env={**os.environ, "FAKE_SRC": str(src), "FAKE_EXE": str(cls.exe)})
        assert cls.exe.exists(), p.stderr

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def run_script(self, action, exit_code=0, daemon=None, sleep_ms=0, listen=None, steam_id=None):
        tag = f"{action}-{exit_code}" + (f"-listen{abs(hash((listen, steam_id)))}" if listen else "")
        job = self.dir / "data" / f"runtime-job-{tag}.json"
        args_file = self.dir / f"args-{tag}.txt"
        env = {**os.environ, "DAISY_RUNTIME_SETUP_TEST": "1", "FAKE_DAEMON_ARGS": str(args_file),
               "FAKE_DAEMON_EXIT": str(exit_code), "FAKE_DAEMON_SLEEP_MS": str(sleep_ms)}
        extra = (["-ListenWatchPid", listen] if listen else []) + (["-ListenSteamId", steam_id] if steam_id else [])
        p = subprocess.run(PS + ["-File", str(RUNTIME_SETUP), "-Daemon", str(daemon or self.exe), "-Action", action, "-JobFile", str(job)] + extra,
                           capture_output=True, text=True, timeout=120, env=env)
        self.args_file = args_file
        result = json.loads(job.read_text(encoding="utf-8-sig")) if job.exists() else None
        return p, result, (args_file.read_text() if args_file.exists() else None)

    def args_after(self, seconds, until=None):
        """The stand-in's last arguments once `until` shows up (or `seconds` have passed)."""
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            text = self.args_file.read_text() if self.args_file.exists() else None
            if until is not None and text == until:
                return text
            time.sleep(0.1)
        return self.args_file.read_text() if self.args_file.exists() else None

    def test_a_restore_that_doesnt_happen_brings_the_listener_back(self):
        # A failed restore: still on, so the script starts `listen --watch-pid` again (nobody needs to poll).
        p, job, args = self.run_script("restore", exit_code=3, listen="4242")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(job["state"], "finished")
        self.assertEqual(self.args_after(20, until="listen|--watch-pid|4242"), "listen|--watch-pid|4242")
        # A restore that happened: no listener.
        p, job, args = self.run_script("restore", exit_code=0, listen="4243")
        self.assertEqual(job["exit_code"], 0)
        self.assertEqual(self.args_after(2), "setup|--restore|--json")
        # Turning it on never starts one from here; a malformed PID is refused before anything runs.
        p, job, args = self.run_script("enable", exit_code=3, listen="4244")
        self.assertEqual(self.args_after(2), "setup|--json")
        p, job, args = self.run_script("restore", exit_code=3, listen="1;calc")
        self.assertNotEqual(p.returncode, 0)
        self.assertIsNone(job)
        self.assertIsNone(args)

    def test_the_restarted_listener_keeps_the_steam_id(self):
        sid = "76561198000000003"
        p, job, args = self.run_script("restore", exit_code=3, listen="4245", steam_id=sid)
        self.assertEqual(p.returncode, 0, p.stderr)
        want = f"listen|--watch-pid|4245|--steam-id|{sid}"
        self.assertEqual(self.args_after(20, until=want), want)
        for bad in ("1;calc", "0123", "1" * 21):
            p, job, args = self.run_script("restore", exit_code=3, listen="4246", steam_id=bad)
            self.assertNotEqual(p.returncode, 0, bad)
            self.assertIsNone(job, bad)
            self.assertIsNone(args, bad)

    def test_enable_runs_setup_and_records_the_exit_code(self):
        p, job, args = self.run_script("enable")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(args, "setup|--json")
        self.assertEqual((job["action"], job["state"], job["exit_code"]), ("enable", "finished", 0))

    def test_restore_and_a_failing_setup(self):
        p, job, args = self.run_script("restore", exit_code=3)
        self.assertEqual(args, "setup|--restore|--json")
        self.assertEqual((job["action"], job["state"], job["exit_code"]), ("restore", "finished", 3))

    def test_running_is_reported_while_setup_runs(self):
        import threading
        out = {}
        t = threading.Thread(target=lambda: out.update(zip(("p", "job", "args"), self.run_script("enable", exit_code=0, sleep_ms=4000))))
        t.start()
        job = self.dir / "data" / "runtime-job-enable-0.json"
        seen = set()
        deadline = time.monotonic() + 60
        while t.is_alive() and time.monotonic() < deadline:
            try:
                seen.add(json.loads(job.read_text(encoding="utf-8-sig"))["state"])
            except (OSError, ValueError, KeyError):
                pass
            time.sleep(0.1)
        t.join()
        self.assertIn("running", seen)
        self.assertEqual(out["job"]["state"], "finished")

    def test_the_detached_spawn_command_end_to_end(self):
        """daisy_cli's command, run by cmd.exe like Millennium's utils.exec, from a folder with ' & ( ) in its name."""
        cli = new_lua().eval('require("daisy_cli")')
        data = self.dir / "spawned"
        data.mkdir(exist_ok=True)
        job, args_file = data / "runtime-job.json", data / "args.txt"
        cmd = cli.runtime_setup_spawn_command(str(RUNTIME_SETUP), str(self.exe), "restore", str(job), str(data / "o.log"), str(data / "e.log"))
        self.assertRaises(Exception, cli.runtime_setup_spawn_command, str(RUNTIME_SETUP), str(self.exe), "enable; calc", str(job), "o", "e")
        env = {**os.environ, "DAISY_RUNTIME_SETUP_TEST": "1", "FAKE_DAEMON_ARGS": str(args_file), "FAKE_DAEMON_EXIT": "0"}
        out = subprocess.run(f'{os.environ.get("COMSPEC", "cmd.exe")} /c {cmd}', capture_output=True, text=True, timeout=60, env=env).stdout
        pid, _ = cli.parse_pid_start(out)
        self.assertIsNotNone(pid, out)
        self.addCleanup(wait_for_exit, pid)  # the detached cmd.exe holds its log files until it exits
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            try:
                if json.loads(job.read_text(encoding="utf-8-sig"))["state"] == "finished":
                    break
            except (OSError, ValueError, KeyError):
                pass
            time.sleep(0.2)
        result = json.loads(job.read_text(encoding="utf-8-sig"))
        self.assertEqual((result["action"], result["state"], result["exit_code"]), ("restore", "finished", 0))
        self.assertEqual(args_file.read_text(), "setup|--restore|--json")

    def test_a_missing_daemon_and_an_unknown_action(self):
        p, job, args = self.run_script("enable", daemon=self.dir / "nope.exe")
        self.assertEqual((p.returncode, job["state"], args), (1, "error", None))
        self.assertIn("isn't at", job["error"])
        p, job, args = self.run_script("enable; calc")
        self.assertNotEqual(p.returncode, 0)
        self.assertIsNone(job, "-Action is one of two words, or nothing runs")
        self.assertIsNone(args)

    def test_a_declined_uac_prompt_is_cancelled_in_any_language(self):
        r = ps_json_script(RUNTIME_SETUP, """
            $c = New-Object ComponentModel.Win32Exception 1223
            $wrapped = New-Object Management.Automation.MethodInvocationException 'Exception calling "Start"', $c
            $other = New-Object ComponentModel.Win32Exception 2
            @{ c = (Get-DaisyStartFailure $c).state; w = (Get-DaisyStartFailure $wrapped).state;
               o = Get-DaisyStartFailure $other; r = (Get-DaisyStartFailure (New-Object InvalidOperationException 'x')).state;
               e = Get-DaisySetupArguments 'enable'; s = Get-DaisySetupArguments 'restore' } | ConvertTo-Json -Compress""")
        self.assertEqual((r["c"], r["w"], r["r"]), ("cancelled", "cancelled", "error"))
        self.assertEqual(r["o"]["state"], "error")
        self.assertTrue(r["o"]["error"])
        self.assertEqual((r["e"], r["s"]), ("setup --json", "setup --restore --json"))


def wait_for_exit(pid, timeout_ms=30000):
    """Wait for process `pid` (not a child of ours) to exit."""
    import ctypes
    k32 = ctypes.windll.kernel32
    h = k32.OpenProcess(0x00100000, False, pid)  # SYNCHRONIZE
    if h:
        k32.WaitForSingleObject(h, timeout_ms)
        k32.CloseHandle(h)


def ps_json_script(script, body):
    """Like ps_json, for another script that supports -LibraryOnly."""
    p = subprocess.run(PS + ["-Command", f". '{script}' -LibraryOnly\n{body}"], capture_output=True, text=True, timeout=120)
    if p.returncode:
        raise AssertionError(p.stderr or p.stdout)
    return json.loads(p.stdout)


# ── Release packaging and self-update ───────────────────────────────────────────────────────────────────────────────

PLUGIN = BACKEND.parent
REPO = PLUGIN.parent.parent
UPDATER = BACKEND / "updater.ps1"
PS = ["powershell.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass"]
API_PATH = "/repos/spiiritual/daisy/releases/latest"
PING = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32" / "PING.EXE"
UPDATER_TEST_ENV = {**os.environ, "DAISY_UPDATER_TEST": "1"}  # updater.ps1 ignores -TestApiUrl without it


def ps_json(body):
    """Run PowerShell `body` (with updater.ps1's functions loaded) and parse the JSON it prints."""
    script = f". '{UPDATER}' -LibraryOnly\n{body}"
    p = subprocess.run(PS + ["-Command", script], capture_output=True, text=True, timeout=120)
    if p.returncode:
        raise AssertionError(p.stderr or p.stdout)
    return json.loads(p.stdout)


def release_zip(version, extra=None, manifest_version=None):
    """A release zip like package.ps1's (small stand-in files), plus `extra` {entry name: data}."""
    import io, zipfile
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("plugin.json", json.dumps({"name": "daisy", "version": manifest_version or version}))
        z.writestr("backend/main.lua", f"-- main v{version}")
        z.writestr(".millennium/Dist/index.js", f"// v{version}")
        z.writestr("bin/daisy-daemon.exe", f"NEW DAEMON {version}")
        z.writestr("bin/daisy-app.exe", f"NEW APP {version}")
        for name, data in (extra or {}).items():
            z.writestr(zipfile.ZipInfo(name), data)
    return buf.getvalue()


class ReleaseServer:
    """A stand-in for the GitHub API and release downloads on 127.0.0.1 (the zip comes through a 302, like GitHub's)."""

    def __init__(self, test):
        import http.server, threading
        self.routes, self.hits = {}, []
        server = self

        class H(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                server.hits.append(self.path)
                status, headers, body = server.routes.get(self.path, (404, {}, b'{"message":"Not Found"}'))
                self.send_response(status)
                for k, v in headers.items():
                    self.send_header(k, v)
                if callable(body):  # writes its own (slow) body; Content-Length is in `headers`
                    self.end_headers()
                    try:
                        body(self.wfile)
                    except OSError:
                        pass  # the client gave up, as it should
                    return
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *a):
                pass

        self.srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()
        test.addCleanup(self.srv.server_close)
        test.addCleanup(self.srv.shutdown)
        self.base = f"http://127.0.0.1:{self.srv.server_address[1]}"
        self.api = self.base + API_PATH

    def release(self, version, zip_bytes, sha_text=None, tag=None, zip_url=None, prerelease=False, name=None):
        """Publish `version` as the latest release (and at /releases/tags/v<version>), its zip named `name`
        (default: package.ps1's daisy-v<version>.zip)."""
        import hashlib
        name = name or f"daisy-v{version}.zip"
        sha = sha_text if sha_text is not None else f"{hashlib.sha256(zip_bytes).hexdigest()}  {name}\n"
        self.routes[f"/spiiritual/daisy/releases/download/v{version}/{name}"] = (302, {"Location": f"/cdn/{name}"}, b"")
        self.routes[f"/cdn/{name}"] = (200, {"Content-Type": "application/zip"}, zip_bytes)
        self.routes[f"/spiiritual/daisy/releases/download/v{version}/{name}.sha256"] = (200, {}, sha.encode())
        body = (200, {"Content-Type": "application/json"}, json.dumps({
            "tag_name": tag or f"v{version}", "draft": False, "prerelease": prerelease,
            "assets": [
                {"name": name, "size": len(zip_bytes),
                 "browser_download_url": zip_url or f"{self.base}/spiiritual/daisy/releases/download/v{version}/{name}"},
                {"name": name + ".sha256",
                 "browser_download_url": f"{self.base}/spiiritual/daisy/releases/download/v{version}/{name}.sha256"},
            ]}).encode())
        self.routes[API_PATH] = body
        self.routes[f"/repos/spiiritual/daisy/releases/tags/v{version}"] = body

    def millennium(self, version, zip_bytes, sha_text=None, digest=None, zip_url=None, prerelease=False):
        """Publish Millennium `version` as SteamClientHomebrew/Millennium's latest release, named and laid out like the
        real one (millennium-v<ver>-windows-x86_64.zip + .sha256, GitHub's sha256: digest), at <api>/millennium."""
        import hashlib
        name = f"millennium-v{version}-windows-x86_64"
        dl = f"/SteamClientHomebrew/Millennium/releases/download/v{version}"
        hexsha = hashlib.sha256(zip_bytes).hexdigest()
        sha = sha_text if sha_text is not None else f"{hexsha}  {name}.zip\n"
        self.routes[f"{dl}/{name}.zip"] = (302, {"Location": f"/cdn/{name}.zip"}, b"")
        self.routes[f"/cdn/{name}.zip"] = (200, {"Content-Type": "application/zip"}, zip_bytes)
        self.routes[f"{dl}/{name}.sha256"] = (200, {}, sha.encode())
        self.routes[MILLENNIUM_API_PATH] = (200, {"Content-Type": "application/json"}, json.dumps({
            "tag_name": f"v{version}", "draft": False, "prerelease": prerelease,
            "assets": [
                {"name": f"{name}.installsize", "browser_download_url": f"{self.base}{dl}/{name}.installsize"},
                {"name": f"{name}.sha256", "browser_download_url": f"{self.base}{dl}/{name}.sha256",
                 "digest": "sha256:" + hashlib.sha256(sha.encode()).hexdigest()},
                {"name": f"{name}.zip", "size": len(zip_bytes), "digest": digest or f"sha256:{hexsha}",
                 "browser_download_url": zip_url or f"{self.base}{dl}/{name}.zip"},
            ]}).encode())


MILLENNIUM_API_PATH = "/repos/spiiritual/daisy/millennium/releases/latest"  # install.ps1's test stand-in: <api>/millennium
# The real millennium-v3.7.0-windows-x86_64.zip's entries (directories included), with small stand-in contents.
MILLENNIUM_FILES = {"wsock32.dll": b"MZ wsock32 proxy", "millennium/bin/millennium.luavm64.exe": b"MZ luavm",
                    "millennium/bin/millennium.crashhandler64.exe": b"MZ crashhandler",
                    "millennium/lib/millennium.hhx64.dll": b"MZ hhx64", "millennium/lib/millennium.dll": b"MZ millennium"}


def millennium_zip(drop=(), extra=None):
    """A zip laid out like Millennium's Windows release, without the `drop` entries, plus `extra` {entry name: data}."""
    import io, zipfile
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("wsock32.dll", MILLENNIUM_FILES["wsock32.dll"])
        for d in ("millennium/", "millennium/bin/", "millennium/lib/"):
            z.writestr(zipfile.ZipInfo(d), b"")
        for name, data in MILLENNIUM_FILES.items():
            if name != "wsock32.dll" and name not in drop:
                z.writestr(name, data)
        for name, data in (extra or {}).items():
            z.writestr(zipfile.ZipInfo(name), data)
    return buf.getvalue()


class SelfUpdateLibrary(unittest.TestCase):
    """updater.ps1's version, URL and zip-entry rules (its functions, dot-sourced)."""

    def test_leftovers_are_removed_or_put_back(self):
        # Remove-DaisyLeftovers (shared with install.ps1): an .old next to its file was a running .exe (removed); an
        # .old without its file is what an interrupted swap left (put back); backend\data\ is never touched.
        guid = "0123456789abcdef0123456789abcdef"
        files = {"bin/daisy-daemon.exe": "new", "bin/daisy-daemon.exe.old": "was running",
                 f"bin/daisy-daemon.exe.{guid}.old": "was running too",
                 "backend/main.lua.old": "the only copy", f"plugin.json.{guid}.old": "the only manifest",
                 "backend/data/state.json.old": "user data", "backend/data/avatars/p1.txt.old": "user data",
                 "notes.old.txt": "not an .old", "x.OLDER": "not an .old either"}
        with tempfile.TemporaryDirectory() as d:
            root = Path(d) / "daisy it's"
            for rel, text in files.items():
                (root / rel).parent.mkdir(parents=True, exist_ok=True)
                (root / rel).write_text(text)
            ps_json(f"Remove-DaisyLeftovers '{str(root).replace(chr(39), chr(39) * 2)}'; '[]'")
            after = {p.relative_to(root).as_posix(): p.read_text() for p in root.rglob("*") if p.is_file()}
        self.assertEqual(after, {"bin/daisy-daemon.exe": "new", "backend/main.lua": "the only copy", "plugin.json": "the only manifest",
                                 "backend/data/state.json.old": "user data", "backend/data/avatars/p1.txt.old": "user data",
                                 "notes.old.txt": "not an .old", "x.OLDER": "not an .old either"})

    def test_version_compare(self):
        pairs = [["0.1.0", "0.2.0"], ["0.2.0", "0.1.0"], ["0.10.0", "0.2.0"], ["0.2.0", "0.10.0"], ["v1.2.3", "1.2.3"],
                 ["1.0.0", "0.99.99"], ["2.0.0", "10.0.0"], ["v0.1.1", "v0.1.0"], ["1.2.3", "1.2.3"]]
        bad = ["1.2", "01.2.3", "1.2.3-beta", "v1.2.3.4", "V1.2.3", "x", "", " 1.2.3", "1.2.3 ", "1.-2.3"]
        r = ps_json(f"""
            $pairs = '{json.dumps(pairs)}' | ConvertFrom-Json
            $bad = '{json.dumps(bad)}' | ConvertFrom-Json
            @{{ cmp = @($pairs | ForEach-Object {{ Compare-DaisyVersion $_[0] $_[1] }});
               parsed = @($bad | ForEach-Object {{ $null -eq (ConvertTo-DaisyVersion $_) }});
               v = (ConvertTo-DaisyVersion 'v0.10.2') -join '.' }} | ConvertTo-Json -Compress""")
        self.assertEqual(r["cmp"], [-1, 1, 1, -1, 0, 1, -1, 1, 0])
        self.assertEqual(r["parsed"], [True] * len(bad), "none of these is a version")
        self.assertEqual(r["v"], "0.10.2")

    def test_where_downloads_may_come_from_and_zip_entries(self):
        asset_ok = ["https://github.com/spiiritual/daisy/releases/download/v0.2.0/daisy-v0.2.0.zip"]
        asset_bad = ["http://github.com/spiiritual/daisy/releases/download/v0.2.0/daisy-v0.2.0.zip",
                     "https://github.com/evil/daisy/releases/download/v0.2.0/daisy-v0.2.0.zip",
                     "https://github.com/spiiritual/daisy-fork/releases/download/x.zip",
                     "https://github.com.evil.net/spiiritual/daisy/releases/download/x.zip",
                     "https://github.com:8443/spiiritual/daisy/releases/download/x.zip",
                     "https://me@github.com/spiiritual/daisy/releases/download/x.zip",
                     "https://objects.githubusercontent.com/github-production-release-asset/x",
                     "https://github.com/spiiritual/daisy/releases/download/%2e%2e/%2e%2e/evil/x/releases/download/a.zip",
                     "https://github.com/spiiritual/daisy/releases/download/v0.2.0/daisy%2Dv0.2.0.zip",
                     "file:///C:/daisy.zip", "not a url"]
        redirect_ok = ["https://objects.githubusercontent.com/github-production-release-asset-2e65be/1?x=y",
                       "https://release-assets.githubusercontent.com/a", "https://github.com/spiiritual/daisy/x",
                       "https://Objects.GitHubUserContent.com/a"]
        redirect_bad = ["http://objects.githubusercontent.com/a", "https://evilgithubusercontent.com/a",
                        "https://githubusercontent.com.evil.net/a", "https://example.com/a", "https://objects.githubusercontent.com:444/a",
                        "https://raw.githubusercontent.com/someone/repo/main/daisy.zip", "https://gist.githubusercontent.com/a",
                        "https://evil.githubusercontent.com/a", "https://githubusercontent.com/a"]
        names_ok = ["plugin.json", "backend/main.lua", "bin/daisy-daemon.exe", ".millennium/Dist/index.js", "backend/",
                    "bin/console.exe", "backend/com10.lua", "backend/nul_handler.lua", "backend/auxiliary.lua"]
        names_bad = ["../evil.txt", "backend/../../evil.txt", "/etc/passwd", "C:/Windows/x.dll", "bin\\..\\x", "a/./b",
                     "backend/data/state.json", "BACKEND/Data/x", "backend/data", "backend/daisy.json", "x/con.", "x/y ", "", "a//b",
                     "backend/DAISY~1.JSO", "BACKEND/DATA~1/state.json", "bin/CON", "bin/con.txt", "NUL", "lpt1.log", "x/Com9.dll",
                     "aux .txt", "PRN/x.lua", "bin/CONOUT$", "backend/AUX.tar.gz"]
        everything = json.dumps({"a": asset_ok + asset_bad, "r": redirect_ok + redirect_bad, "n": names_ok + names_bad})
        r = ps_json(f"""
            $t = '{everything}' | ConvertFrom-Json
            @{{ a = @($t.a | ForEach-Object {{ Test-DaisyAssetUrl $_ }}); r = @($t.r | ForEach-Object {{ Test-DaisyRedirectUrl $_ }});
               n = @($t.n | ForEach-Object {{ Test-DaisyZipEntryName $_ }}) }} | ConvertTo-Json -Compress""")
        self.assertEqual(r["a"], [True] * len(asset_ok) + [False] * len(asset_bad))
        self.assertEqual(r["r"], [True] * len(redirect_ok) + [False] * len(redirect_bad))
        self.assertEqual(r["n"], [True] * len(names_ok) + [False] * len(names_bad))

    def test_a_stalled_or_trickling_download_times_out(self):
        server = ReleaseServer(self)

        def stall(w):  # headers and 10 bytes, then nothing
            w.write(b"x" * 10); w.flush(); time.sleep(8)

        def trickle(w):  # a byte every 0.3 s: never idle for long, never done
            for _ in range(40):
                w.write(b"x"); w.flush(); time.sleep(0.3)

        server.routes["/stall"] = (200, {"Content-Length": "100000"}, stall)
        server.routes["/trickle"] = (200, {"Content-Length": "100000"}, trickle)
        server.routes["/ok"] = (200, {}, b"y" * 200000)
        with tempfile.TemporaryDirectory() as d:
            r = ps_json(f"""
                $r = @{{}}
                foreach ($p in 'stall', 'trickle', 'ok') {{
                    $sw = [Diagnostics.Stopwatch]::StartNew()
                    try {{
                        Invoke-DaisyGet -Url ('{server.base}/' + $p) -OutFile (Join-Path '{d}' $p) -MaxBytes 1MB -TimeoutSec 2 -DeadlineSec 4 -FirstUrlOk {{ $true }}
                        $r[$p] = 'done'
                    }} catch {{ $r[$p] = $_.Exception.Message }}
                    $r[$p + '_s'] = $sw.Elapsed.TotalSeconds
                }}
                $r | ConvertTo-Json -Compress""")
        self.assertTrue(r["stall"].startswith("timed out downloading"), r)
        self.assertLess(r["stall_s"], 4, "the stalled read gave up after its 2 s")
        self.assertTrue(r["trickle"].startswith("timed out downloading"), r)
        self.assertGreaterEqual(r["trickle_s"], 3.5)
        self.assertLess(r["trickle_s"], 6, "the whole download's 4 s deadline")
        self.assertEqual(r["ok"], "done")

    def test_lua_version_check(self):
        cli = new_lua().eval('require("daisy_cli")')
        self.assertTrue(cli.version_ok("0.1.0") and cli.version_ok("10.20.30"))
        for bad in ("v0.1.0", "0.1", "0.1.0-beta", "0.1.0\n", None, 1):
            self.assertFalse(cli.version_ok(bad), bad)


class SelfUpdater(unittest.TestCase):
    """The real updater.ps1 against a local stand-in for GitHub (-TestApiUrl), on a fake installed plugin."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name) / "plugins" / "daisy"
        files = {
            "plugin.json": json.dumps({"name": "daisy", "version": "0.1.0"}),
            "backend/main.lua": "-- main v0.1.0",
            "backend/data/state.json": '{"products":{"3352":{"playtime_minutes":42}},"update_checked_at":1}',
            "backend/data/avatars/p1.txt": "data:image/png;base64,AAAA",
            "backend/daisy.json": '{"daemon_path":"C:\\\\dev\\\\daisy-daemon.exe"}',
            "bin/daisy-app.exe": "OLD APP",
            "notes.txt": "not part of any release",
        }
        for rel, text in files.items():
            (self.root / rel).parent.mkdir(parents=True, exist_ok=True)
            (self.root / rel).write_text(text, encoding="utf-8")
        import shutil
        shutil.copy(PING, self.root / "bin" / "daisy-daemon.exe")  # a real .exe, so it can be running
        self.server = ReleaseServer(self)

    def snapshot(self):
        out = {}
        for p in self.root.rglob("*"):
            rel = p.relative_to(self.root).as_posix()
            if p.is_file() and rel != "backend/data/update-status.json":
                out[rel] = p.read_bytes()
        return out

    def update(self):
        p = subprocess.run(PS + ["-File", str(UPDATER), "-PluginDir", str(self.root), "-TestApiUrl", self.server.api],
                           capture_output=True, text=True, timeout=180, env=UPDATER_TEST_ENV)
        status = json.loads((self.root / "backend" / "data" / "update-status.json").read_text(encoding="utf-8-sig"))
        return p.returncode, p.stdout + p.stderr, status

    def assert_refused(self, fragment):
        before = self.snapshot()
        code, out, status = self.update()
        self.assertEqual((code, status["state"]), (1, "error"), out)
        self.assertIn(fragment, status["error"])
        self.assertEqual(self.snapshot(), before, "the plugin folder is untouched")
        return status

    def test_update_replaces_the_plugin_and_keeps_the_users_data(self):
        self.server.release("0.2.0", release_zip("0.2.0"))
        user = {k: v for k, v in self.snapshot().items() if k.startswith("backend/data/") or k in ("backend/daisy.json", "notes.txt")}
        daemon = subprocess.Popen([str(self.root / "bin" / "daisy-daemon.exe"), "-n", "60", "127.0.0.1"], stdout=subprocess.DEVNULL)
        try:
            code, out, status = self.update()
            self.assertEqual(code, 0, out)
            self.assertEqual((status["state"], status["version"], status["from"]), ("updated", "0.2.0", "0.1.0"))
            after = self.snapshot()
            self.assertEqual(json.loads(after["plugin.json"])["version"], "0.2.0")
            self.assertEqual(after["backend/main.lua"], b"-- main v0.2.0")
            self.assertEqual(after[".millennium/Dist/index.js"], b"// v0.2.0")
            self.assertEqual(after["bin/daisy-daemon.exe"], b"NEW DAEMON 0.2.0", "the running exe was swapped")
            self.assertEqual(after["bin/daisy-app.exe"], b"NEW APP 0.2.0")
            self.assertEqual({k: after[k] for k in user}, user, "state, avatars, daisy.json and other files are untouched")
            self.assertIn("bin/daisy-daemon.exe.old", after, "the running exe was moved aside")
            self.assertEqual([k for k in after if k.endswith(".old")], ["bin/daisy-daemon.exe.old"], "other .old files are removed")
            self.assertIsNone(daemon.poll(), "the running daisy-daemon keeps running")
            self.assertIn("/cdn/daisy-v0.2.0.zip", self.server.hits, "the download followed the redirect")
        finally:
            daemon.kill()
            daemon.wait()
        # The next check: nothing newer, and the .old left by the running exe goes.
        code, out, status = self.update()
        self.assertEqual((code, status["state"], status["current"], status["latest"]), (0, "current", "0.2.0", "0.2.0"), out)
        self.assertNotIn("bin/daisy-daemon.exe.old", self.snapshot())

    def test_the_test_url_needs_the_test_switch(self):
        self.server.release("0.2.0", release_zip("0.2.0"))
        before = self.snapshot()
        env = {k: v for k, v in os.environ.items() if k.upper() != "DAISY_UPDATER_TEST"}
        for value in (None, "0", "true"):
            if value is not None:
                env["DAISY_UPDATER_TEST"] = value
            p = subprocess.run(PS + ["-File", str(UPDATER), "-PluginDir", str(self.root), "-TestApiUrl", self.server.api],
                               capture_output=True, text=True, timeout=120, env=env)
            self.assertEqual(p.returncode, 2, p.stdout + p.stderr)
            self.assertIn("only for tests", p.stderr)
        self.assertEqual(self.server.hits, [], "nothing was fetched")
        self.assertFalse((self.root / "backend" / "data" / "update-status.json").exists())
        self.assertEqual(self.snapshot(), before)

    def test_checksum_mismatch_changes_nothing(self):
        self.server.release("0.2.0", release_zip("0.2.0"), sha_text="0" * 64 + "  daisy-v0.2.0.zip\n")
        self.assert_refused("checksum mismatch")
        # A checksum file for another file, or not a checksum file at all.
        self.server.release("0.2.0", release_zip("0.2.0"), sha_text="a" * 64 + "  daisy-v0.1.0.zip\n")
        self.assert_refused("is for 'daisy-v0.1.0.zip'")
        self.server.release("0.2.0", release_zip("0.2.0"), sha_text="<html>")
        self.assert_refused("isn't a SHA256 checksum file")

    def test_unsafe_zips_are_refused_whole(self):
        for name in ("../evil.txt", "backend/../../evil.txt", "C:/evil.txt", "backend/data/state.json", "backend/daisy.json",
                     "backend/DAISY~1.JSO", "bin/CON", "bin/nul.txt"):
            self.server.release("0.2.0", release_zip("0.2.0", {name: "pwned"}))
            self.assert_refused("unsafe path")
        self.assertFalse((self.root.parent / "evil.txt").exists() or (self.root.parent.parent / "evil.txt").exists())
        self.server.release("0.3.0", release_zip("0.3.0", manifest_version="0.2.0"))
        self.assert_refused("isn't Daisy v0.3.0")

    def test_only_a_strictly_newer_release_from_the_release_url(self):
        before = self.snapshot()
        for version, kw in (("0.1.0", {}), ("0.0.9", {}), ("0.3.0", {"prerelease": True})):
            self.server.release(version, release_zip(version), **kw)
            code, out, status = self.update()
            self.assertEqual((code, status["state"]), (0, "current"), out)
        self.assertEqual(self.snapshot(), before)
        self.server.release("0.2.0", release_zip("0.2.0"), tag="release-2")
        self.assert_refused("isn't vX.Y.Z")
        other = self.server.base.replace("127.0.0.1", "localhost")
        self.server.release("0.2.0", release_zip("0.2.0"), zip_url=f"{other}/spiiritual/daisy/releases/download/v0.2.0/daisy-v0.2.0.zip")
        self.assert_refused("refusing a release asset")
        # No release published (the API answers 404): nothing to do.
        self.server.routes.clear()
        code, out, status = self.update()
        self.assertEqual((code, status["state"]), (0, "current"), out)
        self.assertEqual(self.snapshot(), before)


class Packaging(unittest.TestCase):
    """package.ps1 -SkipBuild, and its zip installed by the updater."""

    def test_release_zip_and_checksum_then_self_update_from_it(self):
        import hashlib, struct, zipfile
        version = json.loads((PLUGIN / "plugin.json").read_text(encoding="utf-8"))["version"]
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "daisy-daemon.exe").write_bytes(b"DAEMON BUILD")
            (d / "daisy-app.exe").write_bytes(b"APP BUILD")
            # package.ps1 runs from a copy of the plugin (and the icon's SVG at the same place relative to it), so the
            # things that must never be packaged can be planted without touching the real backend\.
            import shutil
            copy = d / "repo" / "plugins" / "millennium"
            shutil.copytree(BACKEND, copy / "backend", ignore=shutil.ignore_patterns("data", "daisy.json", "__pycache__"))
            for rel in ("package.ps1", "plugin.json", ".millennium/Dist/index.js", "tools/make_icon.py"):
                (copy / rel).parent.mkdir(parents=True, exist_ok=True)
                shutil.copy(PLUGIN / rel, copy / rel)
            svg = Path("crates/daisy-app/assets/soft-2.svg")
            (d / "repo" / svg).parent.mkdir(parents=True)
            shutil.copy(REPO / svg, d / "repo" / svg)
            for rel in ("backend/data/state.json", "backend/data/avatars/p1.txt", "backend/daisy.json", "backend/zz.tmp",
                        "backend/updater.ps1.old", "backend/update.log", "backend/main.lua~", "backend/__pycache__/x.pyc"):
                (copy / rel).parent.mkdir(parents=True, exist_ok=True)
                (copy / rel).write_text("{}")
            p = subprocess.run(PS + ["-File", str(copy / "package.ps1"), "-SkipBuild", "-OutDir", str(d / "dist"),
                                     "-DaemonExe", str(d / "daisy-daemon.exe"), "-AppExe", str(d / "daisy-app.exe")],
                               capture_output=True, text=True, timeout=300)
            self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
            name = f"daisy-v{version}.zip"
            zip_path = d / "dist" / name
            data = zip_path.read_bytes()
            sha = (d / "dist" / (name + ".sha256")).read_bytes()
            self.assertEqual(sha, f"{hashlib.sha256(data).hexdigest()}  {name}\n".encode(), "<hex>  <name>, LF, no BOM")
            with zipfile.ZipFile(zip_path) as z:
                names = sorted(z.namelist())
                self.assertEqual(names, sorted([
                    "plugin.json", ".millennium/Dist/index.js", "daisy.ico", "bin/daisy-daemon.exe", "bin/daisy-app.exe",
                    "backend/catalog.json", "backend/daisy_cli.lua", "backend/main.lua", "backend/updater.ps1", "backend/restart_steam.cmd",
                    "backend/runtime_setup.ps1", "backend/win32.lua",
                ]))
                self.assertEqual(z.read("bin/daisy-daemon.exe"), b"DAEMON BUILD")
                self.assertEqual(z.read("backend/updater.ps1"), UPDATER.read_bytes())
                ico = z.read("daisy.ico")
            reserved, kind, count = struct.unpack("<HHH", ico[:6])
            sizes = sorted((ico[6 + 16 * i] or 256) for i in range(count))
            self.assertEqual((reserved, kind, sizes), (0, 1, [16, 24, 32, 48, 64, 128, 256]))

            # A plugin installed at an older version updates itself from exactly this release.
            root = d / "steam" / "plugins" / "daisy"
            (root / "backend" / "data").mkdir(parents=True)
            (root / "plugin.json").write_text(json.dumps({"name": "daisy", "version": "0.0.1"}))
            (root / "backend" / "data" / "state.json").write_text('{"keep":true}')
            server = ReleaseServer(self)
            server.release(version, data, sha_text=sha.decode())
            r = subprocess.run(PS + ["-File", str(UPDATER), "-PluginDir", str(root), "-TestApiUrl", server.api],
                               capture_output=True, text=True, timeout=180, env=UPDATER_TEST_ENV)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            self.assertEqual((root / "bin" / "daisy-app.exe").read_bytes(), b"APP BUILD")
            self.assertEqual((root / "backend" / "restart_steam.cmd").read_bytes(), (BACKEND / "restart_steam.cmd").read_bytes())
            self.assertEqual((root / "backend" / "data" / "state.json").read_text(), '{"keep":true}')
            self.assertEqual(json.loads((root / "plugin.json").read_text())["version"], version)


class UpdaterLua(FakeSpawns):
    """CheckForUpdates / GetUpdateStatus / RestartSteam in main.lua, and the bin\\ daemon."""

    FIRST_PID = 4000

    @property
    def last_spawn(self):
        return self.spawns[-1]

    def start(self, version="0.1.0"):
        lua, g, mocks, bdir = self.load(self.exec_fn, {"daemon_path": r"C:\nope\daisy-daemon.exe"}, plugin_version=version)
        for name in ("updater.ps1", "restart_steam.cmd"):  # shipped next to main.lua
            (bdir / name).write_text("rem stand-in")
        return g

    def status_file(self, **st):
        (self.bdir / "data").mkdir(exist_ok=True)
        (self.bdir / "data" / "update-status.json").write_text(json.dumps(st))

    def test_check_is_detached_and_throttled_to_every_six_hours(self):
        g = self.start()
        r = self.j(g.CheckForUpdates())
        self.assertTrue(r["ok"] and r["started"], r)
        self.assertIn("-File", self.last_spawn)
        self.assertIn(str(self.bdir / "updater.ps1"), self.last_spawn)
        self.assertIn(f"-PluginDir", self.last_spawn)
        self.assertIn(str(self.plugin_dir), self.last_spawn)
        self.assertNotIn("TestApiUrl", self.last_spawn, "production never overrides the repo")
        self.assertEqual(self.j(g.CheckForUpdates()), {"ok": True, "running": True}, "one at a time")
        self.alive.clear()
        self.clock[0] += 5 * 3600
        r = self.j(g.CheckForUpdates())
        self.assertEqual((r.get("throttled"), self.spawned), (True, 1), "within 6 hours: no new check")
        self.assertEqual(r["next_check"], 1_800_000_000 + 6 * 3600)
        state = json.loads((self.bdir / "data" / "state.json").read_text())
        self.assertEqual(state["update_checked_at"], 1_800_000_000, "kept in state.json")
        self.clock[0] += 3600 + 1
        self.assertTrue(self.j(g.CheckForUpdates())["started"])
        self.assertEqual(self.spawned, 2)

    def test_status_and_the_restart_prompt_once_per_version(self):
        g = self.start()
        g.CheckForUpdates()
        self.status_file(state="checking", current="0.1.0")
        r = self.j(g.GetUpdateStatus())
        self.assertEqual((r["running"], r["state"], r.get("updated")), (True, "checking", None))
        self.alive.clear()
        self.status_file(state="updated", version="0.2.0", **{"from": "0.1.0"}, checked_at=1)
        r = self.j(g.GetUpdateStatus())
        self.assertEqual((r["running"], r["state"], r["version"], r["updated"]), (False, "updated", "0.2.0", True))
        self.assertEqual(r["loaded"], "0.1.0")
        self.assertNotIn("updated", self.j(g.GetUpdateStatus()), "only once per version")
        # Garbage in the status file isn't passed on.
        self.status_file(state="<script>", version="0.3.0")
        self.assertNotIn("state", self.j(g.GetUpdateStatus()))
        self.status_file(state="updated", version="0.3.0<img>")
        r = self.j(g.GetUpdateStatus())
        self.assertEqual((r.get("version"), r.get("updated")), (None, None))

    def test_no_prompt_when_steam_already_runs_the_new_version(self):
        g = self.start(version="0.2.0")
        self.status_file(state="updated", version="0.2.0", **{"from": "0.1.0"})
        r = self.j(g.GetUpdateStatus())
        self.assertFalse(r["updated"])

    def test_a_stuck_updater_is_stopped(self):
        g = self.start()
        g.CheckForUpdates()
        self.clock[0] += 16 * 60
        r = self.j(g.GetUpdateStatus())
        self.assertFalse(r["running"])
        self.assertTrue(any(c.startswith("taskkill /PID 4001") for c in self.calls))

    def test_restart_steam_runs_the_script_detached(self):
        g = self.start()
        r = self.j(g.RestartSteam())
        self.assertTrue(r["ok"] and r["started"], r)
        self.assertIn("restart_steam.cmd", self.last_spawn)
        self.assertIn("restart-steam.log", self.last_spawn)

    def test_the_plugins_own_bin_daemon_comes_first(self):
        g = self.start()
        exe = self.plugin_dir / "bin" / "daisy-daemon.exe"
        exe.parent.mkdir()
        exe.write_bytes(b"")
        (self.bdir / "daisy.json").write_text(json.dumps({"daemon_path": sys.executable}))
        lib = self.j(g.GetLibrary())
        self.assertEqual(lib["daemon"], str(exe))


class RestartSteamScript(unittest.TestCase):
    """restart_steam.cmd for real, with a stand-in "steam" (a copy of ping.exe) instead of Steam."""

    def test_waits_for_the_old_one_to_exit_then_starts_it_again(self):
        import shutil
        with tempfile.TemporaryDirectory() as d:
            steam = Path(d) / "Games & Apps & echo INJECTED" / "Steam"  # cmd must never treat the & as "and then"
            steam.mkdir(parents=True)
            fake = steam / "fakesteam.exe"
            shutil.copy(PING, fake)
            running = subprocess.Popen([str(fake), "-n", "4", "127.0.0.1"], stdout=subprocess.DEVNULL)  # exits in ~3 s
            t0 = time.monotonic()
            p = subprocess.run(["cmd.exe", "/d", "/c", str(BACKEND / "restart_steam.cmd"), str(fake)],
                               capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL)
            elapsed = time.monotonic() - t0
            running.wait()
            self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
            self.assertIn(f'shutting down "{fake}"', p.stdout)
            self.assertIn(f'starting "{fake}"', p.stdout)
            self.assertNotIn("INJECTED", [l.strip() for l in p.stdout.splitlines()], "no second command ran")
            self.assertNotIn("is not recognized", p.stderr)
            self.assertGreaterEqual(elapsed, 2, "it waited for the running one to exit")
            time.sleep(1)  # let the restarted stand-in (ping without arguments) exit
            missing = subprocess.run(["cmd.exe", "/d", "/c", str(BACKEND / "restart_steam.cmd"), str(steam / "nope.exe")],
                                     capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)
            self.assertEqual(missing.returncode, 1)
            self.assertIn("not found", missing.stdout)
            self.assertNotIn("INJECTED", [l.strip() for l in missing.stdout.splitlines()])


# ── The public one-liner installer (repo-root install.ps1) ─────────────────────────────────────────────────────────────

INSTALLER = REPO / "install.ps1"


def powershell_function(text, name):
    """The source of PowerShell function `name` in `text` (from `function name` to its matching brace)."""
    start = text.index(f"function {name}")
    depth, i = 0, text.index("{", start)
    while True:
        depth += {"{": 1, "}": -1}.get(text[i], 0)
        if depth == 0:
            return text[start:i + 1]
        i += 1


class PublicInstaller(unittest.TestCase):
    """install.ps1 (irm | iex) against a local stand-in for GitHub and a stand-in Steam folder (DAISY_INSTALLER_TEST)."""

    @classmethod
    def setUpClass(cls):
        cls.class_tmp = tempfile.TemporaryDirectory()
        cls.fake_exe = Path(cls.class_tmp.name) / "fake.exe"
        compile_cs(FAKE_EXE_CS, cls.fake_exe)  # logs its argv to FAKE_ARGV_LOG; `setup` prints FAKE_SETUP_JSON

    @classmethod
    def tearDownClass(cls):
        time.sleep(0.3)
        cls.class_tmp.cleanup()

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.steam = Path(self.tmp.name) / "Steam it's & (x86)"
        (self.steam / "millennium" / "lib").mkdir(parents=True)
        (self.steam / "millennium" / "lib" / "millennium.dll").write_bytes(b"")
        (self.steam / "millennium" / "config").mkdir()
        self.config = self.steam / "millennium" / "config" / "config.json"
        self.config.write_text(json.dumps({"general": {"checkForMillenniumUpdates": True},
                                           "plugins": {"enabledPlugins": ["luatools"]}, "themes": {"activeTheme": "x"}}))
        self.target = self.steam / "millennium" / "plugins" / "daisy"
        self.server = ReleaseServer(self)
        self.procs = []

    def tearDown(self):
        for p in self.procs:  # only what these tests started
            p.kill()
            p.wait()
        time.sleep(0.2)

    def env(self, **extra):
        return {**os.environ, "DAISY_INSTALLER_TEST": "1", "DAISY_INSTALLER_TEST_API": self.server.base + "/repos/spiiritual/daisy", **extra}

    def install(self, *args, env=None, steam=None):
        p = subprocess.run(PS + ["-File", str(INSTALLER), "-SteamDir", str(steam or self.steam), *args],
                           capture_output=True, text=True, timeout=180, env=env or self.env(), stdin=subprocess.DEVNULL)
        return p.returncode, p.stdout + p.stderr

    def bare_steam(self, name="Bare Steam it's & (x86)"):
        """A Steam folder without Millennium: just steam.exe."""
        s = Path(self.tmp.name) / name
        s.mkdir()
        (s / "steam.exe").write_bytes(b"not really steam")
        return s

    @staticmethod
    def tree(root):
        """Every file and folder under `root`: {relative path: bytes, or None for a folder}."""
        return {p.relative_to(root).as_posix(): (None if p.is_dir() else p.read_bytes()) for p in root.rglob("*")}

    def millennium_hits(self):
        return [h for h in self.server.hits if "illennium" in h]

    def daisy_hits(self):
        return [h for h in self.server.hits if "illennium" not in h]

    def test_installs_millennium_first_then_daisy(self):
        self.server.release("0.2.0", release_zip("0.2.0"))
        self.server.millennium("3.7.0", millennium_zip())
        for how, args, env in (("-InstallMillennium", ["-InstallMillennium"], self.env()),
                               ("Enter at the question", [], self.env(DAISY_INSTALLER_TEST_ANSWER=">")),
                               ("y at the question", [], self.env(DAISY_INSTALLER_TEST_ANSWER=">y"))):
            with self.subTest(how):
                s = self.bare_steam(how)
                self.server.hits.clear()
                code, out = self.install(*args, env=env, steam=s)
                self.assertEqual(code, 0, out)
                self.assertIn("Installed Millennium v3.7.0", out)
                self.assertIn("Installed Daisy v0.2.0", out)
                if args:
                    self.assertNotIn("[Y/n]", out, "-InstallMillennium doesn't ask")
                else:
                    self.assertIn(f"Millennium isn't installed in {s}. Install Millennium now? [Y/n]", out)
                for rel, data in MILLENNIUM_FILES.items():
                    self.assertEqual((s / rel).read_bytes(), data, rel)
                self.assertEqual(json.loads((s / "millennium/plugins/daisy/plugin.json").read_text())["version"], "0.2.0")
                cfg = s / "millennium" / "config" / "config.json"
                self.assertEqual(json.loads(cfg.read_text(encoding="utf-8-sig")), {"plugins": {"enabledPlugins": ["daisy"]}},
                                 "only Daisy enabled; Millennium fills in its own defaults on first start")
                self.assertIn("Next: start Steam,", out)
                self.assertIn("/cdn/millennium-v3.7.0-windows-x86_64.zip", self.server.hits, "through the 302, like GitHub's CDN")
                self.assertLess(max(self.server.hits.index(h) for h in self.millennium_hits()),
                                self.server.hits.index(API_PATH), "Millennium first, then Daisy")
                leftovers = [p.name for p in Path(tempfile.gettempdir()).glob("daisy-millennium-*")]
                self.assertEqual(leftovers, [], "its download folder is removed")
                # Now Millennium is there: the next run doesn't ask or download it again.
                self.server.hits.clear()
                code, out = self.install(steam=s)
                self.assertEqual(code, 0, out)
                self.assertIn("Reinstalled Daisy v0.2.0", out)
                self.assertEqual(self.millennium_hits(), [])

    def test_a_broken_millennium_keeps_its_config_and_plugins(self):
        # millennium\ is there (config, other plugins), its DLL isn't: Millennium is installed around them.
        self.server.release("0.2.0", release_zip("0.2.0"))
        self.server.millennium("3.7.0", millennium_zip())
        s = self.bare_steam()
        (s / "millennium/config").mkdir(parents=True)
        (s / "millennium/config/config.json").write_text(json.dumps({"plugins": {"enabledPlugins": ["luatools"]}, "x": 1}))
        (s / "millennium/plugins/luatools").mkdir(parents=True)
        (s / "millennium/plugins/luatools/plugin.json").write_text("{}")
        code, out = self.install("-InstallMillennium", steam=s)
        self.assertEqual(code, 0, out)
        cfg = json.loads((s / "millennium/config/config.json").read_text(encoding="utf-8-sig"))
        self.assertEqual(cfg, {"plugins": {"enabledPlugins": ["luatools", "daisy"]}, "x": 1})
        self.assertTrue((s / "millennium/config/config.json.daisy-backup").exists())
        self.assertEqual((s / "millennium/plugins/luatools/plugin.json").read_text(), "{}")

    def test_with_steam_running_millennium_waits_for_a_restart(self):
        import shutil
        self.server.release("0.2.0", release_zip("0.2.0"))
        self.server.millennium("3.7.0", millennium_zip())
        s = self.bare_steam()
        shutil.copy(self.fake_exe, s / "steam.exe")
        self.procs.append(subprocess.Popen([str(s / "steam.exe"), "run"]))  # this folder's "Steam", running
        code, out = self.install("-InstallMillennium", steam=s)
        self.assertEqual(code, 0, out)
        self.assertIn("Installed Millennium v3.7.0", out)
        self.assertIn("restart Steam (Steam > Exit, then start it again) to load Millennium and Daisy", out)
        self.assertEqual(json.loads((s / "millennium/config/config.json").read_text(encoding="utf-8-sig")),
                         {"plugins": {"enabledPlugins": ["daisy"]}}, "no Millennium running yet to overwrite it")

    def test_a_bad_millennium_download_changes_nothing(self):
        self.server.release("0.2.0", release_zip("0.2.0"))
        s = self.bare_steam()
        good = millennium_zip()
        cases = [
            ("bad checksum", dict(zip_bytes=good, sha_text="0" * 64 + "  millennium-v3.7.0-windows-x86_64.zip\n",
                                  digest="sha256:" + "0" * 64), "checksum mismatch"),  # .sha256 and digest agree, the zip doesn't
            ("not a checksum", dict(zip_bytes=good, sha_text="not a checksum\n"), "isn't a SHA256"),
            ("checksum of another file", dict(zip_bytes=good, sha_text="a" * 64 + "  other.zip\n"), "is for 'other.zip'"),
            ("GitHub's digest disagrees", dict(zip_bytes=good, digest="sha256:" + "b" * 64), "disagree"),
            ("foreign URL", dict(zip_bytes=good, zip_url="https://evil.example/SteamClientHomebrew/Millennium/releases/download/v3.7.0/x.zip"),
             "refusing a Millennium asset"),
            ("pre-release", dict(zip_bytes=good, prerelease=True), "isn't a final release"),
            ("not Millennium", dict(zip_bytes=millennium_zip(drop=["millennium/lib/millennium.dll"])), "isn't a Millennium build"),
        ]
        for entry in ("../evil.dll", "millennium/../../evil.dll", "millennium/lib/CON", "C:/evil.dll", "millennium/MILLEN~1.DLL"):
            cases.append((entry, dict(zip_bytes=millennium_zip(extra={entry: b"x"})), "unsafe path"))
        for entry in ("steam.exe", "steamui/index.html", "millennium/plugins/evil/plugin.json", "millennium/config/config.json", "evil.txt"):
            cases.append((entry, dict(zip_bytes=millennium_zip(extra={entry: b"x"})), "a file Millennium doesn't install"))
        before = self.tree(s)
        for case, kw, why in cases:
            with self.subTest(case):
                self.server.millennium("3.7.0", **kw)
                self.server.hits.clear()
                code, out = self.install("-InstallMillennium", steam=s)
                self.assertEqual(code, 1, out)
                self.assertIn(why, out)
                self.assertEqual(self.tree(s), before, "Steam's folder untouched")
                self.assertEqual(self.daisy_hits(), [], "Daisy isn't even looked up")
                self.assertNotIn("Millennium itself was installed", out)

    def test_millennium_files_already_there_are_never_replaced(self):
        self.server.release("0.2.0", release_zip("0.2.0"))
        self.server.millennium("3.7.0", millennium_zip())
        s = self.bare_steam()
        (s / "wsock32.dll").write_bytes(b"another Steam mod's")
        before = self.tree(s)
        code, out = self.install("-InstallMillennium", steam=s)
        self.assertEqual(code, 1, out)
        self.assertIn(f"{s} already has wsock32.dll", out)
        self.assertIn("https://steambrew.app", out)
        self.assertEqual(self.tree(s), before)
        self.assertEqual(self.daisy_hits(), [])

    def test_a_failure_halfway_takes_every_millennium_file_out_again(self):
        self.server.release("0.2.0", release_zip("0.2.0"))
        self.server.millennium("3.7.0", millennium_zip())
        s = self.bare_steam()
        (s / "millennium").mkdir()
        (s / "millennium" / "lib").write_bytes(b"a file where Millennium needs a folder")  # bin\ goes in, lib\ can't
        before = self.tree(s)
        code, out = self.install("-InstallMillennium", steam=s)
        self.assertEqual(code, 1, out)
        self.assertEqual(self.tree(s), before, "bin\\ and its files removed again; wsock32.dll (last) never written")
        self.assertEqual(self.daisy_hits(), [])

    def test_no_millennium_and_no_one_to_ask_changes_nothing(self):
        self.server.release("0.2.0", release_zip("0.2.0"))
        self.server.millennium("3.7.0", millennium_zip())
        s = self.bare_steam()
        before = self.tree(s)
        # n at the question; no console at all (stdin piped, even with a "y" in it); -NonInteractive; -Uninstall.
        runs = [("n", lambda: self.install(env=self.env(DAISY_INSTALLER_TEST_ANSWER=">n"), steam=s)),
                ("piped stdin", lambda: (lambda p: (p.returncode, p.stdout + p.stderr))(subprocess.run(
                    [x for x in PS if x != "-NonInteractive"] + ["-File", str(INSTALLER), "-SteamDir", str(s)],
                    input="y\n", capture_output=True, text=True, timeout=180, env=self.env()))),
                ("-NonInteractive", lambda: self.install(steam=s)),
                ("-Uninstall", lambda: self.install("-Uninstall", "-InstallMillennium", steam=s))]
        for case, run in runs:
            with self.subTest(case):
                code, out = run()
                self.assertEqual(code, 2, out)
                self.assertIn("https://steambrew.app", out)
                self.assertIn("-InstallMillennium", out)
                self.assertEqual(self.tree(s), before)
        self.assertEqual(self.server.hits, [], "GitHub isn't even asked")

    def test_irm_iex_installs_millennium_and_daisy_from_scratch(self):
        # The real one-liner in Windows PowerShell 5.1, the script itself fetched with irm, into an empty Steam folder.
        self.server.release("0.2.0", release_zip("0.2.0"))
        self.server.millennium("3.7.0", millennium_zip())
        self.server.routes["/install.ps1"] = (200, {"Content-Type": "text/plain"}, INSTALLER.read_bytes())
        s = self.bare_steam()
        script = (f"$ErrorActionPreference = 'Continue'; irm {self.server.base}/install.ps1 | iex; "
                  "'still here'; $ErrorActionPreference; [bool](Get-Command Install-DaisyMillennium -ErrorAction SilentlyContinue)")
        env = self.env(DAISY_INSTALLER_TEST_STEAM=str(s), DAISY_INSTALLER_TEST_ANSWER=">")
        p = subprocess.run(PS + ["-Command", script], capture_output=True, text=True, timeout=180, env=env, stdin=subprocess.DEVNULL)
        out = p.stdout
        self.assertIn("Install Millennium now? [Y/n]", out, out + p.stderr)
        self.assertIn("Installed Millennium v3.7.0", out, out + p.stderr)
        self.assertIn("Installed Daisy v0.2.0", out, out + p.stderr)
        self.assertEqual(out.strip().splitlines()[-3:], ["still here", "Continue", "False"], "no exit, nothing leaked")
        for rel, data in MILLENNIUM_FILES.items():
            self.assertEqual((s / rel).read_bytes(), data, rel)
        self.assertTrue((s / "millennium/plugins/daisy/plugin.json").exists())
        self.assertEqual(json.loads((s / "millennium/config/config.json").read_text(encoding="utf-8-sig")),
                         {"plugins": {"enabledPlugins": ["daisy"]}})

    def enabled(self):
        return json.loads(self.config.read_text(encoding="utf-8-sig"))["plugins"]["enabledPlugins"]

    def snapshot(self):
        return {p.relative_to(self.steam).as_posix(): p.read_bytes() for p in self.steam.rglob("*") if p.is_file()}

    def test_fresh_install_with_steam_closed_enables_it(self):
        self.server.release("0.2.0", release_zip("0.2.0"), name="daisy-v0.2.0-windows-x64.zip")
        code, out = self.install()
        self.assertEqual(code, 0, out)
        self.assertIn("Installed Daisy v0.2.0", out)
        self.assertIn("SHA256 verified", out)
        self.assertEqual(json.loads((self.target / "plugin.json").read_text())["version"], "0.2.0")
        self.assertEqual((self.target / "bin" / "daisy-daemon.exe").read_text(), "NEW DAEMON 0.2.0")
        self.assertTrue((self.target / ".millennium" / "Dist" / "index.js").exists())
        cfg = json.loads(self.config.read_text(encoding="utf-8-sig"))
        self.assertEqual(cfg["plugins"]["enabledPlugins"], ["luatools", "daisy"])
        self.assertEqual((cfg["general"], cfg["themes"]), ({"checkForMillenniumUpdates": True}, {"activeTheme": "x"}), "the rest is kept")
        self.assertTrue((self.config.parent / "config.json.daisy-backup").exists())
        self.assertIn("/cdn/daisy-v0.2.0-windows-x64.zip", self.server.hits, "through the 302, like GitHub's CDN")
        # Again: a reinstall, still enabled once.
        code, out = self.install()
        self.assertEqual(code, 0, out)
        self.assertIn("Reinstalled Daisy v0.2.0", out)
        self.assertEqual(self.enabled(), ["luatools", "daisy"])

    def test_upgrade_keeps_the_users_data_and_moves_a_running_daemon_aside(self):
        import shutil
        self.server.release("0.1.0", release_zip("0.1.0"))  # package.ps1's asset name works too
        self.server.release("0.2.0", release_zip("0.2.0"), name="daisy-v0.2.0-windows-x64.zip")
        code, out = self.install("-Version", "0.1.0")
        self.assertEqual(code, 0, out)
        self.assertEqual(json.loads((self.target / "plugin.json").read_text())["version"], "0.1.0")
        user = {"backend/data/state.json": '{"products":{"3352":{"playtime_minutes":42}}}',
                "backend/data/avatars/p1.txt": "data:image/png;base64,AAAA", "backend/daisy.json": '{"daemon_path":"x"}'}
        for rel, text in user.items():
            (self.target / rel).parent.mkdir(parents=True, exist_ok=True)
            (self.target / rel).write_text(text)
        daemon = self.target / "bin" / "daisy-daemon.exe"
        shutil.copy(PING, daemon)  # a real .exe, running: it can be renamed, not overwritten
        self.procs.append(subprocess.Popen([str(daemon), "-n", "60", "127.0.0.1"], stdout=subprocess.DEVNULL))
        code, out = self.install()
        self.assertEqual(code, 0, out)
        self.assertIn("Updated v0.1.0 -> Daisy v0.2.0", out)
        self.assertEqual(json.loads((self.target / "plugin.json").read_text())["version"], "0.2.0")
        self.assertEqual(daemon.read_text(), "NEW DAEMON 0.2.0")
        self.assertTrue((self.target / "bin" / "daisy-daemon.exe.old").exists(), "the running one, renamed")
        for rel, text in user.items():
            self.assertEqual((self.target / rel).read_text(), text, rel)
        self.assertEqual(self.enabled(), ["luatools", "daisy"])

    def test_a_bad_checksum_installs_nothing(self):
        self.server.release("0.1.0", release_zip("0.1.0"))
        self.assertEqual(self.install()[0], 0)
        (self.target / "backend" / "data").mkdir(parents=True, exist_ok=True)
        (self.target / "backend" / "data" / "state.json").write_text("{}")
        before = self.snapshot()
        for sha in ("0" * 64 + "  daisy-v0.2.0.zip\n", "not a checksum\n", "a" * 64 + "  other.zip\n"):
            self.server.release("0.2.0", release_zip("0.2.0"), sha_text=sha)
            code, out = self.install()
            self.assertEqual(code, 1, out)
            self.assertTrue(any(s in out for s in ("checksum mismatch", "isn't a SHA256", "is for 'other.zip'")), out)
            self.assertEqual(self.snapshot(), before, "nothing changed")

    def test_unsafe_zips_and_foreign_urls_install_nothing(self):
        before = self.snapshot()
        for extra in ({"../evil.txt": "x"}, {"backend/../../evil.txt": "x"}, {"backend/data/state.json": "{}"},
                      {"backend/daisy.json": "{}"}, {"bin/CON": "x"}, {"C:/evil.txt": "x"}, {"backend/DAISY~1.JSO": "x"}):
            self.server.release("0.2.0", release_zip("0.2.0", extra=extra))
            code, out = self.install()
            self.assertEqual(code, 1, (extra, out))
            self.assertIn("unsafe path", out)
            self.assertEqual(self.snapshot(), before, extra)
            self.assertFalse((self.steam / "millennium" / "plugins" / "evil.txt").exists())
        self.server.release("0.2.0", release_zip("0.2.0"), zip_url="https://evil.example/spiiritual/daisy/releases/download/v0.2.0/daisy-v0.2.0.zip")
        code, out = self.install()
        self.assertEqual(code, 1)
        self.assertIn("refusing a release asset", out)
        self.server.release("0.2.0", release_zip("0.2.0", manifest_version="0.1.9"))
        code, out = self.install()
        self.assertIn("isn't Daisy v0.2.0", out)
        self.assertEqual(self.snapshot(), before)

    def test_without_millennium_nothing_is_changed(self):
        self.server.release("0.2.0", release_zip("0.2.0"))
        for steam, setup in (("no-millennium", lambda s: None), ("empty-millennium", lambda s: (s / "millennium").mkdir())):
            s = Path(self.tmp.name) / steam
            s.mkdir()
            (s / "steam.exe").write_bytes(b"")
            setup(s)
            code, out = self.install(steam=s)
            self.assertEqual(code, 2, out)
            self.assertIn("https://steambrew.app", out)
            self.assertFalse((s / "millennium" / "plugins").exists())
        self.assertEqual(self.server.hits, [], "GitHub isn't even asked")

    def test_with_steam_running_it_says_what_to_click(self):
        import shutil
        steam_exe = self.steam / "steam.exe"
        shutil.copy(self.fake_exe, steam_exe)
        self.procs.append(subprocess.Popen([str(steam_exe), "run"]))  # this folder's "Steam", running
        self.server.release("0.2.0", release_zip("0.2.0"))
        code, out = self.install()
        self.assertEqual(code, 0, out)
        self.assertIn("open Steam > Millennium > Plugins, enable Daisy, and reload Steam", out)
        self.assertIn("Replace Ubisoft Connect ON", out)
        self.assertEqual(self.enabled(), ["luatools"], "Millennium would overwrite it on exit: left alone")
        self.assertFalse((self.config.parent / "config.json.daisy-backup").exists())
        self.config.write_text(json.dumps({"plugins": {"enabledPlugins": ["daisy"]}}))
        code, out = self.install()
        self.assertIn("restart Steam to load this version", out)

    def argv_log(self, log):
        import base64
        return [[base64.b64decode(x[1:]).decode() for x in line[1:-1].split(",") if x]
                for line in (log.read_text().splitlines() if log.exists() else [])]

    def test_uninstall_stops_the_listener_and_refuses_while_replace_is_on(self):
        import shutil
        self.server.release("0.2.0", release_zip("0.2.0"))
        self.assertEqual(self.install()[0], 0)
        shutil.copy(self.fake_exe, self.target / "bin" / "daisy-daemon.exe")
        log = Path(self.tmp.name) / "argv.log"
        on = setup_status_output(True, extra_log=False).strip()
        code, out = self.install("-Uninstall", env=self.env(FAKE_ARGV_LOG=str(log), FAKE_SETUP_JSON=on))
        self.assertEqual(code, 1, out)
        self.assertIn("Replace Ubisoft Connect is still ON", out)
        self.assertTrue(self.target.exists())
        self.assertEqual(self.argv_log(log), [["setup", "--status", "--json"]], "read-only, and no stop")
        off = setup_status_output(False).strip()
        code, out = self.install("-Uninstall", env=self.env(FAKE_ARGV_LOG=str(log), FAKE_SETUP_JSON=off))
        self.assertEqual(code, 0, out)
        self.assertFalse(self.target.exists())
        self.assertEqual(self.argv_log(log)[1:], [["setup", "--status", "--json"], ["listen", "--stop"]])
        self.assertEqual(self.enabled(), ["luatools"])
        code, out = self.install("-Uninstall")
        self.assertEqual(code, 0)
        self.assertIn("isn't installed", out)
        # -Force: removed even while it is on.
        self.assertEqual(self.install()[0], 0)
        shutil.copy(self.fake_exe, self.target / "bin" / "daisy-daemon.exe")
        code, out = self.install("-Uninstall", "-Force", env=self.env(FAKE_ARGV_LOG=str(log), FAKE_SETUP_JSON=on))
        self.assertEqual(code, 0, out)
        self.assertFalse(self.target.exists())

    def test_uninstall_refuses_when_it_cant_tell_whether_replace_is_on(self):
        import shutil
        self.server.release("0.2.0", release_zip("0.2.0"))
        daemon = self.target / "bin" / "daisy-daemon.exe"
        log = Path(self.tmp.name) / "argv.log"
        env = self.env(FAKE_ARGV_LOG=str(log))
        env.pop("FAKE_SETUP_JSON", None)  # the stand-in then answers `{}`: no status
        for case, prepare, why in (("no status", lambda: shutil.copy(self.fake_exe, daemon), "daisy-daemon didn't say"),
                                   ("not a program", lambda: None, "daisy-daemon didn't say"),  # the zip's stand-in file
                                   ("missing", lambda: daemon.unlink(), "is missing")):
            with self.subTest(case):
                self.assertEqual(self.install()[0], 0)
                prepare()
                log.unlink(missing_ok=True)
                code, out = self.install("-Uninstall", env=env)
                self.assertEqual(code, 1, out)
                self.assertIn("Couldn't tell whether Replace Ubisoft Connect is on", out)
                self.assertIn(why, out)
                self.assertIn("run this again with -Force", out)
                self.assertIn("Nothing was removed", out)
                self.assertTrue((self.target / "plugin.json").exists())
                self.assertNotIn(["listen", "--stop"], self.argv_log(log), "nothing stopped either")
        # Sure it is off: -Force removes it without asking daisy-daemon (here: missing) anything.
        code, out = self.install("-Uninstall", "-Force", env=env)
        self.assertEqual(code, 0, out)
        self.assertFalse(self.target.exists())

    def test_an_interrupted_swap_is_repaired_before_the_next_install(self):
        self.server.release("0.1.0", release_zip("0.1.0"))
        self.server.release("0.2.0", release_zip("0.2.0"), name="daisy-v0.2.0-windows-x64.zip")
        self.assertEqual(self.install("-Version", "0.1.0")[0], 0)
        # Killed between moving plugin.json aside and copying the new one: only plugin.json.old is left.
        (self.target / "plugin.json").rename(self.target / "plugin.json.old")
        code, out = self.install()
        self.assertEqual(code, 0, out)
        self.assertIn("Updated v0.1.0 -> Daisy v0.2.0", out, "the old manifest was put back first")
        self.assertEqual(json.loads((self.target / "plugin.json").read_text())["version"], "0.2.0")
        self.assertEqual(sorted(p.name for p in self.target.rglob("*.old")), [])

    def test_piped_to_iex_it_leaves_the_session_alone(self):
        self.server.release("0.2.0", release_zip("0.2.0"))
        script = ("$ErrorActionPreference = 'Continue'; Get-Content -Raw -LiteralPath $env:DAISY_INSTALLER_FILE | iex; "
                  "'still here'; $ErrorActionPreference; [bool](Get-Command Install-Daisy -ErrorAction SilentlyContinue)")
        env = self.env(DAISY_INSTALLER_TEST_STEAM=str(self.steam), DAISY_INSTALLER_FILE=str(INSTALLER))
        p = subprocess.run(PS + ["-Command", script], capture_output=True, text=True, timeout=180, env=env)
        out = p.stdout
        self.assertIn("Installed Daisy v0.2.0", out, out + p.stderr)
        self.assertEqual(out.strip().splitlines()[-3:], ["still here", "Continue", "False"], "no exit, nothing leaked")
        self.assertEqual(self.enabled(), ["luatools", "daisy"])
        # A failure under iex doesn't close the window either.
        self.server.release("0.3.0", release_zip("0.3.0"), sha_text="0" * 64 + "\n")
        p = subprocess.run(PS + ["-Command", script], capture_output=True, text=True, timeout=180, env=env)
        self.assertIn("checksum mismatch", p.stdout)
        self.assertEqual(p.stdout.strip().splitlines()[-3:], ["still here", "Continue", "False"])

    def test_versions_and_missing_releases(self):
        self.server.release("0.1.0", release_zip("0.1.0"))
        for bad in ("1.2", "01.2.3", "1.2.3-beta", "1.2.3; calc"):
            code, out = self.install("-Version", bad)
            self.assertEqual(code, 1, bad)
            self.assertIn("isn't X.Y.Z", out)
        self.assertEqual(self.server.hits, [])
        code, out = self.install("-Version", "9.9.9")
        self.assertEqual(code, 1)
        self.assertIn("there is no Daisy release v9.9.9", out)
        self.assertFalse(self.target.exists())
        code, out = self.install("-Version", "v0.1.0")
        self.assertEqual(code, 0, out)

    def test_shared_functions_match_the_updater(self):
        mine, theirs = INSTALLER.read_text(), UPDATER.read_text()
        for name in ("ConvertTo-DaisyVersion", "Get-DaisyUri", "Test-DaisySameOrigin", "Test-DaisyAssetUrl",
                     "Test-DaisyRedirectUrl", "Wait-DaisyTask", "Invoke-DaisyGet", "Read-DaisySha256",
                     "Test-DaisyProtectedPath", "Test-DaisyZipEntryName", "Expand-DaisyZip", "Install-DaisyFiles",
                     "Remove-DaisyLeftovers", "Get-DaisyProp"):
            self.assertEqual(powershell_function(mine, name).replace("daisy-installer", "daisy-updater"),
                             powershell_function(theirs, name), name)
        hosts = "$RedirectHosts = @('github.com', 'objects.githubusercontent.com', 'release-assets.githubusercontent.com')"
        self.assertIn(hosts, mine)
        self.assertIn(hosts, theirs)
        self.assertIn("$UpdateRepo = 'spiiritual/daisy'", mine)
        self.assertTrue(all(ord(c) < 128 for c in mine), "ASCII only (Windows PowerShell 5.1 reads BOM-less files as ANSI)")


if __name__ == "__main__":
    unittest.main(verbosity=2)
