local SHOW = 40000
if not string.match(args.repo, "^[%w%-%._]+/[%w%-%._]+$") then
  error("repo is owner/name")
end
local function enc(s)
  return (string.gsub(s, "[^%w%-%._~/]", function(c)
    return string.format("%%%02X", string.byte(c))
  end))
end
local path = string.gsub(args.path, "^/+", "")
local r = http.send({
  url = "https://raw.githubusercontent.com/" .. args.repo .. "/" .. enc(args.ref or "HEAD") .. "/" .. enc(path),
})
if r.status ~= 200 then
  error("GitHub answered " .. r.status .. " for " .. args.repo .. " " .. path)
end
local from = math.max(args.from or 1, 1)
local next = from + SHOW
return {
  text = string.sub(r.body, from, next - 1),
  bytes = #r.body,
  more = next <= #r.body and ("call again with from = " .. next) or nil,
}
