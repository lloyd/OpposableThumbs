-- A synthetic club schedule API, for tests.  No real site has these urls.
return {
  name = "demo",
  description = "A youth soccer club's schedule",
  hosts = {"api.example.com"},
  base_url = "https://api.example.com",
  operations = {
    events = {
      path = "/teams/{team}/events",
      query = {"from", "to"},
      description = "A team's games and trainings between two dates",
    },
    me = {path = "/me", description = "The signed-in account and its teams"},
  },
  tools = {
    next_events = {
      description = "The signed-in account's next games and trainings",
      input = {
        type = "object",
        properties = {limit = {type = "integer", description = "How many, 5 if not given"}},
      },
    },
  },
}
