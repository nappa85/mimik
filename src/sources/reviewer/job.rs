//! The reviewer's send job (docs/sources-and-retrieval.md, API reviewer — the send path,
//! job): one job at a time for the
//! install, one row per selected page in `source_review_jobs` (migration 042), pages run in
//! page order as an async task on the application's runtime. `start` refuses while any job's
//! rows still exist ("save or discard the previous review first"), not only while a task runs.
//! The row insert onward runs inside the spawned task (the id comes back through a oneshot), so
//! a dropped `start` future cannot leave `running` rows with no task behind them; `discard`
//! settles and deletes such an orphaned row. The task holds the control slot's lock from before
//! the row insert until the slot is filled, and `discard` reads the slot under that same lock
//! across its delete, so a `discard` cannot land between the insert and the fill and delete a
//! job whose task then runs. Just before each send the page is rebuilt and its
//! payload hash compared (a mismatch fails that page only) and the settings, key identity and
//! bundle hash are rechecked through the binding hash (a mismatch stops the job). One retry on
//! 429/503 within the page budget, honouring `Retry-After`. Cancel works between pages and
//! during one. A job whose page work panics is settled failed with a fixed reason and releases
//! the slot (the task's `JoinError` is awaited). On startup a running job is marked interrupted
//! and its `pending`/`running` pages cancelled in the same transaction. Provider error bodies
//! are never shown or stored: status codes map to fixed messages. Rows are deleted when the
//! report is saved (in the same transaction as the report's insert, so saving is atomic) or the
//! job is discarded; saving builds one v2 report of the succeeded pages from the endpoint,
//! requested model and the source's bundle and PDF hashes stored on the rows at start (the
//! report's `created_at` comes from the rows' stored `created_at`, so the digest is
//! deterministic) and feeds it through `sources::reports::import_with` (the send path's
//! validation and report), which rechecks
//! the bundle binding against the source's current bundle (the only recheck at save time). A
//! job with no succeeded page stores no report. The routes pass a session recheck
//! ([`WriteRecheck`]) into `start`, `save` and `discard`; it runs inside their write
//! transactions, so a session revoked, logged out or disabled after the request's own checks
//! still refuses the write with nothing written. The page payloads are prepared off the store
//! lock (`payload::off_lock`, under the reviewer's own per-page preparation permit — never the
//! region job slot — with `raw_json` parsed once per preview, confirm or job), so image and
//! JSON work never holds the database mutex.
use super::{Provider, ReviewError, Reviewer, binding, key, payload, settings::Settings};
use crate::{AppError, Store, assistant::download::https, sources::reports};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::Digest;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{Mutex, MutexGuard, watch};

/// The write recheck a route passes into the manager's writes (`start`, `save`, `discard`): it
/// runs inside the write transaction, so a session revoked, logged out or disabled after the
/// request's own checks still refuses the write with nothing written. The routes pass
/// `move |db| admission.recheck_owner_write(db, &auth).map(|_| ())`; the backend's own tests
/// pass a no-op.
pub(crate) type WriteRecheck = Arc<dyn Fn(&Connection) -> Result<(), AppError> + Send + Sync>;

/// The per-page failure reason when the cumulative 5,000-issue cap is reached.
pub(crate) const REPORT_FULL: &str = "report full";
/// The per-page failure reason when the re-serialized findings exceed the 4 MiB column bound.
pub(crate) const REPLY_TOO_LARGE: &str = "the reply is too large";
/// The per-page failure reason when the rebuilt payload no longer matches the confirmed one.
pub(crate) const PAGE_CHANGED: &str = "the page changed since the preview";
/// The per-page failure reason when the page could not be rebuilt at all.
pub(crate) const PAGE_UNREADABLE: &str = "the page could not be rebuilt";
/// The job-level stop reason when the source's raw extraction cannot be read or parsed.
pub(crate) const SOURCE_UNREADABLE: &str = "the source's extraction could not be read";
/// The job-level stop reason when the settings, key or bundle changed mid-job.
pub(crate) const BINDING_CHANGED: &str = "the reviewer settings or the source changed";
/// The job-level stop reason set at startup on a job that was running.
pub(crate) const INTERRUPTED: &str = "interrupted";
/// The job-level stop reason when the job's page work panicked (the task's `JoinError` is
/// settled, so a panic cannot leak the manager's slot).
pub(crate) const PANICKED: &str = "the job's page work panicked";
/// The reason an orphaned `running` row is settled with when it is discarded (no task is behind
/// it: the caller that started it was dropped before the task ran).
pub(crate) const ORPHANED: &str = "orphaned: no job task is behind it";

/// The most bytes of re-serialized findings the `findings` column holds (the 4 MiB bound).
const FINDINGS_LIMIT: usize = 4 * 1024 * 1024;

static MANAGER_OPEN: AtomicBool = AtomicBool::new(false);

/// One page of a running job, as the task sees it.
#[derive(Clone, Debug)]
struct JobPage {
    page_id: i64,
    pdf_page: i64,
    payload_hash: String,
}

/// What a progress poll shows of one page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageProgress {
    pub page_id: i64,
    pub pdf_page: i64,
    pub page_state: String,
    pub failure: Option<String>,
}

/// What a progress poll shows of the job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct JobProgress {
    pub id: i64,
    pub source: i64,
    pub state: String,
    pub reason: Option<String>,
    pub done: usize,
    pub total: usize,
    pub pages: Vec<PageProgress>,
}

struct Running {
    id: i64,
    cancel: watch::Sender<bool>,
}

struct Inner {
    store: Store,
    exclusions: Arc<dyn binding::SourceExclusions>,
    gate: Mutex<()>,
    control: Mutex<Option<Running>>,
    singleton: bool,
    /// The transport the manager's `build` uses in `start`, when the manager was opened with
    /// one: a test build's route-test fake provider, or a `dev-endpoint` build's
    /// `--reviewer-dev-*` flags. `None` means the shipped transport. The field does not exist
    /// in a release build, which always builds the shipped transport.
    #[cfg(any(test, feature = "dev-endpoint"))]
    transport: Option<https::Transport>,
    /// Test hook, per manager (so parallel job tests cannot consume each other's flag): when
    /// set, the next page's work panics once, to prove a panicking job still settles and
    /// releases this manager's slot.
    #[cfg(test)]
    panic_pages: AtomicBool,
    /// Test hook, per manager: when set, the next `settle_job`'s first settle fails once, to
    /// prove the retry still settles the job and releases the slot.
    #[cfg(test)]
    fail_first_settle: AtomicBool,
    /// Test hook, per manager: the next started job's task holds between its row insert and its
    /// control-slot fill, so a `discard` in that window can be tested. Armed through
    /// [`Manager::arm_insert_fill_hold`].
    #[cfg(test)]
    insert_fill_hold: std::sync::Mutex<Option<Hold>>,
    /// Test hook, per manager: the next started job's task holds between the confirmation and
    /// its row insert (before any page is sent), so a session revoked in that window can be
    /// tested against the insert transaction's recheck. Armed through
    /// [`Manager::arm_pre_insert_hold`].
    #[cfg(test)]
    pre_insert_hold: std::sync::Mutex<Option<Hold>>,
    /// Test hook, per manager: the next `save` or `discard` holds before its write transaction,
    /// so a session revoked in that window can be tested against the recheck. Armed through
    /// [`Manager::arm_write_hold`].
    #[cfg(test)]
    write_hold: std::sync::Mutex<Option<Hold>>,
    /// Test hook, per manager: the next `settle_job` holds between its row update and its
    /// control-slot clear, so a job page read in that window can be tested. Armed through
    /// [`Manager::arm_settle_hold`].
    #[cfg(test)]
    settle_hold: std::sync::Mutex<Option<Hold>>,
}

/// A test hold: `entered` is signalled once the holder reaches the hold point, then it waits
/// for `release`.
#[cfg(test)]
pub(crate) struct Hold {
    pub(crate) entered: tokio::sync::oneshot::Sender<()>,
    pub(crate) release: tokio::sync::oneshot::Receiver<()>,
}

/// The insert/fill hold of the job task, as [`Hold`].
#[cfg(test)]
pub(crate) type InsertFillHold = Hold;

#[cfg(test)]
impl Inner {
    fn take_insert_fill_hold(&self) -> Option<Hold> {
        self.insert_fill_hold.lock().ok()?.take()
    }

    fn take_pre_insert_hold(&self) -> Option<Hold> {
        self.pre_insert_hold.lock().ok()?.take()
    }

    fn take_write_hold(&self) -> Option<Hold> {
        self.write_hold.lock().ok()?.take()
    }

    fn take_settle_hold(&self) -> Option<Hold> {
        self.settle_hold.lock().ok()?.take()
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if self.singleton {
            MANAGER_OPEN.store(false, Ordering::Release);
        }
    }
}

/// The process-wide reviewer job manager: one job at a time, opened once at startup.
#[derive(Clone)]
pub struct Manager {
    inner: Arc<Inner>,
}

async fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().await
}

fn now(db: &Connection) -> Result<i64, AppError> {
    Ok(db.query_row("SELECT mimik_auth_now()", [], |row| row.get(0))?)
}

impl Manager {
    /// Opens the manager once at startup and marks a job that was running as interrupted, its
    /// pages that never finished as cancelled (in the same transaction); its succeeded pages
    /// stay and can still be saved as a report.
    ///
    /// # Errors
    /// A second manager, or a database failure.
    pub async fn open(store: Store) -> Result<Self, AppError> {
        if MANAGER_OPEN.swap(true, Ordering::AcqRel) {
            return Err(AppError::Conflict);
        }
        let result = Self::open_singleton(store).await;
        match result {
            Ok(manager) => Ok(manager),
            Err(error) => {
                MANAGER_OPEN.store(false, Ordering::Release);
                Err(error)
            }
        }
    }

    /// The singleton open's `initialize` call: without a transport in a release build, with an
    /// optional one in test and `dev-endpoint` builds.
    #[cfg(not(any(test, feature = "dev-endpoint")))]
    async fn open_singleton(store: Store) -> Result<Self, AppError> {
        Self::initialize(store, Arc::new(binding::NoSourceExclusions), true).await
    }

    /// The singleton open's `initialize` call, in a build that carries a transport seam.
    #[cfg(any(test, feature = "dev-endpoint"))]
    async fn open_singleton(store: Store) -> Result<Self, AppError> {
        Self::initialize(store, Arc::new(binding::NoSourceExclusions), true, None).await
    }

    /// [`Self::open`] over an explicit transport, which the manager keeps and uses for the
    /// `build` its `start` runs — a route test's send reaches its fake provider through the
    /// manager, with no process-wide static a concurrent test could arm or disarm, and a
    /// `dev-endpoint` build's `main` opens its one manager over the `--reviewer-dev-*`
    /// transport the same way (`development::open_manager`, once at startup). Like
    /// [`Self::with_exclusions`] this is a non-singleton manager: it never touches the
    /// process-wide `MANAGER_OPEN` guard (only production's [`Self::open`] does), so the dev
    /// manager skips the singleton guard and `main` opens it once, and a test whose stalled
    /// job keeps its manager alive until its runtime is dropped cannot make another test's
    /// `open_with_transport` fail with `Conflict`. Available in test builds and in
    /// `dev-endpoint` builds; the field and this constructor do not exist in a release build.
    ///
    /// # Errors
    /// A database failure.
    #[cfg(any(test, feature = "dev-endpoint"))]
    pub(crate) async fn open_with_transport(
        store: Store,
        transport: https::Transport,
    ) -> Result<Self, AppError> {
        Self::initialize(
            store,
            Arc::new(binding::NoSourceExclusions),
            false,
            Some(transport),
        )
        .await
    }

    /// Test seam: a manager with a different source-exclusion lookup (a synthetic source with
    /// exclusions), not the process singleton.
    #[cfg(test)]
    pub(crate) async fn with_exclusions(
        store: Store,
        exclusions: Arc<dyn binding::SourceExclusions>,
    ) -> Result<Self, AppError> {
        Self::initialize(store, exclusions, false, None).await
    }

    /// Test seam: [`Self::with_exclusions`] whose next page's work panics once — the flag is
    /// this manager's own, so a parallel job test cannot consume it.
    #[cfg(test)]
    pub(crate) async fn panicking(
        store: Store,
        exclusions: Arc<dyn binding::SourceExclusions>,
    ) -> Result<Self, AppError> {
        let manager = Self::with_exclusions(store, exclusions).await?;
        manager.inner.panic_pages.store(true, Ordering::Release);
        Ok(manager)
    }

    /// Test seam: [`Self::with_exclusions`] whose next `settle_job` fails its first settle once
    /// (the retry must still settle the job and release the slot) — the flag is this manager's
    /// own, so a parallel job test cannot consume it.
    #[cfg(test)]
    pub(crate) async fn failing_settle(
        store: Store,
        exclusions: Arc<dyn binding::SourceExclusions>,
    ) -> Result<Self, AppError> {
        let manager = Self::with_exclusions(store, exclusions).await?;
        manager
            .inner
            .fail_first_settle
            .store(true, Ordering::Release);
        Ok(manager)
    }

    /// Test seam: arms the insert/fill hold on this manager — the next started job's task
    /// signals `hold.entered` once its rows are inserted and then waits for `hold.release`
    /// before it fills the control slot.
    #[cfg(test)]
    pub(crate) fn arm_insert_fill_hold(&self, hold: InsertFillHold) {
        if let Ok(mut guard) = self.inner.insert_fill_hold.lock() {
            *guard = Some(hold);
        }
    }

    /// Test seam: arms the pre-insert hold on this manager — the next started job's task
    /// signals `hold.entered` once the confirmation is done and then waits for `hold.release`
    /// before it inserts its rows (before any page is sent).
    #[cfg(test)]
    pub(crate) fn arm_pre_insert_hold(&self, hold: Hold) {
        if let Ok(mut guard) = self.inner.pre_insert_hold.lock() {
            *guard = Some(hold);
        }
    }

    /// Test seam: arms the write hold on this manager — the next `save` or `discard` signals
    /// `hold.entered` once it begins and then waits for `hold.release` before its write
    /// transaction.
    #[cfg(test)]
    pub(crate) fn arm_write_hold(&self, hold: Hold) {
        if let Ok(mut guard) = self.inner.write_hold.lock() {
            *guard = Some(hold);
        }
    }

    /// Test seam: arms the settle hold on this manager — the next `settle_job` signals
    /// `hold.entered` once its row update has committed and then waits for `hold.release` before
    /// it clears the control slot.
    #[cfg(test)]
    pub(crate) fn arm_settle_hold(&self, hold: Hold) {
        if let Ok(mut guard) = self.inner.settle_hold.lock() {
            *guard = Some(hold);
        }
    }

    async fn initialize(
        store: Store,
        exclusions: Arc<dyn binding::SourceExclusions>,
        singleton: bool,
        #[cfg(any(test, feature = "dev-endpoint"))] transport: Option<https::Transport>,
    ) -> Result<Self, AppError> {
        store
            .run(|db| {
                let now = now(db)?;
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                // The interrupted job's pages that never finished are cancelled in the same
                // transaction, so they do not look pending or running any more.
                tx.execute(
                    "UPDATE source_review_jobs SET page_state='cancelled'
                     WHERE state='running' AND page_state IN ('pending','running')",
                    [],
                )?;
                tx.execute(
                    "UPDATE source_review_jobs SET state='interrupted', reason=?1, finished_at=?2
                     WHERE state='running'",
                    params![INTERRUPTED, now],
                )?;
                tx.commit()?;
                Ok(())
            })
            .await?;
        Ok(Self {
            inner: Arc::new(Inner {
                store,
                exclusions,
                gate: Mutex::new(()),
                control: Mutex::new(None),
                singleton,
                #[cfg(any(test, feature = "dev-endpoint"))]
                transport,
                #[cfg(test)]
                panic_pages: AtomicBool::new(false),
                #[cfg(test)]
                fail_first_settle: AtomicBool::new(false),
                #[cfg(test)]
                insert_fill_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                pre_insert_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                write_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                settle_hold: std::sync::Mutex::new(None),
            }),
        })
    }

    fn store(&self) -> &Store {
        &self.inner.store
    }

    /// The manager's source-exclusion lookup, for the routes that rebuild one page's payload
    /// (the preview page's image and unit JSON links).
    pub(crate) fn exclusions(&self) -> &Arc<dyn binding::SourceExclusions> {
        &self.inner.exclusions
    }

    /// Starts one job: rebuilds everything through [`binding::confirm`] and refuses a hash
    /// mismatch, stores one row per page with the confirmed payload hash and the endpoint and
    /// model the job starts with, and spawns the job task. One job at a time for the install:
    /// `start` refuses while any job's rows still exist, not only while a task runs. The
    /// `recheck` runs inside the transaction that inserts the job rows (in the job task, before
    /// any page is sent): a session revoked after the request's own checks refuses the start
    /// with nothing written, the job never runs and the control slot stays free.
    ///
    /// # Errors
    /// Another job is running, a previous job's rows still exist (save or discard the previous
    /// review first), no reviewer is configured (no key or no model), the confirmation or the
    /// hash does not hold, the recheck refuses, or a storage failure.
    pub(crate) async fn start(
        &self,
        source: i64,
        pages: &[i64],
        hash: &str,
        no_exclusion_confirmed: bool,
        recheck: WriteRecheck,
    ) -> Result<i64, AppError> {
        let reviewer = self.build_reviewer().await?.ok_or(AppError::Invalid(
            "The reviewer is not configured: set the API key and the model.",
        ))?;
        self.begin(
            reviewer,
            source,
            pages,
            hash,
            no_exclusion_confirmed,
            recheck,
        )
        .await
    }

    /// The reviewer [`Self::start`] builds: over the transport the manager was opened with in a
    /// test or `dev-endpoint` build (a route test's fake provider, or the `--reviewer-dev-*`
    /// loopback fake), over the shipped one otherwise.
    async fn build_reviewer(&self) -> Result<Option<Reviewer>, AppError> {
        #[cfg(any(test, feature = "dev-endpoint"))]
        let built = match self.inner.transport.clone() {
            Some(transport) => super::build_on(self.store(), transport).await,
            None => super::build(self.store()).await,
        };
        #[cfg(not(any(test, feature = "dev-endpoint")))]
        let built = super::build(self.store()).await;
        built
    }

    /// Test seam: [`Self::start`] with an explicit reviewer (the fake provider's transport) and
    /// an explicit write recheck (a no-op in these tests).
    #[cfg(test)]
    pub(crate) async fn start_with_reviewer(
        &self,
        reviewer: Reviewer,
        source: i64,
        pages: &[i64],
        hash: &str,
        no_exclusion_confirmed: bool,
        recheck: WriteRecheck,
    ) -> Result<i64, AppError> {
        self.begin(
            reviewer,
            source,
            pages,
            hash,
            no_exclusion_confirmed,
            recheck,
        )
        .await
    }

    async fn begin(
        &self,
        reviewer: Reviewer,
        source: i64,
        pages: &[i64],
        hash: &str,
        no_exclusion_confirmed: bool,
        recheck: WriteRecheck,
    ) -> Result<i64, AppError> {
        let _gate = lock(&self.inner.gate).await;
        // The control slot is checked and then released before the wait: the job task takes
        // that lock across its row insert and the slot fill, and this future waits holding only
        // the gate (which the task never takes), so it cannot deadlock against the task.
        {
            let control = lock(&self.inner.control).await;
            if control.is_some() {
                return Err(AppError::Invalid("A review job is already running."));
            }
        }
        let store = self.store().clone();
        // The key file is file I/O: read its identity on a blocking thread.
        let key_identity = key::key_identity(&store)
            .await?
            .ok_or(AppError::Invalid("The reviewer key is not set."))?;
        let exclusions = self.inner.exclusions.clone();
        let preview = binding::confirm(
            &store,
            &key_identity,
            source,
            pages,
            hash,
            &exclusions,
            no_exclusion_confirmed,
        )
        .await?;
        // The settings race: the built reviewer must still be the one the preview confirmed —
        // its model and base URL differ from the confirmed ones when the settings changed
        // between the build and the confirmation.
        if reviewer.model() != preview.requested_model
            || reviewer.base_url().as_str() != preview.endpoint
        {
            return Err(AppError::Invalid(
                "The source, the reviewer settings or the selected pages changed since the preview; preview again.",
            ));
        }
        let start = JobStart {
            source,
            binding_hash: preview.hash.clone(),
            bundle_hash: preview.bundle_hash.clone(),
            pdf_hash: preview.pdf_hash.clone(),
            endpoint: preview.endpoint.clone(),
            requested_model: preview.requested_model.clone(),
            provider: preview.provider,
            pages: preview
                .pages
                .iter()
                .map(|page| JobPage {
                    page_id: page.page_id,
                    pdf_page: page.pdf_page,
                    payload_hash: page.hash.clone(),
                })
                .collect(),
            recheck,
        };
        let (id_sender, id_receiver) = tokio::sync::oneshot::channel();
        let (cancel, cancelled) = watch::channel(false);
        self.spawn_job_task(&store, reviewer, start, cancelled, id_sender, cancel);
        // The task fills the control slot before it hands the id back, so once this returns
        // `Ok` the slot is filled.
        match id_receiver.await {
            Ok(Ok(job_id)) => Ok(job_id),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(AppError::Worker),
        }
    }

    /// Spawns the job task. The work from the row insert onward runs inside it, independently
    /// of the `begin` future: if that is dropped while it waits, the rows still commit, the job
    /// still runs and settles, and the slot is released — nothing is left wedged. The task holds
    /// the control lock from before the row insert until the slot is filled and the id is handed
    /// back, so a `discard` (which reads the slot under that same lock) cannot run between the
    /// insert and the fill: it sees either no rows yet or the filled slot, never a `running` row
    /// with an empty slot. The job id (or the insert's error) is handed back through
    /// `id_sender`.
    fn spawn_job_task(
        &self,
        store: &Store,
        reviewer: Reviewer,
        start: JobStart,
        cancelled: watch::Receiver<bool>,
        id_sender: tokio::sync::oneshot::Sender<Result<i64, AppError>>,
        cancel: watch::Sender<bool>,
    ) {
        let inner = self.inner.clone();
        let supervisor_store = store.clone();
        tokio::spawn(async move {
            #[cfg(test)]
            let pre_insert_hold = inner.take_pre_insert_hold();
            #[cfg(test)]
            let hold = inner.take_insert_fill_hold();
            // Test hold between the confirmation and the row insert, before any page is sent:
            // the store lock is free here, so a test can revoke the session in this window.
            #[cfg(test)]
            if let Some(hold) = pre_insert_hold {
                let _ = hold.entered.send(());
                let _ = hold.release.await;
            }
            let mut control = inner.control.lock().await;
            let pages = start.pages.clone();
            let inserted = insert_job_rows(&supervisor_store, &start, pages).await;
            let job_id = match inserted {
                Ok(job_id) => job_id,
                Err(error) => {
                    let _ = id_sender.send(Err(error));
                    return;
                }
            };
            // Test hold between the row insert and the slot fill.
            #[cfg(test)]
            if let Some(hold) = hold {
                let _ = hold.entered.send(());
                let _ = hold.release.await;
            }
            // Fill the control slot in the same critical section as the insert.
            *control = Some(Running {
                id: job_id,
                cancel: cancel.clone(),
            });
            let _ = id_sender.send(Ok(job_id));
            drop(control);
            let job = tokio::spawn(run_job(
                inner.clone(),
                job_id,
                start.source,
                start.pages,
                reviewer,
                start.provider,
                cancelled,
            ));
            // Await the job task's handle: a panic (or abort) in the page work settles the job
            // failed with a fixed reason and releases the manager's slot instead of leaking it.
            if job.await.is_err() {
                settle_job(&inner, &supervisor_store, job_id, Some(PANICKED)).await;
            }
        });
    }

    /// Cancels the job with id `id`, between pages or during one; `false` when nothing runs or
    /// the running job is not `id` (a job that ended and a new one that started between the
    /// check and the cancel must not be cancelled by the old id). The id is compared with the
    /// running slot under the control lock.
    pub(crate) async fn cancel(&self, id: i64) -> bool {
        let control = lock(&self.inner.control).await;
        match control.as_ref() {
            Some(running) if running.id == id => running.cancel.send(true).is_ok(),
            _ => false,
        }
    }

    /// Whether a live job task is behind the control slot for `id`. Test-only single read: the
    /// job page reads the progress and the liveness together through
    /// [`Self::progress_with_liveness`] instead, so both come from the same moment.
    #[cfg(test)]
    pub(crate) async fn is_live(&self, id: i64) -> bool {
        let control = lock(&self.inner.control).await;
        control.as_ref().is_some_and(|running| running.id == id)
    }

    /// The current job's progress, or `None` when there is none. Reads the rows, never the
    /// findings.
    ///
    /// # Errors
    /// A database failure.
    pub(crate) async fn progress(&self) -> Result<Option<JobProgress>, AppError> {
        self.store().run(read_progress).await
    }

    /// The job page's read: the current job's progress and whether a live job task is behind it,
    /// read together under the control lock — lock order control, then store, as the job task
    /// holds them across its row insert and slot fill, and `settle_job` never holds both, so
    /// this cannot deadlock against either. Reading both in one critical section means a
    /// `settle_job` landing between two separate reads can no longer show a finishing job as
    /// stuck: the page treats the job as stuck only when both readings come from the same moment.
    ///
    /// # Errors
    /// A database failure.
    pub(crate) async fn progress_with_liveness(
        &self,
    ) -> Result<Option<(JobProgress, bool)>, AppError> {
        let control = lock(&self.inner.control).await;
        let slot_id = control.as_ref().map(|running| running.id);
        let progress = self.store().run(read_progress).await?;
        let live = progress
            .as_ref()
            .is_some_and(|progress| Some(progress.id) == slot_id);
        Ok(progress.map(|progress| (progress, live)))
    }

    /// Saves the job's report: one v2 report of the succeeded pages, fed through
    /// `sources::reports::import_with` (which rechecks the bundle binding against the source's
    /// current bundle — the only recheck at save time) and deletes the job's rows in the same
    /// transaction as the report's insert, so saving is atomic. `Ok(None)` when no page
    /// succeeded: no report is stored, the rows still go. The report is built from the endpoint,
    /// requested model and the source's bundle and PDF hashes stored on the job's rows at start,
    /// and its `created_at` from the rows' stored `created_at`, so a key rotation, a settings
    /// change or a repeated save after the job does not lose or duplicate its succeeded pages.
    /// The `recheck` runs inside the `import_with` transaction (and inside the delete
    /// transaction when no report is stored): a session revoked after the request's own checks
    /// refuses the save with nothing written.
    ///
    /// # Errors
    /// The job is still running, the report is refused, the recheck refuses, or a storage failure.
    pub(crate) async fn save(
        &self,
        id: i64,
        recheck: WriteRecheck,
    ) -> Result<Option<crate::sources::SuggestionReportSummary>, AppError> {
        let _gate = lock(&self.inner.gate).await;
        // Test hold before the write transactions: the store lock is free here, so a test can
        // revoke the session in this window.
        #[cfg(test)]
        let hold = self.inner.take_write_hold();
        #[cfg(test)]
        if let Some(hold) = hold {
            let _ = hold.entered.send(());
            let _ = hold.release.await;
        }
        let store = self.store().clone();
        let prepared = store.run(move |db| prepare_report(db, id)).await?;
        let Some((source, report, digest)) = prepared else {
            // No succeeded page: no report, and the rows go.
            delete_rows(&store, id, recheck).await?;
            return Ok(None);
        };
        // `import_with` owns its transaction, rechecks the bundle binding and the passed
        // recheck, and deletes the job's rows in the same transaction as the insert.
        let summary = store
            .run(move |db| {
                reports::import_with(
                    db,
                    source,
                    &report,
                    &digest,
                    Some(id),
                    Some(recheck.as_ref()),
                )
            })
            .await?;
        Ok(Some(summary))
    }

    /// Discards the job: its rows go, no report is stored. A `running` row whose id is not the
    /// one in the control slot is orphaned (no task is behind it: the task that inserted it died
    /// before filling the slot): it is settled, then deleted, in the same transaction. The
    /// control slot is held across the delete — the job task holds that lock from before its
    /// row insert until its slot is filled — so a live job's `running` row always reads with its
    /// slot filled here and is refused, never deleted. The `recheck` runs inside the delete
    /// transaction: a session revoked after the request's own checks refuses the discard with
    /// nothing written.
    ///
    /// # Errors
    /// The job is still running with a task behind it, the recheck refuses, or a storage failure.
    pub(crate) async fn discard(&self, id: i64, recheck: WriteRecheck) -> Result<(), AppError> {
        let _gate = lock(&self.inner.gate).await;
        // Test hold before the write transaction: the store lock is free here, so a test can
        // revoke the session in this window.
        #[cfg(test)]
        let hold = self.inner.take_write_hold();
        #[cfg(test)]
        if let Some(hold) = hold {
            let _ = hold.entered.send(());
            let _ = hold.release.await;
        }
        let control = lock(&self.inner.control).await;
        let control_id = control.as_ref().map(|running| running.id);
        self.store()
            .run(move |db| {
                let now = now(db)?;
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                recheck(&tx)?;
                let state: Option<String> = tx
                    .query_row(
                        "SELECT state FROM source_review_jobs WHERE id=?1 LIMIT 1",
                        [id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(state) = state else {
                    return Err(AppError::SourceNotFound);
                };
                if state == "running" {
                    if control_id == Some(id) {
                        return Err(AppError::Invalid("The review job is still running."));
                    }
                    // Orphaned: settle the row, then delete it.
                    tx.execute(
                        "UPDATE source_review_jobs SET page_state='cancelled'
                         WHERE id=?1 AND page_state IN ('pending','running')",
                        [id],
                    )?;
                    tx.execute(
                        "UPDATE source_review_jobs SET state='failed', reason=?2, finished_at=?3 WHERE id=?1",
                        params![id, ORPHANED, now],
                    )?;
                }
                tx.execute("DELETE FROM source_review_jobs WHERE id=?1", [id])?;
                recheck(&tx)?;
                tx.commit()?;
                Ok(())
            })
            .await
    }
}

/// What a job starts with, as the preview confirmed it: stored on every row of the job, plus
/// the write recheck the route passed in (run inside the row-insert transaction).
struct JobStart {
    source: i64,
    binding_hash: String,
    bundle_hash: String,
    pdf_hash: String,
    endpoint: String,
    requested_model: String,
    provider: Provider,
    pages: Vec<JobPage>,
    recheck: WriteRecheck,
}

/// Allocates a job id from the monotonic counter table (migration 042): an id is never reused
/// after its rows are deleted, unlike `max(id)+1`.
///
/// # Errors
/// The id space is exhausted, or a storage failure.
pub(super) fn next_job_id(db: &Connection) -> Result<i64, AppError> {
    db.execute(
        "INSERT INTO source_review_job_ids(singleton,last_id) VALUES(1,0) ON CONFLICT(singleton) DO NOTHING",
        [],
    )?;
    db.query_row(
        "UPDATE source_review_job_ids SET last_id=last_id+1
         WHERE singleton=1 AND last_id<?1 RETURNING last_id",
        [i64::MAX],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(AppError::Invalid("The review job id space is exhausted."))
}

/// Stores the job's rows (one per page) in one transaction and returns the job id. Refuses
/// while any job's rows still exist: one unsaved job at a time, so a finished but unsaved job
/// is not orphaned behind a new one ("save or discard the previous review first"). The
/// source's bundle and PDF hashes as confirmed by the preview are stored on every row, so the
/// saved report's binding is checked against the source's current bundle, not a copy. The
/// `recheck` runs inside the transaction, before any row is written and again before the
/// commit: a failed recheck refuses the start with nothing written.
async fn insert_job_rows(
    store: &Store,
    start: &JobStart,
    job_pages: Vec<JobPage>,
) -> Result<i64, AppError> {
    let recheck = start.recheck.clone();
    let start = JobStart {
        source: start.source,
        binding_hash: start.binding_hash.clone(),
        bundle_hash: start.bundle_hash.clone(),
        pdf_hash: start.pdf_hash.clone(),
        endpoint: start.endpoint.clone(),
        requested_model: start.requested_model.clone(),
        provider: start.provider,
        pages: job_pages,
        recheck: recheck.clone(),
    };
    store
        .run(move |db| {
            let now = now(db)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            recheck(&tx)?;
            let existing: Option<i64> = tx
                .query_row("SELECT 1 FROM source_review_jobs LIMIT 1", [], |row| {
                    row.get(0)
                })
                .optional()?;
            if existing.is_some() {
                return Err(AppError::Invalid(
                    "Save or discard the previous review first.",
                ));
            }
            let id = next_job_id(&tx)?;
            for page in &start.pages {
                tx.execute(
                    "INSERT INTO source_review_jobs
                     (id,source_id,binding_hash,bundle_hash,pdf_hash,endpoint,requested_model,state,created_at,started_at,page_id,pdf_page,payload_hash,page_state)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,'running',?8,?8,?9,?10,?11,'pending')",
                    params![
                        id,
                        start.source,
                        start.binding_hash,
                        start.bundle_hash,
                        start.pdf_hash,
                        start.endpoint,
                        start.requested_model,
                        now,
                        page.page_id,
                        page.pdf_page,
                        page.payload_hash
                    ],
                )?;
            }
            recheck(&tx)?;
            tx.commit()?;
            Ok(id)
        })
        .await
}

/// Reads the job's rows and builds the report to save: `Ok(None)` when no page succeeded.
/// Refuses a running job. The report is built from the endpoint, requested model and the
/// source's bundle and PDF hashes stored on the job's rows at start, not from the current
/// settings or the source's current hashes; the only recheck at save time is the bundle
/// binding, which `import` does against the source's current bundle. The report's
/// `created_at` comes from the rows' stored `created_at`, not the current time, so the digest
/// is deterministic and saving twice cannot store two reports.
pub(super) fn prepare_report(
    db: &Connection,
    id: i64,
) -> Result<Option<(i64, reports::Report, String)>, AppError> {
    let state: Option<String> = db
        .query_row(
            "SELECT state FROM source_review_jobs WHERE id=?1 LIMIT 1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    let state = state.ok_or(AppError::SourceNotFound)?;
    if state == "running" {
        return Err(AppError::Invalid("The review job is still running."));
    }
    let (source, endpoint, requested_model, bundle_hash, pdf_hash, created_at): (
        i64,
        String,
        String,
        String,
        String,
        i64,
    ) = db.query_row(
        "SELECT source_id,endpoint,requested_model,bundle_hash,pdf_hash,created_at
         FROM source_review_jobs WHERE id=?1 LIMIT 1",
        [id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    )?;
    let mut pages = Vec::new();
    let mut query = db.prepare(
        "SELECT pdf_page,payload_hash,findings FROM source_review_jobs
         WHERE id=?1 AND page_state='succeeded' ORDER BY pdf_page",
    )?;
    let rows = query.query_map([id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    for row in rows {
        let (pdf_page, payload_hash, findings) = row?;
        let findings = findings.ok_or(AppError::Invalid(
            "A succeeded page has no stored findings.",
        ))?;
        let findings: reports::Findings = serde_json::from_str(&findings)?;
        pages.push(reports::JobPage {
            pdf_page,
            payload_hash,
            findings,
        });
    }
    if pages.is_empty() {
        return Ok(None);
    }
    let created_at = time::OffsetDateTime::from_unix_timestamp(created_at)
        .map_err(|_| AppError::Worker)?
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|_| AppError::Worker)?;
    let report = reports::job_report(
        &pdf_hash,
        &bundle_hash,
        &endpoint,
        &requested_model,
        &created_at,
        pages,
    )?;
    let bytes = serde_json::to_vec(&report)?;
    let digest = hex::encode(sha2::Sha256::digest(&bytes));
    Ok(Some((source, report, digest)))
}

/// Deletes all of the job's rows in one transaction, after the `recheck` (a failed recheck
/// refuses the delete with nothing written).
async fn delete_rows(store: &Store, id: i64, recheck: WriteRecheck) -> Result<(), AppError> {
    store
        .run(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            recheck(&tx)?;
            tx.execute("DELETE FROM source_review_jobs WHERE id=?1", [id])?;
            recheck(&tx)?;
            tx.commit()?;
            Ok(())
        })
        .await
}

/// Reads the current job's progress (the highest job id's rows), or `None` when there is none.
/// Reads the rows, never the findings.
fn read_progress(db: &mut Connection) -> Result<Option<JobProgress>, AppError> {
    let id: Option<i64> = db.query_row("SELECT max(id) FROM source_review_jobs", [], |row| {
        row.get(0)
    })?;
    let Some(id) = id else {
        return Ok(None);
    };
    Ok(Some(load_progress(db, id)?))
}

fn load_progress(db: &Connection, id: i64) -> Result<JobProgress, AppError> {
    let (source, state, reason): (i64, String, Option<String>) = db.query_row(
        "SELECT source_id,state,reason FROM source_review_jobs WHERE id=?1 LIMIT 1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let mut query = db.prepare(
        "SELECT page_id,pdf_page,page_state,failure FROM source_review_jobs WHERE id=?1 ORDER BY pdf_page",
    )?;
    let rows = query.query_map([id], |row| {
        Ok(PageProgress {
            page_id: row.get(0)?,
            pdf_page: row.get(1)?,
            page_state: row.get(2)?,
            failure: row.get(3)?,
        })
    })?;
    let pages: Vec<PageProgress> = rows.collect::<Result<_, _>>()?;
    let done = pages
        .iter()
        .filter(|page| !matches!(page.page_state.as_str(), "pending" | "running"))
        .count();
    Ok(JobProgress {
        id,
        source,
        state,
        reason,
        done,
        total: pages.len(),
        pages,
    })
}

/// Marks one page failed with a fixed reason.
async fn fail_page(
    store: &Store,
    job_id: i64,
    page_id: i64,
    failure: &str,
) -> Result<(), AppError> {
    let failure = failure.to_owned();
    store
        .run(move |db| {
            db.execute(
                "UPDATE source_review_jobs SET page_state='failed', failure=?3
                 WHERE id=?1 AND page_id=?2 AND page_state IN ('pending','running')",
                params![job_id, page_id, failure],
            )?;
            Ok(())
        })
        .await
}

/// The outcome of one page's send.
enum SendOutcome {
    Reply(super::PageReply),
    Cancelled,
    Failed(String),
}

/// Sends one page: one attempt under the remaining page budget, one retry on 429/503 honouring
/// `Retry-After`, cancellable throughout. The failure text is always a fixed message.
async fn send_page(
    reviewer: &Reviewer,
    page: &payload::PagePayload,
    cancelled: &mut watch::Receiver<bool>,
) -> SendOutcome {
    let deadline = tokio::time::Instant::now() + https::PAGE_BUDGET;
    let mut retried = false;
    loop {
        if *cancelled.borrow() {
            return SendOutcome::Cancelled;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return SendOutcome::Failed(ReviewError::Budget.to_string());
        }
        let attempt = tokio::select! {
            biased;
            _ = cancelled.changed() => return SendOutcome::Cancelled,
            attempt = reviewer.attempt(remaining, &page.image, &page.units_json) => attempt,
        };
        match attempt.reply {
            Ok(reply) => return SendOutcome::Reply(reply),
            Err(error) => {
                let retryable = matches!(error, ReviewError::Status(429 | 503));
                if retryable && !retried {
                    retried = true;
                    // Honour the asked wait, but never past the page budget.
                    if attempt.retry_after.is_some_and(|wait| wait > remaining) {
                        return SendOutcome::Failed(error.to_string());
                    }
                    let wait = attempt
                        .retry_after
                        .unwrap_or(std::time::Duration::ZERO)
                        .min(remaining);
                    tokio::select! {
                        biased;
                        _ = cancelled.changed() => return SendOutcome::Cancelled,
                        () = tokio::time::sleep(wait) => {}
                    }
                    continue;
                }
                return SendOutcome::Failed(error.to_string());
            }
        }
    }
}

/// Rebuilds one page and compares its payload hash with the one the job was started with: a
/// mismatch fails this page only. The page's rows are read under the store lock; the image and
/// unit JSON are rebuilt off it, under the reviewer's per-page preparation permit, from the
/// job's shared parsed raw extraction (`document`, parsed once per job).
async fn rebuild_page(
    store: &Store,
    exclusions: &Arc<dyn binding::SourceExclusions>,
    source: i64,
    provider: Provider,
    page: &JobPage,
    document: &Arc<payload::RawDocument>,
) -> Result<payload::PagePayload, &'static str> {
    let page_id = page.page_id;
    let expected = page.payload_hash.clone();
    let exclusions = exclusions.clone();
    let document = document.clone();
    let read = store
        .run(move |db| {
            let row = payload::page_row(db, source, page_id)?;
            let boxes = exclusions.of(db, source)?;
            let page_boxes = boxes.get(&row.pdf_page).cloned().unwrap_or_default();
            Ok((row, page_boxes))
        })
        .await;
    let Ok((row, page_boxes)) = read else {
        return Err(PAGE_UNREADABLE);
    };
    match payload::build_page_off_lock(store, row, page_boxes, document, provider).await {
        Ok(rebuilt) if rebuilt.hash == expected => Ok(rebuilt),
        Ok(_) => Err(PAGE_CHANGED),
        Err(_) => Err(PAGE_UNREADABLE),
    }
}

/// Rechecks the settings, the key identity and the bundle hash through the binding hash over the
/// stored page hashes: a mismatch stops the job.
async fn binding_still_holds(store: &Store, job_id: i64, source: i64) -> bool {
    // The key identity is read from the file on a blocking thread, outside the database closure.
    let key_identity = key::key_identity(store).await.ok().flatten();
    let recheck = {
        let store = store.clone();
        store
            .run(move |db| {
                let Some(key_identity) = key_identity else {
                    return Ok(false);
                };
                let tx = db.transaction()?;
                let settings = Settings::load(&tx)?;
                let (bundle_hash, _) = payload::source_hashes(&tx, source)?;
                let mut stored = Vec::new();
                {
                    let mut query = tx.prepare(
                        "SELECT payload_hash FROM source_review_jobs WHERE id=?1 ORDER BY pdf_page",
                    )?;
                    let rows = query.query_map([job_id], |row| row.get(0))?;
                    for row in rows {
                        stored.push(row?);
                    }
                }
                let hash = binding::binding_hash(&settings, &key_identity, &bundle_hash, &stored);
                let binding_hash: String = tx.query_row(
                    "SELECT binding_hash FROM source_review_jobs WHERE id=?1 LIMIT 1",
                    [job_id],
                    |row| row.get(0),
                )?;
                tx.commit()?;
                Ok(hash == binding_hash)
            })
            .await
    };
    matches!(recheck, Ok(true))
}

/// The model name a reply named, bounded for the `returned_model` column: NULs dropped and the
/// text truncated to 200 bytes on a char boundary, so a long model name cannot fail the page.
fn bounded_model(model: Option<String>) -> Option<String> {
    model.map(|model| {
        let clean: String = model.chars().filter(|c| *c != '\0').collect();
        if clean.len() <= 200 {
            clean
        } else {
            let mut end = 200;
            while !clean.is_char_boundary(end) {
                end -= 1;
            }
            clean[..end].to_owned()
        }
    })
}

/// Validates one reply as it arrives and stores it on the page row, using the job's shared
/// [`reports::PageContext`] (one parse of the raw extraction for the whole job). Returns the
/// number of issues issued so far, or `None` when the reply was rejected (report full, reply
/// too large or invalid).
async fn handle_reply(
    store: &Store,
    job_id: i64,
    page: &JobPage,
    reply: &super::PageReply,
    issued: usize,
    report_context: Arc<reports::PageContext>,
) -> Option<usize> {
    let pdf_page = page.pdf_page;
    let page_id = page.page_id;
    let reply = reply.clone();
    let handled = store
        .run(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let findings = reports::reviewer_findings(&tx, &report_context, pdf_page, &reply.findings)?;
            if issued.saturating_add(findings.issues.len()) > 5000 {
                tx.execute(
                    "UPDATE source_review_jobs SET page_state='failed', failure=?3
                     WHERE id=?1 AND page_id=?2",
                    params![job_id, page_id, REPORT_FULL],
                )?;
                tx.commit()?;
                return Ok(None);
            }
            reports::validate_page(&tx, &report_context, pdf_page, &findings, issued)?;
            let findings_json = serde_json::to_string(&findings)?;
            if findings_json.len() > FINDINGS_LIMIT {
                // The re-serialized findings exceed the 4 MiB column bound: a fixed "reply too
                // large" reason, not a validation failure.
                tx.execute(
                    "UPDATE source_review_jobs SET page_state='failed', failure=?3
                     WHERE id=?1 AND page_id=?2",
                    params![job_id, page_id, REPLY_TOO_LARGE],
                )?;
                tx.commit()?;
                return Ok(None);
            }
            tx.execute(
                "UPDATE source_review_jobs SET page_state='succeeded', findings=?3, returned_model=?4, usage=?5
                 WHERE id=?1 AND page_id=?2",
                params![
                    job_id,
                    page_id,
                    findings_json,
                    bounded_model(reply.model),
                    reply.usage.to_string()
                ],
            )?;
            tx.commit()?;
            Ok(Some(findings.issues.len()))
        })
        .await;
    match handled {
        Ok(Some(count)) => Some(issued + count),
        Ok(None) => None,
        Err(_) => {
            let _ = fail_page(
                store,
                job_id,
                page_id,
                "the reply's findings do not validate",
            )
            .await;
            None
        }
    }
}

/// Settles the job's rows in one transaction: the pages that never ran are cancelled and the
/// job's own state and reason are set.
fn settle_rows(
    db: &mut Connection,
    job_id: i64,
    final_state: &str,
    reason: Option<&str>,
) -> Result<(), AppError> {
    let now = now(db)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE source_review_jobs SET page_state='cancelled'
         WHERE id=?1 AND page_state IN ('pending','running')",
        [job_id],
    )?;
    tx.execute(
        "UPDATE source_review_jobs SET state=?2, reason=?3, finished_at=?4 WHERE id=?1",
        params![job_id, final_state, reason, now],
    )?;
    tx.commit()?;
    Ok(())
}

/// Marks the job's pages that never ran cancelled, settles the job's own state and releases the
/// manager's slot. A database failure is never dropped silently: it is logged with a fixed
/// message (never the error text) and retried once; if the slot is released with the rows still
/// `running`, `discard`'s orphan rule settles and deletes them.
async fn settle_job(inner: &Arc<Inner>, store: &Store, job_id: i64, stopped: Option<&'static str>) {
    let (final_state, reason) = match stopped {
        Some("cancelled") => ("cancelled", Some("cancelled")),
        Some(reason) => ("failed", Some(reason)),
        None => ("succeeded", None),
    };
    // Test hook: the first settle fails once, without touching the database; the retry below
    // must still settle the job.
    #[cfg(test)]
    let fail_first = inner.fail_first_settle.swap(false, Ordering::AcqRel);
    #[cfg(not(test))]
    let fail_first = false;
    let result = if fail_first {
        Err(AppError::Worker)
    } else {
        store
            .clone()
            .run(move |db| settle_rows(db, job_id, final_state, reason))
            .await
    };
    if result.is_err() {
        eprintln!("Mimik: the reviewer job could not be settled; retrying once");
        let retry = store
            .clone()
            .run(move |db| settle_rows(db, job_id, final_state, reason))
            .await;
        if retry.is_err() {
            eprintln!("Mimik: the reviewer job could not be settled again");
        }
    }
    // Test hook: hold between the row update and the slot clear — the rows are settled, the slot
    // is still filled — so a job page read in this window can be tested.
    #[cfg(test)]
    if let Some(hold) = inner.take_settle_hold() {
        let _ = hold.entered.send(());
        let _ = hold.release.await;
    }
    // Release the manager's slot.
    let mut control = inner.control.lock().await;
    if control.as_ref().is_some_and(|running| running.id == job_id) {
        *control = None;
    }
}

/// Runs the job's pages in order, then settles the job's state and releases the manager's slot.
/// A panic in the page work is settled by the spawned supervisor (the task's `JoinError`), so it
/// cannot leak the slot.
async fn run_job(
    inner: Arc<Inner>,
    job_id: i64,
    source: i64,
    pages: Vec<JobPage>,
    reviewer: Reviewer,
    provider: Provider,
    mut cancelled: watch::Receiver<bool>,
) {
    let store = inner.store.clone();
    let exclusions = inner.exclusions.clone();
    let reviewer_model = reviewer.model().to_owned();
    // The shared report context for every page of the job: one bounded read and one parse of
    // the raw extraction, not one per page — the parse is shared with the payload document the
    // page rebuilds use, and both run off the store lock under the reviewer's preparation
    // permit.
    let origin = format!("reviewer:{reviewer_model}");
    let read = store
        .clone()
        .run(move |db| {
            let bundle_hash: String = db
                .query_row(
                    "SELECT bundle_hash FROM sources WHERE id=?1",
                    [source],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(AppError::SourceNotFound)?;
            let raw = payload::raw_json(db, source)?;
            Ok((bundle_hash, raw))
        })
        .await;
    let built = match read {
        Ok((bundle_hash, raw)) => {
            payload::off_lock(&store, move || {
                let mut document = payload::RawDocument::parse(&raw)?;
                // The node images are never sent; drop them so the job does not hold the
                // embedded base64 for its whole run.
                document.drop_images();
                let context = reports::PageContext::from_document(
                    source,
                    &bundle_hash,
                    document.value(),
                    &origin,
                    2,
                )?;
                Ok((Arc::new(document), context))
            })
            .await
        }
        Err(_) => Err(AppError::SourceNotFound),
    };
    let Ok((document, context)) = built else {
        settle_job(&inner, &store, job_id, Some(SOURCE_UNREADABLE)).await;
        return;
    };
    let report_context = Arc::new(context);
    let mut issued = 0_usize;
    let mut stopped: Option<&'static str> = None;
    for page in &pages {
        if *cancelled.borrow() {
            stopped = Some("cancelled");
            break;
        }
        #[cfg(test)]
        assert!(
            !inner.panic_pages.swap(false, Ordering::AcqRel),
            "the page work panicked (test hook)"
        );
        // Rebuild the page and compare its hash: a mismatch fails this page only.
        let page_payload =
            match rebuild_page(&store, &exclusions, source, provider, page, &document).await {
                Ok(page_payload) => page_payload,
                Err(reason) => {
                    let _ = fail_page(&store, job_id, page.page_id, reason).await;
                    continue;
                }
            };
        // Recheck the binding: a mismatch stops the job.
        if !binding_still_holds(&store, job_id, source).await {
            stopped = Some(BINDING_CHANGED);
            break;
        }
        // Send the page.
        let page_id = page.page_id;
        let _ = store
            .run(move |db| {
                db.execute(
                    "UPDATE source_review_jobs SET page_state='running' WHERE id=?1 AND page_id=?2 AND page_state='pending'",
                    params![job_id, page_id],
                )?;
                Ok(())
            })
            .await;
        match send_page(&reviewer, &page_payload, &mut cancelled).await {
            SendOutcome::Reply(reply) => {
                if let Some(total) =
                    handle_reply(&store, job_id, page, &reply, issued, report_context.clone()).await
                {
                    issued = total;
                }
            }
            SendOutcome::Cancelled => {
                stopped = Some("cancelled");
                break;
            }
            SendOutcome::Failed(reason) => {
                let _ = fail_page(&store, job_id, page.page_id, &reason).await;
            }
        }
    }
    settle_job(&inner, &store, job_id, stopped).await;
}
