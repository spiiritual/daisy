-- Direct Win32 process calls through LuaJIT's FFI: start an .exe with CreateProcessW (no shell, no PowerShell, ~1 ms
-- instead of ~300 ms of CLR start-up) and check a PID + creation time with OpenProcess / GetProcessTimes (well under
-- 1 ms instead of ~250 ms). `available` is false without the FFI (another Lua, a restricted VM, not Windows): main.lua
-- then uses daisy_cli's PowerShell commands, which report the same "<pid> <start>" values.
--
-- A start time is the process's creation FILETIME as a decimal string, the same number PowerShell's
-- StartTime.ToFileTimeUtc() gives, so either path can check what the other spawned.

local M = { available = false }

local okf, ffi = pcall(require, "ffi")
if not okf or type(ffi) ~= "table" or ffi.os ~= "Windows" then return M end
local cli = require("daisy_cli")

-- One declaration per cdef: one this Lua state already has (an earlier load, another plugin module) fails on its own
-- and the rest still go in. Whatever is missing afterwards shows in the probe below.
for _, decl in ipairs({
    "typedef struct { uint32_t lo, hi; } daisy_FILETIME;",
    "typedef union { daisy_FILETIME ft; uint64_t u; } daisy_FILETIME64;",
    [[typedef struct {
        uint32_t cb; void *lpReserved; void *lpDesktop; void *lpTitle;
        uint32_t dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
        uint16_t wShowWindow, cbReserved2; void *lpReserved2; void *hStdInput, *hStdOutput, *hStdError;
    } daisy_STARTUPINFOW;]],
    "typedef struct { void *hProcess, *hThread; uint32_t dwProcessId, dwThreadId; } daisy_PROCESS_INFORMATION;",
    [[typedef struct {
        int32_t ExitStatus; void *PebBaseAddress; uintptr_t AffinityMask; int32_t BasePriority;
        uintptr_t UniqueProcessId, InheritedFromUniqueProcessId;
    } daisy_PROCESS_BASIC_INFORMATION;]],
    "uint32_t __stdcall GetCurrentProcessId(void);",
    "int32_t __stdcall NtQueryInformationProcess(void *h, int cls, void *info, uint32_t len, uint32_t *ret);",
    [[int __stdcall CreateProcessW(const uint16_t *app, uint16_t *cmd, void *pa, void *ta, int inherit, uint32_t flags,
        void *env, const uint16_t *dir, daisy_STARTUPINFOW *si, daisy_PROCESS_INFORMATION *pi);]],
    "void * __stdcall OpenProcess(uint32_t access, int inherit, uint32_t pid);",
    "int __stdcall GetProcessTimes(void *h, daisy_FILETIME *created, daisy_FILETIME *exited, daisy_FILETIME *k, daisy_FILETIME *u);",
    "int __stdcall GetExitCodeProcess(void *h, uint32_t *code);",
    "uint32_t __stdcall WaitForSingleObject(void *h, uint32_t ms);",
    "int __stdcall QueryFullProcessImageNameW(void *h, uint32_t flags, uint16_t *name, uint32_t *size);",
    "int __stdcall CloseHandle(void *h);",
    "uint32_t __stdcall GetLastError(void);",
    "int __stdcall MultiByteToWideChar(uint32_t cp, uint32_t flags, const char *s, int n, uint16_t *w, int wn);",
    "int __stdcall WideCharToMultiByte(uint32_t cp, uint32_t flags, const uint16_t *w, int wn, char *s, int n, const char *d, int *used);",
}) do
    pcall(ffi.cdef, decl)
end

local C = ffi.C
-- Every symbol and type used below must resolve, or the FFI path is off and main.lua uses PowerShell.
if not pcall(function()
    return C.CreateProcessW, C.OpenProcess, C.GetProcessTimes, C.GetExitCodeProcess, C.WaitForSingleObject,
        C.QueryFullProcessImageNameW, C.CloseHandle, C.GetLastError, C.MultiByteToWideChar, C.WideCharToMultiByte,
        C.GetCurrentProcessId, ffi.sizeof("daisy_STARTUPINFOW"), ffi.sizeof("daisy_PROCESS_INFORMATION"),
        ffi.sizeof("daisy_FILETIME64")
end) then return M end
-- Parent PIDs (NtQueryInformationProcess) are only needed to find Steam: without them `can_walk` is false and
-- main.lua asks PowerShell instead.
local okn, ntdll = pcall(ffi.load, "ntdll")
if not (okn and pcall(function()
    return ntdll.NtQueryInformationProcess, ffi.sizeof("daisy_PROCESS_BASIC_INFORMATION")
end)) then ntdll = nil end
M.can_walk = ntdll ~= nil

local CP_UTF8, STILL_ACTIVE, WAIT_TIMEOUT = 65001, 259, 0x102
local PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZE = 0x1000, 0x100000
local CREATE_NEW_CONSOLE, CREATE_NO_WINDOW = 0x10, 0x08000000
local STARTF_USESHOWWINDOW, SW_HIDE = 1, 0
local WAIT_OBJECT_0, ProcessBasicInformation = 0, 0

local function wide(s)
    local n = C.MultiByteToWideChar(CP_UTF8, 0, s, #s + 1, nil, 0)
    if n == 0 then return nil end
    local w = ffi.new("uint16_t[?]", n)
    C.MultiByteToWideChar(CP_UTF8, 0, s, #s + 1, w, n)
    return w
end

local function narrow(w, wn)
    local n = C.WideCharToMultiByte(CP_UTF8, 0, w, wn, nil, 0, nil, nil)
    local s = ffi.new("char[?]", n + 1)
    C.WideCharToMultiByte(CP_UTF8, 0, w, wn, s, n, nil, nil)
    return ffi.string(s, n)
end

--- The process's creation time as a decimal FILETIME string, or nil.
local function created(h)
    local t = ffi.new("daisy_FILETIME64[4]")
    if C.GetProcessTimes(h, t[0].ft, t[1].ft, t[2].ft, t[3].ft) == 0 then return nil end
    return (tostring(t[0].u):match("^(%d+)"))
end

--- Whether FILETIME string `a` is later than `b` (both decimal; too big for a Lua number to compare exactly).
local function later(a, b) return #a > #b or (#a == #b and a > b) end

--- CreateProcessW `exe args...` in exe's folder: no inherited handles, no shell. Returns the PROCESS_INFORMATION (both
--- handles open) or nil and why not. Only an `.exe`: CreateProcessW would hand a .cmd / .bat to cmd.exe, which
--- re-parses the arguments.
local function create(exe, args, visible)
    exe = tostring(exe)
    if not exe:lower():match("%.exe$") then return nil, "not an .exe" end
    local okl, line = pcall(cli.command_line, exe, args)
    if not okl then return nil, tostring(line) end
    local dir = cli.dirname(exe)
    local si, pi = ffi.new("daisy_STARTUPINFOW"), ffi.new("daisy_PROCESS_INFORMATION")
    si.cb = ffi.sizeof(si)
    if not visible then si.dwFlags, si.wShowWindow = STARTF_USESHOWWINDOW, SW_HIDE end
    local flags = visible and CREATE_NEW_CONSOLE or CREATE_NO_WINDOW
    if C.CreateProcessW(wide(exe), wide(line), nil, nil, 0, flags, nil, dir ~= "" and wide(dir) or nil, si, pi) == 0 then
        return nil, "CreateProcessW failed (error " .. tonumber(C.GetLastError()) .. ")"
    end
    return pi
end

--- Start `exe args...` detached, hidden (no console window) unless `visible` (its own console). Returns pid, start;
--- or nil and why not.
function M.spawn(exe, args, visible)
    local pi, e = create(exe, args, visible)
    if not pi then return nil, e end
    C.CloseHandle(pi.hThread)
    local okc, start = pcall(created, pi.hProcess)
    C.CloseHandle(pi.hProcess)
    return tonumber(pi.dwProcessId), okc and start or nil
end

--- WaitForSingleObject + GetExitCodeProcess on `h`: the exit code, or nil and why not.
local function wait_exit(h, timeout_ms)
    local w = C.WaitForSingleObject(h, timeout_ms)
    if w == WAIT_TIMEOUT then return nil, ("still running after %d ms"):format(timeout_ms) end
    if w ~= WAIT_OBJECT_0 then return nil, "waiting for it failed (error " .. tonumber(C.GetLastError()) .. ")" end
    local code = ffi.new("uint32_t[1]")
    if C.GetExitCodeProcess(h, code) == 0 then return nil, "it exited but its exit code is unreadable (error " .. tonumber(C.GetLastError()) .. ")" end
    return tonumber(code[0])
end

--- Run `exe args...` hidden and wait at most `timeout_ms` for it: its exit code; or nil, why not, and (once it was
--- started) its pid: "still running after N ms", or a failed wait / unreadable exit code.
function M.run(exe, args, timeout_ms)
    timeout_ms = math.max(0, math.floor(tonumber(timeout_ms) or 0))
    local pi, e = create(exe, args, false)
    if not pi then return nil, e end
    C.CloseHandle(pi.hThread)
    local okw, code, why = pcall(wait_exit, pi.hProcess, timeout_ms)
    local pid = tonumber(pi.dwProcessId)
    C.CloseHandle(pi.hProcess)
    if not okw then return nil, tostring(code), pid end
    if code == nil then return nil, why, pid end
    return code
end

--- The PID of the process that started the one open as `h` (it may have exited since), or nil.
local function parent_of(h)
    if not ntdll then return nil end
    local pbi = ffi.new("daisy_PROCESS_BASIC_INFORMATION")
    if ntdll.NtQueryInformationProcess(h, ProcessBasicInformation, pbi, ffi.sizeof(pbi), nil) ~= 0 then return nil end
    return tonumber(pbi.InheritedFromUniqueProcessId)
end

--- name, start, parent of the process open as `h` if it is still running, else nothing.
local function inspect(h)
    local code = ffi.new("uint32_t[1]")
    -- STILL_ACTIVE could also be a real exit code: an exited process is signalled.
    if C.GetExitCodeProcess(h, code) == 0 or code[0] ~= STILL_ACTIVE or C.WaitForSingleObject(h, 0) ~= WAIT_TIMEOUT then
        return nil
    end
    local start = created(h)
    if not start then return nil end
    local buf, size = ffi.new("uint16_t[1024]"), ffi.new("uint32_t[1]", 1024)
    local name = C.QueryFullProcessImageNameW(h, 0, buf, size) ~= 0 and cli.process_name(narrow(buf, size[0])) or ""
    return name, start, parent_of(h)
end

--- The name (as daisy_cli.process_name gives it), start and parent PID of the live process `pid`, or nil when there
--- is none (exited, never existed, or not ours to query).
function M.process_info(pid)
    pid = tonumber(pid)
    if not pid or pid <= 0 or pid ~= math.floor(pid) then return nil end
    local h = C.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION + SYNCHRONIZE, 0, pid)
    if h == nil then return nil end
    local okq, name, start, parent = pcall(inspect, h)
    C.CloseHandle(h) -- (always: inspect may have thrown)
    if not okq or not start then return nil end
    return name, start, parent
end

--- Whether `pid` is alive, named `name` (case-insensitive) and started at exactly `start`: the process we spawned.
function M.process_is(pid, name, start)
    if start == nil or start == "" then return false end
    local n, s = M.process_info(pid)
    return n ~= nil and n:lower() == tostring(name):lower() and s == tostring(start)
end

--- The nearest live process named `name` among `pid` (default: this one) and its ancestors: pid, start; or nil. A
--- parent that started after its child holds a reused PID (the real parent exited), which ends the walk.
function M.ancestor(name, pid)
    pid = tonumber(pid) or tonumber(C.GetCurrentProcessId())
    local n, start, parent = M.process_info(pid)
    for _ = 1, 16 do
        if not n then return nil end
        if n:lower() == tostring(name):lower() then return pid, start end
        if not parent or parent == 0 or parent == pid then return nil end
        local pn, ps, pp = M.process_info(parent)
        if not ps or later(ps, start) then return nil end
        pid, n, start, parent = parent, pn, ps, pp
    end
    return nil
end

--- The steam.exe this backend runs under, or nil. Millennium runs each Lua backend in its own
--- millennium.luavm64.exe, which steam.exe starts, so this is usually our parent, not this process.
function M.steam_pid() return (M.ancestor("steam")) end

M.available = true
return M
