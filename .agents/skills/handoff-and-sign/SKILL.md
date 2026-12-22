---
name: handoff-and-sign
description: Safely close an Antigravity or OpenCode session by running checks, making an atomic signed commit with exact model/harness trailers, and updating HANDOFF.md for seamless handoff.
---

# Skill: handoff-and-sign

Use this skill whenever the user asks to wrap up, switch between Antigravity and OpenCode, or save progress before running out of credits.

## Steps

1. **Verify before saving**
   - Run `cargo test --workspace`.
   - Run `git status` and `git diff --stat`.
   - Confirm no private paths (`AGENTS.local.md`, `C:\Users\...`), game files, dumps, or binaries are staged.

2. **Prepare an atomic signed commit**
   - Stage only related, verified files (`git add <files>`).
   - Write a concise commit message explaining *why* and the verification run.
   - Append exact trailers using your **real** active harness and model ID (never guess):
     ```text
     AI-Harness: <Antigravity|OpenCode>
     AI-Model: <exact-model-id>
     AI-Role: <implementation|review|docs|test|refactor>
     Co-authored-by: <exact-model-id> via <Antigravity|OpenCode> <noreply@atole.local>
     ```
   - Commit so `.githooks/commit-msg` validates privacy and signatures.

3. **Update `HANDOFF.md`**
   - Update:
     - Timestamp, Harness, real Model ID
     - Branch and exact commit hash (`git rev-parse --short HEAD`)
     - Exact result of the last verification
     - **One single next atomic task** (concrete files + acceptance check)
     - Paused / do-not-touch items
   - Append a 1-line entry to the handoff log table.
   - Commit `HANDOFF.md` (or amend into the final session commit if appropriate and unpushed).

4. **Final report to the user**
   - State commit hash, `git status` cleanliness, and the exact 1-line prompt to paste into the next harness.
