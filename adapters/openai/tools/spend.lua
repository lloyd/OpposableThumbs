local DAY, PROJECTS = 86400, 30
local now = math.floor(now() / 1000)

local function epoch(y, m, d)
  if m <= 2 then
    y = y - 1
  end
  local era = math.floor(y / 400)
  local yoe = y - era * 400
  local doy = math.floor((153 * (m > 2 and m - 3 or m + 9) + 2) / 5) + d - 1
  return era * 146097 + yoe * 365 + math.floor(yoe / 4) - math.floor(yoe / 100) + doy - 719468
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
-- Costs come in whole UTC days.
from = math.floor(math.max(from, now - 364 * DAY) / DAY) * DAY
if from >= now then
  error("that hasn't happened yet")
end

local function need(r)
  if r.status == 401 or r.status == 403 then
    error(
      "OpenAI needs an admin key to show spend: call sign_in with connection openai. Only an organization's owner can make one; otherwise its spend is at https://platform.openai.com/usage"
    )
  end
  if r.status ~= 200 then
    local e = type(r.body) == "table" and r.body.error
    error("OpenAI answered " .. r.status .. ": " .. (type(e) == "table" and e.message or "no reason given"))
  end
  return r.body
end

local function dollars(dimension, key)
  local sum, page = {}, nil
  repeat
    local b = need(
      ops.cost({start_time = from, end_time = now, group_by = dimension, api_key_ids = key, limit = 180, page = page})
    )
    for _, bucket in ipairs(b.data) do
      for _, row in ipairs(bucket.results) do
        local k = row[dimension] or ""
        sum[k] = (sum[k] or 0) + tonumber(row.amount.value)
      end
    end
    page = b.has_more and b.next_page or nil
  until not page
  return sum
end
local function usd(d)
  return math.floor(d * 100 + 0.5) / 100
end
local function ranked(sum, name)
  local out = {}
  for k, d in pairs(sum) do
    out[#out + 1] = {name = name(k), usd = usd(d)}
  end
  table.sort(out, function(a, b)
    if a.usd ~= b.usd then
      return a.usd > b.usd
    end
    return a.name < b.name
  end)
  return json.array(out)
end

local by_key = dollars("api_key_id")
local ends = kv.get("key_ends")
ends = ends or ""
local names, mine, same = {}, nil, 0
-- Keys are listed a project at a time.
local fns = {}
for i, p in ipairs(need(ops.projects({limit = 100})).data) do
  if i <= PROJECTS then
    fns[i] = function()
      return need(ops.keys({project = p.id, limit = 100})).data
    end
  end
end
for _, keys in ipairs(parallel(fns)) do
  for _, k in ipairs(keys) do
    names[k.id] = k.name
    -- How much of the end a redacted key shows varies.
    local tail = string.match(k.redacted_value or "", "[^%.%*]+$")
    tail = tail or ""
    local n = math.min(#tail, #ends)
    local shown, held = string.sub(tail, -n), string.sub(ends, -n)
    if n >= 3 and shown == held then
      mine, same = k, same + 1
    end
  end
end

local total = 0
for _, d in pairs(by_key) do
  total = total + d
end
local out = {
  days = math.ceil((now - from) / DAY),
  total_usd = usd(total),
  keys = ranked(by_key, function(id)
    return id == "" and "no key" or names[id] or id
  end),
}
if same == 1 then
  out.thumbs_key = {
    name = mine.name,
    usd = usd(by_key[mine.id] or 0),
    models = ranked(dollars("line_item", mine.id), function(m)
      return m == "" and "other" or m
    end),
  }
else
  out.note = ends ~= "" and "which of these is the key thumbs uses isn't clear" or "thumbs isn't using an OpenAI key"
end
return out
