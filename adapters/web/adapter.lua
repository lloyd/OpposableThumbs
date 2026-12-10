-- The public web, read only: what the harness looks for API descriptions,
-- docs and web apps with.  It's the one connector that reaches any host, so
-- it has no sign-in, and no script a model writes can run on it.
return {
  name = "web",
  description = "Public pages and files",
  hosts = {"*"},
  only = {"GET *"},
  tools = {get = {public = true, description = "GET one public URL, with no cookies or tokens"}},
}
