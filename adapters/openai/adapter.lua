-- The OpenAI API as an account: which models a key can use, and what its
-- organization has spent.  `only` keeps every script to these reads, since
-- an admin key can do a lot more.
return {
  name = "openai",
  description = "The user's OpenAI API account: spend by key and model",
  hosts = {"api.openai.com"},
  base_url = "https://api.openai.com",
  only = {
    "GET /v1/models",
    "GET /v1/organization/costs",
    "GET /v1/organization/projects",
    "GET /v1/organization/projects/*",
  },
  auth = {
    page = "https://platform.openai.com/settings/organization/admin-keys",
    asks = "admin key",
    starts = "sk-admin-",
    why = "An OpenAI admin key, so thumbs can read what your API keys spend. The key that answers chats can't see spend. Only an organization's owner can make one.",
    check = "projects",
  },
  operations = {
    models = {path = "/v1/models", hidden = true},
    projects = {path = "/v1/organization/projects", query = {"limit", "after"}, hidden = true},
    keys = {path = "/v1/organization/projects/{project}/api_keys", query = {"limit", "after"}, hidden = true},
    cost = {
      path = "/v1/organization/costs",
      query = {"start_time", "end_time", "group_by", "api_key_ids", "limit", "page"},
      hidden = true,
    },
  },
  tools = {
    spend = {
      description = "What the user's OpenAI API keys cost, in US dollars: the key thumbs answers with, by model, and every other key. Not a ChatGPT plan's usage. Needs sign_in with an admin key, so only when the user asked about spend.",
      input = {
        type = "object",
        properties = {
          days = {type = "integer", description = "The last this many days, 30 if not given"},
          since = {type = "string", description = "Instead of days: from this UTC date, such as 2026-12-01"},
        },
      },
    },
  },
}
