# Bench runs see only the tools they were given

## TL;DR

**Goal:** A config can leave out `~/.thumbs/adapters`, and traces report cache writes, so a benchmark run is private and costed right.

**Context:** In Toolapalooza's horizon runs, 101 of OT's 434 tools came from the user's own adapters, 38k characters of each request.  One task called `teamworks_userinfo`.  Cache writes are folded into `tokens_in`.

**In:**
- A `home_adapters` config key
- Cache writes in usage, traces and `thumbs run` output

**Out:**
- Toolapalooza's adapter, which sets the key
- Built-in tools

## Decisions

- **`home_adapters = false` drops the home dir from the adapter list.**  Today `~/.thumbs/adapters` always comes first and `adapters` only adds to it.  Default true, so nothing changes for people.  Rule 16: the bench is a config, not a fork.
- **Cache writes get their own field.**  `Usage` gains `cache_write` beside `cached`, from `cache_creation_input_tokens`; `prompt` still holds the whole prompt.  `model.called` and `turn.ended` record it, and `thumbs run` prints it, so a bench can price writes at 1.25 times and reads at 0.1 times.
- **Measured from the trace.**  The 101 tools and 38k characters are the first `model.called` request blob of `horizon-fanout-10`, split by adapter name.

## Done when

- A test: with `home_adapters = false` a node registers no tool from `~/.thumbs/adapters`, and with it unset it does.
- A test: an Anthropic stream with `cache_creation_input_tokens` reports it as `cache_write`, in the trace and in `thumbs run` JSON.
- Toolapalooza's OT adapter sets the key, and a horizon run's requests hold only MCP and built-in tools.

## Plan

1. `home_adapters`, with its test.
2. `cache_write` through usage, trace and `thumbs run`.
