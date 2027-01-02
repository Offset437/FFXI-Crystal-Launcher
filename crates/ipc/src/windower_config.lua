
-- Only the temporary helper for a deferred Config launch includes this code.
local request = windower.addon_path .. 'config'
local last_id, last_zone, last_index
local remaining, misses, queued, finished = 0, 0, false, false

local function player_in_world()
    local info = windower.ffxi.get_info()
    if not (info and info.logged_in and info.zone and info.zone > 0) then return end
    local p = windower.ffxi.get_player()
    if not (p and p.id and p.id > 0 and p.index and p.index > 0) then return end
    local actor = windower.ffxi.get_mob_by_index(p.index)
    if actor and actor.id == p.id then return p.id, info.zone, p.index end
end

local function warn()
    windower.add_to_chat(123, 'Crystal could not request Config. Use //load Config when ready.')
end

local function sample()
    queued = false
    if finished or remaining == 0 then return end
    -- A shutdown marker can disappear immediately after acknowledgement.
    -- Its expiry is five seconds into the host's 42-second countdown budget.
    -- Save probes during that countdown. A stale marker alone cannot extend it.
    local cooling = consumed and os.time() <= consumed + 37
    local ok, id, zone, index
    if not cooling then
        remaining = remaining - 1
        ok, id, zone, index = pcall(player_in_world)
    end
    if not ok or not id or windower.file_exists(path) then
        last_id = nil
    elseif id ~= last_id or zone ~= last_zone or index ~= last_index then
        last_id, last_zone, last_index = id, zone, index
    else
        if not windower.file_exists(request) then return end
        local file = io.open(request, 'r+b')
        if file then
            -- Consume first. Reloading the helper must not repeat a command.
            finished = true
            if file:read(2) ~= '?' then
                file:close()
                return
            end
            local pending = file:seek('set', 0) and file:write('+')
            if not file:close() or not pending then return warn() end
            local sent, result = pcall(windower.send_command, 'load Config')
            if not sent or result == false then warn() end
            return
        end
        misses = misses + 1
        if misses >= 5 then
            finished = true
            return warn()
        end
    end
    if remaining > 0 then
        queued = true
        coroutine.schedule(sample, 1)
    end
end

-- No polling at character selection. Login and zone transitions reset both
-- samples, including when a character logs back in with the same ID.
local function start()
    if finished then return end
    remaining, last_id = 60, nil
    if not queued then
        queued = true
        coroutine.schedule(sample, 1)
    end
end
windower.register_event('login', 'zone change', start)
windower.register_event('logout', function() remaining, last_id = 0, nil end)
local ok, info = pcall(windower.ffxi.get_info)
if ok and info and info.logged_in then start() end
