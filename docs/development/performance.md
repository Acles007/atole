# Performance Methodology

1. **Capture-off rule**: All scored benchmarks MUST run with `ATOLE_CAPTURE=0` and overlays disabled.
2. **Like-for-like**: Same power plan, plugged-in laptop, same Agility SDK (`1.620.2`), same shader cache state.
3. **Include tails**: Report median alongside p95/p99 frame times (or GPU us/dispatch) and document confounders (thermal throttling, background processes, pagefile paging).
4. **Warm-up**: Run one normal warm-up pass for local tests; verify a separate warm restart before tagging a release.
