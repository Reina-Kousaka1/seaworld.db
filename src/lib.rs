// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]
//! SeaWorld DB V1 embedded document database engine.
//!
//! The public API and the planned SQL adapter share one document-native engine. The
//! V1–V4 files remain readable; new databases use V5 with optional collection schemas.

mod advisor;
mod api;
mod btree;
mod codec;
mod document;
mod error;
mod format;
mod index;
pub mod jellylogs;
#[cfg(feature = "mtls-monitor")]
pub mod monitor;
mod mvcc;
mod query;
pub mod schema;
mod sql;
mod storage;
mod update;

pub use advisor::{
    CAS_CONTENTION_THRESHOLD, CollectionObservation, HOT_DOCUMENT_WRITE_THRESHOLD,
    INDEX_RECOMMENDATION_SCAN_THRESHOLD, OptimizationCandidate, OptimizationCandidateKind,
    OptimizationCandidateLifecycle, OptimizationCandidateLifecycleState, OptimizationEffect,
    OptimizationEvidence, OptimizationLevel, OptimizationMetrics, OptimizationObservationWindows,
    OptimizationRationale, OptimizationRecommendation, OptimizationSimulation,
    OptimizationSimulationReevaluation, OptimizationTarget, OptimizationWorkloadDrift,
    OptimizationWorkloadProfile, WorkloadDriftDimension, WorkloadDriftDirection,
    WorkloadDriftEvidence,
};
pub use api::{
    API_VERSION, ApiInfo, Capabilities, EngineHealth, OperationContext, PublicEngine,
    PublicQueryRow, PublicRowValue, PublicTransaction, RequestId, capabilities,
};
pub use document::{Document, MAX_DOCUMENT_BYTES, Value};
pub use error::{Error, ErrorCode, Result};
pub use index::{FieldPath, IndexId, MAX_FIELD_PATH_DEPTH, MAX_INDEXES};
pub use mvcc::{
    CommitVersion, MAX_ACTIVE_SNAPSHOTS, MAX_MVCC_HISTORY_BYTES, Snapshot, SnapshotRow,
};
pub use query::{
    CompareOp, Filter, MAX_FILTER_DEPTH, MAX_FILTER_NODES, MAX_PROJECTED_BYTES,
    MAX_PROJECTION_FIELDS, MAX_QUERY_RESULTS, ProjectedRow, Projection, Query, QueryPlan, QueryRow,
    SortDirection,
};
pub use schema::{
    CollectionSchema, FieldConstraint, FieldType, MAX_SCHEMA_BYTES, MAX_SCHEMA_FIELD_NAME_BYTES,
    MAX_SCHEMA_FIELDS,
};
pub use sql::{MAX_SQL_BYTES, MAX_SQL_TOKENS, SqlResult, SqlRow};
pub use storage::{
    COMPACTION_RECOMMENDED_FILL_PERCENT, COMPACTION_RECOMMENDED_MIN_FILE_BYTES, CompactionReport,
    Database, IndexInfo, IntegrityReport, MAX_COLLECTIONS, MAX_DATABASE_BYTES, MAX_DOCUMENTS,
    RecoveryReport, StorageUsage, Transaction,
};
pub use update::{
    CompareAndSetExpectation, CompareAndSetResult, DocumentOperation, apply_document_operations,
};

/// A stable, positive identifier assigned to a document within a database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DocumentId(i64);

impl DocumentId {
    /// Creates a document identifier after checking the on-disk invariant.
    pub fn new(value: i64) -> Result<Self> {
        if value <= 0 {
            return Err(Error::InvalidInput("document IDs must be positive".into()));
        }
        Ok(Self(value))
    }

    /// Returns the signed 64-bit identifier value.
    pub const fn value(self) -> i64 {
        self.0
    }
}

/// A stable identifier for a collection within a database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CollectionId(i64);

impl CollectionId {
    /// Returns the signed 64-bit identifier value.
    pub const fn value(self) -> i64 {
        self.0
    }
}
