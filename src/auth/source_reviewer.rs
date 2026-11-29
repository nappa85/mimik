//! The API reviewer's routes on a source (docs/sources-and-retrieval.md, API reviewer — the
//! routes and the page): the preview
//! (`GET /admin/materials/sources/{id}/reviewer`), the exact image and unit JSON one page
//! would send, the send (`POST …/reviewer/send`), and the job page with its cancel, save and
//! discard forms (`…/reviewer/job…`). Owner only; every POST checks `csrf_admission` with a
//! `csrf` field before any work and lives in a router with a small `DefaultBodyLimit`; the send,
//! save and discard pass the admission into the manager's writes, which recheck it inside their
//! write transactions, so a session revoked after the request's checks still refuses the write.
//! Errors map through the materials `error()` style. The pages are material pages: they render
//! under the strict sheet policy, need no JavaScript (the job page refreshes through a
//! `<meta http-equiv="refresh">` while a live job runs), and never show findings text, raw
//! provider data or the key.
use super::materials::{TrustedDraft, error, html};
use super::nav::{Nav, Section};
use super::{AuthResult, AuthState, CsrfAdmission, RequestAuth, csrf_admission, owner_auth};
use crate::AppError;
use crate::sources::reviewer::{binding, job, key, payload, prompt};
use askama::Template;
use axum::{
    Router,
    extract::{DefaultBodyLimit, Form, Path, Query, State},
    http::StatusCode,
    http::header,
    response::{IntoResponse, Redirect},
    routing::{get, post},
};
use rusqlite::{OptionalExtension, params};
use std::sync::Arc;
use tower_sessions::Session;

/// The most pages one preview or send may select: the binding hash, the send form and the job's
/// rows carry every selected page, so the count is bounded (the job sends them one at a time,
/// each under its own budget) — and the preview and the send's confirmation rebuild every
/// selected page inside one request's deadline, which is the real reason for the bound.
const MAX_SELECTED_PAGES: usize = binding::SELECTION_LIMIT;
/// The count bound's fixed message; the assertion keeps the two from drifting apart.
const TOO_MANY_PAGES: &str = "Select at most 200 pages.";
const _: () = assert!(
    MAX_SELECTED_PAGES == 200,
    "TOO_MANY_PAGES states the bound: update it too"
);
/// The fixed refusal of a selection field that is not a page id.
const NOT_A_PAGE_ID: &str = "The page selection holds something that is not a page id.";
/// The send form's bound: a CSRF token, the 64-hex binding hash and at most
/// [`MAX_SELECTED_PAGES`] page ids in one `pages` field.
const SEND_BODY_LIMIT: usize = 16 * 1024;
/// The job action forms' bound: a CSRF token and one job id.
const JOB_BODY_LIMIT: usize = 1024;
/// The preview's page-list window, as on the upload screens.
const WINDOW: usize = 100;

pub(super) fn routes() -> Router<AuthState> {
    Router::new()
        .route("/admin/materials/sources/{id}/reviewer", get(preview_page))
        .route("/admin/materials/sources/{id}/reviewer/job", get(job_page))
        .route(
            "/admin/materials/sources/{id}/reviewer/pages/{page}/image",
            get(page_image),
        )
        .route(
            "/admin/materials/sources/{id}/reviewer/pages/{page}/units",
            get(page_units),
        )
        .merge(
            Router::new()
                .route("/admin/materials/sources/{id}/reviewer/send", post(send))
                .layer(DefaultBodyLimit::max(SEND_BODY_LIMIT)),
        )
        .merge(
            Router::new()
                .route(
                    "/admin/materials/sources/{id}/reviewer/job/cancel",
                    post(job_cancel),
                )
                .route(
                    "/admin/materials/sources/{id}/reviewer/job/save",
                    post(job_save),
                )
                .route(
                    "/admin/materials/sources/{id}/reviewer/job/discard",
                    post(job_discard),
                )
                .layer(DefaultBodyLimit::max(JOB_BODY_LIMIT)),
        )
        .layer(axum::middleware::map_response(strict_policy))
}

/// The material pages' strict policy applies to these pages.
async fn strict_policy(mut response: axum::response::Response) -> axum::response::Response {
    response
        .extensions_mut()
        .insert(crate::campaigns::web::SheetPage);
    response
}

/// The header of a reviewer page on a source, under the strict sheet policy.
fn nav() -> Nav {
    Nav::here_strict(Section::Materials)
}

/// The reviewer's job manager, opened at startup; `None` only for local commands that never
/// serve.
fn manager(state: &AuthState) -> Result<job::Manager, StatusCode> {
    state
        .options
        .reviewer
        .clone()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

fn job_path(source: i64) -> String {
    format!("/admin/materials/sources/{source}/reviewer/job")
}

/// The single value of a form field; a repeated field is refused whole.
fn single_field(fields: &[(String, String)], name: &str) -> Result<Option<String>, StatusCode> {
    let mut found = None;
    for (key, value) in fields {
        if key == name {
            if found.is_some() {
                return Err(StatusCode::UNPROCESSABLE_ENTITY);
            }
            found = Some(value.clone());
        }
    }
    Ok(found)
}

/// One page id of the selection, or the fixed refusal.
fn page_id(value: &str) -> Result<i64, &'static str> {
    value.parse::<i64>().map_err(|_| NOT_A_PAGE_ID)
}

/// The page selection of `pages` (comma lists, the hidden field) and `page` (a window checkbox)
/// fields, minus the `off` fields (the window's unticked rows). `Ok(None)` when the request
/// carries no selection field at all: the default selection then.
fn parse_selection(fields: &[(String, String)]) -> Result<Option<Vec<i64>>, &'static str> {
    let mut base: Option<Vec<i64>> = None;
    let mut add = Vec::new();
    let mut remove = Vec::new();
    for (key, value) in fields {
        match key.as_str() {
            "pages" => {
                let list = base.get_or_insert_with(Vec::new);
                for part in value.split(',') {
                    let part = part.trim();
                    if !part.is_empty() {
                        list.push(page_id(part)?);
                    }
                }
            }
            "page" => add.push(page_id(value)?),
            "off" => remove.push(page_id(value)?),
            _ => {}
        }
    }
    if base.is_none() && add.is_empty() && remove.is_empty() {
        return Ok(None);
    }
    let mut selection = base.unwrap_or_default();
    for id in remove {
        selection.retain(|selected| *selected != id);
    }
    for id in add {
        if !selection.contains(&id) {
            selection.push(id);
        }
    }
    Ok(Some(selection))
}

/// The selection's count bound.
fn check_bound(selection: &[i64]) -> Result<(), &'static str> {
    if selection.len() > MAX_SELECTED_PAGES {
        return Err(TOO_MANY_PAGES);
    }
    Ok(())
}

/// One row of the preview's page-list window.
struct WindowRow {
    id: i64,
    pdf_page: i64,
    complete: bool,
    printed_label: String,
    selected: bool,
}

/// The write recheck the routes pass into the manager's writes: the CSRF admission bound to the
/// owner's session is rechecked inside the write transaction, so a session revoked, logged out
/// or disabled after the request's own checks still refuses the write with nothing written.
fn write_recheck(admission: &CsrfAdmission, auth: &RequestAuth) -> job::WriteRecheck {
    let admission = admission.clone();
    let auth = auth.clone();
    Arc::new(move |db| admission.recheck_owner_write(db, &auth).map(|_| ()))
}

#[derive(Template)]
#[template(path = "source_reviewer.html")]
struct PreviewPage {
    nav: Nav,
    csrf: String,
    source: i64,
    /// A reviewer can be built (a key is set and a model is stored).
    configured: bool,
    /// The source has exclusion regions recorded.
    has_exclusions: bool,
    /// The owner ticked the no-exclusion confirmation.
    confirmed: bool,
    /// The built preview, when it built.
    preview: Option<binding::Preview>,
    /// The fixed message of the last refusal (never provider data or the key).
    message: String,
    rows: Vec<WindowRow>,
    next: Option<i64>,
    after: i64,
    /// The current selection as a comma list, carried by the forms' hidden field.
    selection_field: String,
    /// A review job exists (whatever its source; the job page redirects to its own source).
    job: Option<i64>,
    /// The fixed instruction sent with every page.
    instruction: &'static str,
    /// The default-batch banner, when the selection is the default batch (not an explicit
    /// `pages` field): the source's incomplete-page count and the next batch's cursor.
    default_batch: Option<DefaultBatchView>,
}

/// The preview page's default-batch banner.
struct DefaultBatchView {
    /// The source's incomplete-page count.
    incomplete_total: i64,
    /// The `after` cursor of the next default batch, when more incomplete pages follow.
    next_batch: Option<i64>,
}

/// The preview page: the header (provider, host, model, page count, the approximate text and
/// image bytes), every selected page with its sizes and the links to the exact image and unit
/// JSON that would be sent, the no-exclusion statement with its required checkbox, the Send
/// form carrying the binding hash, the page ids and the CSRF token, and the selection form. With
/// no key or no model, a message linking to `/admin/reviewer` instead of the form.
async fn preview_page(
    State(state): State<AuthState>,
    session: Session,
    Path(source): Path<i64>,
    Query(fields): Query<Vec<(String, String)>>,
) -> AuthResult {
    let _auth = owner_auth(&state, &session).await?;
    let manager = manager(&state)?;
    let (selection, message) = match parse_selection(&fields) {
        Ok(selection) => (selection, None),
        // A malformed selection leaves the selection empty (the page shows the fixed message,
        // not the default selection silently filled into the forms).
        Err(text) => (Some(Vec::new()), Some(text.to_owned())),
    };
    let parse_failed = message.is_some();
    let confirmed = fields
        .iter()
        .any(|(key, value)| key == "confirmed" && value == "yes");
    let after = fields
        .iter()
        .find(|(key, _)| key == "after")
        .and_then(|(_, value)| value.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    render_preview(
        &state,
        &session,
        &manager,
        source,
        PreviewRequest {
            selection,
            confirmed,
            after,
            message,
            parse_failed,
        },
    )
    .await
}

/// The preview page's request parameters: the selection (None: the default one), the
/// no-exclusion confirmation, the page-list window cursor and an explicit fixed message (from a
/// refused send).
struct PreviewRequest {
    selection: Option<Vec<i64>>,
    confirmed: bool,
    after: i64,
    message: Option<String>,
    /// The selection field was malformed: the page then shows the fixed message and no preview
    /// (the default selection is not silently used instead).
    parse_failed: bool,
}

/// Reads the preview's inputs under the store lock: the source's existence, whether it has
/// exclusion regions, the selection (the default batch when `request.selection` is `None`) and
/// the page-list window.
async fn read_preview_inputs(
    store: &crate::Store,
    exclusions: &std::sync::Arc<dyn binding::SourceExclusions>,
    source: i64,
    request: &PreviewRequest,
) -> Result<PreviewInputs, StatusCode> {
    let exclusions = exclusions.clone();
    let selection = request.selection.clone();
    let after = request.after;
    store
        .run(move |db| {
            // The source must exist.
            payload::source_hashes(db, source)?;
            let boxes = exclusions.of(db, source)?;
            let (selected, default_batch) = if let Some(pages) = selection {
                (pages, None)
            } else {
                let batch = binding::default_pages(db, source, after)?;
                let view = Some(DefaultBatchView {
                    incomplete_total: batch.incomplete_total,
                    next_batch: if batch.has_more {
                        batch.last_pdf_page
                    } else {
                        None
                    },
                });
                (batch.pages, view)
            };
            let mut query = db.prepare(
                "SELECT id,pdf_page,complete,printed_label FROM source_pages
                 WHERE source_id=?1 AND pdf_page>?2 ORDER BY pdf_page LIMIT ?3",
            )?;
            let mut rows = Vec::new();
            let window = i64::try_from(WINDOW).unwrap_or(i64::MAX) + 1;
            let mapped = query.query_map(params![source, after, window], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            for row in mapped {
                let (id, pdf_page, complete, printed_label) = row?;
                rows.push(WindowRow {
                    id,
                    pdf_page,
                    complete,
                    printed_label,
                    selected: selected.contains(&id),
                });
            }
            let next = (rows.len() > WINDOW).then(|| rows[WINDOW - 1].pdf_page);
            rows.truncate(WINDOW);
            Ok(PreviewInputs {
                has_exclusions: !boxes.is_empty(),
                selected,
                default_batch,
                rows,
                next,
            })
        })
        .await
        .map_err(|e| error(&e))
}

/// The preview's inputs as read under the store lock.
struct PreviewInputs {
    has_exclusions: bool,
    selected: Vec<i64>,
    default_batch: Option<DefaultBatchView>,
    rows: Vec<WindowRow>,
    next: Option<i64>,
}

/// Builds the preview of `selected`: the count bound first, then `binding::preview`. A refusal
/// comes back as the fixed message (the caller's `message` wins over the preview's own), with no
/// preview.
async fn build_preview(
    store: &crate::Store,
    key: &key::KeyIdentity,
    exclusions: &std::sync::Arc<dyn binding::SourceExclusions>,
    source: i64,
    selected: &[i64],
    confirmed: bool,
    message: Option<String>,
) -> Result<(Option<binding::Preview>, Option<String>), StatusCode> {
    if let Err(text) = check_bound(selected) {
        return Ok((None, message.or_else(|| Some(text.to_owned()))));
    }
    match binding::preview(store, key, source, selected, exclusions, confirmed).await {
        Ok(built) if built.source == source => Ok((Some(built), message)),
        Ok(_) => Err(error(&AppError::SourceNotFound)),
        Err(AppError::Invalid(text)) => Ok((None, message.or_else(|| Some(text.to_owned())))),
        Err(e) => Err(error(&e)),
    }
}

/// Renders the preview page: the source's pages, the exclusions and the selection are read, and
/// the preview is built when a reviewer is configured and the no-exclusion confirmation is in. A
/// refused selection or preview re-renders the page with the fixed message at 422 (the owner sees
/// the fresh preview); the needs-confirmation and not-configured states are normal pages at 200.
async fn render_preview(
    state: &AuthState,
    session: &Session,
    manager: &job::Manager,
    source: i64,
    request: PreviewRequest,
) -> AuthResult {
    let csrf = super::token(session).await?.ok_or(StatusCode::FORBIDDEN)?;
    let store = state.store();
    let exclusions = manager.exclusions().clone();
    let inputs = read_preview_inputs(&store, &exclusions, source, &request).await?;
    let settings = store.reviewer_settings().await.map_err(|e| error(&e))?;
    let key = key::key_identity(&store).await.map_err(|e| error(&e))?;
    let configured = key.is_some() && !settings.model.is_empty();
    // The current job whatever its source: the link goes to this source's job page, which
    // redirects to the job's own source when it is another source's.
    let job = manager
        .progress()
        .await
        .map_err(|e| error(&e))?
        .map(|progress| progress.id);
    let allowed = !request.parse_failed && (request.confirmed || inputs.has_exclusions);
    let (preview, message) = match (&key, configured, allowed) {
        (Some(key), true, true) => {
            build_preview(
                &store,
                key,
                &exclusions,
                source,
                &inputs.selected,
                request.confirmed,
                request.message,
            )
            .await?
        }
        _ => (None, request.message),
    };
    let selection_field = inputs
        .selected
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let message = message.unwrap_or_default();
    let mut response = html(&PreviewPage {
        nav: nav(),
        csrf,
        source,
        configured,
        has_exclusions: inputs.has_exclusions,
        confirmed: request.confirmed,
        preview,
        message: message.clone(),
        rows: inputs.rows,
        next: inputs.next,
        after: request.after,
        selection_field,
        job,
        instruction: prompt::INSTRUCTION,
        default_batch: inputs.default_batch,
    })?;
    // A refused selection or preview (the fixed message) answers 422 with the page kept, so the
    // owner sees the fresh preview.
    if !message.is_empty() {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
        response.extensions_mut().insert(TrustedDraft);
    }
    Ok(response)
}

/// POST the send: `job::Manager::start` with the binding hash, the page ids and the
/// no-exclusion confirmation, and the session recheck that the job task runs inside its row
/// insert. Success redirects (303) to the job page; a hash mismatch, a binding error or a
/// refused selection re-renders the preview with the fixed message, so the owner sees the fresh
/// preview.
async fn send(
    State(state): State<AuthState>,
    session: Session,
    Path(source): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> AuthResult {
    let auth = owner_auth(&state, &session).await?;
    let csrf_token = single_field(&fields, "csrf")?.ok_or(StatusCode::FORBIDDEN)?;
    let admission = csrf_admission(&session, &csrf_token).await?;
    let manager = manager(&state)?;
    let hash = single_field(&fields, "hash")?.unwrap_or_default();
    let confirmed = fields
        .iter()
        .any(|(key, value)| key == "confirm" && value == "yes");
    let (selection, parse_message) = match parse_selection(&fields) {
        Ok(selection) => (selection, None),
        Err(text) => (None, Some(text.to_owned())),
    };
    let parse_failed = parse_message.is_some();
    let selection = selection.unwrap_or_default();
    // A fixed `Invalid` message (a hash mismatch, a binding error, a refused selection or the
    // one-at-a-time refusal) re-renders the preview; any other failure maps through `error()`.
    let result = match &parse_message {
        Some(message) => Err(message.clone()),
        None => match manager
            .start(
                source,
                &selection,
                &hash,
                confirmed,
                write_recheck(&admission, &auth),
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(AppError::Invalid(text)) => Err(text.to_owned()),
            Err(e) => return Err(error(&e)),
        },
    };
    match result {
        Ok(()) => Ok(Redirect::to(&job_path(source)).into_response()),
        Err(message) => {
            // The fixed message re-renders the preview at 422, with the fresh preview.
            render_preview(
                &state,
                &session,
                &manager,
                source,
                PreviewRequest {
                    selection: Some(selection),
                    confirmed,
                    after: 0,
                    message: Some(message),
                    parse_failed,
                },
            )
            .await
        }
    }
}

/// One page's image exactly as it would be sent: `payload::page_payload`, `image/png` with
/// `Cache-Control: no-store`.
async fn page_image(
    State(state): State<AuthState>,
    session: Session,
    Path((source, page)): Path<(i64, i64)>,
) -> AuthResult {
    let _auth = owner_auth(&state, &session).await?;
    let manager = manager(&state)?;
    let settings = state
        .store()
        .reviewer_settings()
        .await
        .map_err(|e| error(&e))?;
    let payload = payload::page_payload(
        &state.store(),
        source,
        page,
        settings.provider,
        manager.exclusions(),
    )
    .await
    .map_err(|e| error(&e))?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        payload.image,
    )
        .into_response())
}

/// One page's unit JSON exactly as it would be sent: `application/json` with
/// `Cache-Control: no-store` (served as JSON, never HTML).
async fn page_units(
    State(state): State<AuthState>,
    session: Session,
    Path((source, page)): Path<(i64, i64)>,
) -> AuthResult {
    let _auth = owner_auth(&state, &session).await?;
    let manager = manager(&state)?;
    let settings = state
        .store()
        .reviewer_settings()
        .await
        .map_err(|e| error(&e))?;
    let payload = payload::page_payload(
        &state.store(),
        source,
        page,
        settings.provider,
        manager.exclusions(),
    )
    .await
    .map_err(|e| error(&e))?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        payload.units_json,
    )
        .into_response())
}

#[derive(Template)]
#[template(path = "source_reviewer_job.html")]
struct JobPage {
    nav: Nav,
    csrf: String,
    source: i64,
    /// The current job, when one exists. Never its findings or raw provider data.
    job: Option<job::JobProgress>,
    /// Whether the job runs with a live task behind it (the page then refreshes itself every
    /// two seconds and shows the cancel form).
    refresh: bool,
    /// The job's row says `running` but no task is live behind it (stuck): the page shows the
    /// discard form, which settles the orphaned row, and no refresh.
    stuck: bool,
}

/// The job page: the current job's state, reason, done/total and each page's state and fixed
/// failure. While it runs with a task behind it, a cancel form; when it has ended, save and
/// discard forms; when its `running` row has no live task (stuck), the discard form only, with
/// no refresh. A job of another source is not shown under this source: it redirects to its own
/// source. The progress and the liveness are read together under the manager's control lock
/// ([`job::Manager::progress_with_liveness`]), so a `settle_job` landing between two separate
/// reads cannot show a finishing job as stuck.
async fn job_page(
    State(state): State<AuthState>,
    session: Session,
    Path(source): Path<i64>,
) -> AuthResult {
    let _auth = owner_auth(&state, &session).await?;
    let manager = manager(&state)?;
    let csrf = super::token(&session).await?.ok_or(StatusCode::FORBIDDEN)?;
    let Some((progress, live)) = manager
        .progress_with_liveness()
        .await
        .map_err(|e| error(&e))?
    else {
        return html(&JobPage {
            nav: nav(),
            csrf,
            source,
            job: None,
            refresh: false,
            stuck: false,
        });
    };
    if progress.source != source {
        return Ok(Redirect::to(&format!(
            "/admin/materials/sources/{}/reviewer/job",
            progress.source
        ))
        .into_response());
    }
    let refresh = progress.state == "running" && live;
    let stuck = progress.state == "running" && !live;
    html(&JobPage {
        nav: nav(),
        csrf,
        source,
        job: Some(progress),
        refresh,
        stuck,
    })
}

/// What a job action (cancel, save, discard) admitted: the manager, the posted job id and the
/// CSRF admission (for the write recheck), after the ownership, CSRF and job checks: the posted
/// id must be the current job's and the current job must be this source's.
struct JobAdmission {
    manager: job::Manager,
    job_id: i64,
    admission: CsrfAdmission,
}

async fn admit_job_action(
    state: &AuthState,
    session: &Session,
    fields: &[(String, String)],
    source: i64,
) -> Result<JobAdmission, StatusCode> {
    let csrf_token = single_field(fields, "csrf")?.ok_or(StatusCode::FORBIDDEN)?;
    let admission = csrf_admission(session, &csrf_token).await?;
    let job_field = single_field(fields, "job")?
        .ok_or_else(|| error(&AppError::Invalid("The job id is missing.")))?;
    let job_id = job_field
        .parse::<i64>()
        .map_err(|_| error(&AppError::Invalid("The job id is malformed.")))?;
    let manager = manager(state)?;
    let progress = manager.progress().await.map_err(|e| error(&e))?;
    let Some(progress) = progress else {
        return Err(error(&AppError::SourceNotFound));
    };
    if progress.id != job_id {
        return Err(error(&AppError::Invalid(
            "That is not the current review job.",
        )));
    }
    if progress.source != source {
        return Err(error(&AppError::SourceNotFound));
    }
    Ok(JobAdmission {
        manager,
        job_id,
        admission,
    })
}

async fn job_cancel(
    State(state): State<AuthState>,
    session: Session,
    Path(source): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> AuthResult {
    let _auth = owner_auth(&state, &session).await?;
    let admission = admit_job_action(&state, &session, &fields, source).await?;
    // `false` when the job ended between the progress read and here, or the id is not the
    // running slot's: the redirect to the job page then shows its ended state with the save and
    // discard forms.
    let _ = admission.manager.cancel(admission.job_id).await;
    Ok(Redirect::to(&job_path(source)).into_response())
}

/// Saves the job's report and redirects to the source's review screen with a notice of how many
/// issues were stored (`saved=none` when no page succeeded: no report was stored, and the flag
/// is worded so a hand-made link cannot claim a save that did not happen).
async fn job_save(
    State(state): State<AuthState>,
    session: Session,
    Path(source): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> AuthResult {
    let auth = owner_auth(&state, &session).await?;
    let admission = admit_job_action(&state, &session, &fields, source).await?;
    let target = match admission
        .manager
        .save(admission.job_id, write_recheck(&admission.admission, &auth))
        .await
    {
        Ok(Some(summary)) => format!(
            "/admin/materials/sources/{source}/review?report={}",
            summary.report_id
        ),
        Ok(None) => format!("/admin/materials/sources/{source}/review?saved=none"),
        Err(e) => return Err(error(&e)),
    };
    Ok(Redirect::to(&target).into_response())
}

async fn job_discard(
    State(state): State<AuthState>,
    session: Session,
    Path(source): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> AuthResult {
    let auth = owner_auth(&state, &session).await?;
    let admission = admit_job_action(&state, &session, &fields, source).await?;
    admission
        .manager
        .discard(admission.job_id, write_recheck(&admission.admission, &auth))
        .await
        .map_err(|e| error(&e))?;
    Ok(Redirect::to(&job_path(source)).into_response())
}

/// Reads the suggestion report of a save redirect, for the review screen's notice; `None` when
/// the report is not this source's (a hand-made link must not claim a save that did not
/// happen).
pub(super) async fn report_notice(
    state: &AuthState,
    source: i64,
    report: i64,
) -> Result<Option<String>, StatusCode> {
    state
        .store()
        .run(move |db| {
            let counts: Option<(i64, i64, i64, i64, i64)> = db
                .query_row(
                    "SELECT correction,reject,merge,missing_text,note FROM source_suggestion_reports
                     WHERE id=?1 AND source_id=?2",
                    params![report, source],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()?;
            Ok(counts.map(
                |(correction, reject, merge, missing_text, note)| {
                    format!(
                        "The API review stored suggestion report #{report} with {} issue(s). They are suggestions: nothing was accepted automatically.",
                        correction + reject + merge + missing_text + note
                    )
                },
            ))
        })
        .await
        .map_err(|e| error(&e))
}
