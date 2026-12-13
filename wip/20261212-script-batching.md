# Scripts that batch, and survive a failed branch

## TL;DR

**Goal:** The model reaches for `code_run` to page and to make bulk writes, and knows `parallel` can keep going past a failed call.

**Context:** On the horizon set OT used `code_run` in 6 of 20 tasks.  In one, a single dead tool failed a whole `parallel` batch; `parallel(fns, {settled = true})` already keeps the others, but no description says so.

**In:**
- `code_run`'s description: paging, bulk writes, `settled`

**Out:**
- Changing `parallel`'s default
- Saving the scripts as tools

## Decisions

- **Only the description changes.**  `parallel` raising on the first failure is right for straight-line code (rule 27).  The description names `settled` and shows one line of a paged loop, since prompts are code (rule 17).
- **Measured by use.**  How many horizon tasks call `code_run`, and the model calls a task, before and after, from the `tool.called` and `model.called` events in each task's trace.

## Done when

- `code_run`'s description names `settled` and paging, and the tool-set hash changes.
- A horizon run, as in `20261212-stuck-answers`, records `code_run` use and model calls a task here, and success is not lower.

## Plan

1. The description.
2. The run, its numbers here.
