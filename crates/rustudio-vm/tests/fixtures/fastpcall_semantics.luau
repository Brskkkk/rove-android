-- Compiled with Luau 0.746, -O2 and LuauCompileFastpcall=true.
-- The v14 fixture must execute without adapting instruction bytes.
local ok, a, b = pcall(function(x) return x + 1, "done" end, 41)
assert(ok and a == 42 and b == "done")
local failed, message = pcall(function() error("expected failure") end)
assert(not failed and string.find(message, "expected failure", 1, true))
local caught, transformed = xpcall(function() error("inner") end, function(e) return "handled" end)
assert(not caught and transformed == "handled")
local co = coroutine.create(function()
    local yes, result = pcall(function()
        local n = coroutine.yield("pause")
        return n + 1
    end)
    return yes, result
end)
local first, paused = coroutine.resume(co)
assert(first and paused == "pause")
local second, status, result = coroutine.resume(co, 41)
assert(second and status and result == 42)
return "fastpcall-ok"
