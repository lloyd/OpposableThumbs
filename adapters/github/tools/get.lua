if string.sub(args.path, 1, 1) ~= "/" then
  error("path starts with /")
end
local r = http.send({url = "https://api.github.com" .. args.path})
if r.status == 401 then
  error("not signed in to GitHub: call sign_in with connection github, if the user asked for this")
end
if r.status ~= 200 then
  error("GitHub answered " .. r.status .. ": " .. string.sub(r.body, 1, 300))
end
return json.decode(r.body)
