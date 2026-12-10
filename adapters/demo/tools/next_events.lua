-- Every team on the account, fetched at once, merged and sorted by start.
local base = "https://api.example.com"
local me = json.decode(http.send({url = base .. "/me"}).body)
local fns = {}
for i, team in ipairs(me.teams) do
  fns[i] = function()
    return json.decode(http.send({url = base .. "/teams/" .. team .. "/events"}).body).events
  end
end
local out = {}
for _, events in ipairs(parallel(fns)) do
  for _, e in ipairs(events) do
    out[#out + 1] = e
  end
end
table.sort(out, function(a, b)
  return a.start < b.start
end)
local n = args and args.limit or 5
local first = {}
for i = 1, math.min(n, #out) do
  first[i] = out[i].title .. " " .. out[i].start
end
return first
