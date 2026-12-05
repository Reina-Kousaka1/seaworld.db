# Replication and scaling assessment

Status: architecture assessment only. SeaWorld does not currently implement
replication, a database-serving network protocol, automatic failover, or
multi-writer operation.

## Current evidence

- The storage engine owns one local file and obtains a cooperative exclusive
  writer lock. A second writer is rejected with `Locked`; transactions are
  serialized by ownership rather than by a distributed conflict protocol.
- V2–V4 commits append a complete checksummed transaction batch and call
  `File::sync_all()` before returning success. A sync error is ambiguous; the
  handle fails closed and must be reopened and inspected.
- `RequestId` is correlation metadata. It is not a durable idempotency receipt
  and does not provide safe retry semantics for a remote mutation.
- Backups are validated compacted copies published to a new path. They retain
  the database UUID, while the source and copy may subsequently diverge in
  document IDs and committed state.
- The optional `mtls-monitor` feature is only an authenticated, read-only
  health/readiness endpoint. It exposes no database data path.

These properties are defined in the transaction, storage, and backup
contracts. They do not provide the primitives required for safe leader
promotion or continuous replication.

## Feasibility

Vertical scaling within the current embedded model is supported only within
the documented file, record, document, index, MVCC-history, and memory bounds.
Readers can use fixed snapshots/read-only handles; writes remain single-writer.
Multiple independent database files can be hosted by an application, but
SeaWorld does not coordinate them as one logical database.

Asynchronous log shipping could be designed, but it is not safe to copy the
active file and call that replication. A future protocol would need a stable
commit LSN, gap detection, authenticated ordered batches, durable receiver
acknowledgements, replay protection, snapshot-plus-log bootstrap, and explicit
divergence handling. Promotion additionally needs an external fencing or
lease/epoch authority so an old writer cannot resume after a replacement is
promoted. The current local lock cannot fence a process on another host.

For synchronous replication, the acknowledgement contract would need to define
how many independent durable copies must sync before `commit()` returns, and
how to resolve partial replication when a peer times out. The current API has
no such commit quorum or recovery state. Adding it as a transport wrapper would
weaken the existing outcome-ambiguity semantics rather than solve them.

## Safe next design gates

1. Define a versioned remote data protocol separately from the monitoring
   protocol, including operation grants, namespaces, bounded payloads, and
   TLS identity mapping.
2. Add durable request receipts to the same storage transaction as mutations;
   distinguish committed, not committed, and unknown outcomes on reconnect.
3. Define replication LSNs, snapshot bootstrap, lag reporting, and immutable
   replay validation before implementing a follower.
4. Define fencing/epoch ownership with an independent authority before any
   automatic promotion. If fencing cannot be proven, fail closed and require
   operator reconciliation.
5. Test process interruption, network partitions, duplicate delivery, divergent
   copies, and recovery on Linux AMD64, Linux ARM64, and Windows before making
   availability or durability claims.

Until those gates are met, SeaWorld is an embedded single-writer engine with
validated offline backup/restore, not a replicated cloud database. No external
failover or replication behavior is enabled by the mTLS monitor.
