# Emacs keys in the terminal prompt

## TL;DR

**Goal:** The basic Emacs keys move, cut and paste in the terminal client's prompt.

**Context:** thumbs is a small agent harness with a terminal client.  Its prompt knew only some of the keys a shell user's hands expect, and a long message was slow to fix.

**In:**
- Moving by character, word and line
- Cutting, and pasting the last cut
- The same up, down and delete keys in pickers

**Out:**
- A kill ring, undo, search or key config
- New keys for answering a write

## Decisions

- **Confirming a write keeps Ctrl+Y and Ctrl+N.**  While a write waits, Ctrl+Y allows it instead of pasting, so a paste at the wrong moment approves the write.  The README says so.
- **One cut is kept.**  Cuts in a row join, and Ctrl+Y pastes them all.
- **Words are Emacs's.**  Alt+Backspace now stops at punctuation; Ctrl+W still cuts back to a space.
- **Up and Down move through a message's lines before they walk history.**
- **Control keys never type into a secret.**  Ctrl+H deletes and Ctrl+U clears.

## Done when

- Tests cover moving, cutting, joining cuts, pasting, history and secrets.
- `/help` and the README list the keys.
- `cargo xtask check` passes.

## Plan

1. The keys, their tests, `/help` and the README.
2. Delete this SOW.
