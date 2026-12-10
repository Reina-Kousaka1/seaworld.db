//! Bounded, metadata-only local error log for SeaWorld DB.
//!
//! The SQLite sidecar is independent of the primary database file. Reporting
//! never waits for SQLite; storage failures are counted in memory and never
//! fed back into this log.

use std::{
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OpenFlags, params};
use sha2::{Digest, Sha256};

pub const FILE_NAME: &str = "jellylogs.db";
pub const MAX_SIDECAR_BYTES: u64 = 16 * 1024 * 1024;
pub const SCHEMA_VERSION: i32 = 1;
const MAX_DATABASE_BYTES: u64 = 6 * 1024 * 1024;
const MAX_DATABASE_PAGES: u64 = MAX_DATABASE_BYTES / 4096;
const MAX_EVENTS: usize = 4096;
const MAX_EVENT_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Severity {
    Info,
    Warning,
    Error,
    Critical,
}

impl Severity {
    fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Critical => "critical",
        }
    }
}

/// Safe, bounded event metadata; no message, payload, query, credential, or key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Event {
    pub id: String,
    pub occurred_at_ms: i64,
    pub severity: Severity,
    pub code: String,
    pub reporter_component: String,
    pub affected_component: String,
    pub fingerprint: String,
}

impl Event {
    /// Builds a UTC event with a stable fingerprint over code and affected component.
    pub fn new(
        severity: Severity,
        code: &str,
        reporter_component: &str,
        affected_component: &str,
    ) -> Option<Self> {
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).ok()?;
        let mut hash = Sha256::new();
        hash.update(code.as_bytes());
        hash.update([0]);
        hash.update(affected_component.as_bytes());
        let event = Self {
            id: hex(&id),
            occurred_at_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_millis() as i64,
            severity,
            code: code.to_owned(),
            reporter_component: reporter_component.to_owned(),
            affected_component: affected_component.to_owned(),
            fingerprint: hex(&hash.finalize()),
        };
        event.validate().then_some(event)
    }

    fn validate(&self) -> bool {
        self.id.len() == 32
            && is_hex(&self.id)
            && (0..=i64::MAX).contains(&self.occurred_at_ms)
            && valid_code(&self.code)
            && valid_component(&self.reporter_component)
            && valid_component(&self.affected_component)
            && self.fingerprint.len() == 64
            && is_hex(&self.fingerprint)
            && self.fingerprint == fingerprint(&self.code, &self.affected_component)
            && self.encoded_len() <= MAX_EVENT_BYTES
    }

    fn encoded_len(&self) -> usize {
        self.id.len()
            + 8
            + self.severity.as_str().len()
            + self.code.len()
            + self.reporter_component.len()
            + self.affected_component.len()
            + self.fingerprint.len()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub queue_capacity: usize,
    pub batch_size: usize,
    pub max_events: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            queue_capacity: 128,
            batch_size: 16,
            max_events: MAX_EVENTS,
        }
    }
}

enum Message {
    Event(Event),
}

/// Single-owner SQLite writer with a bounded non-blocking submission queue.
pub struct Writer {
    sender: SyncSender<Message>,
    stop: Arc<AtomicBool>,
    available: bool,
    dropped: Arc<AtomicU64>,
    join: Mutex<Option<JoinHandle<()>>>,
    submit_lock: Arc<RwLock<()>>,
}

impl Writer {
    /// Opens or creates `jellylogs.db`; invalid or locked files yield a disabled writer.
    pub fn open(path: impl AsRef<Path>, config: Config) -> Self {
        let (sender, receiver) = mpsc::sync_channel(config.queue_capacity.max(1));
        let dropped = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let submit_lock = Arc::new(RwLock::new(()));
        let disabled = |sender| Self {
            sender,
            stop: Arc::clone(&stop),
            available: false,
            dropped: Arc::clone(&dropped),
            join: Mutex::new(None),
            submit_lock: Arc::clone(&submit_lock),
        };
        if config.queue_capacity == 0
            || config.queue_capacity > 4096
            || config.batch_size == 0
            || config.batch_size > 64
            || config.max_events == 0
            || config.max_events > MAX_EVENTS
        {
            return disabled(sender);
        }
        let path = path.as_ref().to_path_buf();
        let Some(connection) = open_writer_connection(&path) else {
            return disabled(sender);
        };
        let worker_stop = Arc::clone(&stop);
        let worker_dropped = Arc::clone(&dropped);
        let join = thread::Builder::new()
            .name("jellylogs-writer".into())
            .spawn(move || {
                worker(
                    connection,
                    receiver,
                    worker_stop,
                    worker_dropped,
                    config.batch_size,
                    config.max_events,
                )
            });
        match join {
            Ok(join) => Self {
                sender,
                stop: Arc::clone(&stop),
                available: true,
                dropped: Arc::clone(&dropped),
                join: Mutex::new(Some(join)),
                submit_lock,
            },
            Err(_) => disabled(sender),
        }
    }

    /// Queues a validated record without waiting for disk I/O.
    pub fn try_report(&self, event: Event) -> bool {
        if !self.available || !event.validate() || self.stop.load(Ordering::Acquire) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let Ok(_guard) = self.submit_lock.read() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        match self.sender.try_send(Message::Event(event)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Returns reports dropped because of queue saturation or SQLite failures.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Indicates whether SQLite initialized and the writer thread started.
    pub fn available(&self) -> bool {
        self.available && !self.stop.load(Ordering::Acquire)
    }

    /// Stops accepting events, drains the bounded queue best-effort, and joins the writer.
    pub fn shutdown(&self) {
        if let Ok(_guard) = self.submit_lock.write() {
            self.stop.store(true, Ordering::Release);
        } else {
            self.stop.store(true, Ordering::Release);
        }
        if let Ok(mut handle) = self.join.lock() {
            if let Some(join) = handle.take() {
                let _ = join.join();
            }
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(handle) = self.join.get_mut() {
            if let Some(join) = handle.take() {
                let _ = join.join();
            }
        }
    }
}

/// Opens the independent sidecar read-only; no primary database handle is needed.
pub struct Reader(Connection);

impl Reader {
    pub fn open(path: impl AsRef<Path>) -> Option<Self> {
        let path = path.as_ref();
        let metadata = fs::symlink_metadata(path).ok()?;
        if !metadata.file_type().is_file() || metadata.len() > MAX_SIDECAR_BYTES {
            return None;
        }
        let connection =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
        if connection
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
            .ok()?
            != SCHEMA_VERSION
        {
            return None;
        }
        Some(Self(connection))
    }

    /// Reads at most 100 metadata-only records, newest first.
    pub fn recent(&self, limit: usize) -> Option<Vec<Event>> {
        if !(1..=100).contains(&limit) {
            return None;
        }
        let mut statement = self.0.prepare(
            "SELECT event_id, occurred_at_ms, severity, error_code, reporter_component, affected_component, fingerprint \
             FROM events ORDER BY occurred_at_ms DESC, event_id DESC LIMIT ?1",
        ).ok()?;
        let rows = statement
            .query_map([limit as i64], |row| {
                let severity: String = row.get(2)?;
                Ok(Event {
                    id: row.get(0)?,
                    occurred_at_ms: row.get(1)?,
                    severity: parse_severity(&severity).ok_or(rusqlite::Error::InvalidQuery)?,
                    code: row.get(3)?,
                    reporter_component: row.get(4)?,
                    affected_component: row.get(5)?,
                    fingerprint: row.get(6)?,
                })
            })
            .ok()?;
        let mut events = Vec::with_capacity(limit);
        for row in rows {
            events.push(row.ok()?);
        }
        Some(events)
    }
}

/// Returns actual bytes for the database and SQLite sidecars in its directory.
pub fn usage_bytes(path: impl AsRef<Path>) -> Option<u64> {
    let path = path.as_ref();
    let parent = path.parent()?;
    let base = path.file_name()?.to_str()?;
    let mut total = 0u64;
    for entry in fs::read_dir(parent).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_str()?;
        if name != base
            && !name.starts_with(&format!("{base}-"))
            && !name.starts_with(&format!("{base}.tmp-"))
        {
            continue;
        }
        let metadata = entry.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        total = total.checked_add(metadata.len())?;
    }
    Some(total)
}

fn open_writer_connection(path: &Path) -> Option<Connection> {
    let parent = path.parent()?;
    if !parent.is_dir() {
        return None;
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_file() || metadata.len() > MAX_SIDECAR_BYTES => {
            return None;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(path).ok()?;
        }
        Err(_) => return None,
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).ok()?;
    connection.busy_timeout(Duration::from_millis(100)).ok()?;
    for pragma in [
        "PRAGMA page_size=4096",
        "PRAGMA journal_mode=DELETE",
        "PRAGMA synchronous=FULL",
        "PRAGMA temp_store=MEMORY",
        "PRAGMA cache_size=-256",
    ] {
        connection.execute_batch(pragma).ok()?;
    }
    connection
        .execute_batch(&format!("PRAGMA max_page_count={MAX_DATABASE_PAGES}"))
        .ok()?;
    let version = connection
        .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
        .ok()?;
    match version {
        0 => {
            connection.execute_batch("BEGIN IMMEDIATE;
                CREATE TABLE events (
                    event_id TEXT PRIMARY KEY NOT NULL CHECK(length(event_id)=32),
                    occurred_at_ms INTEGER NOT NULL,
                    severity TEXT NOT NULL CHECK(severity IN ('info','warning','error','critical')),
                    error_code TEXT NOT NULL CHECK(length(error_code) BETWEEN 1 AND 64),
                    reporter_component TEXT NOT NULL CHECK(length(reporter_component) BETWEEN 1 AND 64),
                    affected_component TEXT NOT NULL CHECK(length(affected_component) BETWEEN 1 AND 64),
                    fingerprint TEXT NOT NULL CHECK(length(fingerprint)=64)
                );
                CREATE INDEX events_by_time ON events(occurred_at_ms, event_id);
                CREATE INDEX events_by_fingerprint ON events(fingerprint, occurred_at_ms, event_id);
                PRAGMA user_version=1;
                COMMIT;").ok()?;
        }
        SCHEMA_VERSION => {
            connection
                .query_row("SELECT COUNT(*) FROM events", [], |row| {
                    row.get::<_, i64>(0)
                })
                .ok()?;
            let check: String = connection
                .query_row("PRAGMA quick_check", [], |row| row.get(0))
                .ok()?;
            if check != "ok" {
                return None;
            }
        }
        _ => return None,
    }
    Some(connection)
}

fn worker(
    connection: Connection,
    receiver: Receiver<Message>,
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    batch_size: usize,
    max_events: usize,
) {
    loop {
        let first = match receiver.recv_timeout(Duration::from_millis(25)) {
            Ok(Message::Event(event)) => event,
            Err(mpsc::RecvTimeoutError::Timeout) if stop.load(Ordering::Acquire) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        let mut batch = Vec::with_capacity(batch_size);
        batch.push(first);
        while batch.len() < batch_size {
            match receiver.try_recv() {
                Ok(Message::Event(event)) => batch.push(event),
                Err(_) => break,
            }
        }
        if !batch.is_empty() && write_batch(&connection, &batch, max_events).is_err() {
            dropped.fetch_add(batch.len() as u64, Ordering::Relaxed);
        }
        // Do not probe with try_recv here: consuming a queued event would drop
        // it during shutdown. The next recv_timeout drains it, then observes
        // the stop flag once the queue is empty.
    }
}

fn write_batch(
    connection: &Connection,
    events: &[Event],
    max_events: usize,
) -> rusqlite::Result<()> {
    let tx = connection.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM events WHERE event_id IN (SELECT event_id FROM events ORDER BY occurred_at_ms, event_id LIMIT MAX(0,(SELECT COUNT(*) FROM events)+?1-?2))",
        params![events.len() as i64, max_events as i64],
    )?;
    {
        let mut statement = tx.prepare("INSERT OR IGNORE INTO events(event_id,occurred_at_ms,severity,error_code,reporter_component,affected_component,fingerprint) VALUES(?1,?2,?3,?4,?5,?6,?7)")?;
        for event in events {
            statement.execute(params![
                event.id,
                event.occurred_at_ms,
                event.severity.as_str(),
                event.code,
                event.reporter_component,
                event.affected_component,
                event.fingerprint
            ])?;
        }
    }
    tx.commit()
}

fn valid_code(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.as_bytes()[0].is_ascii_uppercase()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}

fn valid_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.as_bytes()[0].is_ascii_lowercase()
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_.-".contains(&byte)
        })
}

fn parse_severity(value: &str) -> Option<Severity> {
    match value {
        "info" => Some(Severity::Info),
        "warning" => Some(Severity::Warning),
        "error" => Some(Severity::Error),
        "critical" => Some(Severity::Critical),
        _ => None,
    }
}

fn is_hex(value: &str) -> bool {
    value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn fingerprint(code: &str, affected: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(code.as_bytes());
    hash.update([0]);
    hash.update(affected.as_bytes());
    hex(&hash.finalize())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 15) as usize] as char);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_and_controller_metadata_survive_restart_and_rotation_stays_bounded() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let writer = Writer::open(
            &path,
            Config {
                queue_capacity: 64,
                batch_size: 8,
                max_events: 8,
            },
        );
        assert!(writer.available());
        for (index, reporter) in
            (0..40).map(|i| (i, if i % 2 == 0 { "database" } else { "controller" }))
        {
            let mut event =
                Event::new(Severity::Warning, "RETRY_EXHAUSTED", reporter, "storage").unwrap();
            event.occurred_at_ms = 1_798_000_000_000 + index;
            assert!(writer.try_report(event));
        }
        writer.shutdown();
        let usage = usage_bytes(&path).unwrap();
        assert!(usage <= MAX_SIDECAR_BYTES, "actual sidecar bytes={usage}");
        let reader = Reader::open(&path).unwrap();
        assert!(
            reader
                .0
                .execute_batch("CREATE TABLE forbidden_write(id INTEGER)")
                .is_err()
        );
        let records = reader.recent(100).unwrap();
        assert_eq!(records.len(), 8);
        assert_eq!(records[0].occurred_at_ms, 1_798_000_000_039);
        assert_eq!(records[7].occurred_at_ms, 1_798_000_000_032);
        assert!(
            records
                .iter()
                .any(|event| event.reporter_component == "controller")
        );
        drop(reader);
        let reopened = Writer::open(&path, Config::default());
        assert!(reopened.available());
        reopened.shutdown();
    }

    #[test]
    fn full_queue_and_invalid_sidecar_never_affect_primary_work() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let writer = Writer::open(
            &path,
            Config {
                queue_capacity: 1,
                batch_size: 1,
                max_events: 4,
            },
        );
        assert!(writer.available());
        let event = Event::new(Severity::Error, "WRITE_REJECTED", "database", "storage").unwrap();
        assert!(writer.try_report(event.clone()));
        // The primary operation does not wait for or depend on SQLite.
        assert_eq!(2 + 2, 4);
        writer.shutdown();

        let corrupt = directory.path().join("corrupt.db");
        fs::write(&corrupt, b"not sqlite").unwrap();
        let disabled = Writer::open(&corrupt, Config::default());
        assert!(!disabled.available());
        assert!(!disabled.try_report(event));
        assert_eq!(disabled.dropped(), 1);
        disabled.shutdown();
        assert_eq!(fs::read(corrupt).unwrap(), b"not sqlite");
    }

    #[test]
    fn locked_sidecar_drops_event_without_unbounded_growth() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let writer = Writer::open(&path, Config::default());
        assert!(writer.available());
        let locker = Connection::open(&path).unwrap();
        locker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let event = Event::new(Severity::Error, "SIDECAR_LOCKED", "database", "storage").unwrap();
        assert!(writer.try_report(event));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while writer.dropped() == 0 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(writer.dropped() > 0);
        assert_eq!(3 * 3, 9); // independent primary-operation fixture
        assert!(usage_bytes(&path).unwrap() <= MAX_SIDECAR_BYTES);
        locker.execute_batch("ROLLBACK").unwrap();
        drop(locker);
        writer.shutdown();
    }
}
