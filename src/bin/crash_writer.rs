// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]
use std::{env, path::PathBuf, process};

use seaworld_db::{
    CollectionSchema, CompareAndSetExpectation, CompareAndSetResult, CompareOp, Database, Document,
    DocumentId, DocumentOperation, FieldConstraint, FieldPath, FieldType, Filter, Query, Value,
};

fn path(value: &str) -> FieldPath {
    FieldPath::parse(value).expect("fixed field path")
}

fn main() {
    let mut arguments = env::args_os().skip(1);
    let Some(database_path) = arguments.next().map(PathBuf::from) else {
        eprintln!(
            "usage: crash_writer <database-path> [--recover|--backup TARGET|--compact TARGET|--compact-verified TARGET|--create-index|--bulk-update|--bulk-delete|--upsert|--mixed-transaction|--compare-and-set|--schema-migration]"
        );
        process::exit(2);
    };
    let mode = arguments.next();
    let recovery_mode = mode.as_deref().is_some_and(|value| value == "--recover");
    let mut database = match Database::open(database_path) {
        Ok(database) => database,
        Err(error) => {
            eprintln!("could not open database: {error}");
            process::exit(3);
        }
    };
    if recovery_mode {
        if let Err(error) = database.close() {
            eprintln!("could not close recovered database: {error}");
            process::exit(5);
        }
        return;
    }
    if mode.as_deref().is_some_and(|value| value == "--backup") {
        let Some(target) = arguments.next().map(PathBuf::from) else {
            eprintln!("backup mode requires a destination path");
            process::exit(2);
        };
        if let Err(error) = database.backup(target).and_then(|()| database.close()) {
            eprintln!("could not create backup: {error}");
            process::exit(7);
        }
        return;
    }
    if mode.as_deref().is_some_and(|value| value == "--compact") {
        let Some(target) = arguments.next().map(PathBuf::from) else {
            eprintln!("compact mode requires a destination path");
            process::exit(2);
        };
        if let Err(error) = database
            .write_compacted_copy(target)
            .and_then(|()| database.close())
        {
            eprintln!("could not create compacted copy: {error}");
            process::exit(8);
        }
        return;
    }

    if mode
        .as_deref()
        .is_some_and(|value| value == "--compact-verified")
    {
        let Some(target) = arguments.next().map(PathBuf::from) else {
            eprintln!("verified compact mode requires a destination path");
            process::exit(2);
        };
        if let Err(error) = database
            .compact_verified(target)
            .and_then(|_| database.close())
        {
            eprintln!("could not create verified compacted copy: {error}");
            process::exit(9);
        }
        return;
    }

    let result = match mode.as_deref().and_then(|value| value.to_str()) {
        Some("--create-index") => database.create_index("users", "score").map(|_| ()),
        Some("--update-indexed") => (|| {
            let mut transaction = database.begin_transaction()?;
            transaction.update(
                "users",
                DocumentId::new(1)?,
                Document::empty().with("score", Value::Integer(2)),
            )?;
            transaction.commit()
        })(),
        Some("--bulk-update") => database
            .update_many(
                &Query::new(
                    "users",
                    Filter::Compare {
                        path: path("score"),
                        op: CompareOp::Gte,
                        value: Value::Integer(2),
                    },
                ),
                &[DocumentOperation::Increment(
                    path("score"),
                    Value::Integer(10),
                )],
            )
            .map(|_| ()),
        Some("--bulk-delete") => database
            .delete_many(&Query::new(
                "users",
                Filter::Compare {
                    path: path("score"),
                    op: CompareOp::Gte,
                    value: Value::Integer(2),
                },
            ))
            .map(|_| ()),
        Some("--upsert") => database
            .upsert_one(
                &Query::new(
                    "users",
                    Filter::Compare {
                        path: path("key"),
                        op: CompareOp::Eq,
                        value: Value::String("upsert".into()),
                    },
                ),
                Document::empty()
                    .with("key", Value::String("upsert".into()))
                    .with("score", Value::Integer(4)),
                &[DocumentOperation::Set(
                    path("profile.state"),
                    Value::String("written".into()),
                )],
            )
            .map(|_| ()),
        Some("--mixed-transaction") => (|| {
            let mut transaction = database.begin_transaction()?;
            transaction.update(
                "users",
                DocumentId::new(1)?,
                Document::empty()
                    .with("key", Value::String("a".into()))
                    .with("score", Value::Integer(11)),
            )?;
            transaction.delete("users", DocumentId::new(2)?)?;
            transaction.insert(
                "users",
                Document::empty()
                    .with("key", Value::String("d".into()))
                    .with("score", Value::Integer(4)),
            )?;
            transaction.commit()
        })(),
        Some("--compare-and-set") => (|| {
            let mut transaction = database.begin_transaction()?;
            let result = transaction.compare_and_set(
                "users",
                DocumentId::new(1)?,
                path("score"),
                CompareAndSetExpectation::Value(Value::Integer(1)),
                Value::Integer(2),
            )?;
            if result != CompareAndSetResult::Updated {
                return Err(seaworld_db::Error::TransactionState(
                    "crash fixture compare-and-set condition did not match".into(),
                ));
            }
            transaction.commit()
        })(),
        Some("--schema-migration") => (|| {
            let mut transaction = database.begin_transaction()?;
            transaction.update(
                "members",
                DocumentId::new(1)?,
                Document::empty()
                    .with("name", Value::String("Alice".into()))
                    .with("active", Value::Bool(true)),
            )?;
            let schema = CollectionSchema::new(1, false)?
                .with_field("name", FieldConstraint::new(FieldType::String).required())?
                .with_field("active", FieldConstraint::new(FieldType::Bool).required())?;
            transaction.set_collection_schema("members", schema)?;
            transaction.commit()
        })(),
        _ => (|| {
            let mut transaction = database.begin_transaction()?;
            transaction.create_collection("users")?;
            transaction.insert("users", Document::empty())?;
            transaction.insert("users", Document::empty())?;
            transaction.commit()
        })(),
    };
    if let Err(error) = result {
        eprintln!("could not commit transaction: {error}");
        process::exit(4);
    }
    process::exit(0);
}
