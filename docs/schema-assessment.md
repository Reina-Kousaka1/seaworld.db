# Collection schemas and format compatibility

SeaWorld DB V5 supports optional, engine-enforced, versioned collection
schemas. V1–V4 remain readable and retain their prior schema-less behavior.
Opening a legacy database does not modify it; schema use on V1–V4 returns an
upgrade-required error.

## Schema model

`CollectionSchema` contains a positive `u64` schema version, an explicit
unknown-field policy, and up to 128 top-level field rules. A field rule can
declare a value kind, requiredness, nullability, inclusive numeric bounds, and
inclusive length bounds. Integer-only bounds use `integer_range(i64, i64)` to
avoid floating-point precision loss. String lengths are UTF-8 bytes; binary,
array, and object lengths count elements/entries. Nested-field constraints are
not part of this first version. Missing fields are distinct from explicit
`Value::Null`.

Definitions have a deterministic encoding bounded to 64 KiB. Field names are
bounded to 255 UTF-8 bytes; duplicate, malformed, unknown-type, non-finite, or
out-of-order constraints are rejected. The schema operation also carries the
stable collection ID, so a name reuse cannot silently rebind a schema.

## Enforcement and schema changes

V5 mutations validate inserted and replaced documents against the active
collection schema before staging. Schema definition, document edits, and
`TX_COMMIT` share the existing append-only transaction/WAL. Recovery applies a
schema only from a complete, checksummed, committed transaction; an incomplete
tail is discarded by the existing recovery protocol, and a complete invalid
record fails closed.

Schema versions must increase monotonically. Republishing the exact current
definition is a no-op; a same-version change or rollback is rejected. Before a
new definition is staged, all existing documents plus this transaction's
projected edits are validated. A caller may update documents and publish the
new schema in one transaction. If validation or transaction resource limits
fail, no commit is written and the previous definition remains active. A
transaction can stage at most 10,000 operations and 64 MiB of mutation payload;
the schema itself is capped at 64 KiB. There is no implicit multi-transaction
partial migration.

## File formats and upgrade

New databases use V5. V5 adds one transaction-record type for collection-schema
publication; V1–V4 headers and record grammars are unchanged. Existing
V1–V4 databases remain readable and writable under their existing feature
limits. `write_v5_compacted_copy` creates a separate no-overwrite V5 copy and
does not switch, replace, or delete its source. Callers must validate the copy
and explicitly choose when to use it. V5 compaction preserves schema definitions
alongside documents and indexes. Backups preserve the source format; restoring
a V1–V4 backup does not silently upgrade it.

This is not a schema-language standard shared with NekoDB. There is no automatic
cross-database translation, nested constraint language, or general-purpose
transformation engine. Schema changes validate and commit document edits that
the caller explicitly stages; they do not invent data values.
