-- The Anthropic API as an account: which models a key can use, and what its
-- organization has spent.  `only` keeps every script to these reads, since
-- an admin key can do a lot more.
return {
  name = "anthropic",
  description = "The user's Anthropic API account: spend by key and model",
  hosts = {"api.anthropic.com"},
  base_url = "https://api.anthropic.com",
  only = {"GET /v1/models", "GET /v1/organizations/api_keys", "GET /v1/organizations/analytics/cost"},
  auth = {
    send = {header = "x-api-key"},
    page = "https://platform.claude.com/settings/admin-keys",
    asks = "admin key",
    starts = "sk-ant-admin",
    why = "An Anthropic admin key, so thumbs can read what your API keys spend. The key that answers chats can't see spend. Only an organization's admin can make one.",
    check = "keys",
  },
  operations = {
    models = {path = "/v1/models", query = {"limit"}, headers = {["anthropic-version"] = "2023-06-01"}, hidden = true},
    keys = {
      path = "/v1/organizations/api_keys",
      query = {"limit", "after_id"},
      headers = {["anthropic-version"] = "2026-10-21"},
      hidden = true,
    },
    cost = {
      path = "/v1/organizations/analytics/cost",
      query = {"starting_at", "ending_at", "group_by[]", "api_key_ids[]", "limit", "page"},
      headers = {["anthropic-version"] = "2026-10-21", ["anthropic-beta"] = "analytics-usage-cost-2026-08-24"},
      hidden = true,
    },
  },
  tools = {
    spend = {
      description = "What the user's Anthropic (Claude) API keys cost, in US dollars: the key thumbs answers with, by model, and every other key. Needs sign_in with an admin key, so only when the user asked about spend.",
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
