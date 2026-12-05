# Compatibility contract and release gate

This is the SeaWorld V1 compatibility contract. It freezes the supported
package/API surface and documents the on-disk, platform, and durability
boundaries. It does not promise compatibility for unstated formats, APIs,
hardware, or filesystems.

## Version spaces

- **Package:** `seaworld-db` 1.0.0 is the first stable Rust package release.
- **Public API:** API 1.1.0 is the backend-neutral Rust client contract described
  in [the public API](public-api.md). Compatible API additions use a later 1.x
  version; breaking changes require API 2.0.0.
- **On disk:** V5 is the current file format. V1--V5 remain readable; format
  version changes follow the explicit migration/feature-flag rules below and do
  not track package or API version automatically.

## Format compatibility

- New databases use SeaWorld format V5; V1–V5 are readable. V5 adds optional
  collection schemas as transactional metadata. The
  checked-in Java-generated V1 fixture remains a compatibility oracle. V1
  retains single-operation CRUD; transactions and indexes require a copy to
  V2 or newer, owning snapshots require V3 or newer, and schemas require V5.
- Opening V1–V4 never upgrades the file. `write_v5_compacted_copy` creates a
  separate V5 copy; it does not switch or replace the source. Backup/restore
  outputs V5 while format-preserving compaction retains the input version.
- Opening an older file does not silently migrate it. An unknown format version
  is rejected as `Error::UnsupportedFormatVersion`, mapped to the stable
  `unknown_format_version` category. Unsupported required flags are
  `Error::UnsupportedFeature`, mapped to `incompatible_format`. Malformed
  headers remain `corrupt_format`, and checksum or semantic failures are
  `integrity_failure`; clients must use the code rather than parse diagnostics.
- Writes whose append/sync outcome is ambiguous use the additive
  `outcome_unknown` error code. Clients must reopen and inspect committed state
  before retrying; `RequestId` remains non-idempotent correlation metadata.
- Compacted-copy migration is explicit and does not overwrite an existing target.
  Verify the new copy and retain the source until the application accepts it.
  Changes that make existing bytes unreadable or reinterpret their meaning need
  a new format version or an explicitly negotiated required feature flag.
  Changes confined to in-memory algorithms, an additive API or query evaluation
  need not change the file version, but still require semantic compatibility tests.
- Backup, restore and compaction preserve the database UUID, live collection and
  document IDs, index definitions and committed document-ID high-water mark.
  V3–V5 commit-version watermarks never move backwards and may advance during a
  copy. Copies can diverge under the same UUID; later allocations in one copy
  are not known to the others. Rolled-back provisional IDs may be reused.

## Limits and durability

The encoded document limit is 16 MiB; an encoded record is at most 17 MiB,
and a database file at most 128 MiB. One transaction is limited to 10,000
operations and 64 MiB of encoded operation data, including V4 index publication
and V5 schema records. Bulk operations use one transaction and can therefore fail at these
limits without publishing a partial result. Query result limit and offset are
at most 100,000; filter depth is 64 and node count 1,024. Paths have at most 64
segments; projections accept at most 1,024 paths. Projected query results have
a 128 MiB accounting budget for encoded values, path bytes and per-field
overhead. This is a guard, not a precise bound on all process memory; the legacy
direct `Projection::apply` helper does not enforce this budget. Documents and
index state are held in memory, and allocation failures are not recoverable in
every situation. Each intermediate field-update document must fit the document
limit, even if a subsequent operation would shrink it.

Commit synchronizes the log before success; a sync error can leave the outcome
ambiguous and requires reopen. An incomplete tail is recovered on writable open,
while read-only open reports recovery required. Complete corrupt records fail
closed. Copy publication uses same-directory hard links without overwrite and
directory synchronization where supported. Linux and Windows process-kill CI does
not prove survival of OS crashes, power loss, dishonest devices, or arbitrary
filesystems. CRC32C detects accidental damage but does not authenticate data.
See [storage](storage-format.md), [transactions](transactions.md) and
[backups](backup.md), and [platform qualification](platform-support.md) for
details and limitations.

## V1 release gate

### V1-BLOCKER

None known. Package version 1.0.0 and API version 1.1.0 freeze the documented
Rust contract at its current additive level. `PublicQueryRow` is backend-neutral and `ErrorCode` is
non-exhaustive; request IDs do not imply deduplication. A Git tag and GitHub
release are deliberately separate owner actions and have not been created here.

The present Linux/Windows release gate includes generated document and recovery
inputs, V1--V5 plus Java-V1 compatibility fixtures, indexed/full-scan
differentials, snapshots, backup/restore, compaction, and bounded semantic
process-crash cases for composite mutations. Those cases close the current
parser/recovery fuzzing and composite-crash technical qualification item; they
do not prove power-loss durability or exhaustive malformed-input coverage.

### POST-V1

- Additional drivers and a transport service, subject to their own security and
  deployment review; they are not required by the current embedded contract.
- Dedicated libFuzzer targets and broader long-running adversarial input and
  filesystem/power-loss qualification remain defense-in-depth work, not a
  condition of the current bounded release gate.

### ARCHITECTURE DECISION

- Whether and how WiredTiger becomes a backend; multikey-index and serializable
  isolation semantics; durable external idempotency and its retention boundary.

### EXPERIMENT

- A disposable WiredTiger adapter prototype, if separately authorized. No such
  backend, migration or service is part of the present release gate.
