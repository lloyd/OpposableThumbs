local function enc(s)
  return (string.gsub(s, "[^%w%-%._~]", function(c)
    return string.format("%%%02X", string.byte(c))
  end))
end
local n = math.min(math.max(args.limit or 10, 1), 30)
local r = http.send({url = "https://api.github.com/search/repositories?per_page=" .. n .. "&q=" .. enc(args.query)})
if r.status == 403 or r.status == 429 then
  error(
    "GitHub's signed-out limit is ten searches a minute. Wait a minute or carry on without it; don't sign in for this"
  )
end
if r.status ~= 200 then
  error("GitHub answered " .. r.status)
end
local body = json.decode(r.body)
local repos = {}
for i, x in ipairs(body.items) do
  repos[i] = {
    repo = x.full_name,
    about = x.description,
    stars = x.stargazers_count,
    language = x.language,
    pushed = x.pushed_at,
  }
end
return {total = body.total_count, repos = json.array(repos)}
