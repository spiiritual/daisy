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

pcall(ffi.cdef, [[
typedef struct { uint32_t lo, hi; } daisy_FILETIME;
typedef union { daisy_FILETIME ft; uint64_t u; } daisy_FILETIME64;
typedef struct {
    uint32_t cb; void *lpReserved; void *lpDesktop; void *lpTitle;
    uint32_t dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
    uint16_t wShowWindow, cbReserved2; void *lpReserved2; void *hStdInput, *hStdOutput, *hStdError;
} daisy_STARTUPINFOW;
typedef struct { void *hProcess, *hThread; uint32_t dwProcessId, dwThreadId; } daisy_PROCESS_INFORMATION;
int __stdcall CreateProcessW(const uint16_t *app, uint16_t *cmd, void *pa, void *ta, int inherit, uint32_t flags,
    void *env, const uint16_t *dir, daisy_STARTUPINFOW *si, daisy_PROCESS_INFORMATION *pi);
void * __stdcall OpenProcess(uint32_t access, int inherit, uint32_t pid);
int __stdcall GetProcessTimes(void *h, daisy_FILETIME *created, daisy_FILETIME *exited, daisy_FILETIME *k, daisy_FILETIME *u);
int __stdcall GetExitCodeProcess(void *h, uint32_t *code);
uint32_t __stdcall WaitForSingleObject(void *h, uint32_t ms);
int __stdcall QueryFullProcessImageNameW(void *h, uint32_t flags, uint16_t *name, uint32_t *size);
int __stdcall CloseHandle(void *h);
uint32_t __stdcall GetLastError(void);
int __stdcall MultiByteToWideChar(uint32_t cp, uint32_t flags, const char *s, int n, uint16_t *w, int wn);
int __stdcall WideCharToMultiByte(uint32_t cp, uint32_t flags, const uint16_t *w, int wn, char *s, int n, const char *d, int *used);
]]) -- (fails harmlessly when this Lua state already has the declarations)

local C = ffi.C
if not pcall(function() return C.CreateProcessW, C.GetProcessTimes, ffi.sizeof("daisy_STARTUPINFOW") end) then return M end

local CP_UTF8, STILL_ACTIVE, WAIT_TIMEOUT = 65001, 259, 0x102
local PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZE = 0x1000, 0x100000
local CREATE_NEW_CONSOLE, CREATE_NO_WINDOW = 0x10, 0x08000000
local STARTF_USESHOWWINDOW, SW_HIDE = 1, 0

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

--- Start `exe args...` detached in exe's folder: no inherited handles, no shell. Hidden (no console window) unless
--- `visible` (its own console). Returns pid, start; or nil and why not. Only an `.exe`: CreateProcessW would hand a
--- .cmd / .bat to cmd.exe, which re-parses the arguments.
function M.spawn(exe, args, visible)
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
    local start = created(pi.hProcess)
    C.CloseHandle(pi.hThread)
    C.CloseHandle(pi.hProcess)
    return tonumber(pi.dwProcessId), start
end

--- The name (as daisy_cli.process_name gives it) and start of the live process `pid`, or nil when there is none
--- (exited, never existed, or not ours to query).
function M.process_info(pid)
    pid = tonumber(pid)
    if not pid or pid <= 0 or pid ~= math.floor(pid) then return nil end
    local h = C.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION + SYNCHRONIZE, 0, pid)
    if h == nil then return nil end
    local name, start
    local code = ffi.new("uint32_t[1]")
    -- STILL_ACTIVE could also be a real exit code: an exited process is signalled.
    if C.GetExitCodeProcess(h, code) ~= 0 and code[0] == STILL_ACTIVE and C.WaitForSingleObject(h, 0) == WAIT_TIMEOUT then
        start = created(h)
        local buf, size = ffi.new("uint16_t[1024]"), ffi.new("uint32_t[1]", 1024)
        name = C.QueryFullProcessImageNameW(h, 0, buf, size) ~= 0 and cli.process_name(narrow(buf, size[0])) or ""
    end
    C.CloseHandle(h)
    if not start then return nil end
    return name, start
end

--- Whether `pid` is alive, named `name` (case-insensitive) and started at exactly `start`: the process we spawned.
function M.process_is(pid, name, start)
    if start == nil or start == "" then return false end
    local n, s = M.process_info(pid)
    return n ~= nil and n:lower() == tostring(name):lower() and s == tostring(start)
end

M.available = true
return M
