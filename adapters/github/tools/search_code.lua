local function enc(s)
  return (string.gsub(s, "[^%w%-%._~]", function(c)
    return string.format("%%%02X", string.byte(c))
  end))
end
local r = http.send({
  url = "https://api.github.com/search/code?per_page=15&q=" .. enc(args.query),
  headers = {Accept = "application/vnd.github.text-match+json"},
})
if r.status == 401 then
  error("not signed in to GitHub: call sign_in with connection github, if the user asked for this")
end
if r.status ~= 200 then
  error("GitHub answered " .. r.status)
end
local body = json.decode(r.body)
local hits = {}
for i, x in ipairs(body.items) do
  local lines = {}
  for j, m in ipairs(x.text_matches or {}) do
    if j <= 2 then
      lines[j] = string.sub(string.gsub(m.fragment, "%s+", " "), 1, 200)
    end
  end
  hits[i] = {repo = x.repository.full_name, path = x.path, lines = json.array(lines)}
end
return {total = body.total_count, hits = json.array(hits)}
