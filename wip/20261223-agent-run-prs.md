# Agents run the pull requests

## TL;DR

**Goal:** Every change lands through a pull request that an agent carries from opening to merge.

**Context:** Opposable thumbs is a small agent harness for tool search experiments. Agents could push straight to `main`, and finished pull requests waited for someone to press merge.

**In:**
- A local rule saying what the agent does, and when it needs Lloyd's yes.

**Out:**
- Agents that run in the cloud or in GitHub Actions.

## Decisions

- GitHub enforces the pull request and the checks. It can't enforce Lloyd's yes, because agents use Lloyd's account, so the rule asks the agent to say where it got it.
- The session that opens a pull request stays with it, so there is nothing new to host.
- Gemini's review stays advice, but the agent must answer it.

## Done when

- GitHub refuses a direct push to `main`.
- The rule is in the README.

## Plan

1. The rule.
2. Close.
