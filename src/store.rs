use crate::{AppError, Character, CharacterInput};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

/// Current database schema version; migration `N` sets `PRAGMA user_version=N`.
pub const SCHEMA_VERSION: i64 = 45;

/// Contiguous migrations in application order: index `N-1` holds migration `N`.
const MIGRATIONS: [&str; 45] = [
    include_str!("../migrations/001_characters.sql"),
    include_str!("../migrations/002_mork_borg.sql"),
    include_str!("../migrations/003_sources.sql"),
    include_str!("../migrations/004_source_coverage.sql"),
    include_str!("../migrations/005_registry.sql"),
    include_str!("../migrations/006_definition_drafts.sql"),
    include_str!("../migrations/007_source_finalization.sql"),
    include_str!("../migrations/008_definition_publication.sql"),
    include_str!("../migrations/009_review_integrity.sql"),
    include_str!("../migrations/010_accounts.sql"),
    include_str!("../migrations/011_auth_sessions.sql"),
    include_str!("../migrations/012_campaigns.sql"),
    include_str!("../migrations/013_owner_administration.sql"),
    include_str!("../migrations/014_account_administration.sql"),
    include_str!("../migrations/015_material_administration.sql"),
    include_str!("../migrations/016_registry_administration.sql"),
    include_str!("../migrations/017_source_search.sql"),
    include_str!("../migrations/018_formula_profile.sql"),
    include_str!("../migrations/019_catalogues.sql"),
    include_str!("../migrations/020_sheet_notes.sql"),
    include_str!("../migrations/021_row_notes.sql"),
    include_str!("../migrations/022_assistant_models.sql"),
    include_str!("../migrations/023_assistant_downloads.sql"),
    include_str!("../migrations/024_source_documents.sql"),
    include_str!("../migrations/025_source_review.sql"),
    include_str!("../migrations/026_source_uploads.sql"),
    include_str!("../migrations/027_upload_fingerprint_key.sql"),
    include_str!("../migrations/028_owner_table_units.sql"),
    include_str!("../migrations/029_source_page_words.sql"),
    include_str!("../migrations/030_owner_replacements.sql"),
    include_str!("../migrations/031_home_marks.sql"),
    include_str!("../migrations/032_assistant_reply_length.sql"),
    include_str!("../migrations/033_catalogue_entry_names.sql"),
    include_str!("../migrations/034_note_bundles.sql"),
    include_str!("../migrations/035_assistant_reminders.sql"),
    include_str!("../migrations/036_upload_limits.sql"),
    include_str!("../migrations/037_pdf_store.sql"),
    include_str!("../migrations/038_remove_native_game.sql"),
    include_str!("../migrations/039_master_view.sql"),
    include_str!("../migrations/040_home_sheet_times.sql"),
    include_str!("../migrations/041_reviewer_settings.sql"),
    include_str!("../migrations/042_source_review_jobs.sql"),
    include_str!("../migrations/043_safety_limits.sql"),
    include_str!("../migrations/044_sheet_list_names.sql"),
    include_str!("../migrations/045_model_size_uncapped.sql"),
];

#[derive(Clone)]
pub struct Store(
    Arc<Mutex<Connection>>,
    Arc<std::sync::OnceLock<NoteHook>>,
    pub(crate) Arc<crate::sources::proposals::ProposalCache>,
    pub(crate) Arc<crate::sources::pdf_store::PdfStore>,
    crate::hub::Hub,
    Arc<crate::streams::Streams>,
    /// The data folder's `secrets/` directory (the reviewer's key file; the API reviewer plan
    /// step 3), beside the PDF store's `sources/` directory.
    pub(crate) Arc<crate::sources::reviewer::key::Secrets>,
    /// Test hook holder: the reviewer's payload preparation can be held at its start (armed per
    /// store through [`Store::arm_prepare_hold`], so parallel tests cannot consume each other's
    /// hold). Test builds only: the field, `Store::take_prepare_hold` and its call site in
    /// `payload::off_lock` are all `#[cfg(test)]`, so a non-test build carries neither the field
    /// nor the call.
    #[cfg(test)]
    pub(crate) Arc<Mutex<Option<crate::sources::reviewer::payload::PrepareHold>>>,
);

/// Called after every committed sheet save that wrote change notes: the sheet, the new
/// revision and the noted addresses (the assistant's post-commit hook, plan §1.4).
pub(crate) type NoteHook = Arc<dyn Fn(i64, i64, &[String]) + Send + Sync>;

pub(crate) static AUTH_WORKERS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(16)));

pub(crate) fn register_auth_clock(
    connection: &Connection,
    clock: Arc<dyn Fn() -> Result<i64, AppError> + Send + Sync>,
) -> Result<(), AppError> {
    connection.create_scalar_function(
        "mimik_auth_now",
        0,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
        move |_| {
            let now = clock()
                .map_err(|_| rusqlite::Error::UserFunctionError("Auth clock failed.".into()))?;
            if !(1..=253_402_300_799).contains(&now) {
                return Err(rusqlite::Error::UserFunctionError(
                    "Auth clock out of bounds.".into(),
                ));
            }
            Ok(now)
        },
    )?;
    Ok(())
}

impl Store {
    #[cfg(target_os = "linux")]
    pub(crate) fn upload_storage<T>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        let mut connection = self.0.lock().map_err(|_| AppError::Worker)?;
        operation(&mut connection)
    }
    /// Open a local database and apply supported migrations.
    ///
    /// # Errors
    /// Fails on filesystem/SQLite errors or a database from a newer application schema.
    pub fn open(path: &Path) -> Result<Self, AppError> {
        Self::initialize(Connection::open(path)?)
    }

    fn initialize(connection: Connection) -> Result<Self, AppError> {
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        Self::migrate(connection)
    }

    fn migrate(mut connection: Connection) -> Result<Self, AppError> {
        // The PDF store is the `sources/` directory beside the database file.
        let data = connection
            .path()
            .map(Path::new)
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let files = crate::sources::pdf_store::PdfStore::in_directory(data)?;
        let secrets = crate::sources::reviewer::key::Secrets::in_directory(data)?;
        crate::auth::register_domain_guard(&connection)?;
        crate::sources::search::install_budget_handler(&mut connection)?;
        register_auth_clock(
            &connection,
            Arc::new(|| {
                let seconds = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|_| AppError::Invalid("Auth clock failed."))?
                    .as_secs();
                i64::try_from(seconds).map_err(|_| AppError::Invalid("Auth clock overflow."))
            }),
        )?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(AppError::Invalid(
                "Database schema is newer than this application.",
            ));
        }
        for (number, migration) in (1_i64..).zip(MIGRATIONS) {
            if version < number {
                // 037 drops `sources.pdf`. A database whose version was set back below 037 after
                // that (a restore, or a test fixture rewinding the schema) has no column left to
                // drop: only its version is set again.
                if number == 37
                    && tx.query_row(
                        "SELECT count(*)=0 FROM pragma_table_info('sources') WHERE name='pdf'",
                        [],
                        |r| r.get::<_, bool>(0),
                    )?
                {
                    tx.execute_batch("PRAGMA user_version=37;")?;
                    continue;
                }
                // 038 drops `mork_borg_sheets`. A database whose version was set back below 038
                // after that (a restore, or a test fixture rewinding the schema) has nothing
                // left to drop or refuse: only its version is set again.
                if number == 38 {
                    if tx.query_row(
                        "SELECT count(*)=0 FROM sqlite_schema WHERE type='table' AND name='mork_borg_sheets'",
                        [],
                        |r| r.get::<_, bool>(0),
                    )? {
                        tx.execute_batch("PRAGMA user_version=38;")?;
                        continue;
                    }
                    refuse_native_data(&tx)?;
                }
                // 039 and 044 add a `private_sheets` column first, then only idempotent
                // statements. A database whose version was set back below them after that (a
                // restore, or a test fixture rewinding the schema) already has the column: only
                // that first statement (the file's first line) is skipped.
                if let Some(column) = match number {
                    39 => Some("is_npc"),
                    44 => Some("list_name"),
                    _ => None,
                } && tx.query_row(
                    "SELECT count(*)>0 FROM pragma_table_xinfo('private_sheets') WHERE name=?1",
                    [column],
                    |r| r.get::<_, bool>(0),
                )? {
                    let (_, rest) = migration
                        .split_once('\n')
                        .filter(|(first, _)| {
                            first.starts_with(&format!(
                                "ALTER TABLE private_sheets ADD COLUMN {column} "
                            ))
                        })
                        .ok_or(AppError::Invalid(
                            "A column migration must start with its ALTER.",
                        ))?;
                    tx.execute_batch(rest)?;
                    continue;
                }
                tx.execute_batch(migration)?;
            }
        }
        crate::sources::search::ensure(&tx)?;
        tx.commit()?;
        let store_id: String =
            connection.query_row("SELECT store_id FROM pdf_store_identity", [], |r| r.get(0))?;
        files.bind_identity(&store_id)?;
        // A failure must not stop the application: the marker stays unset, the next open
        // starts again, and `rebuild-catalogue-index` repairs it by hand. Nothing names data.
        if crate::catalogues::names::ensure(&mut connection).is_err() {
            eprintln!(
                "Mimik: the catalogue name rows could not be rebuilt at open; run rebuild-catalogue-index"
            );
        }
        Ok(Self(
            Arc::new(Mutex::new(connection)),
            Arc::new(std::sync::OnceLock::new()),
            Arc::default(),
            Arc::new(files),
            crate::hub::Hub::default(),
            Arc::default(),
            Arc::new(secrets),
            #[cfg(test)]
            Arc::new(Mutex::new(None)),
        ))
    }

    /// The data folder's `secrets/` directory (the reviewer's key file).
    pub(crate) fn secrets(&self) -> &Arc<crate::sources::reviewer::key::Secrets> {
        &self.6
    }

    /// Arms the payload-preparation hold on this store (test only): the next preparation run
    /// on this store signals `hold.entered` at its start and then waits for `hold.release`.
    #[cfg(test)]
    pub(crate) fn arm_prepare_hold(&self, hold: crate::sources::reviewer::payload::PrepareHold) {
        if let Ok(mut guard) = self.7.lock() {
            *guard = Some(hold);
        }
    }

    /// Takes the armed preparation hold, if any: the next preparation on this store holds once.
    /// Test builds only — the field it reads exists only under `cfg(test)`.
    #[cfg(test)]
    pub(crate) fn take_prepare_hold(
        &self,
    ) -> Option<crate::sources::reviewer::payload::PrepareHold> {
        self.7.lock().ok()?.take()
    }

    /// A receiver of the hints published from now on (the Master view's invalidations).
    pub(crate) fn subscribe(&self) -> tokio::sync::broadcast::Receiver<crate::hub::Hint> {
        self.4.subscribe()
    }

    /// A subscription filtered by campaign and seen recipient only. It does not authorize:
    /// the caller must already have admitted `account` as a current Master of `campaign`.
    pub(crate) fn feed(&self, campaign: i64, account: i64) -> crate::hub::Feed {
        crate::hub::Feed::new(self.subscribe(), campaign, account)
    }

    /// The event streams of this store (slots, worker pool, shutdown).
    pub(crate) fn streams(&self) -> Arc<crate::streams::Streams> {
        self.5.clone()
    }

    /// Starts one short stream operation on a blocking thread that owns `permit` (of the
    /// stream-worker pool) until it exits, whether or not anyone still waits. It skips the SQL
    /// when `cancelled` is set by the time the database mutex is held, and runs it with the
    /// request admission `auth` for the SQL guards. Takes no `AUTH_WORKERS` permit.
    pub(crate) fn stream_operation<T: Send + 'static>(
        &self,
        permit: tokio::sync::OwnedSemaphorePermit,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
        auth: crate::auth::RequestAuth,
        operation: impl FnOnce(&mut Connection) -> Result<T, AppError> + Send + 'static,
    ) -> tokio::task::JoinHandle<Result<T, AppError>> {
        let connection = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut guard = connection.lock().map_err(|_| AppError::Worker)?;
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                return Err(AppError::AuthStorageBusy);
            }
            crate::auth::with_domain_request(auth, || operation(&mut guard))
        })
    }

    /// Publishes hints of a committed change (never call it before the commit).
    pub(crate) fn publish(&self, hints: impl IntoIterator<Item = crate::hub::Hint>) {
        self.4.publish(hints);
    }

    /// Installs the post-commit note hook; a second one is refused.
    pub(crate) fn set_note_hook(&self, hook: NoteHook) -> Result<(), AppError> {
        self.1
            .set(hook)
            .map_err(|_| AppError::Invalid("A note hook is already installed."))
    }

    /// Runs the post-commit note hook, when one is installed.
    pub(crate) fn notes_committed(&self, sheet: i64, revision: i64, addresses: &[String]) {
        if let Some(hook) = self.1.get()
            && !addresses.is_empty()
        {
            hook(sheet, revision, addresses);
        }
    }

    /// Test-only: changes this store's review read deadline overrides.
    #[cfg(test)]
    pub(crate) async fn update_read_deadlines(
        &self,
        change: impl FnOnce(&mut crate::sources::review::ReadDeadlines) + Send + 'static,
    ) {
        self.run(move |db| {
            crate::sources::review::update_read_deadlines(
                crate::sources::review::store_path(db),
                change,
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    /// Test-only: removes every review read deadline override of this store (the production
    /// 250 ms deadline applies again).
    #[cfg(test)]
    pub(crate) async fn clear_read_deadlines(&self) {
        self.run(|db| {
            crate::sources::review::clear_read_deadlines(crate::sources::review::store_path(db));
            Ok(())
        })
        .await
        .unwrap();
    }

    /// Test-only: forces the next review read labelled `label` to expire after `within`.
    #[cfg(test)]
    pub(crate) async fn force_read_deadline(&self, label: &'static str, within: Duration) {
        self.update_read_deadlines(move |hooks| hooks.once = Some((label, within)))
            .await;
    }

    /// Test-only: drops a forced expiry that no read consumed.
    #[cfg(test)]
    pub(crate) async fn clear_forced_read_deadline(&self) {
        self.update_read_deadlines(|hooks| hooks.once = None).await;
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T, AppError> + Send + 'static,
    ) -> Result<T, AppError> {
        let connection = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = connection.lock().map_err(|_| AppError::Worker)?;
            operation(&mut guard)
        })
        .await
        .map_err(|_| AppError::Worker)?
    }

    /// [`Self::run`], then `after` on the operation's success inside the same blocking task
    /// once the database mutex is released: it runs whether or not the caller is still
    /// waiting (a cancelled request still committed), and never under the mutex.
    pub(crate) async fn run_after<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T, AppError> + Send + 'static,
        after: impl FnOnce(&T) + Send + 'static,
    ) -> Result<T, AppError> {
        let permit = AUTH_WORKERS
            .clone()
            .try_acquire_owned()
            .map_err(|_| AppError::AuthStorageBusy)?;
        let connection = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let result = {
                let mut guard = connection.lock().map_err(|_| AppError::Worker)?;
                operation(&mut guard)
            };
            if let Ok(value) = &result {
                after(value);
            }
            result
        })
        .await
        .map_err(|_| AppError::Worker)?
    }

    /// [`Self::run_campaign`] for a write that owns its transaction and returns, with its result,
    /// the hints of what it committed: they are published after the commit, outside the database
    /// mutex, by the committing task itself (so also when the caller is cancelled), and never
    /// when the operation fails.
    pub(crate) async fn run_publishing<T: Send + 'static>(
        &self,
        auth: crate::auth::RequestAuth,
        operation: impl FnOnce(&mut Connection) -> Result<(T, Vec<crate::hub::Hint>), AppError>
        + Send
        + 'static,
    ) -> Result<T, AppError> {
        let hub = self.4.clone();
        self.run_after(
            move |db| crate::auth::with_domain_request(auth, || operation(db)),
            move |(_, hints)| hub.publish(hints.iter().copied()),
        )
        .await
        .map(|(value, _)| value)
    }

    pub(crate) async fn run_bounded_auth<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T, AppError> + Send + 'static,
    ) -> Result<T, AppError> {
        let permit = AUTH_WORKERS
            .clone()
            .try_acquire_owned()
            .map_err(|_| AppError::AuthStorageBusy)?;
        self.run(move |db| {
            let _permit = permit;
            operation(db)
        })
        .await
    }

    pub(crate) async fn run_campaign<T: Send + 'static>(
        &self,
        auth: crate::auth::RequestAuth,
        operation: impl FnOnce(&mut Connection) -> Result<T, AppError> + Send + 'static,
    ) -> Result<T, AppError> {
        self.run_bounded_auth(move |db| crate::auth::with_domain_request(auth, || operation(db)))
            .await
    }

    /// List character records, newest first.
    ///
    /// # Errors
    /// Returns storage/worker failures.
    pub async fn list(&self) -> Result<Vec<Character>, AppError> {
        self.run(|db| {
            let mut query = db.prepare("SELECT c.id,c.name,c.system_id,c.edition,c.notes,c.revision,r.game_id,r.edition_id FROM characters c LEFT JOIN character_rulesets r ON r.character_id=c.id ORDER BY c.id DESC")?;
            let rows = query.query_map([], read_character)?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        }).await
    }

    /// Load a character by its local database identifier.
    ///
    /// # Errors
    /// Fails if the character does not exist or storage is unavailable.
    pub async fn get(&self, id: i64) -> Result<Character, AppError> {
        self.run(move |db| load(db, id)).await
    }

    /// Create a validated character identity record.
    ///
    /// # Errors
    /// Fails on invalid input or storage/worker failures.
    pub async fn create(&self, input: CharacterInput) -> Result<Character, AppError> {
        let input = input.normalize();
        input.validate()?;
        self.run(move |db| {
            let tx = db.transaction()?;
            let character = insert_character(&tx, &input)?;
            tx.commit()?;
            Ok(character)
        })
        .await
    }

    /// Update an identity using optimistic revision checks.
    ///
    /// # Errors
    /// Fails on invalid input, an unknown character, stale revision or storage errors.
    pub async fn update(&self, id: i64, input: CharacterInput) -> Result<Character, AppError> {
        let input = input.normalize();
        input.validate()?;
        self.run(move |db| {
            let tx = db.transaction()?;
            let current = load(&tx, id)?;
            if current.input.revision != input.revision { return Err(AppError::Conflict); }
            if current.input.system_id != input.system_id || current.input.edition != input.edition {
                return Err(AppError::Invalid("Game and edition cannot be changed on an existing record."));
            }
            let changed = tx.execute("UPDATE characters SET name = ?1, notes = ?2, revision = revision + 1 WHERE id = ?3 AND revision = ?4",
                params![input.name, input.notes, id, input.revision])?;
            if changed != 1 { return Err(AppError::Conflict); }
            let result = load(&tx, id)?;
            tx.commit()?;
            Ok(result)
        }).await
    }
}

pub(crate) fn insert_character(
    db: &Connection,
    input: &CharacterInput,
) -> Result<Character, AppError> {
    db.execute(
        "INSERT INTO characters (name,system_id,edition,notes) VALUES (?1,?2,?3,?4)",
        params![input.name, input.system_id, input.edition, input.notes],
    )?;
    let id = db.last_insert_rowid();
    db.execute("INSERT INTO character_rulesets SELECT ?1,game_id,edition_id FROM legacy_ruleset_aliases WHERE system_id=?2 AND edition=?3", params![id,input.system_id,input.edition])?;
    load(db, id)
}

fn read_character(row: &rusqlite::Row<'_>) -> rusqlite::Result<Character> {
    Ok(Character {
        id: row.get(0)?,
        input: CharacterInput {
            name: row.get(1)?,
            system_id: row.get(2)?,
            edition: row.get(3)?,
            notes: row.get(4)?,
            revision: row.get(5)?,
        },
        ruleset: row
            .get::<_, Option<String>>(6)?
            .map(|game_id| {
                row.get(7).map(|edition_id| crate::registry::RulesetKey {
                    game_id,
                    edition_id,
                })
            })
            .transpose()?,
    })
}

pub(crate) fn load(db: &Connection, id: i64) -> Result<Character, AppError> {
    db.query_row(
        "SELECT c.id,c.name,c.system_id,c.edition,c.notes,c.revision,r.game_id,r.edition_id FROM characters c LEFT JOIN character_rulesets r ON r.character_id=c.id WHERE c.id=?1",
        [id],
        read_character,
    )
    .optional()?
    .ok_or(AppError::NotFound)
}

/// Migration 038 drops the native MÖRK BORG sheet. Pre-release data is disposable, so it is
/// never converted: a database holding native sheet data is refused with an operator
/// message. (`RAISE` only exists inside triggers, so plain SQL could not say why.)
fn refuse_native_data(tx: &Connection) -> Result<(), AppError> {
    let native: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM mork_borg_sheets) OR EXISTS(SELECT 1 FROM private_sheets WHERE kind='native')",
        [],
        |r| r.get(0),
    )?;
    if native {
        return Err(AppError::Invalid(
            "This database holds native MÖRK BORG sheet data, which this version no longer supports. Pre-release data is not converted: move the database file and its `sources/` folder (or the whole data folder) aside and start a new one.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod migration_tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver, Sender};

    struct BusySync {
        blocked: Sender<()>,
        resume: Receiver<()>,
    }

    static BUSY_SYNC: Mutex<Option<BusySync>> = Mutex::new(None);

    fn wait_for_migration_commit(attempt: i32) -> bool {
        assert_eq!(
            attempt, 0,
            "migration should only wait for the held writer once"
        );
        let guard = BUSY_SYNC.lock().unwrap();
        let sync = guard.as_ref().unwrap();
        sync.blocked.send(()).unwrap();
        sync.resume.recv_timeout(Duration::from_secs(10)).unwrap();
        true
    }

    #[test]
    fn concurrent_migration_reads_version_after_writer_commits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.sqlite3");
        let mut writer = Connection::open(&path).unwrap();
        let tx = writer
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let (blocked_tx, blocked_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        *BUSY_SYNC.lock().unwrap() = Some(BusySync {
            blocked: blocked_tx,
            resume: resume_rx,
        });
        let worker = std::thread::spawn(move || {
            let mut connection = Connection::open(path).unwrap();
            connection.execute_batch("PRAGMA foreign_keys=ON").unwrap();
            connection
                .busy_handler(Some(wait_for_migration_commit))
                .unwrap();
            Store::migrate(connection)
        });
        // SQLite itself signals lock contention; no scheduler timing or sleeps.
        blocked_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        for migration in &MIGRATIONS[..10] {
            tx.execute_batch(migration).unwrap();
        }
        tx.commit().unwrap();
        resume_tx.send(()).unwrap();
        let result = worker.join().unwrap();
        *BUSY_SYNC.lock().unwrap() = None;
        assert!(
            result.is_ok(),
            "concurrent opener reused a stale schema version: {:?}",
            result.err()
        );
        assert_eq!(
            writer
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
    }

    #[test]
    fn migration_files_are_contiguous_and_match_the_applied_chain() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        let mut files = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        files.sort();
        assert_eq!(i64::try_from(MIGRATIONS.len()).unwrap(), SCHEMA_VERSION);
        assert_eq!(files.len(), MIGRATIONS.len(), "{files:?}");
        for ((number, file), applied) in (1_i64..).zip(&files).zip(MIGRATIONS) {
            let (prefix, rest) = file.split_once('_').unwrap();
            assert_eq!(
                prefix,
                format!("{number:03}"),
                "migration numbers must be contiguous: {files:?}"
            );
            let name = Path::new(rest);
            assert!(
                name.extension().is_some_and(|extension| extension == "sql")
                    && name.file_stem().is_some_and(|stem| !stem.is_empty()),
                "{file}"
            );
            let contents = std::fs::read_to_string(directory.join(file)).unwrap();
            assert_eq!(contents, applied, "{file} is out of chain order");
            // `--` comment lines are not statements; a version-only migration may start with one.
            let statements: String = contents
                .lines()
                .filter(|line| !line.trim_start().starts_with("--"))
                .collect::<Vec<_>>()
                .join("\n");
            let last = statements.trim_end().rsplit(';').nth(1).unwrap().trim();
            assert_eq!(
                last.replace(' ', ""),
                format!("PRAGMAuser_version={number}"),
                "{file} must end by setting its own schema version"
            );
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "store_native_tests.rs"]
mod native_removal_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "store_upload_tests.rs"]
mod upload_limits_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "store_pdf_tests.rs"]
mod pdf_store_migration_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "store_master_tests.rs"]
mod master_view_migration_tests;
