-- The Gemini API as an account: which models a key can use.  `only` keeps
-- every script to that one read.
return {
  name = "gemini",
  description = "The user's Gemini API account, from Google AI Studio",
  hosts = {"generativelanguage.googleapis.com"},
  base_url = "https://generativelanguage.googleapis.com",
  only = {"GET /v1beta/openai/models"},
  auth = {
    page = "https://aistudio.google.com/apikey",
    asks = "API key",
    why = "A Gemini API key from Google AI Studio.",
  },
  operations = {models = {path = "/v1beta/openai/models", hidden = true}},
}
