# 20261205-hill-climb: beat Pi on gemma-4-e4b on every axis, and make thumbs a place to try tool designs

- owner: Lloyd
- amendment: no - it measures the harness the rules describe and changes only what the measurements justify

## Why

The first full race on the 25-task Aider Polyglot subset (gemma-4-e4b on llama-server, one sample per task) has thumbs ahead on partial credit and behind on requests, output tokens and wall time.  Forensics on the traces says why: gemma's hidden reasoning is dropped between calls, so thumbs plans again on every call, and its loop guards fire too late to save anything.  Pi's low request count is partly quitting (10 of 22 turns changed no file).

Each difference between the two harnesses is now a config switch, so the question is which ones matter.  A run takes over an hour and one sample per task is noisy (grade-school scored 0/20, 20/20 and 12/20 for thumbs across three rounds), so the first job is a faster, honest way to measure.

## Goals

1. **A fast screen that agrees with the slow race.**  Pick the tasks that tell harnesses apart, run more of them at once, and cache model calls so a change only pays for the steps it changes.
2. **Know what each lever is worth,** starting from thumbs set up as Pi and adding one lever at a time.
3. **Beat Pi on every axis** on the 25-task subset: partial credit, tokens, requests, wall time, CPU and RAM.
4. **A tool design bench:** replay the moments where the model chose an edit, with a different tool design, and score the call it makes.  One model call per sample instead of a whole task.
5. Then the next model (gemma-4-26b-a4b), and Claude Haiku and Sonnet through the gateway.

## Gates

Each bar is written before the run that tests it.  A failed gate stops its phase, and the result says so.

| Gate | Bar | Passes when |
|---|---|---|
| G1 instrument | thumbs with the `pi-equiv` profile vs Pi on the 8-task dev subset, 3 runs each, default sampling | mean partial credit within 0.10, and median output tokens per task and median requests per task within 25% |
| G2 screen | the fast screen vs the slow race on `pi-equiv`, `ot-default` and `ot-next` | the screen orders the three configs the same way on mean partial credit and on total output tokens |
| G3 lever | one lever added to a base config, on the screen | its target metric improves with a paired bootstrap 90% interval that excludes zero, and mean partial credit drops by no more than 0.03 |
| G4 replay | the edit-design replay bench vs full runs | the edit design that wins on replay also has the lower failed-edit rate in a full run |
| Exit | thumbs vs Pi on the 25-task subset, 2 runs each, default sampling, interleaved at the same concurrency | thumbs is at least Pi on mean partial credit, and at most Pi on total output tokens, total tokens, median requests per task, total wall time, median CPU seconds and peak RSS |

## Order of work

1. Throughput: how many llama-server slots this machine runs before per-slot speed falls off.
2. The screen's task set, chosen from every run so far: tasks where the harnesses or the runs disagree, weighted toward short ones.
3. A caching proxy and a deterministic screen mode (temperature 0), and a check of how deterministic it is.
4. G1.  A failure means a difference between the harnesses is still hiding, and finding it comes before the ladder.
5. G2, then the ladder (G3): reasoning replay first, then the edit fixes, the guards, the length nudge, the prompt and the tool text.
6. The replay bench (G4), then edit designs on it: exact text replacement, line ranges, anchored lines, unified diff.
7. The exit run.  After it, the same protocol on gemma-4-26b-a4b and on Haiku and Sonnet.

## Decisions

- **Default sampling for the gates that compare with Pi** (G1 and the exit), so the numbers mean what the first race meant.  Temperature 0 is only for the screen, where it buys paired comparisons.
- **Tokens and requests are the efficiency metrics during the climb,** because they don't depend on how busy the server is.  Wall time is measured in the exit run, with both harnesses at the same concurrency.
- **Pi's prompt and tool text never enter this repo.**  `bench/pi_profile.py` copies them from a Pi session at bench time.

## Open questions

- Does replaying gemma's reasoning move the prompt cache?  Reasoning sent back within a turn only adds to the end, but dropping it at the end of a turn rewrites the middle (rule 11).
- Is temperature 0 on llama-server deterministic enough for a cache to hit after the first divergence?
