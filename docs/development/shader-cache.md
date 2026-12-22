# Shader Cache Policy

- Shaders live in `shaders/replace/` as clean HLSL source + attribution metadata only.
- Compiled DXIL/PSO caches belong in gitignored `cache/` directories.
- Every PR touching shader translation, `shaders/replace/`, or `atole-mh` PSO layout MUST state whether existing user caches remain valid or require invalidation/re-warming.
