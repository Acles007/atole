# Working on ATOLE

Make every problem reproducible and keep every change small, clean, and easy to review.
For a local checkout, read `AGENTS.local.md` if present. **Keep its contents strictly private** (never copy local paths, usernames, or game file names into commits, code, PRs, or docs).
Both **Antigravity** and **OpenCode** read this file alongside `HANDOFF.md`.

## 1. Start with the goal (Mandatory Session Boot)

Before editing any file:
1. Read `AGENTS.md`, `AGENTS.local.md` (if present), and `HANDOFF.md`.
2. Confirm the current git branch, `git status`, latest commit, and the single active atomic task in `HANDOFF.md`.
3. Preserve existing local changes and human authorship. Stop work immediately on any paused goal. A status question alone does not change the goal.
4. Read `CONTRIBUTING.md` and `docs/development/architecture.md` to trace the producer and every affected consumer. Prefer the smallest fix that resolves the actual failure.
5. Respect the user's scope for commits, pushes, tags, publishing, and installs. Default to a human merge.

## 2. Protect users, hardware, and legality

- **Zero proprietary/private leaks**: Keep personal settings, game executables/assets, private reports, crash dumps, saves, shader caches, and absolute local paths out of commits and release packages. Use isolated synthetic fixtures for tests.
- **Public prose rule**: Always write **"the game"** or **"the title"** in public documentation, commits, and PRs. Never expose local disk paths, private crash logs, or unpublished build details.
- **Target hardware envelope (Primary)**: AMD Ryzen 7 7730U (iGPU Radeon Vega 8 / GCN 5, wave64 native, **MeshShader Tier-0**, **no hardware DXR**, 32 GB UMA system RAM) on Windows 10 with Agility SDK `1.620.2`.
- **Memory safety**: Because UMA titles can commit ~32 GB virtual memory, keep memory watchdog checks active and never allocate unbounded staging buffers without eviction/LRU caps.
- **Never interrupt a live session**: Never overwrite a running runtime directory or delete user saves/caches without explicit instruction.

## 3. Prove every change (Code + Visual + Performance)

- Run focused unit/integration checks (`cargo test --workspace`) and report exact observed results, untested hardware, and limitations. A successful build alone never proves runtime behavior.
- Follow `docs/development/performance.md`: keep scored timing runs strictly **capture-off**, compare like-for-like runs, report median + tail latencies (p95/p99), and document confounders.
- Pair performance changes with separate visual verification (`docs/development/testing.md`): inspect matched control vs. candidate frames and separate motion clips. Missing geometry, broken shaders, or unexplained regressions disqualify any speedup.
- For shader or pipeline changes, state cache impact (`docs/development/shader-cache.md`) and verify a warm restart.
- For risky changes, run a focused independent review (1–3 rounds max; stop on nits; recheck only changed behavior and open findings).

## 4. Antigravity <-> OpenCode Handoff & Commit Signing

This project alternates between **Antigravity** and **OpenCode** depending on available credits.

### Mandatory Git Trailers (enforced by `.githooks/commit-msg`)
Every commit authored or assisted by an AI agent MUST end with exact execution metadata:

```text
AI-Harness: <Antigravity | OpenCode>
AI-Model: <exact-runtime-model-id>
AI-Role: <implementation | review | docs | test>
Co-authored-by: <exact-runtime-model-id> via <Antigravity | OpenCode> <noreply@atole.local>
```

Rules:
- **Never guess a model name.** Use only the real model identifier reported in your active session.
- Separate implementers from reviewers. Omit a model used only to draft a PR description from implementation credit.
- Purely human commits with zero AI assistance must include `AI-Disclosure: none`.

### Mandatory Handoff before switching harness
Before ending a session or switching tools, invoke skill `.agents/skills/handoff-and-sign/SKILL.md`:
1. Leave the working tree clean (atomic signed commit or explicit WIP note on a feature branch).
2. Update `HANDOFF.md` with exact commit hash, last test results, blockers, and **one single next atomic task**.

## 5. Project Skills & Command Map

Use project skills in `.agents/skills/` for recurring workflows (a skill name grants no extra permissions):
- `.agents/skills/handoff-and-sign/SKILL.md`
- `.agents/skills/amd-vega-verify/SKILL.md`
- `.agents/skills/upstream-cherry-pick/SKILL.md`

```text
cargo test --workspace
cargo build --release --workspace
powershell -ExecutionPolicy Bypass -File scripts/get-runtimes.ps1
powershell -ExecutionPolicy Bypass -File scripts/verify-run.ps1 -Mode smoke
```

## 6. Pull Requests & Attribution

Follow `.github/pull_request_template.md`. Lead with the problem and concrete verification evidence.
Credit upstream repositories (`VODKA`, `vodka-rdna`, `pascalvodka`, `LARP-no-rtx-fix`, `victory-rx580`, `XboxCompatLayer`, `mesh-hybrid-rs`) in `UPSTREAM.md` and commit messages.
End every PR and Release note with an explicit **AI Disclosure** section.

## 7. Mandatory `mesh-hybrid` Freshness Check (Every Session)

At the start of every session, run `powershell -ExecutionPolicy Bypass -File scripts/check-mesh-sync.ps1` (see `.agents/skills/sync-mesh-hybrid/SKILL.md`).
`crates/atole-mh` consumes `mh-abi`, `mh-dxil`, `mh-d3d12-raw` and `mh-emu` directly from the pinned Git dependency in the workspace `Cargo.toml` (optional local override via gitignored `.cargo/config.toml`, template in `.cargo/config.toml.example`; when the local crate version differs from `Cargo.lock`, run `cargo update -p mh-abi -p mh-dxil -p mh-d3d12-raw -p mh-emu` to actually apply it). Never copy or port engine sources into this repository: compare the local `mesh-hybrid-rs` checkout declared in `AGENTS.local.md` against `refs/`/`UPSTREAM.md`, report whether the pinned tag/rev must be updated (`cargo update -p mh-emu`), and confirm the local override compiles cleanly. Never write local paths into tracked files.
