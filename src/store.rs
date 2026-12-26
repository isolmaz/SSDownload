use crate::{
    model::{Job, JobState, Settings},
    secure,
};
use anyhow::{Context, Result};
use rusqlite::{
    params, params_from_iter, types::Value, Connection, OpenFlags, OptionalExtension,
    TransactionBehavior,
};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

/// Schema generation written to `PRAGMA user_version`. A database from a newer
/// generation is refused instead of being rewritten by an older build.
const SCHEMA_VERSION: i64 = 1;

/// Every table and its columns, as `initialize` creates them.
const TABLES: [(&str, &str); 3] = [
    ("jobs", "id, payload, created_at"),
    ("settings", "singleton, payload"),
    ("quarantine", "id, payload, reason, quarantined_at"),
];

/// What follows the name of the database in the names of the new one that replaces a damaged one,
/// while it is written and once it is complete, of a damaged one that is kept, and of the files
/// SQLite keeps beside a database.
const BUILDING: &str = ".building";
const REBUILD: &str = ".rebuild";
const CORRUPT: &str = ".corrupt-";
const SIDES: [&str; 2] = ["-wal", "-shm"];

/// The rows read from each table of `TABLES`, by row id.
type Rows = Vec<BTreeMap<i64, Vec<Value>>>;

/// SQLite is owned by the engine actor. Keeping the connection on that one thread
/// makes every state transition and its durable representation ordered.
pub(crate) struct Store {
    connection: Connection,
    pub warnings: Vec<String>,
    /// The state, phase and error of each held job record (see `hold`).
    held: HashMap<String, HeldRecord>,
}

/// The state, phase and error that a held job record keeps.
pub(crate) type HeldRecord = (JobState, String, Option<String>);

impl Store {
    /// Opens the database. A file SQLite reports as not a database or malformed, when it is
    /// opened or when its records are read, is moved aside as `*.corrupt-<timestamp>` and a new
    /// one takes its place with the records that could still be read, with a warning; every
    /// other failure (busy, disk full, a newer schema) is returned and the file stays. A
    /// replacement that did not get to its end is ended first.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let rebuilt = with_suffix(path, REBUILD);
        let mut replaced = None;
        // The new database is complete before the damaged one leaves its place.
        if !path.try_exists()? && rebuilt.try_exists()? {
            let moved = last_moved_aside(path).unwrap_or_else(|| aside(path));
            put_rebuilt_in_place(path, &moved)?;
            replaced = Some(moved);
        }
        let mut store = match Self::initialize(path).and_then(Self::read_through) {
            Ok(store) => store,
            Err(error) if is_corrupt_database(&error) => return Self::replace_damaged(path),
            Err(error) => return Err(error),
        };
        if let Some(moved) = replaced {
            store.warn_of_damage(&moved)?;
        } else if rebuilt.try_exists()? {
            // Version 1.12.1 opens an empty database in a place that the damaged one has left.
            store
                .warnings
                .push(match move_aside(&rebuilt, &aside(path)) {
                    Ok(kept) => empty_queue_text(&kept),
                    Err(error) => format!("{error:#}"),
                });
        }
        Ok(store)
    }

    /// Reads every record in the order the loads and saves use, so that a damaged page shows
    /// before anything depends on it.
    fn read_through(self) -> Result<Self> {
        for query in [
            "SELECT id, payload FROM jobs ORDER BY created_at, id",
            "SELECT id FROM jobs ORDER BY id",
            "SELECT payload FROM settings",
            "SELECT id, payload FROM quarantine",
        ] {
            let mut statement = self.connection.prepare(query)?;
            let mut rows = statement.query([])?;
            while rows.next()?.is_some() {}
        }
        Ok(self)
    }

    /// The rows of the damaged database `path` that can still be read. Each table is read from
    /// both ends: a damaged page ends a scan, and the other one reaches the rows behind the page.
    fn readable_rows(path: &Path) -> Result<Rows> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        // Without it SQLite reads nothing from a file that lacks pages or has an entry in its
        // schema that makes no sense.
        connection.pragma_update(None, "writable_schema", "ON")?;
        let rows = TABLES
            .iter()
            .map(|(table, columns)| {
                let mut found = BTreeMap::new();
                for order in ["ASC", "DESC"] {
                    let query = format!(
                        "SELECT rowid, {columns} FROM {table} NOT INDEXED ORDER BY rowid {order}"
                    );
                    let Ok(mut statement) = connection.prepare(&query) else {
                        continue;
                    };
                    let width = statement.column_count();
                    let Ok(mut rows) = statement.query([]) else {
                        continue;
                    };
                    while let Ok(Some(row)) = rows.next() {
                        let values = (1..width)
                            .map(|column| row.get::<_, Value>(column))
                            .collect::<rusqlite::Result<Vec<_>>>();
                        if let (Ok(rowid), Ok(values)) = (row.get::<_, i64>(0), values) {
                            found.entry(rowid).or_insert(values);
                        }
                    }
                }
                found
            })
            .collect();
        Ok(rows)
    }

    /// Puts a new database with the readable rows of the damaged one in its place and keeps the
    /// damaged one. The new one is complete before the damaged one is moved, so a failure leaves
    /// the profile as it is or for the next `open` to go on with.
    fn replace_damaged(path: &Path) -> Result<Self> {
        let rows = Self::readable_rows(path)?;
        // `open` takes what is called `REBUILD` for complete.
        let building = with_suffix(path, BUILDING);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(with_suffix(&building, suffix));
        }
        let mut store = Self::initialize(&building)?;
        let tx = store.connection.transaction()?;
        for ((table, columns), rows) in TABLES.iter().zip(rows) {
            let values = vec!["?"; columns.split(',').count()].join(", ");
            let mut statement = tx.prepare(&format!(
                "INSERT OR IGNORE INTO {table}({columns}) VALUES({values})"
            ))?;
            for row in rows.values() {
                statement.execute(params_from_iter(row))?;
            }
        }
        tx.commit()?;
        // Without a write-ahead log the file alone is the whole database.
        store
            .connection
            .pragma_update(None, "journal_mode", "DELETE")?;
        drop(store);
        let rebuilt = with_suffix(path, REBUILD);
        if rebuilt.try_exists()? {
            // It need not hold what this database held.
            move_aside(&rebuilt, &aside(path))?;
        }
        crate::recovery::rename_patiently(&building, &rebuilt)?;

        let moved = move_aside(path, &aside(path))?;
        put_rebuilt_in_place(path, &moved)?;
        let mut store = Self::initialize(path)?;
        store.warn_of_damage(&moved)?;
        Ok(store)
    }

    /// Says that this database has replaced the damaged one that is kept as `moved`.
    fn warn_of_damage(&mut self, moved: &Path) -> Result<()> {
        let rescued: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs) OR EXISTS(SELECT 1 FROM settings)
                 OR EXISTS(SELECT 1 FROM quarantine)",
            [],
            |row| row.get(0),
        )?;
        self.warnings.push(if rescued {
            crate::i18n::ui_format!("İndirme veritabanı hasarlıydı; okunabilen kayıtlar korundu ve hasarlı dosya {0} olarak saklandı. Listeyi ve ayarları denetleyin.", "The download database was damaged; the records that could be read were kept and the damaged file was saved as {0}. Check the list and the settings.", moved.display())
        } else {
            empty_queue_text(moved)
        });
        Ok(())
    }

    fn initialize(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                crate::i18n::ui_format!(
                    "Veritabanı klasörü oluşturulamadı: {0}",
                    "The database folder could not be created: {0}",
                    parent.display()
                )
            })?;
        }
        let connection = Connection::open(path).with_context(|| {
            crate::i18n::ui_format!(
                "İndirme veritabanı açılamadı: {0}",
                "The download database could not be opened: {0}",
                path.display()
            )
        })?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS jobs (
                 id TEXT PRIMARY KEY NOT NULL,
                 payload TEXT NOT NULL,
                 created_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS jobs_created_at ON jobs(created_at, id);
             CREATE TABLE IF NOT EXISTS settings (
                 singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                 payload TEXT NOT NULL
             );",
        )?;
        connection.execute_batch("CREATE TABLE IF NOT EXISTS quarantine (id TEXT, payload TEXT, reason TEXT, quarantined_at INTEGER);")?;
        let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            anyhow::bail!(
                "{}",
                crate::i18n::ui(
                    "İndirme veritabanı bu sürümden daha yeni bir SSDownload ile oluşturulmuş; güncel sürümü kurun.",
                    "The download database was created by a newer SSDownload; install the current version.",
                )
            );
        }
        // Generation 0 is the same table layout without a recorded version.
        if version < SCHEMA_VERSION {
            connection.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        Ok(Self {
            connection,
            warnings: Vec::new(),
            held: HashMap::new(),
        })
    }

    /// Moves quarantined job records back once they decode again - for example after
    /// the profile returned to the Windows account whose DPAPI key sealed them.
    fn restore_quarantined(&mut self) -> Result<usize> {
        let rows = self
            .connection
            .prepare("SELECT rowid, id, payload FROM quarantine WHERE id IS NOT NULL AND id != 'settings'")?
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut restored = 0;
        for (rowid, id, payload) in rows {
            let Ok(job) = decode_job(&payload) else {
                continue;
            };
            if job.id != id || uuid::Uuid::parse_str(&id).is_err() {
                continue;
            }
            let tx = self.connection.transaction()?;
            let present: bool = tx
                .query_row("SELECT 1 FROM jobs WHERE id=?1", params![id], |_| Ok(true))
                .optional()?
                .unwrap_or(false);
            if !present {
                tx.execute(
                    "INSERT INTO jobs(id, payload, created_at) VALUES(?1, ?2, ?3)",
                    params![id, payload, job.created_at],
                )?;
                restored += 1;
            }
            tx.execute("DELETE FROM quarantine WHERE rowid=?1", params![rowid])?;
            tx.commit()?;
        }
        Ok(restored)
    }

    pub(crate) fn load_jobs(&mut self) -> Result<Vec<Job>> {
        let restored = self.restore_quarantined()?;
        if restored > 0 {
            self.warnings.push(restored_records_text(restored));
        }
        let rows = self
            .connection
            .prepare("SELECT id, payload FROM jobs ORDER BY created_at, id")?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut jobs = Vec::new();
        for (id, payload) in rows {
            match decode_job(&payload).and_then(|job| {
                anyhow::ensure!(
                    job.id == id && uuid::Uuid::parse_str(&id).is_ok(),
                    "{}",
                    crate::i18n::ui("İş kimliği geçersiz", "The job id is invalid")
                );
                Ok(job)
            }) {
                Ok(job) => jobs.push(job),
                Err(_) => {
                    let tx = self.connection.transaction()?;
                    tx.execute(
                        "INSERT INTO quarantine VALUES(?1,?2,'İş kaydı okunamadı',unixepoch())",
                        params![id, payload],
                    )?;
                    tx.execute("DELETE FROM jobs WHERE id=?1", params![id])?;
                    tx.commit()?;
                    self.warnings.push(crate::i18n::ui_format!("Okunamayan bir iş kaydı karantinaya alındı: {id}. Diğer indirmeler korundu.", "An unreadable job record was quarantined: {id}. Other downloads were kept.", id = id));
                }
            }
        }
        Ok(jobs)
    }

    /// The settings saved in a profile database, or `None` when the file is missing, cannot be
    /// read, or holds no readable settings. The connection is read-only: a running app keeps
    /// its write lock and the file stays untouched, unlike `load_settings`, which repairs.
    pub(crate) fn stored_settings(database: &Path) -> Option<Settings> {
        let connection = Connection::open_with_flags(
            database,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        connection
            .busy_timeout(std::time::Duration::from_millis(250))
            .ok()?;
        let payload = connection
            .query_row(
                "SELECT payload FROM settings WHERE singleton = 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()??;
        serde_json::from_str(&payload).ok()
    }

    pub(crate) fn load_settings(&mut self) -> Result<Option<Settings>> {
        let payload = self
            .connection
            .query_row(
                "SELECT payload FROM settings WHERE singleton = 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        match payload {
            None => Ok(None),
            Some(value) => {
                match serde_json::from_str(&value) {
                    Ok(settings) => Ok(Some(settings)),
                    Err(_) => {
                        // Do not leave the unreadable singleton in place: otherwise every
                        // start would create another quarantine record and repeat the warning.
                        let tx = self.connection.transaction()?;
                        tx.execute(
                            "INSERT INTO quarantine VALUES('settings',?1,'Ayar kaydı okunamadı',unixepoch())",
                            params![value],
                        )?;
                        tx.execute("DELETE FROM settings WHERE singleton = 1", [])?;
                        tx.commit()?;
                        self.warnings.push(
                            crate::i18n::ui(
                                "Kayıtlı ayarlar okunamadı; yedeği karantinada, varsayılan ayarlar açıldı.",
                                "The saved settings could not be read; a copy is in quarantine and the defaults are in use.",
                            )
                            .into(),
                        );
                        Ok(None)
                    }
                }
            }
        }
    }

    /// Holds the record of a job that a browser transfer begins for before the job is authorized
    /// for one. Until `release`, a save of the job while it waits for its receiver
    /// (`Downloading`, not authorized) writes the state, phase and error the job has now.
    pub(crate) fn hold(&mut self, job: &Job) {
        self.held.insert(
            job.id.clone(),
            (job.state, job.phase.clone(), job.error.clone()),
        );
    }

    /// Ends the hold and returns the record it kept.
    pub(crate) fn release(&mut self, id: &str) -> Option<HeldRecord> {
        self.held.remove(id)
    }

    fn encode(&self, job: &Job) -> Result<String> {
        match self.held.get(&job.id) {
            Some((state, phase, error))
                if job.state == JobState::Downloading && !job.browser_transfer_authorized =>
            {
                encode_job(&Job {
                    state: *state,
                    phase: phase.clone(),
                    error: error.clone(),
                    ..job.clone()
                })
            }
            _ => encode_job(job),
        }
    }

    pub(crate) fn save_job(&mut self, job: &Job) -> Result<()> {
        let payload = self.encode(job)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO jobs(id, payload, created_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET payload=excluded.payload, created_at=excluded.created_at",
            params![job.id, payload, job.created_at],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn save_jobs(&mut self, jobs: &[Job]) -> Result<()> {
        let encoded = jobs
            .iter()
            .map(|job| Ok((job, self.encode(job)?)))
            .collect::<Result<Vec<_>>>()?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut statement = tx.prepare(
                "INSERT INTO jobs(id, payload, created_at) VALUES(?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET payload=excluded.payload, created_at=excluded.created_at",
            )?;
            for (job, payload) in encoded {
                statement.execute(params![job.id, payload, job.created_at])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn delete_job(&mut self, id: &str) -> Result<()> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM jobs WHERE id=?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn delete_jobs(&mut self, ids: &[String]) -> Result<()> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut statement = tx.prepare("DELETE FROM jobs WHERE id=?1")?;
            for id in ids {
                statement.execute(params![id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn save_settings(&mut self, settings: &Settings) -> Result<()> {
        self.save_jobs_and_settings(&[], settings)
    }

    pub(crate) fn save_job_and_settings(&mut self, job: &Job, settings: &Settings) -> Result<()> {
        self.save_jobs_and_settings(std::slice::from_ref(job), settings)
    }

    /// Commits queue membership/job progress and its settings-owned policy counters
    /// together so a crash cannot grant quota or split a queue move across owners.
    pub(crate) fn save_jobs_and_settings(
        &mut self,
        jobs: &[Job],
        settings: &Settings,
    ) -> Result<()> {
        let settings_payload = serde_json::to_string(settings).context(crate::i18n::ui(
            "Ayarlar kodlanamadı",
            "The settings could not be encoded",
        ))?;
        let encoded = jobs
            .iter()
            .map(|job| Ok((job, self.encode(job)?)))
            .collect::<Result<Vec<_>>>()?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut statement = tx.prepare(
                "INSERT INTO jobs(id, payload, created_at) VALUES(?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET payload=excluded.payload, created_at=excluded.created_at",
            )?;
            for (job, payload) in encoded {
                statement.execute(params![job.id, payload, job.created_at])?;
            }
        }
        tx.execute(
            "INSERT INTO settings(singleton, payload) VALUES(1, ?1)
             ON CONFLICT(singleton) DO UPDATE SET payload=excluded.payload",
            params![settings_payload],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// A process can disappear after persisting an active state. No transfer is
    /// alive after open, so such jobs must be made schedulable before exposure.
    pub(crate) fn recover_interrupted(&mut self) -> Result<Vec<Job>> {
        let mut jobs = self.load_jobs()?;
        let now = chrono::Utc::now().timestamp();
        let mut changed = Vec::new();
        for job in &mut jobs {
            if job.state.is_active() {
                job.state = if job.browser_transfer_authorized {
                    JobState::Paused
                } else {
                    JobState::Queued
                };
                job.speed = 0;
                job.eta = None;
                job.phase = if job.browser_transfer_authorized {
                    crate::i18n::ui(
                        "Tarayıcı bağlantısı koptu; açıkça sürdürmeniz gerekiyor",
                        "The browser connection was lost; resume it explicitly",
                    )
                } else {
                    crate::i18n::ui(
                        "Önceki oturumdan devam edecek",
                        "Continues from the previous session",
                    )
                }
                .into();
                job.updated_at = now;
                changed.push(job.clone());
            }
        }
        if !changed.is_empty() {
            self.save_jobs(&changed)?;
        }
        Ok(jobs)
    }

    pub(crate) fn flush(&self) -> Result<()> {
        self.connection
            .execute_batch("PRAGMA wal_checkpoint(FULL);")?;
        Ok(())
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

/// Where a damaged database `path` goes now.
fn aside(path: &Path) -> PathBuf {
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    with_suffix(path, &format!("{CORRUPT}{stamp}"))
}

/// The damaged database that was moved aside last; the names end in the time.
fn last_moved_aside(path: &Path) -> Option<PathBuf> {
    let prefix = format!("{}{CORRUPT}", path.file_name()?.to_str()?);
    std::fs::read_dir(path.parent()?)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(&prefix))
        // `move_aside` puts the number of a taken name behind the ending.
        .filter(|name| !SIDES.iter().any(|side| name[prefix.len()..].contains(side)))
        .max()
        .map(|name| path.with_file_name(name))
}

/// The warning that a new database is empty and the records of the earlier one are in `kept`.
fn empty_queue_text(kept: &Path) -> String {
    crate::i18n::ui_format!("İndirme veritabanı okunamadı; bozuk dosya {0} olarak saklandı ve boş bir kuyruk açıldı.", "The download database could not be read; the damaged file was kept as {0} and an empty queue was opened.", kept.display())
}

/// Moves `from` to `to`, or to a numbered name when `to` is taken, and returns the name.
fn move_aside(from: &Path, to: &Path) -> Result<PathBuf> {
    crate::output::publish(from, to).with_context(|| {
        crate::i18n::ui_format!(
            "Bozuk veritabanı kenara alınamadı: {0}",
            "The damaged database could not be moved aside: {0}",
            from.display()
        )
    })
}

/// Puts the complete new database in the place that the damaged one has left for `moved`.
fn put_rebuilt_in_place(path: &Path, moved: &Path) -> Result<()> {
    // SQLite would replay a log that is left behind into the new database.
    for suffix in SIDES {
        let side = with_suffix(path, suffix);
        if side.try_exists()? {
            move_aside(&side, &with_suffix(moved, suffix))?;
        }
    }
    Ok(crate::recovery::rename_patiently(
        &with_suffix(path, REBUILD),
        path,
    )?)
}

/// The warning after `restored` (at least one) quarantined job records were read again.
fn restored_records_text(restored: usize) -> String {
    if restored == 1 {
        crate::i18n::ui(
            "1 karantinadaki iş kaydı yeniden okunabildi ve listeye geri alındı.",
            "1 quarantined job record could be read again and was restored.",
        )
        .to_owned()
    } else {
        crate::i18n::ui_format!(
            "{restored} karantinadaki iş kaydı yeniden okunabildi ve listeye geri alındı.",
            "{restored} quarantined job records could be read again and were restored.",
            restored = restored
        )
    }
}

fn is_corrupt_database(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(failure, _))
                if matches!(
                    failure.code,
                    rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt
                )
        )
    })
}

fn encode_job(job: &Job) -> Result<String> {
    let json = serde_json::to_string(job).context(crate::i18n::ui(
        "İş kaydı kodlanamadı",
        "The job record could not be encoded",
    ))?;
    secure::seal(json).context(crate::i18n::ui(
        "İş kaydı şifrelenemedi",
        "The job record could not be encrypted",
    ))
}

fn decode_job(payload: &str) -> Result<Job> {
    let json = secure::unseal(payload).context(crate::i18n::ui(
        "İş kaydı çözülemedi",
        "The job record could not be decrypted",
    ))?;
    serde_json::from_str(&json).context(crate::i18n::ui(
        "İş kaydı okunamadı",
        "The job record could not be read",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AddRequest, JobState};
    use std::fs;
    use uuid::Uuid;

    fn scratch() -> PathBuf {
        let value = std::env::temp_dir().join(format!("ssdownload-store-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&value).unwrap();
        value
    }

    fn job(id: String, state: JobState) -> Job {
        Job {
            id,
            request: AddRequest {
                url: "https://example.test/file.bin".into(),
                ..Default::default()
            },
            name: "file.bin".into(),
            state,
            path: PathBuf::from(r"C:\\isolated\\file.bin"),
            downloaded: 17,
            total: Some(20),
            speed: 4,
            eta: Some(1),
            error: None,
            phase: "İndiriliyor".into(),
            created_at: 1,
            updated_at: 1,
            attempts: 1,
            work_dir: None,
            remove_requested: None,
            claim: None,
            legacy_completed: false,
            browser_transfer_authorized: false,
            priority: 0,
            force_start: false,
            open_when_done: false,
            live: false,
            sequence: 0,
            ranges: None,
            resumable: None,
        }
    }

    #[test]
    fn corrupt_job_is_quarantined_without_losing_other_jobs() {
        let root = scratch();
        let mut store = Store::open(&root.join("queue.sqlite3")).unwrap();
        let valid = job(Uuid::new_v4().to_string(), JobState::Queued);
        let corrupt_id = Uuid::new_v4().to_string();
        store.save_job(&valid).unwrap();
        store
            .connection
            .execute(
                "INSERT INTO jobs(id, payload, created_at) VALUES(?1, 'not-a-dpapi-record', 2)",
                params![corrupt_id],
            )
            .unwrap();

        let loaded = store.load_jobs().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, valid.id);
        assert_eq!(
            store
                .connection
                .query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM quarantine WHERE id = ?1",
                    params![corrupt_id],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unreadable_database_file_is_set_aside_and_replaced_with_an_empty_queue() {
        let root = scratch();
        let path = root.join("queue.sqlite3");
        fs::write(&path, vec![0x5au8; 4096]).unwrap();

        let mut store = Store::open(&path).unwrap();
        assert!(store.load_jobs().unwrap().is_empty());
        assert_eq!(store.warnings.len(), 1);
        let kept = fs::read_dir(&root)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("queue.sqlite3.corrupt-")
            })
            .collect::<Vec<_>>();
        assert_eq!(kept.len(), 1);
        assert_eq!(fs::read(kept[0].path()).unwrap(), vec![0x5au8; 4096]);
        store
            .save_job(&job(Uuid::new_v4().to_string(), JobState::Queued))
            .unwrap();
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_database_with_a_damaged_page_opens_with_the_records_that_can_still_be_read() {
        let root = scratch();
        let path = root.join("queue.sqlite3");
        let jobs = sixty_jobs(&path);

        // The start of the page that holds one job's row is overwritten; the header and the
        // schema stay sound. 13 is the type of a page that holds the rows of a table.
        let mut bytes = fs::read(&path).unwrap();
        let page_size = page_size(&bytes);
        let lost = jobs[30].id.as_bytes();
        let page = bytes
            .chunks(page_size)
            .position(|page| page[0] == 13 && page.windows(lost.len()).any(|text| text == lost))
            .expect("the page of the job's row");
        bytes[page * page_size..][..64].fill(0x5a);
        fs::write(&path, &bytes).unwrap();

        let mut store = Store::open(&path).unwrap();
        let kept = store
            .load_jobs()
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect::<Vec<_>>();
        assert!(kept.contains(&jobs[0].id) && kept.contains(&jobs[59].id));
        assert!(!kept.contains(&jobs[30].id));
        assert!(kept.len() >= 40, "{} of 60 jobs were kept", kept.len());
        assert_eq!(
            store.load_settings().unwrap().unwrap().download_dir,
            PathBuf::from(r"D:\kept")
        );
        assert_eq!(store.warnings.len(), 1, "{:?}", store.warnings);
        assert!(fs::read_dir(&root)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("queue.sqlite3.corrupt-")
            }));
        store.save_job(&jobs[0]).unwrap();
        drop(store);

        // The next start finds a sound database.
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.load_jobs().unwrap().len(), kept.len());
        assert!(store.warnings.is_empty());
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    /// Writes a database with 60 jobs and settings to `path` and returns the jobs.
    fn sixty_jobs(path: &Path) -> Vec<Job> {
        let jobs = (0..60)
            .map(|index| Job {
                created_at: index,
                ..job(Uuid::new_v4().to_string(), JobState::Queued)
            })
            .collect::<Vec<_>>();
        let mut store = Store::open(path).unwrap();
        store.save_jobs(&jobs).unwrap();
        store
            .save_settings(&Settings {
                download_dir: PathBuf::from(r"D:\kept"),
                ..Settings::default()
            })
            .unwrap();
        jobs
    }

    fn page_size(bytes: &[u8]) -> usize {
        usize::from(u16::from_be_bytes([bytes[16], bytes[17]]))
    }

    #[test]
    fn a_database_that_does_not_open_any_more_gives_up_the_records_that_can_still_be_read() {
        type Damage = fn(&Path);
        let without_its_last_page: Damage = |path| {
            let mut bytes = fs::read(path).unwrap();
            bytes.truncate(bytes.len() - page_size(&bytes));
            fs::write(path, bytes).unwrap();
        };
        let with_a_broken_schema: Damage = |path| {
            let connection = Connection::open(path).unwrap();
            connection
                .execute_batch(
                    "PRAGMA writable_schema=ON;
                     UPDATE sqlite_schema SET sql='CREATE TABLE (' WHERE name='quarantine';",
                )
                .unwrap();
        };
        for (damage, least) in [(without_its_last_page, 40), (with_a_broken_schema, 60)] {
            let root = scratch();
            let path = root.join("queue.sqlite3");
            sixty_jobs(&path);
            damage(&path);
            let damaged = fs::read(&path).unwrap();
            assert!(Store::initialize(&path).is_err_and(|error| is_corrupt_database(&error)));

            let mut store = Store::open(&path).unwrap();
            let kept = store.load_jobs().unwrap().len();
            assert!(kept >= least, "{kept} of 60 jobs were kept");
            assert_eq!(
                store.load_settings().unwrap().unwrap().download_dir,
                PathBuf::from(r"D:\kept")
            );
            assert_eq!(store.warnings.len(), 1, "{:?}", store.warnings);
            drop(store);
            let moved = last_moved_aside(&path).unwrap();
            assert_eq!(fs::read(moved).unwrap(), damaged);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn a_replacement_the_app_did_not_live_to_end_is_ended_by_the_next_start() {
        let root = scratch();
        let path = root.join("queue.sqlite3");
        let named = |suffix: &str| with_suffix(&path, suffix);
        let jobs = sixty_jobs(&named(REBUILD));
        // The app ended between the move of the damaged database and that of its log.
        for (suffix, bytes) in [
            (".corrupt-20260101-000000", b"an earlier one"),
            (".corrupt-20261224-101112", b"the damaged db"),
            (".corrupt-20261224-101112-wal (1)", b"an earlier log"),
            ("-wal", b"log of damaged"),
        ] {
            fs::write(named(suffix), bytes).unwrap();
        }

        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.load_jobs().unwrap().len(), jobs.len());
        assert_eq!(
            store.load_settings().unwrap().unwrap().download_dir,
            PathBuf::from(r"D:\kept")
        );
        let moved = named(".corrupt-20261224-101112");
        assert_eq!(store.warnings.len(), 1, "{:?}", store.warnings);
        assert!(store.warnings[0].contains(&moved.display().to_string()));
        drop(store);
        assert!(!named(REBUILD).exists());
        for (suffix, bytes) in [
            (".corrupt-20260101-000000", b"an earlier one"),
            (".corrupt-20261224-101112", b"the damaged db"),
            (".corrupt-20261224-101112-wal (1)", b"an earlier log"),
            (".corrupt-20261224-101112-wal", b"log of damaged"),
        ] {
            assert_eq!(fs::read(named(suffix)).unwrap(), bytes, "{suffix}");
        }

        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.load_jobs().unwrap().len(), jobs.len());
        assert!(store.warnings.is_empty());
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_new_database_that_was_not_complete_does_not_replace_a_deleted_one() {
        let root = scratch();
        let path = root.join("queue.sqlite3");
        sixty_jobs(&path);
        // The settings cannot be taken over, which ends the replacement in the middle as the end
        // of the app does.
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "DROP TABLE settings;
                 CREATE TABLE settings (singleton, payload);
                 INSERT INTO settings VALUES('no number', '{}');
                 PRAGMA writable_schema=ON;
                 UPDATE sqlite_schema SET sql='CREATE TABLE (' WHERE name='quarantine';",
            )
            .unwrap();
        assert!(Store::open(&path).is_err());
        assert!(path.exists() && fs::read_dir(&root).unwrap().count() > 1);

        fs::remove_file(&path).unwrap();
        let store = Store::open(&path).unwrap();
        assert!(store.warnings.is_empty(), "{:?}", store.warnings);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rescued_records_beside_a_database_that_opens_are_kept_and_do_not_come_back() {
        let root = scratch();
        let path = root.join("queue.sqlite3");
        let own = job(Uuid::new_v4().to_string(), JobState::Queued);
        Store::open(&path).unwrap().save_job(&own).unwrap();
        let rescued = sixty_jobs(&with_suffix(&path, REBUILD));

        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.load_jobs().unwrap().len(), 1);
        let kept = last_moved_aside(&path).unwrap();
        assert_eq!(store.warnings.len(), 1, "{:?}", store.warnings);
        assert!(store.warnings[0].contains(&kept.display().to_string()));
        drop(store);
        let records = Store::open(&kept).unwrap().load_jobs().unwrap();
        assert_eq!(records.len(), rescued.len());

        assert!(Store::open(&path).unwrap().warnings.is_empty());
        fs::remove_file(&path).unwrap();
        let mut store = Store::open(&path).unwrap();
        assert!(store.load_jobs().unwrap().is_empty());
        assert!(store.warnings.is_empty(), "{:?}", store.warnings);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rescued_records_beside_a_damaged_database_are_kept() {
        let root = scratch();
        let path = root.join("queue.sqlite3");
        fs::write(&path, [0x5a; 4096]).unwrap();
        fs::write(with_suffix(&path, REBUILD), b"rescued before").unwrap();
        drop(Store::open(&path).unwrap());
        let kept = fs::read_dir(&root)
            .unwrap()
            .map(|entry| fs::read(entry.unwrap().path()).unwrap())
            .collect::<Vec<_>>();
        assert!(kept.contains(&b"rescued before".to_vec()));
        assert!(kept.contains(&vec![0x5a; 4096]));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_damaged_database_does_not_take_the_place_of_one_that_was_kept_before() {
        let root = scratch();
        let path = root.join("queue.sqlite3");
        fs::write(&path, vec![0x5au8; 4096]).unwrap();
        let now = chrono::Utc::now();
        let earlier = (0..120)
            .map(|seconds| {
                let stamp = (now + chrono::Duration::seconds(seconds)).format("%Y%m%d-%H%M%S");
                with_suffix(&path, &format!("{CORRUPT}{stamp}"))
            })
            .collect::<Vec<_>>();
        for kept in &earlier {
            fs::write(kept, b"kept before").unwrap();
        }

        drop(Store::open(&path).unwrap());
        for kept in &earlier {
            assert_eq!(fs::read(kept).unwrap(), b"kept before");
        }
        assert_eq!(
            fs::read_dir(&root)
                .unwrap()
                .filter(|entry| fs::read(entry.as_ref().unwrap().path()).unwrap() == [0x5a; 4096])
                .count(),
            1
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corrupt_settings_are_quarantined_once_then_cleared() {
        let root = scratch();
        let mut store = Store::open(&root.join("queue.sqlite3")).unwrap();
        store
            .connection
            .execute(
                "INSERT INTO settings(singleton, payload) VALUES(1, 'not-json')",
                [],
            )
            .unwrap();

        assert!(store.load_settings().unwrap().is_none());
        assert!(store.load_settings().unwrap().is_none());
        assert_eq!(
            store
                .connection
                .query_row("SELECT COUNT(*) FROM settings", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM quarantine WHERE id = 'settings'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_active_job_is_durably_requeued() {
        let root = scratch();
        let mut store = Store::open(&root.join("queue.sqlite3")).unwrap();
        let active = job(Uuid::new_v4().to_string(), JobState::Downloading);
        store.save_job(&active).unwrap();

        let recovered = store.recover_interrupted().unwrap();
        assert_eq!(recovered[0].state, JobState::Queued);
        assert_eq!(recovered[0].speed, 0);
        assert_eq!(recovered[0].eta, None);
        assert_eq!(store.load_jobs().unwrap()[0].state, JobState::Queued);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_job_record_written_before_the_sequence_field_still_loads() {
        let root = scratch();
        let mut store = Store::open(&root.join("queue.sqlite3")).unwrap();
        let id = Uuid::new_v4().to_string();
        let mut record = serde_json::to_value(job(id.clone(), JobState::Queued)).unwrap();
        record
            .as_object_mut()
            .unwrap()
            .remove("sequence")
            .expect("the current record carries the sequence");
        store
            .connection
            .execute(
                "INSERT INTO jobs(id, payload, created_at) VALUES(?1, ?2, 1)",
                params![id, secure::seal(record.to_string()).unwrap()],
            )
            .unwrap();

        let loaded = store.load_jobs().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, id);
        assert_eq!(loaded[0].sequence, 0);
        assert!(store.warnings.is_empty());
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn saving_same_id_updates_one_record_instead_of_creating_duplicates() {
        let root = scratch();
        let mut store = Store::open(&root.join("queue.sqlite3")).unwrap();
        let id = Uuid::new_v4().to_string();
        store.save_job(&job(id.clone(), JobState::Queued)).unwrap();
        store.save_job(&job(id.clone(), JobState::Paused)).unwrap();

        let loaded = store.load_jobs().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, id);
        assert_eq!(loaded[0].state, JobState::Paused);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_warning_about_restored_job_records_is_worded_for_one_and_for_several() {
        crate::i18n::assert_worded_by_count(restored_records_text);
        crate::i18n::with_language("en", || {
            assert_eq!(
                restored_records_text(1),
                "1 quarantined job record could be read again and was restored."
            );
            assert_eq!(
                restored_records_text(2),
                "2 quarantined job records could be read again and were restored."
            );
        });
    }

    #[test]
    fn database_write_failure_is_returned_to_the_engine() {
        let root = scratch();
        let mut store = Store::open(&root.join("queue.sqlite3")).unwrap();
        store.connection.execute("DROP TABLE jobs", []).unwrap();
        assert!(store
            .save_job(&job(Uuid::new_v4().to_string(), JobState::Queued))
            .is_err());
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }
}
