-- Pure helpers for talking to daisy-daemon's command line: JSON output handling, quoting, command building and the
-- library mapping. No Millennium modules here, so this file runs under any Lua 5.1/LuaJIT (see tests/test_backend.py).

local M = {}

local function lines(text)
    local out = {}
    for line in (text .. "\n"):gmatch("(.-)\r?\n") do
        out[#out + 1] = line
    end
    return out
end

--- The JSON document in a `--json` command's stdout: from the first line that starts with `{` or `[` to the end
--- (daisy-daemon prints one line; anything before it, such as a stray log line, is skipped). nil if there is none.
function M.json_payload(text)
    for _, line in ipairs(lines(text or "")) do
        local s = line:match("^%s*([%[{].*)$")
        if s then
            local start = (text):find(s, 1, true)
            return (text:sub(start):gsub("%s+$", ""))
        end
    end
    return nil
end

local ART_FROM_UBISOFT = { capsule = "thumb_image", hero = "background_image", logo = "logo_image", icon = "icon_image" }

--- The frontend's games from `daisy-daemon library --json` (`library.games`), with `catalog.json` overrides applied.
---
--- Each game keeps daisy-daemon's fields (product_id, name, owned, installed, install_dir, exe, app_id, steam_app_id,
--- platform, accounts, publisher, brand, *_image) and gains `developer` (the publisher) and `art`: Ubisoft's own images,
--- but only for games without a Steam counterpart (Steam's art for `steam_app_id` fits Steam's layouts better).
---
--- `catalog.products["<product id>"]` may override `name`, `steam_app_id`, `developer`, `art` (merged key by key),
--- or `hidden = true` to leave the game out. The catalog adds no games of its own.
function M.library_games(library_games, catalog)
    local products = (catalog and catalog.products) or {}
    local out = {}
    for _, g in ipairs(library_games or {}) do
        local id = tonumber(g.product_id)
        local o = products[tostring(id)] or {}
        if id and not o.hidden then
            local game = {}
            for k, v in pairs(g) do game[k] = v end
            game.product_id = id
            game.installed = g.installed and true or false
            game.owned = g.owned ~= false
            if o.name then game.name = o.name end
            local steam = o.steam_app_id or o.steam_art_appid -- (the old key name)
            if steam ~= nil then game.steam_app_id = tonumber(steam) end
            game.developer = o.developer or g.publisher
            local art = {}
            if not game.steam_app_id then
                for key, field in pairs(ART_FROM_UBISOFT) do
                    if type(g[field]) == "string" and g[field] ~= "" then art[key] = g[field] end
                end
            end
            for k, v in pairs(o.art or {}) do art[k] = v end
            if next(art) then game.art = art end
            out[#out + 1] = game
        end
    end
    return out
end

--- Installed games (`daisy-daemon games --json`) in the shape of `library --json` games, for an older or failing
--- `library`: no ownership, no Ubisoft metadata.
function M.installed_as_library(installed)
    local out = {}
    for _, g in ipairs(installed or {}) do
        out[#out + 1] = {
            product_id = g.product_id, name = g.name, installed = true, owned = false,
            install_dir = g.install_dir, exe = g.exe, platform = "ubisoft", accounts = {},
        }
    end
    return out
end

--- `s` as a PowerShell single-quoted string literal.
function M.ps_quote(s)
    return "'" .. tostring(s):gsub("'", "''") .. "'"
end

--- `s` as a cmd.exe double-quoted argument (paths can't contain `"` on Windows; reject them anyway).
function M.cmd_quote(s)
    s = tostring(s)
    assert(not s:find('"', 1, true), "argument contains a double quote")
    return '"' .. s .. '"'
end

--- A cmd.exe command line that starts `exe args...` fully detached and prints its PID.
---
--- Millennium's `utils.exec` runs `cmd.exe /c <cmd>` and reads its stdout pipe to EOF, so a child that inherits the
--- pipe (`start /b`, plain `start`, `io.popen`) blocks the Lua VM for the game's whole lifetime. `Start-Process`
--- goes through ShellExecuteEx, which does not inherit handles: the call returns as soon as PowerShell prints the PID.
function M.detached_spawn_command(exe, args, working_dir)
    local quoted = {}
    for i, a in ipairs(args or {}) do quoted[i] = M.ps_quote(a) end
    local ps = "$p = Start-Process -FilePath " .. M.ps_quote(exe)
    if #quoted > 0 then ps = ps .. " -ArgumentList " .. table.concat(quoted, ",") end
    if working_dir and working_dir ~= "" then ps = ps .. " -WorkingDirectory " .. M.ps_quote(working_dir) end
    ps = ps .. " -WindowStyle Hidden -PassThru; $p.Id"
    assert(not ps:find('"', 1, true), "PowerShell command must not contain double quotes")
    return 'powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -Command "' .. ps .. '"'
end

--- The PID PowerShell printed, or nil.
function M.parse_pid(text)
    for _, line in ipairs(lines(text or "")) do
        local pid = line:match("^%s*(%d+)%s*$")
        if pid then return tonumber(pid) end
    end
    return nil
end

--- `tasklist` filtered to one PID, CSV without header.
function M.tasklist_command(pid)
    return 'tasklist /FI "PID eq ' .. math.floor(tonumber(pid)) .. '" /NH /FO CSV'
end

--- Whether `tasklist_command(pid)` output shows `pid` alive, optionally requiring the image name
--- (case-insensitive) so a recycled PID isn't mistaken for our process.
function M.tasklist_has(text, pid, image)
    for _, line in ipairs(lines(text or "")) do
        local name, p = line:match('^"([^"]+)","(%d+)"')
        if name and tonumber(p) == tonumber(pid) then
            return image == nil or name:lower() == tostring(image):lower()
        end
    end
    return false
end

function M.taskkill_command(pid)
    return "taskkill /PID " .. math.floor(tonumber(pid)) .. " /T /F"
end

--- File name part of a Windows path.
function M.basename(path)
    return (tostring(path):match("([^\\/]+)$")) or tostring(path)
end

--- Directory part of a Windows path ("" when there is none).
function M.dirname(path)
    return (tostring(path):match("^(.*)[\\/][^\\/]*$")) or ""
end

return M
