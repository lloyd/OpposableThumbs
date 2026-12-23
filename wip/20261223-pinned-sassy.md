# Pin Sassy and turn on its review

## TL;DR

**Goal:** CI runs one pinned release of Sassy, and Gemini reviews each pull request for what it can't check.

**Context:** Opposable thumbs is a small agent harness for tool search experiments. It has no CI, and its commit gate rejects titles with more than one space after the area.

**In:**
- The shared workflow in CI, at `v0.3.3`, with `gemini-4-carbon`.
- Any number of spaces after `[area]` in the commit gate.

**Out:**
- Fixing older gaps between the README and the code.
- Blocking on what the review finds.

## Decisions

- Pinned, so a change to Sassy reaches this project only when it changes the tag.
- The review is advice. Its key is the `SASSY_LLM_KEY` secret, and pull requests from forks don't get it.
- The gate stays local: CI runs only Sassy, and running the full gate there is a separate change.

## Done when

- CI passes on the pull request, with a review comment on it.
- The gate accepts one space or more after `[area]`.

## Plan

1. The workflow and the README.
2. Close.
