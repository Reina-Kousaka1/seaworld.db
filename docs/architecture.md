# SeaWorld DB architecture

## Purpose and boundaries

SeaWorld DB is an independent database experiment. Its engine has no Tyvera dependency and is not a fork, wrapper, or proxy for another database. MongoDB, relational systems, Derby, and H2 are conceptual references only.

The first release is embedded-first: an application opens a local `*.seaworld.db` file through a SeaWorld library. A future server may host the same engine behind a network protocol. Replication, clustering, and distributed storage are outside the current scope; see the [replication and scaling assessment](replication-assessment.md) for the current technical gates.

## Language decision: Rust stable

The engine core is implemented in stable Rust. `Cargo.toml` declares Rust 1.89 as its minimum version, and CI compiles all targets with that version. Rust is the engine implementation language; future drivers can target Java, Python, JavaScript/TypeScript, Tyvera, and other hosts without changing that boundary.

V1 remains byte-for-byte supported. New databases use the explicitly versioned V5 header and transaction grammar; V1–V4 remain readable and can be created explicitly for compatibility tooling. V4 adds persistent index pages without changing the V1–V3 record grammar. V5 adds optional persisted collection schemas. V1 handles keep single-operation CRUD and can be copied to a later format through a non-overwriting compacted-copy path before using transactions or indexes.

| Area | C++ | Rust | Java 21 |
| --- | --- | --- | --- |
| Memory safety | RAII and modern ownership types help manage resources, but bounds and lifetime errors remain possible in unsafe code. | Ownership and borrowing prevent many memory errors at compile time without a garbage collector. | Managed memory prevents ordinary pointer misuse; heap use and garbage collection need to be considered for an embedded engine. |
| Performance | High control and predictable native allocation; maximum control also increases implementation risk. | Native code with low runtime overhead and compile-time safety checks. | JIT compilation can optimize hot paths; startup, object footprint, and GC behavior can affect some embedded workloads. No performance claim is made. |
| File I/O | Mature native APIs, but OS-specific details and error handling need care. | Standard file APIs expose explicit sync operations; platform semantics still matter. | NIO `FileChannel` supports reads, writes, locks, truncation, and forcing file updates. |
| Concurrency | Mature primitives with safety depending on ownership and synchronization discipline. | Ownership and `Send`/`Sync` checks catch classes of data-race mistakes at compile time. | Mature threads, synchronization, and executor APIs; mutable shared engine state still needs explicit locking. |
| Portability | Broad, but compiler and platform API differences must be managed. | Broad target support, with support guarantees varying by target tier. | JDK 21 provides a consistent runtime and file/network APIs on major desktop and server platforms. |
| Embedded use | Small native library and direct language bindings are possible. | Small native library and C ABI integration are possible; a Rust ABI is not a stable cross-language interface. | Simple in-process library for JVM applications; requires a JVM and has a larger runtime footprint. |
| Server use | Strong choice, with networking libraries selected separately. | Strong choice; networking and asynchronous runtimes commonly add dependencies. | Strong standard-library networking and mature server ecosystem. |
| Networking | Broad native ecosystem, with platform and library choices to maintain. | Standard TCP support is available; higher-level async servers commonly use crates. | `java.net` and NIO networking are part of the JDK, reducing dependencies for a later server. |
| Testing | Mature test frameworks, usually selected separately. | Built-in unit and integration testing support. | Built-in language tooling; the initial project uses a dependency-free test runner. |
| Crash recovery | Language does not supply database recovery; storage protocol and OS flush semantics determine it. | Same: the engine must design and test its recovery protocol. | Same: `FileChannel.force` is available, but the engine still must design and test recovery. |
| Maintenance | Large ecosystem and long history; manual memory hazards need rigorous review. | Strong safety defaults; steeper learning curve and a smaller pool of database-specific experience. | Familiar, mature ecosystem and easy access to JDK file/network APIs; memory footprint is the main embedded tradeoff. |

Rust is selected for the engine core because SeaWorld is intended to be a native embedded library usable from multiple host languages. Ownership and borrowing reduce memory-safety and data-race risks at compile time, while the standard file APIs support explicit synchronization and the language has no mandatory garbage-collected runtime. C++ offers similar native control but leaves more lifetime and bounds safety to conventions. Java remains a strong portable embedded/server option and was useful as the first reference implementation; its JVM footprint and native-embedding boundary are less aligned with this engine's multi-language library goal. This is an architectural choice, not a performance claim: SeaWorld has no benchmark results. The selection is independent of Tyvera, and any future foreign-language ABI should use a deliberate stable C boundary rather than Rust's native ABI.

The default production build has one direct runtime dependency: [`getrandom` 0.4.3](https://docs.rs/crate/getrandom/0.4.3), which asks the operating system for random bytes used only for the database UUID (the UUID is not a secret). Its license is MIT OR Apache-2.0. Its locked transitive dependencies are [`cfg-if` 1.0.5](https://docs.rs/crate/cfg-if/1.0.5), [`libc` 0.2.191](https://docs.rs/crate/libc/0.2.191), and [`r-efi` 6.0.0](https://docs.rs/crate/r-efi/6.0.0); the first two offer MIT OR Apache-2.0, while `r-efi` offers MIT OR Apache-2.0 OR LGPL-2.1-or-later. The optional `mtls-monitor` feature adds direct runtime dependencies on `rustls` 0.23.46, `rustls-pemfile` 2.2.0, `sha2` 0.10.9, and `zeroize` 1.9.2; their declared licenses are Apache-2.0/ISC/MIT, Apache-2.0/ISC/MIT, MIT/Apache-2.0, and Apache-2.0/MIT, respectively. `rcgen` 0.14.10 is test-only. CRC32C is implemented in the format module to avoid a second runtime dependency in the default build. Exact resolved versions are recorded in `Cargo.lock`.

The comparison relies on the [Rust ownership](https://doc.rust-lang.org/book/ch04-00-understanding-ownership.html), [Rust concurrency](https://doc.rust-lang.org/book/ch16-00-concurrency.html), [Rust file API](https://doc.rust-lang.org/std/fs/struct.File.html), [Rust target support](https://doc.rust-lang.org/rustc/platform-support.html), [Rust C ABI](https://doc.rust-lang.org/reference/items/external-blocks.html), [C++ Core Guidelines](https://isocpp.github.io/CppCoreGuidelines/), and Java 21 [NIO](https://docs.oracle.com/en/java/javase/21/docs/api/java.base/java/nio/channels/package-summary.html), [FileChannel](https://docs.oracle.com/en/java/javase/21/docs/api/java.base/java/nio/channels/FileChannel.html), and [networking](https://docs.oracle.com/en/java/javase/21/docs/api/java.base/java/net/package-summary.html) documentation. These documents describe language capabilities; the performance and maintenance judgments above are engineering assessments, not benchmark results.

## Layering

```text
Application
  ├── Native SeaWorld API ─┐
  └── SQL compatibility ───┤
                           v
                      Query Engine
                           |
                      Query Planner
                           |
                     Document Model
                           |
                   Index / Transactions
                           |
                      Storage Engine
                           |
                     *.seaworld.db
```

The query engine consumes SeaWorld's own typed query representation. Native callers use that representation directly. SQL V0 has a bounded lexer/parser and lowers supported statements to the same query representation, planner, and transaction layer; it has no separate storage path.

A potential future WiredTiger backend and its unresolved responsibility boundaries are assessed in [wiredtiger-assessment.md](wiredtiger-assessment.md). The current SeaWorld backend remains authoritative; no alternative backend or migration is implemented. The [V1 convergence assessment](v1-convergence.md) records the public-contract gaps and decisions still required.

## Modules

- **Storage engine:** owns file creation/opening, V1–V5 versioned headers, append-only record blocks, bounded reads, checksums, `File::sync_all` calls, a writer lock keyed to physical file identity plus shared/exclusive database-file locks, version-aware transaction recovery, and non-overwriting compacted copies.
- **Document model:** defines null, boolean, signed 64-bit integer, finite floating point, UTF-8 string, binary, array, and object values. Nested objects and arrays are ordinary values, not a SQL-only feature. V5 optionally persists and enforces versioned top-level collection schemas; see the [schema compatibility assessment](schema-assessment.md).
- **Collections:** group documents and persist collection metadata. Document IDs are stable, positive 64-bit identifiers within a database.
- **Index engine:** the primary ID map and single-field/unique secondary indexes support equality and range candidates. V2/V3 definitions rebuild entries from documents; V4/V5 store immutable 4 KiB B+Tree pages in the append log and restore in-memory entries from persisted roots. Compound, text, and array-element indexes remain future work.
- **Query engine/planner:** evaluates a typed native filter AST, chooses ID/index lookups or scans, and exposes a basic explain plan. It is independent of SQL.
- **Transactions/recovery:** V2–V5 mutations are grouped under begin/commit markers in the existing append log. V4/V5 COW pages, root-publication records, and V5 schema records share the transaction batch. Recovery applies complete committed batches and discards an uncommitted suffix. V3–V5 snapshots retain bounded in-memory document versions. The append-only log is also the recovery log; there is no independent page journal.
- **SQL interface:** a restricted V0 parser supports SELECT, INSERT, UPDATE, DELETE, CREATE COLLECTION, and EXPLAIN SELECT with one predicate and positional values. Its mapping for null, missing fields, nested paths, arrays, and flexible schemas is specified in `sql.md`. Full SQL and SQL index DDL are not implemented.
- **Server/driver:** the embedded engine remains the data path. The optional `mtls-monitor` feature adds only a read-only health/readiness control plane; it does not serve database requests. No cluster, replication, or external database wire-protocol compatibility is in scope.

## Concurrency and ownership

One exclusive writer handle and any fixed read-only handles are supported. A retained lock keyed by database UUID prevents a hard-link alias or copied file with the same identity from opening a second writer; cooperating processes must share the per-user temporary-directory lock namespace. Readers replay under a shared commit lock and then keep an in-memory view. V3 snapshots held by the writer retain a stable in-process view across commits. Lock enforcement is platform-dependent; another program may still modify the file outside SeaWorld's locking protocol. No isolation level beyond snapshot reads is promised. A future server can own one engine handle and schedule requests over a protocol without moving network concerns into storage code.

## Adaptive optimization foundation

SeaWorld has an opt-in, handle-local native diagnostic component for future
adaptive-engine work. `Database::set_optimization_observation(true)` enables
observation, `optimization_metrics` returns an owned metric snapshot,
`optimization_workload_profile` returns a bounded aggregate profile, and
`optimization_recommendations` returns non-binding suggestions. When enabled,
it counts collection reads,
committed document writes, full scans, primary-ID lookups, secondary-index
lookups, range scans, compare-and-set attempts, and failed compare-and-set
conditions. It can produce explainable suggestions after bounded thresholds: a
repeated full-scan comparison path can be marked as a candidate for a manually
considered index, a repeatedly mutated document can be marked as a potential
hot target, and repeated failed CAS conditions can identify a possible
contention target. Fine-grained path and document candidate maps are capped at
1,024 entries each; aggregate collection counters continue and explicitly
report dropped candidate observations after those bounds.

`optimization_candidates` turns the observations into structured evidence:
candidate kind and target, observed counters, qualitative expected benefit,
expected cost, and confidence. `optimization_simulations` evaluates exactly
those candidates without applying them. A repeated full-scan path can report a
possible reduction in scan pressure and improvement in lookup efficiency,
alongside possible increased write maintenance and storage use. These are
directional `Unknown`/`Low`/`Moderate`/`High` classifications, not latency,
disk, or throughput predictions. Candidates are less confident when a bounded
candidate map has dropped observations. Hot-document and CAS-contention
candidates remain warnings: SeaWorld has no approved automatic action for them.

### Workload windows, drift, and recommendation lifecycle

`rotate_optimization_window` explicitly retains one bounded preceding window
and starts a fresh current one. `optimization_observation_windows` exposes the
two profiles, while `optimization_workload_drift` compares their aggregate
operation shares. No clock, time series, query values, document contents, or
additional persistent state is involved. A restart clears both windows.

The deterministic comparison reports only changes of at least ten percentage
points in full-scan, primary-ID-lookup, range-lookup, or write share. The
largest observed change classifies drift as `Low` (10--24 points), `Moderate`
(25--49), or `High` (50 or more). Its confidence is `Low` below eight observed
operations in either window, `Moderate` below 32, and `High` otherwise. The
returned evidence contains the observed matching and total-operation counts so
an operator can reproduce each classification without treating it as a
latency prediction.

`optimization_candidate_lifecycle` and
`optimization_simulation_reevaluations` compare preceding candidate/simulation
evidence against the current window. Material (`Moderate` or `High`) drift
marks an otherwise still-represented former candidate or simulation `Stale` and
reduces its effective confidence to `Low`; if it no longer has qualifying
current evidence it is `Invalidated`. Low drift caps a formerly `High`
confidence at `Moderate`. With no material drift, a current candidate remains
`Recommended` and a current simulation remains `Simulated`; insufficient new
evidence is represented as `Observed`. These states are diagnostic labels, not
storage-plan states, and do not apply, verify, or roll back any optimization.

This component is not telemetry: it has no network path, is disabled by
default, is never written to a SeaWorld file, and is cleared on reopen. It is
outside the transport-neutral `PublicEngine` contract. It does not create
indexes, alter plans, force compaction, move data, serialize hot keys, schedule
work, or change transaction semantics. It deliberately does not recommend
array-element indexes because multikey indexing has no approved SeaWorld
architecture. Admission control, workload scheduling, shard-local
execution, shard-per-core ownership, cluster operation, replication, and
automatic physical representations remain future architecture work. In
particular, the diagnostics do not create multi-writer conflict detection or
retry semantics; the current transaction core remains one writer at a time.
There is no persistent storage-plan format, plan activation, plan rollback,
autonomous query optimizer in this phase.

## Integrity and trust boundaries

Every persisted length is checked before allocation. The decoder limits record size, document size, nesting depth, collection-name size, field-name size, and element counts. UTF-8 decoding is strict. Header and record CRC32C checks detect accidental corruption; they are not authentication and do not protect against malicious modification. Invalid complete records fail open with a controlled error. Only an incomplete final record is recoverable, and its discarded byte count is exposed to the caller.

The engine never derives file paths from collection names or document values. The database path is supplied by the application. Page key lengths and traversal height are bounded; malformed pages, missing child references, invalid roots, and cycles return errors rather than being silently accepted. CRC32C does not authenticate files. Networking, encryption, and authentication are not implemented.
