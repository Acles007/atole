# Contributing to ATOLE

1. Read `AGENTS.md` and `docs/development/architecture.md` before writing code.
2. Keep pull requests focused on a single failure mode or milestone.
3. Never commit proprietary game files, dumps, caches, saves, or private system paths.
4. Keep commits atomic and include required `AI-Harness` / `AI-Model` / `AI-Role` trailers (or `AI-Disclosure: none` for human-only commits).
5. Install the repository Git hooks before committing:
   ```powershell
   git config core.hooksPath .githooks
   ```
6. Pair performance claims with `ATOLE_CAPTURE=0` measurements and separate visual checks.
