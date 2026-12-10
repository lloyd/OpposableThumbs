local DAY = 86400
local now = math.floor(now() / 1000)

-- Days since 1970 to a date and back, since a script has no os.date.
local function epoch(y, m, d)
  if m <= 2 then
    y = y - 1
  end
  local era = math.floor(y / 400)
  local yoe = y - era * 400
  local doy = math.floor((153 * (m > 2 and m - 3 or m + 9) + 2) / 5) + d - 1
  return era * 146097 + yoe * 365 + math.floor(yoe / 4) - math.floor(yoe / 100) + doy - 719468
end
local function stamp(t)
  local z = math.floor(t / DAY) + 719468
  local era = math.floor(z / 146097)
  local doe = z - era * 146097
  local yoe = math.floor((doe - math.floor(doe / 1460) + math.floor(doe / 36524) - math.floor(doe / 146096)) / 365)
  local doy = doe - (365 * yoe + math.floor(yoe / 4) - math.floor(yoe / 100))
  local mp = math.floor((5 * doy + 2) / 153)
  local m = mp < 10 and mp + 3 or mp - 9
  local y = yoe + era * 400 + (m <= 2 and 1 or 0)
  local s = t % DAY
  return string.format(
    "%04d-%02d-%02dT%02d:%02d:%02dZ",
    y,
    m,
    doy - math.floor((153 * mp + 2) / 5) + 1,
    math.floor(s / 3600),
    math.floor(s / 60) % 60,
    s % 60
  )
end

local from
if args.since then
  local y, m, d = string.match(args.since, "^(%d%d%d%d)%-(%d%d)%-(%d%d)$")
  if not y then
    error("since is a date, such as 2026-12-01")
  end
  from = epoch(tonumber(y), tonumber(m), tonumber(d)) * DAY
else
  from = now - math.max(args.days or 30, 1) * DAY
end
-- The report goes back a year, and no further than 2026.
from = math.max(from, now - 364 * DAY, epoch(2026, 1, 1) * DAY)
if from >= now then
  error("that hasn't happened yet")
end

local function need(r)
  if r.status == 401 or r.status == 403 then
    error(
      "Anthropic needs an admin key to show spend: call sign_in with connection anthropic. An account with no organization can't make one; its spend is at https://platform.claude.com/spending/cost"
    )
  end
  if r.status ~= 200 then
    local e = type(r.body) == "table" and r.body.error
    error("Anthropic answered " .. r.status .. ": " .. (type(e) == "table" and e.message or "no reason given"))
  end
  return r.body
end

-- Cents by one dimension over the whole range, 31 days to a request.
local fresh
local function cents(dimension, key)
  local sum, t = {}, from
  while t < now do
    local to = math.min(t + 31 * DAY, now)
    local page
    repeat
      local b = need(
        ops.cost({
          starting_at = stamp(t),
          ending_at = stamp(to),
          ["group_by[]"] = dimension,
          ["api_key_ids[]"] = key,
          limit = 1000,
          page = page,
        })
      )
      for _, row in ipairs(b.data) do
        local k = row.group[dimension] or ""
        sum[k] = (sum[k] or 0) + tonumber(row.cost.amount)
      end
      fresh = b.data_refreshed_at or fresh
      page = b.has_more and b.next_page or nil
    until not page
    t = to
  end
  return sum
end
local function usd(c)
  return math.floor(c + 0.5) / 100
end
local function ranked(sum, name)
  local out = {}
  for k, c in pairs(sum) do
    out[#out + 1] = {name = name(k), usd = usd(c)}
  end
  table.sort(out, function(a, b)
    if a.usd ~= b.usd then
      return a.usd > b.usd
    end
    return a.name < b.name
  end)
  return json.array(out)
end

local by_key = cents("api_key_id")
local ends = kv.get("key_ends")
local names, mine, same = {}, nil, 0
local after
repeat
  local b = need(ops.keys({limit = 1000, after_id = after}))
  for _, k in ipairs(b.data) do
    local hint = k.partial_key_hint or ""
    names[k.id] = k.name
    if ends and string.sub(hint, -#ends) == ends then
      mine, same = k, same + 1
    end
  end
  after = b.has_more and b.last_id or nil
until not after

local total = 0
for _, c in pairs(by_key) do
  total = total + c
end
local out = {
  from = stamp(from),
  to = stamp(now),
  counted_up_to = fresh,
  total_usd = usd(total),
  keys = ranked(by_key, function(id)
    return id == "" and "no key (Console and sign-ins)" or names[id] or id
  end),
}
if same == 1 then
  out.thumbs_key = {
    name = mine.name,
    usd = usd(by_key[mine.id] or 0),
    models = ranked(cents("model", mine.id), function(m)
      return m == "" and "other" or m
    end),
  }
else
  out.note = ends and "which of these is the key thumbs uses isn't clear" or "thumbs isn't using an Anthropic key"
end
return out
