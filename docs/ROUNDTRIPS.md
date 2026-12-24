# Round trips are the cost model

Context: **who needs to read this, and when.** Anyone (human or agent) touching a protocol that talks to the
bucket: the publish path (`gitcask-wal/src/publish.rs`), sync levels and freshness (`sync.rs`, `handle.rs`),
checkpoints, compaction and its lease (`gitcask-server/src/ops.rs`, `coord.rs`),
LFS, or the `ObjectStore` backends themselves — and anyone writing or triaging simulation
scenarios (`crates/gitcask-server/tests/sim.rs`), because a sim fix that is correct but adds a happy-path request
is a regression, not a fix. Read it *before* designing the change, use §5 when writing the commit/PR, and
keep §2 current. It exists because gitcask runs on tmpfs host instances that own nothing but a bucket: every
user-visible latency is a sum of sequential store requests, and the manifest is a single CAS'd object with a hard
write-rate cap — so the number and shape of round trips *is* the performance design. Referenced from AGENTS.md
(read order and §5 working rules) and from the sim harness briefs.

**Correct is necessary, not sufficient.** gitcask's only durable primitive is a bucket with ~60–80 ms per
request, one serialized overwrite per second per object, and no transactions beyond single-object CAS.
Every protocol we design on top (publish, sync, compaction, checkpoints, leases) is judged on two
axes at once:

1. **Safety/liveness** — the simulation suite (`crates/gitcask-server/tests/sim.rs`) and the contract tests.
2. **Critical-path round trips** — how many *sequential* bucket requests a user-visible operation needs,
   and how many requests in total (cost, contention on CAS'd objects).

A change that is correct but adds a sequential round trip to a hot path is a regression. A fix for a
liveness bug that moves work onto the *failure* path and leaves the happy path at the same depth is the
right shape. This document is the thinking tool; apply it to every protocol change and say so in the commit.

## 1. The latency model
| Primitive | Cost | Notes |
|---|---|---|
| GET / PUT small object | 60–80 ms p50/p99 | one request = one round trip |
| Conditional GET (`If-None-Match`) → 304 | 15–18 ms | the cheapest "is anything new?" |
| HEAD | ≈ GET | never add one on a happy path (`download_object` skips it when `PackRef` already has the size) |
| 404 | free | probe, don't list |
| LIST | slow, paged, eventually-ish | never on a hot path (rule in AGENTS §5) |
| CAS overwrite of one object | serialized, ~1 write/s | a CAS'd object is a throughput cap; 412 is the normal contention signal |
| Range read of a big object | ~100 MB/s per connection | stripe for more; bulk bytes on their own pool |
| Compose | 1 request, no data transfer | ≤ 32 sources |

## 2. Budgets to defend (happy path, sequential depth → total requests)
| Operation | Depth | Requests | Where |
|---|---|---|---|
| Authentication (introspect mode) | 0 on a cache hit; 1 HTTP request to the introspection URL per cache miss. Initialize and internal import resolve/import can make separate target and source checks | 0 store requests; ≤ 1 HTTP request per effective cached TTL per token and optional repository per instance while resident. Concurrent misses for the same key coalesce. Evictions and uncached service errors can require another call | `auth/introspect.rs` |
| Any read (`info/refs`, ls-refs, web refs/resolve) | 1 cond GET (or 0 within `freshness_ttl`) | 1 | `sync.rs::freshness_check` |
| Cold Refs sync | 1 manifest GET → 1 round (checkpoint refs ∥ log tail segments) | no checkpoint: 1 + tail (2 with one segment); checkpoint: 2 + tail | `registry.rs::open`, `sync.rs` |
| Push request / publish (`process_batch`) | 1 freshness GET → pack PUT ∥ idx PUT ∥ log PUT (1 round) → manifest CAS (1 round) → best-effort pending-marker PUT | request: 6; already-synced publish: 5 | `publish.rs` |
| Receive-pack tip validation (including empty packs) | Local lookups / connectivity walk after the existing Full sync, before publish; missing tips are refused before log PUT or manifest CAS | 0 extra; warm push remains 6 requests with a pack, 4 for ref-only | `smart.rs::receive_pack_process` |
| Ref write API | 1 freshness GET → optional tag pack PUT ∥ idx PUT ∥ log PUT → manifest CAS → best-effort pending-marker PUT | ref-only: 4; annotated tag: 6 | `web/api/write.rs`, existing `publish.rs` |
| Commit / merge write API | 1 freshness GET → new-object pack PUT ∥ idx PUT ∥ log PUT → manifest CAS → best-effort pending-marker PUT; a fast-forward publishes no pack; already-merged returns after freshness | commit / merge commit: 6; fast-forward: 4; already merged: 1; cold packs use the existing Full sync budget | `web/api/commit.rs`, existing `publish.rs` |
| Initialize API (warm source and destination) | destination freshness GET → source freshness GET → pack PUT ∥ idx PUT ∥ log PUT → manifest CAS → pending-marker PUT; exact replay stops after destination freshness | first initialization: 7 requests / 5 rounds; exact replay: 1 / 1. Cold source adds existing Full sync work; no LIST or per-blob store reads. Receipt and pristine guard add 0 publisher requests | `web/api/initialize.rs`, existing `publish.rs`; `tests/initialize.rs::publication_failures_ambiguous_success_and_request_budgets` |
| Import resolve, internal warm source/target | target permission/open (no freshness needed), source freshness GET; cold opens add ordinary manifest/snapshot/tail reads | 1 warm request; refs-level, no LIST or pack GET | `web/api/import.rs::resolve_source` |
| Full-history import, warm source/target | target freshness GET → source Full freshness GET → pack PUT ∥ idx PUT ∥ log PUT → manifest CAS → best-effort pending marker | 5 sequential rounds, 7 requests; cold Full sync adds existing pack/side-file GET budget | `web/api/import.rs`, `publish.rs`; `tests/import.rs::fault_lost_response_crash_and_roundtrip_budgets` |
| Full-history import exact replay / matching receipt | target freshness GET, no source lookup/materialization | 1 warm request | `web/api/import.rs`; same fault/budget test |
| Import external public HTTPS | target freshness GET → Git HTTPS through pinned CONNECT tunnel and local validation → pack PUT ∥ idx PUT ∥ log PUT → manifest CAS → pending marker | unchanged at 4 bucket rounds and 6 bucket requests for a warm target; CONNECT and failure-only discovery add zero bucket requests | `import_transport.rs`, `web/api/import.rs` |
| Archive API, no `prefix` (warm packs) | 1 freshness GET → archive GET (plain/304) or HEAD → Range GET; shared-cache miss adds a free 404 probe → archive PUT → serving read | hit plain/304: 2; hit range: 3; miss plain: 4; miss range: 5; cold packs use the existing Full sync budget | `web/api/archive.rs`, `static_object.rs`, `sync.rs` |
| Archive API, with `prefix` (warm packs) | 1 freshness GET; `git archive` writes an unlinked local temporary file and the response streams from it; no archive-cache GET/PUT | 1; cold packs use the existing Full sync budget | `web/api/archive.rs`, `static_object.rs`, `sync.rs` |
| Compaction publish | pack/side-file uploads → log PUT → manifest CAS; no pending marker | unchanged | `publish.rs::publish_compact_impl` |
| Checkpoint | 1 cond GET (freshness) → refs PUT ∥ checkpoint PUT → manifest CAS | 3 rounds, 4 requests | `checkpoint.rs` |
| Lease acquire | 1 GET → 1 CAS put (or 1 Create when absent) | 2 | `coord.rs::try_acquire` |
| Maintainer pending pass | 1 bounded LIST, then each repository keeps its existing unit depth | existing requests per repo; up to `maintenance.workers` repos overlap | `maintain.rs::run_pass` |
| Maintainer heartbeat GC | 1 LIST → heartbeat GETs → conditional DELETEs for expired hosts | 1 + live instance count + expired instance count; at most once per 10 min | `maintain.rs::heartbeats` |
| Events backstop sweep | 1 `pending/` LIST → existing `catch_up` requests per distinct pending/cached repo | events-role periodic path only; no push/read critical-path requests | `bridge.rs::sweep` |
| Bucket GC due check | 1 `gc.pb` GET, only after higher-priority units and only when a compacted pack/checkpoint exists | 1 | `gc.rs::due` |
| Bucket GC unit | lease GET → lease CAS → manifest GET ∥ `gc.pb` GET → 1 repo-prefix LIST → retained log/checkpoint GETs (32-way) → manifest revalidation GET → conditional DELETEs (32-way) → `gc.pb` PUT → lease DELETE | 8 fixed + one GET per physical log/checkpoint + one conditional DELETE per collected object; shared-cache expiry reuses the listing (0 additional LIST, N cache DELETEs); no manifest CAS or user-visible critical-path requests | `gc.rs::collect` |
| Web overview pending state | pending marker HEAD in parallel with opening the repo | +1 request, no added cold-open depth | `web/status.rs::overview` |
| Publish, local commit (2026-08-23) | unchanged in round trips: after the manifest CAS the ref txns are applied to the local copy **before** the new manifest version is advertised, both under `sync_mutex` (the refs phase of every sync); the reverse order let a reader cache the old refs under the new version, and without the lock a concurrent sync replayed the same entry (two `update-ref`, a lock collision). A landed CAS is answered `ok` whatever the local apply does — the next sync replays (one conditional GET that then returns 200, no extra write). | 0 extra | `publish.rs::process_batch` |
| Orphan log slot (failure path only) | +1 fresh manifest GET, +HEAD per probe, +Create at next seq | — | `publish.rs::claim_log_slot` |

`healthy_request_round_trip_budgets` in `crates/gitcask-server/tests/sim.rs` pins the healthy MemoryStore
counts at push **6**, warm refs **1**, cold refs with one tail segment **2**, and checkpoint **4**. Cold open used to spend an
extra unconditional manifest GET (3 requests, 3 sequential rounds); it now applies the manifest it already
fetched directly (2 requests, 2 rounds). `claim_log_slot`, `cas_landed`, and `put_immutable_create` add probes
only after Create/CAS failure, so those failure helpers do not change their rows' healthy counts.

Pending markers intentionally change a healthy push from 3 to 4 store-request rounds (5 to 6 requests):
the marker must follow the manifest CAS so an uncommitted push cannot wake maintenance. Its failure is logged
and counted but never changes the already-committed push result.

Initialization adds one source freshness GET to the existing six-request write API
budget. The source is opened only after the destination receipt check, so a replay
does not touch the source. A conflict may add a destination freshness GET to identify
an identical winning initializer; this verification stays on the failure path.
The publisher captures manifest, CAS version and ref verification under the existing
sync mutex, and advances the pristine predicate with the accepted batch: no extra
bucket request or new CAS object. Existing push/read/checkpoint budgets are unchanged.
Forwarding the negotiated SHA-256 object-format capability to upstream v2 upload-pack
is entirely local and also adds zero bucket requests.

Maintainer parallelism does not add a round trip or change any CAS'd object's write rate. It raises the
instance's maintenance request rate to approximately `maintenance.workers / per-repository latency` while
leaving each repository's checkpoint, compaction and lease protocol unchanged.

Bucket GC adds no push/read critical-path requests and never scans `repos/`. Its one LIST is scoped to a
repository already selected by `pending/`; log/checkpoint reads and conditional deletes are bounded to 32
concurrent requests. Only `gc.pb` is overwritten, once after the delete plan completes.

Keep this table current; when you change a protocol, update the row and put the before/after depth in the
commit message. The sim harness can enforce it: `FaultStore::stats().ops` counts exact store requests per
link, so a scenario can assert "a push on a healthy link is ≤ N requests" as a regression test.

## 3. Rules of thumb
- **Depth before count.** Two PUTs in parallel cost one round trip; the same two in sequence cost two.
  `tokio::join!` independent writes; never `await` uploads one after the other.
- **Let the conditional write be the read.** `PutMode::Create` → 412 *is* "it exists"; `Update(v)` → 412 *is*
  "someone moved it" and may return the current version. Don't GET to decide what a conditional write will
  tell you for free.
- **Verification goes on the failure path.** e.g. `put_immutable_create` HEADs only after a 412; `cas_landed`
  re-reads the manifest only after a non-412 error. The happy path must not pay for rare cases.
- **Carry state in the object you already fetch.** The manifest is the one GET every request makes: anything a
  reader needs at refs level (pack set + side-file inventory, checkpoint pointer, log segments, revision, writer)
  belongs in it, so no second request is needed to know *what* to fetch.
- **Re-use version tokens you hold.** After a CAS success you have the new generation: don't re-GET to learn it.
  After a 412 you may have `current`: skip the GET when the store provides it.
- **Batch at the CAS.** The single-flight publisher (group commit, `wal.batch_window`) turns N concurrent pushes
  into one log PUT + one CAS.
- **Never pay per ref or per pack on a hot path.** O(1) manifest, O(k) resolve; pack data by range, never by
  "download and see".
- **Immutable means cache without revalidation while present**, on every layer (process LRU, bucket
  `cache/api/v1`, HTTP `immutable`). Bucket copies may expire by retention and be recomputed byte-identically.
  One instance computing something all instances need = a shared-cache write, not N recomputations.
- **Jitter every retry** that targets a shared CAS'd object; a synchronized retry storm is a self-inflicted
  serialization on the 1 write/s object.
- **Measure, don't guess**: `gitcask-traces` shows the store span tree per request (count + critical path);
  sim `Stats::ops` gives exact counts; the measurement table holds the numbers.

## 4. Anti-patterns seen (don't reintroduce)
- HEAD/GET "to be safe" before a PUT that is conditional anyway.
- Sequential `.await` on independent uploads.
- Re-sync (GET) after a CAS success to "refresh".
- LIST to find the latest checkpoint/segment (the manifest knows).
- An undelimited LIST over `repos/` to enumerate repositories: it walks every object in the bucket (122 k keys, 8–9 s,
  store deadline retries, 2026-08-22). Enumerate *prefixes* (`list_prefixes`), probe manifests, cache.
- Fixing a liveness bug by adding a wait or a probe to the *happy* path.
- A retry loop without backoff+jitter on `manifest.pb`.

## 5. Checklist for a protocol change (paste into the PR/commit)
- Depth/requests before → after for each affected row in §2.
- What moved to the failure path, and how often that path runs (measured or reasoned).
- Which CAS'd object's write rate changes.
- Sim scenario(s) covering the new failure mode; `Stats::ops` budget assertion if the hot path changed.
