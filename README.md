# SeaWorld DB

[![Stable release](https://img.shields.io/badge/stable-v1.0.0-blue)](https://github.com/Reina-Kousaka1/seaworld.db/releases/tag/v1.0.0)
[![CI](https://github.com/Reina-Kousaka1/seaworld.db/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/Reina-Kousaka1/seaworld.db/actions/workflows/ci.yml)
[![License: AGPL-3.0-only](https://img.shields.io/badge/License-AGPL--3.0--only-blue)](LICENSE)

SeaWorld DB is an embedded document database for Rust applications. Open a local file, store nested documents, and query or update them in transactions without running a database server. You can also explore a file from the `seaworld` shell.

Use it when your app owns its data locally, one writer is enough, and you want document queries, snapshots, and recovery after a process crash. SeaWorld implements its own storage engine; it does not wrap SQLite or MongoDB. For full SQL, simultaneous writers, or a database shared over the network, choose a different engine.

## Try it in a fresh directory

Install [Rust 1.89 or later](https://www.rust-lang.org/tools/install) and Git. Run these commands in a scratch directory with no existing `demo.seaworld.db`:

```sh
git clone https://github.com/Reina-Kousaka1/seaworld.db.git
cd seaworld.db
cargo run --locked --bin seaworld -- --create demo.seaworld.db
```

At the SeaWorld prompt:

```sql
CREATE COLLECTION notes;
INSERT INTO notes VALUES {"title": "Try SeaWorld", "pinned": true};
SELECT title FROM notes WHERE pinned = true;
```

The query returns the note titled `Try SeaWorld`. Exit with `.quit`. Reopen the **same file** with `cargo run --locked --bin seaworld -- --open demo.seaworld.db` and run the same `SELECT` to see the saved note. This example follows `main`; use a tagged version if you need a fixed dependency.

## Embed it in a Rust app

Pin the stable Git tag in your `Cargo.toml`:

```toml
[dependencies]
seaworld-db = { git = "https://github.com/Reina-Kousaka1/seaworld.db.git", tag = "v1.0.0" }
```

```rust
use seaworld_db::{Database, Document, Filter, Query, Value};

fn main() -> seaworld_db::Result<()> {
    // Use a fresh path for this example. Use Database::open next time.
    let mut db = Database::create("notes.seaworld.db")?;
    db.create_collection("notes")?;
    let id = db.insert(
        "notes",
        Document::empty().with("title", Value::String("Try SeaWorld".into())),
    )?;

    let rows = db.execute(&Query::new("notes", Filter::IdEq(id)))?;
    assert_eq!(rows.len(), 1);
    db.close()
}
```

Start with [the document model](docs/document-model.md) for what you can store, [the query engine](docs/query-engine.md) for filters, sorting, and projections, and [the public API](docs/public-api.md) for the application-facing contract on `main`.

## What to expect

- **Documents:** collections hold JSON-like values, plus binary data. Missing fields are distinct from explicit `null`. Native queries can follow dotted object paths.
- **Transactions and snapshots:** one writer, transactional updates, and stable committed views for readers. This is not Serializable isolation.
- **Indexes:** primary-ID lookup and persistent single-field secondary or unique indexes. There are no compound, full-text, geospatial, or multikey indexes.
- **SQL V0:** the shell's SQL subset uses the same document engine. It is not a full SQL dialect and does not include joins or grouping.
- **Security:** files are not encrypted at rest. The optional `mtls-monitor` feature on `main` is a monitoring interface, not a remote database server. See the [security model](docs/security-model.md) and [SECURITY.md](SECURITY.md).

## Know which version you're using

Package, public API, and disk format are versioned separately. Check out the tag for the documentation that matches that release.

| Source | Cargo package | Public API | New files | Readable formats |
| --- | --- | --- | --- | --- |
| [Stable tag `v1.0.0`](https://github.com/Reina-Kousaka1/seaworld.db/releases/tag/v1.0.0) | `1.0.0` | `1.0.0` | V4 | V1–V4 |
| [Published prerelease `v1.1.0-beta.1`](https://github.com/Reina-Kousaka1/seaworld.db/releases/tag/v1.1.0-beta.1) | `1.1.0-beta.1` | `1.0.0` | V4 | V1–V4 |
| Development branch `main`: **SeaWorld DB 1.1-RC1** (unreleased) | `1.1.0-rc.1` | `1.1.0` | V5 | V1–V5 |

V5 adds optional persisted collection schemas. Keep a verified backup before trying a newer format. See the [format documentation](docs/storage-format.md) and [compatibility contract](docs/compatibility-contract.md) before upgrading an existing file.

## Storage, recovery, and backups

- **128 MiB per database file.** This is a disk-file limit, not a process RAM limit. Indexed writes can grow the file faster than the live data. On `main`, an append that would exceed the file limit is rejected before the write; it does not make the handle unusable. Check usage and compact to a new file.
- **Process-crash recovery.** Commit synchronizes the file before reporting success. On writable reopen, recovery can discard an incomplete final transaction. Complete corruption is reported instead of skipped. A read-only reopen can return `RecoveryRequired`. After an ambiguous commit error, reopen and check the outcome before retrying; request IDs do not deduplicate writes.
- **Copies, not in-place replacement.** Backup, restore, and compaction validate new output files and refuse to overwrite existing targets. Inspect a compacted copy before explicitly switching to it.

From a checkout of `main`, run these with unused output paths:

```sh
cargo run --locked --bin seaworld -- check demo.seaworld.db
cargo run --locked --bin seaworld -- usage demo.seaworld.db
cargo run --locked --bin seaworld -- backup demo.seaworld.db backup.seaworld.db
cargo run --locked --bin seaworld -- verify backup.seaworld.db
cargo run --locked --bin seaworld -- restore backup.seaworld.db restored.seaworld.db
cargo run --locked --bin seaworld -- compact demo.seaworld.db compacted.seaworld.db
```

See [transactions and recovery](docs/transactions.md) and [backup, restore, and compaction](docs/backup.md). Process-crash tests do not establish power-loss durability. The CI matrix includes Linux x86-64, Windows x86-64, and hosted Linux ARM64; hosted ARM64 is not Raspberry Pi qualification. See [platform support](docs/platform-support.md).

## Find your way around the repository

| If you want to understand… | Start here |
| --- | --- |
| Public types and the application-facing API | [`src/lib.rs`](src/lib.rs), [`src/api.rs`](src/api.rs), [API contract](docs/public-api.md) |
| The shell and what its SQL does | [`src/bin/seaworld.rs`](src/bin/seaworld.rs), [`src/sql.rs`](src/sql.rs), [query engine](docs/query-engine.md) |
| Which data readers see while a writer commits | [`src/mvcc.rs`](src/mvcc.rs), [MVCC model](docs/mvcc.md) |
| What goes on disk and how it reopens | [`src/storage.rs`](src/storage.rs), [`src/format.rs`](src/format.rs), [storage format](docs/storage-format.md) |
| How indexes are stored and queried | [`src/index.rs`](src/index.rs), [`src/btree.rs`](src/btree.rs), [index storage](docs/index-storage.md) |
| What is tested and what is planned | [`tests/`](tests/), [CI workflow](.github/workflows/ci.yml), [core invariants](docs/core-invariants.md), [roadmap](docs/roadmap.md) |

## Develop and contribute

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --all-features --locked
```

See [CONTRIBUTING.md](CONTRIBUTING.md) to get involved and [SECURITY.md](SECURITY.md) for security reports. Licensed under [AGPL-3.0-only](LICENSE); see also [licensing notes](docs/licensing.md) and [third-party notices](THIRD_PARTY_NOTICES.md).
