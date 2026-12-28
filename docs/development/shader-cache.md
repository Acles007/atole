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
- the pinned mesh-hybrid DXIL codegen revision (`dxil_codegen_rev=v11_cg14` from `atole_mh::DXIL_CODEGEN_REV`), so changing the mesh converter revision invalidates older `atole_shaders.bin` entries automatically;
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

### Append-only journal for large caches

The v1 main-file format is unchanged, so existing `atole_shaders.bin` caches
remain valid and readable. To keep inserting one new shader O(entry) instead of
O(cache), the cache switches adaptively to an append-only journal next to the
main file, `<cache>.journal` (i.e. `atole_shaders.bin.journal` in the same
already-policy-validated directory). While the estimated serialized size of
all entries is at most 8 MiB (`JOURNAL_THRESHOLD_BYTES`), `put` keeps rewriting
the whole main file atomically as before, which also repairs a corrupt main
file on the next write. When a valid main file is already larger than the
threshold at open, or when an insert crosses the threshold, the main file is
persisted in full once (atomic replace) and subsequent puts append to the
journal. If the main file was missing or corrupt at open, the first write is
forced to rewrite the main file in full before journal mode can be used.

The journal is little-endian and uses header magic `ATSHJRNL\0` (9 bytes) +
format version `u32` (= 1), followed by records with exactly the same layout as
a v1 entry: `key_digest[32] | key_len u32 | canonical_key_bytes | stage u8 |
payload_len u32 | payload | payload_digest[32]`. Each record is self-verifying
(canonical key -> key digest, payload -> payload digest). `put` validates the
payload size and the logical serialized cache total (still capped at 1 GiB with
`CacheTooLarge`, plus the journal file size cap), appends the record, flushes
and `sync_data`s it, and only then commits the entry to the in-memory map
(append failure leaves the map unchanged). On open the main file is loaded as
before and the journal is replayed afterwards so later records win, including
same-key replacements. A trailing record truncated by a crash is ignored and
trimmed without marking the main file corrupt; a complete record with a bad
digest is discarded, counted in `corrupt_entries`, and stops replay of the rest
of the journal (the corrupt suffix is trimmed). `file_corrupt` continues to
reflect only the main file. When the main file is valid and the journal has
records, reaching 16 MiB or 256 records (`COMPACT_JOURNAL_BYTES` /
`COMPACT_JOURNAL_RECORDS`) compacts it during open by folding all entries into
a single atomic rewrite of the main file and removing the journal; below those
thresholds open leaves the journal in place to avoid startup cost.
`invalidate_all` removes any journal before writing an empty valid main
file, as do non-journal main-file rewrites, so a crash between the two steps
can only drop journal-only cache entries and can never replay a stale journal
over the new main file.

Translator behavior change (Hito 4C): `descriptor_data` in
`crates/atole-shader/src/emit/lower.rs` now zeroes the destination SGPRs for
`ResourceHeap` descriptor-data loads without descriptor use when the RT-miss
policy (`sites::missed()` / no-DXR host) is active, instead of returning
`a_descriptor_read_only_as_data_is_not_supported`. Under the same RT-miss
policy, and only for programs with an inlined ray-tracing walk
(`Resources::bvh`), a retry after every form refused a lane mask holding lanes
outside EXEC read as data (`MASK_ELSEWHERE`) now reads that mask as zero instead
of returning `a_lane_mask_holding_lanes_elsewhere_read_as_data_is_not_supported`.
Both changes only affect shaders that previously failed and were therefore
never stored in the cache, so existing `HSH1` entries remain valid and
`TRANSLATOR_VERSION` is unchanged (`atole-shader-v0.9.2+miss1+wave32cap1`). The
`CS_TraceShadowRays*` variants that now translate are cached on their next
request; failures are never cached.

Changing any switch, policy, replacement folder, translator version or mesh DXIL
codegen revision therefore invalidates affected keys automatically. Caches from
builds before `HSH1` payload support fail `HSH1` magic validation and are
retranslated safely.

### Mesh-hybrid DXIL bundles (`v11_cg14`)

`atole-mh` exposes `mh_abi::DXIL_CODEGEN_REV` (`v11_cg14` for the pinned
`mesh-hybrid-rs v0.10.16`). Mesh bundles live under
`<cache_root>/mh_cache/v11_cg14/<layout>` (or `_np` for non-packed layouts) with
`meta_index.bin`, `pso_cache.bin` v2 and `pipeline_lib.bin` beside the revision
directory — all outside the repository (`policy::ensure_outside_repo`). Older
`v11_cg12`/`v11_cg13` directories are ignored and preserved untouched.

`atole-cli warm-cache` validates the `v11_cg14` layout and `atole_shaders.bin`
without a `d3d12.dll` dependency. `warm-cache --capture-log <DIR> [--shader-dir
<DIR>]` additionally prepares captured Mesh PSOs offline through `mh-emu`'s
public `convert_or_load_bundle` API from `<log_dir>/capture.jsonl` and
`<log_dir>/shaders/*.(ms|ps|as).dxil`, then writes the bundles into the same
external cache tree for a zero-retranslation warm restart.
