// SPDX-License-Identifier: AGPL-3.0-only
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use seaworld_db::{CollectionSchema, Database, Document, Error, FieldConstraint, FieldType, Value};

static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> io::Result<Self> {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let sequence = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "seaworld-schema-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn schema_v1() -> CollectionSchema {
    schema_with_version(1)
}

fn schema_v2() -> CollectionSchema {
    schema_with_version(2)
        .with_field("active", FieldConstraint::new(FieldType::Bool).required())
        .unwrap()
}

fn schema_with_version(version: u64) -> CollectionSchema {
    CollectionSchema::new(version, false)
        .unwrap()
        .with_field(
            "name",
            FieldConstraint::new(FieldType::String)
                .required()
                .length_range(Some(1), Some(64))
                .unwrap(),
        )
        .unwrap()
        .with_field(
            "balance",
            FieldConstraint::new(FieldType::Integer)
                .required()
                .integer_range(Some(0), Some(1_000_000))
                .unwrap(),
        )
        .unwrap()
}

fn schema_v2_text_balance() -> CollectionSchema {
    CollectionSchema::new(2, false)
        .unwrap()
        .with_field(
            "balance",
            FieldConstraint::new(FieldType::String)
                .required()
                .length_range(Some(1), Some(32))
                .unwrap(),
        )
        .unwrap()
        .with_field(
            "name",
            FieldConstraint::new(FieldType::String)
                .required()
                .length_range(Some(1), Some(64))
                .unwrap(),
        )
        .unwrap()
}

fn member(name: &str, balance: i64) -> Document {
    Document::empty()
        .with("name", Value::String(name.into()))
        .with("balance", Value::Integer(balance))
}

#[test]
fn schema_publication_validates_writes_and_survives_reopen_and_compaction() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("schemas.seaworld.db");
    let compacted = directory.path().join("schemas-compacted.seaworld.db");
    let mut database = Database::create(&path).unwrap();
    assert_eq!(database.format_version(), 5);
    let collection = database
        .create_collection_with_schema("accounts", schema_v1())
        .unwrap();
    let alice = database.insert("accounts", member("Alice", 125)).unwrap();
    assert_eq!(collection.value(), 1);

    assert!(matches!(
        database.insert("accounts", member("Bob", -1)),
        Err(Error::ConstraintViolation(_))
    ));
    assert!(matches!(
        database.insert(
            "accounts",
            Document::empty().with("name", Value::String("".into()))
        ),
        Err(Error::ConstraintViolation(_))
    ));
    assert_eq!(
        database.get("accounts", alice).unwrap(),
        Some(&member("Alice", 125))
    );
    assert_eq!(
        database
            .collection_schema("accounts")
            .unwrap()
            .unwrap()
            .version(),
        1
    );

    database.write_v5_compacted_copy(&compacted).unwrap();
    database.close().unwrap();
    let mut reopened = Database::open(&compacted).unwrap();
    assert_eq!(
        reopened
            .collection_schema("accounts")
            .unwrap()
            .unwrap()
            .version(),
        1
    );
    assert_eq!(
        reopened.get("accounts", alice).unwrap(),
        Some(&member("Alice", 125))
    );
    assert!(matches!(
        reopened.update("accounts", alice, member("Alice", -5)),
        Err(Error::ConstraintViolation(_))
    ));
    let mut migration = reopened.begin_transaction().unwrap();
    migration
        .set_collection_schema("accounts", schema_v2())
        .unwrap();
    assert!(
        migration
            .update(
                "accounts",
                alice,
                member("Alice", 125).with("active", Value::Bool(true)),
            )
            .unwrap()
    );
    migration.commit().unwrap();
    assert_eq!(
        reopened
            .collection_schema("accounts")
            .unwrap()
            .unwrap()
            .version(),
        2
    );
    reopened.close().unwrap();

    let reopened = Database::open(&compacted).unwrap();
    let active = reopened.get("accounts", alice).unwrap().unwrap();
    assert_eq!(active.get("active"), Some(&Value::Bool(true)));
    assert_eq!(
        reopened
            .collection_schema("accounts")
            .unwrap()
            .unwrap()
            .version(),
        2
    );
}

#[test]
fn backup_and_restore_preserve_enforced_schema_and_identical_publication_is_a_true_noop() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("source.seaworld.db");
    let backup = directory.path().join("backup.seaworld.db");
    let restored = directory.path().join("restored.seaworld.db");
    let mut database = Database::create(&path).unwrap();
    database
        .create_collection_with_schema("accounts", schema_v1())
        .unwrap();
    let id = database.insert("accounts", member("Alice", 125)).unwrap();

    let bytes_before_noop = std::fs::read(&path).unwrap();
    let version_before_noop = database.current_version().unwrap();
    database
        .set_collection_schema("accounts", schema_v1())
        .unwrap();
    assert_eq!(database.current_version().unwrap(), version_before_noop);
    assert_eq!(std::fs::read(&path).unwrap(), bytes_before_noop);

    database.backup(&backup).unwrap();
    database.close().unwrap();
    let report = Database::verify_backup(&backup).unwrap();
    assert_eq!(report.format_version, 5);
    Database::restore_backup(&backup, &restored).unwrap();
    let mut restored = Database::open(&restored).unwrap();
    assert_eq!(
        restored.collection_schema("accounts").unwrap(),
        Some(&schema_v1())
    );
    assert_eq!(
        restored.get("accounts", id).unwrap(),
        Some(&member("Alice", 125))
    );
    assert!(matches!(
        restored.insert("accounts", member("Bob", -1)),
        Err(Error::ConstraintViolation(_))
    ));
    restored.close().unwrap();
}

#[test]
fn schema_migration_is_atomic_monotone_and_fails_closed_for_invalid_existing_documents() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("migration.seaworld.db");
    let mut database = Database::create(&path).unwrap();
    database.create_collection("members").unwrap();
    let id = database.insert("members", member("Maddie", 9)).unwrap();
    assert!(matches!(
        database.set_collection_schema("members", schema_v2()),
        Err(Error::ConstraintViolation(_))
    ));
    assert!(database.collection_schema("members").unwrap().is_none());

    let mut transaction = database.begin_transaction().unwrap();
    transaction
        .set_collection_schema("members", schema_v2())
        .unwrap();
    let upgraded = member("Maddie", 9).with("active", Value::Bool(true));
    assert!(transaction.update("members", id, upgraded).unwrap());
    transaction.commit().unwrap();

    assert!(matches!(
        database.set_collection_schema("members", schema_v1()),
        Err(Error::ConstraintViolation(_))
    ));
    assert_eq!(
        database
            .collection_schema("members")
            .unwrap()
            .unwrap()
            .version(),
        2
    );

    let mut rolled_back = database.begin_transaction().unwrap();
    rolled_back
        .set_collection_schema("members", CollectionSchema::new(3, true).unwrap())
        .unwrap();
    rolled_back.rollback();
    assert_eq!(
        database
            .collection_schema("members")
            .unwrap()
            .unwrap()
            .version(),
        2
    );
    database.close().unwrap();

    let reopened = Database::open(&path).unwrap();
    assert_eq!(
        reopened
            .collection_schema("members")
            .unwrap()
            .unwrap()
            .version(),
        2
    );
}

#[test]
fn schema_migration_can_atomically_change_types_and_invalid_projection_is_not_written() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("type-migration.seaworld.db");
    let mut database = Database::create(&path).unwrap();
    database
        .create_collection_with_schema("accounts", schema_v1())
        .unwrap();
    let id = database.insert("accounts", member("Alice", 125)).unwrap();
    let original_file = std::fs::read(&path).unwrap();

    let mut rejected = database.begin_transaction().unwrap();
    rejected
        .set_collection_schema("accounts", schema_v2_text_balance())
        .unwrap();
    assert!(matches!(
        rejected.commit(),
        Err(Error::ConstraintViolation(_))
    ));
    assert_eq!(std::fs::read(&path).unwrap(), original_file);
    assert_eq!(
        database.collection_schema("accounts").unwrap(),
        Some(&schema_v1())
    );

    let mut migration = database.begin_transaction().unwrap();
    migration
        .set_collection_schema("accounts", schema_v2_text_balance())
        .unwrap();
    assert!(
        migration
            .update(
                "accounts",
                id,
                Document::empty()
                    .with("name", Value::String("Alice".into()))
                    .with("balance", Value::String("125".into())),
            )
            .unwrap()
    );
    migration.commit().unwrap();
    assert_eq!(
        database
            .get("accounts", id)
            .unwrap()
            .unwrap()
            .get("balance"),
        Some(&Value::String("125".into()))
    );
    database.close().unwrap();

    let reopened = Database::open(&path).unwrap();
    assert_eq!(
        reopened.collection_schema("accounts").unwrap(),
        Some(&schema_v2_text_balance())
    );
    assert_eq!(
        reopened
            .get("accounts", id)
            .unwrap()
            .unwrap()
            .get("balance"),
        Some(&Value::String("125".into()))
    );
}

#[test]
fn legacy_v4_remains_readable_and_schema_requires_an_explicit_v5_copy() {
    let directory = TempDir::new().unwrap();
    let source = directory.path().join("legacy-v4.seaworld.db");
    let upgraded = directory.path().join("upgraded-v5.seaworld.db");
    let mut database = Database::create_v4(&source).unwrap();
    database.create_collection("members").unwrap();
    let id = database.insert("members", member("Kitty", 77)).unwrap();
    assert_eq!(database.format_version(), 4);
    assert!(matches!(
        database.set_collection_schema("members", schema_v1()),
        Err(Error::UpgradeRequired(_))
    ));
    database.write_v5_compacted_copy(&upgraded).unwrap();
    assert_eq!(database.format_version(), 4);
    database.close().unwrap();

    let legacy = Database::open_reader(&source).unwrap();
    assert_eq!(legacy.format_version(), 4);
    assert_eq!(
        legacy.get("members", id).unwrap(),
        Some(&member("Kitty", 77))
    );
    let upgraded = Database::open(&upgraded).unwrap();
    assert_eq!(upgraded.format_version(), 5);
    assert_eq!(
        upgraded.get("members", id).unwrap(),
        Some(&member("Kitty", 77))
    );
    assert!(upgraded.collection_schema("members").unwrap().is_none());
    legacy.close().unwrap();
    upgraded.close().unwrap();
}
