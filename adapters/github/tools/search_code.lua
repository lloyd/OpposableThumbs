local r = ops.code_search({q = args.query, per_page = 15})
if r.status == 401 then
  error("not signed in to GitHub: call sign_in with connection github, if the user asked for this")
end
if r.status ~= 200 then
  error("GitHub answered " .. r.status)
end
local body = r.body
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
