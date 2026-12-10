local SHOW = 200
if not string.match(args.repo, "^[%w%-%._]+/[%w%-%._]+$") then
  error("repo is owner/name")
end
local function enc(s)
  return (string.gsub(s, "[^%w%-%._~]", function(c)
    return string.format("%%%02X", string.byte(c))
  end))
end
local r = http.send({
  url = "https://api.github.com/repos/" .. args.repo .. "/git/trees/" .. enc(args.ref or "HEAD") .. "?recursive=1",
})
if r.status == 403 or r.status == 429 then
  error("GitHub's signed-out limit is used up for now. github_read_file still works; don't sign in for this")
end
if r.status ~= 200 then
  error("GitHub answered " .. r.status .. " for " .. args.repo)
end
local tree = json.decode(r.body)
local want = args.match and string.lower(args.match)
local paths, total = {}, 0
for _, e in ipairs(tree.tree) do
  if e.type == "blob" and (not want or string.find(string.lower(e.path), want, 1, true)) then
    total = total + 1
    if total <= SHOW then
      paths[total] = e.path
    end
  end
end
return {
  total = total,
  files = json.array(paths),
  more = (tree.truncated or total > SHOW) and "there are more: narrow it with match" or nil,
}
