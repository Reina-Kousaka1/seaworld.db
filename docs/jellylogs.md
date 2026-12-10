# JellyLogs sidecar

SeaWorld DB can write bounded, non-sensitive failure metadata to the separate
`jellylogs.db` SQLite file. Schema version 1 stores only an event ID, UTC
timestamp, severity, stable error code, reporter and affected component, and a
grouping fingerprint. There is deliberately no free-text or payload column.
The matching future MySQL schema is in `jellylogs-mysql.sql`; no MySQL service
or second runtime store is used.

`jellylogs::Writer::open` owns the sole write connection on a worker thread.
`try_report` is non-blocking and uses a bounded queue (default 128, hard maximum
4096); batches default to 16. Queue and storage failures increment an in-memory
drop counter and do not enter the main database's result path. `Reader` opens
the sidecar read-only and can be used after the main database has stopped.
There is not yet a controller-process IPC integration; the API accepts
synthetic controller-reporter events, but no controller is connected.

SQLite is configured for DELETE rollback journaling, FULL synchronous writes,
memory-only temp storage, a 256 KiB page cache, and at most 1,536 4 KiB database
pages (6 MiB). The configured database and rollback journal are measured as
file lengths by `usage_bytes` (not allocated filesystem clusters); tests assert the combined size is below 16
MiB. DELETE journaling avoids persistent `-wal`/`-shm` files. A held reader or
writer lock may cause bounded drops. The configured row retention defaults to
4,096 and removes oldest records first; DELETE does not promise to shrink the
database file. The page cap bounds future growth, but this is not a hard
filesystem quota against unrelated processes or filesystem allocation overhead.
On Windows, new files inherit the destination directory ACL; no custom DACL is set.

Only metadata passing strict field validation is accepted. Sensitive
diagnostics are not stored, so this sidecar does not reuse the primary
database's encryption. Existing invalid or corrupt sidecars are not repaired
or overwritten: writer startup fails closed while the database remains usable.
