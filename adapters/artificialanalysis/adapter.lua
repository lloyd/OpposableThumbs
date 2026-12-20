-- Artificial Analysis's ratings of models: the Intelligence Index and what
-- each costs.  The free tier's list is the only read, and a free key gets
-- 100 requests a day.  Their terms ask that the numbers be credited to
-- https://artificialanalysis.ai/ wherever they're shown.
return {
  name = "artificialanalysis",
  description = "Artificial Analysis's ratings of AI models: intelligence index and price per model",
  hosts = {"artificialanalysis.ai"},
  base_url = "https://artificialanalysis.ai",
  only = {"GET /api/v2/language/models/free"},
  auth = {
    send = {header = "x-api-key"},
    page = "https://artificialanalysis.ai/api-key-management-redirect",
    asks = "API key",
    why = "A free Artificial Analysis API key, so thumbs can rate models by intelligence and price in /model.",
    check = "models",
  },
  operations = {models = {path = "/api/v2/language/models/free", query = {"page"}, hidden = true}},
  tools = {
    ratings = {
      description = "How smart and how costly AI models are, by Artificial Analysis's Intelligence Index: each model's index, its price per million input and output tokens, and its cost per index task, smartest first. Credit Artificial Analysis (artificialanalysis.ai) when showing these.",
      input = {
        type = "object",
        properties = {
          query = {
            type = "string",
            description = "Only models whose name or maker has this, such as gemini or Claude Opus",
          },
          limit = {type = "integer", description = "At most this many, 20 if not given"},
        },
      },
    },
  },
}
