-- GitHub's own code search takes a sign-in, so this reads the likeliest
-- files itself, from the raw host, which counts against no API limit.
local FILES, AT_ONCE, HITS, BIG = 40, 10, 60, 300000
local CODE = {}
for e in string.gmatch(
  "py js ts tsx jsx mjs go rs rb java kt swift php cs c cc cpp lua sh ex dart scala json yaml yml md toml http graphql",
  "%a+"
) do
  CODE[e] = true
end
local LIKELY = {"api", "client", "auth", "login", "http", "request", "endpoint", "const", "config", "url", "readme"}
local NOISE = {"node_modules/", "vendor/", "dist/", "%.min%.", "lock"}

if not string.match(args.repo, "^[%w%-%._]+/[%w%-%._]+$") then
  error("repo is owner/name")
end
local function enc(s, keep)
  return (string.gsub(s, "[^%w%-%._~" .. (keep or "") .. "]", function(c)
    return string.format("%%%02X", string.byte(c))
  end))
end
local ref = args.ref or "HEAD"
local owner, repo = string.match(args.repo, "^(.-)/(.*)$")
local r = ops.get_tree({owner = owner, repo = repo, ref = ref, recursive = 1})
if r.status == 403 or r.status == 429 then
  error("GitHub's signed-out limit is used up for now. github_read_file still works; don't sign in for this")
end
if r.status ~= 200 then
  error("GitHub answered " .. r.status .. " for " .. args.repo)
end

local want = args.match and string.lower(args.match)
local all = {}
for i, e in ipairs(r.body.tree) do
  local p = string.lower(e.path)
  local ext = string.match(p, "%.(%a+)$")
  if e.type == "blob" and (e.size or 0) < BIG and ext and CODE[ext] and (not want or string.find(p, want, 1, true)) then
    local score = 0
    for _, w in ipairs(LIKELY) do
      if string.find(p, w, 1, true) then
        score = score + 1
      end
    end
    for _, w in ipairs(NOISE) do
      if string.find(p, w) then
        score = score - 10
      end
    end
    all[#all + 1] = {path = e.path, score = score, i = i}
  end
end
table.sort(all, function(a, b)
  if a.score ~= b.score then
    return a.score > b.score
  end
  return a.i < b.i
end)

local text = string.lower(args.text)
local hits, read = {}, math.min(FILES, #all)
for first = 1, read, AT_ONCE do
  local fns = {}
  for i = first, math.min(first + AT_ONCE - 1, read) do
    fns[#fns + 1] = function()
      return http.send({
        url = "https://raw.githubusercontent.com/" .. args.repo .. "/" .. enc(ref, "/") .. "/" .. enc(all[i].path, "/"),
      })
    end
  end
  for k, f in ipairs(parallel(fns)) do
    if f.status == 200 and string.find(string.lower(f.body), text, 1, true) then
      local n = 0
      for line in string.gmatch(f.body, "([^\n]*)\n?") do
        n = n + 1
        if #hits < HITS and string.find(string.lower(line), text, 1, true) then
          hits[#hits + 1] = all[first + k - 1].path .. ":" .. n .. ": " .. string.sub(
            string.gsub(line, "^%s+", ""),
            1,
            200
          )
        end
      end
    end
  end
  if #hits >= HITS then
    break
  end
end
return {
  hits = json.array(hits),
  read = read,
  files = #all,
  more = read < #all and "not every file was read: narrow it with match" or nil,
}
