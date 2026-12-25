# Shader Cache Policy

- Shaders live in `shaders/replace/` as clean HLSL source + attribution metadata only.
- Compiled DXIL/PSO caches belong in gitignored `cache/` directories.
- Every PR touching shader translation, `shaders/replace/`, or `atole-mh` PSO layout MUST state whether existing user caches remain valid or require invalidation/re-warming.

## Hito 3 Host Shader Cache

`crates/atole-core/src/d3d12_host.rs` persists the final `HostShader` returned
by `larp_shader::emit::translate` after shader replacements have been applied.
The cache payload is a compact little-endian serialization with magic `HSH1`:

- stage (`HwStage`) and the translated DXIL container bytes;
- user-data dwords, immediate samplers / static samplers, root CBVs/SRVs/UAVs;
- root-indexed view metadata, half views/accesses, LDS meetings, constant
  reads, slot views;
- promoted CBVs/SRVs/table SRVs/bundle count/table samplers/table UAVs, raw UAV
  shift base and packed-shift flag.

The payload is not just raw DXIL: a cache hit can rebuild the root signature
without retranslating or reparsing the console container. Any payload that does
not start with `HSH1`, has truncated/invalid fields or trailing bytes is treated
as a miss and retranslated.

Each entry is addressed by `ShaderCacheKey` (`shader_hash` = full BLAKE3 of the
console shader bytes, `stage` code vertex=0/pixel=1/compute=2/mesh=3,
`driver_version` = GPU probe driver fingerprint, `agility_version` =
`1.620.2/620`, and `atole_flags`). `atole_flags` is a digest of:

- adapter vendor/device id and name;
- AMD/no-DXR policy: `no_dxr`, `guarded_shaders`, `glass_prepass`,
  `skip_shadow_mesh`, `rt_miss`, `soft_rt`, `fsr`, `frame_generation`,
  `wave64_native`;
- translator version tag `atole-shader-v0.9.2+miss1+wave32cap1`;
- every `larp_shader::SWITCHES` environment value (unset vs set);
- effective `larp_shader::emit::shader_opt()` mask;
- host wave-32 retry capability (`host_wave32_supported`), encoded only when true so a
  32-lane-capable host never shares keys with a wave64-native host, and
  `wave32_replacements=refuse` on wave64-only hosts. The translator version
  bump to `+wave32cap1` means entries written by the previous `+miss1` build
  require one safe re-warm (they miss and are retranslated); the refusal
  token (Hito 4A) is part of the digest for every wave64-only host, so older
  wave64-native entries also miss once and re-translate (those that embedded
  wave32-only replacements now keep the translator's wave64 path); afterwards
  wave64-native keys stay stable across hosts;
- `Replacements::identity()` digest (or `none` when unavailable).

The cache file is `atole_shaders.bin` in the configured cache directory
(`Config::load().cache_dir`, default outside the repo; override with
`ATOLE_CACHE_DIR`/`LARP_CACHE_DIR`; any repo path is refused by
`policy::ensure_outside_repo`). `cache/` and `*.bin` are gitignored: never
commit compiled DXIL or caches. Writes are atomic (`tmp-<pid>` + `sync_all` +
rename) with rollback on failure. The file header is `ATSHCACHE\0` + format
version 1 + entry count; every entry stores its canonical key bytes, payload
and BLAKE3, and a BLAKE3 trailer covers the whole file. A missing file starts
empty; a truncated, wrong-version, oversized (>1 GiB) or bad-checksum file is
ignored/rebuilt with `file_corrupt=true` (no silent corruption); an individual
entry with a bad digest or non-`HSH1` payload is dropped and retranslated.
Because entries are content-addressed by the full key, a warm restart
(open the same file after a new process start) reuses every matching
`HostShader`/DXIL without retranslating; changing any key component produces a
miss and a new entry without touching unrelated entries.

Translator behavior change (Hito 4C): `descriptor_data` in
`crates/atole-shader/src/emit/lower.rs` now zeroes the destination SGPRs for
`ResourceHeap` descriptor-data loads without descriptor use when the RT-miss
policy (`sites::missed()` / no-DXR host) is active, instead of returning
`a_descriptor_read_only_as_data_is_not_supported`. This only changes shaders
that previously failed and were therefore never stored in the cache, so
existing `HSH1` entries remain valid and `TRANSLATOR_VERSION` is unchanged
(`atole-shader-v0.9.2+miss1+wave32cap1`). The `CS_TraceShadowRays*` variants
that now translate are cached on their next request; failures are never cached.

Changing any switch, policy, replacement folder or translator version therefore
invalidates affected keys automatically. Caches from builds before `HSH1`
payload support fail `HSH1` magic validation and are retranslated safely.
