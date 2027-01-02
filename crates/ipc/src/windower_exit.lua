-- Crystal Launcher, loaded only for this game. No chat, input or IPC bindings.
_addon.name = 'CrystalExit'
_addon.author = 'Offset'
_addon.version = '2'

local path = windower.addon_path .. 'shutdown'
local consumed, pending, watching

-- Wine with stock LightLuggage only. Disconnect while Windower and its
-- inventory services are still alive. Never close on an elapsed timer alone.
local function observe_logout()
    if watching then return end
    windower.register_event('logout', function()
        if pending and not pending.logout then pending.logout = os.time() end
    end)
    windower.register_event('login', function()
        if pending then pending.cancelled = true end
    end)
    watching = true
end

local function progress(flag, expires, now)
    local p = pending
    if not p or p.expires ~= expires or p.flag ~= flag then
        pending = nil
        return
    end
    if p.cancelled or now < p.sent or now >= expires + 37 then
        pending = nil
        return '-'
    end
    if not p.logout then return end
    local ok, info = pcall(windower.ffxi.get_info)
    if not ok or not info or info.logged_in ~= false then
        -- The event may precede the change in get_info by a frame.
        if not p.quiet and now - p.logout <= 2 and ok and info and info.logged_in == true then return end
        pending = nil
        return '-'
    end
    if not p.quiet then
        p.quiet, p.last, p.flag = now, now, '~'
        return p.flag
    end
    if now < p.last or now - p.last > 2 then
        pending = nil
        return '-'
    end
    p.last = now
    if now - p.quiet >= 5 and p.flag == '~' then
        p.flag = '='
        return p.flag
    end
end

local function process(flag, expires)
    local now = os.time()
    if flag ~= '?' and flag ~= '!' then return progress(flag, expires, now) end
    pending = nil
    if not expires or expires == consumed or expires < now or expires > now + 5 then return end
    -- An interrupted reply must never repeat a command the player has cancelled.
    consumed = expires
    local info = windower.ffxi.get_info()
    if not (info and info.logged_in and not info.menu_open and not info.chat_open
            and not windower.console.visible()) then return '-' end
    if flag == '!' then
        observe_logout()
        pending = { expires = expires, sent = now, flag = '+' }
    end
    if pcall(windower.chat.input, pending and '/logout' or '/shutdown') then return '+' end
    pending = nil
    return '-'
end

local function poll()
    coroutine.schedule(poll, 1)
    if not windower.file_exists(path) then pending = nil return end
    local f = io.open(path, 'r+b')
    if not f then pending = nil return end
    local marker = f:read(32) or ''
    local flag, expiry = marker:match('^([?!+~=%-])([1-9]%d*)$')
    if flag and #marker < 32 then
        local ok, reply = pcall(process, flag, tonumber(expiry))
        if ok and reply then
            f:seek('set', 0)
            if f:read(32) == marker then
                f:seek('set', 0)
                f:write(reply)
            end
        end
    else
        pending = nil
    end
    f:close()
end

coroutine.schedule(poll, 1)
