//! The API reviewer's routes on a source through the full auth router
//! (docs/sources-and-retrieval.md, API reviewer — the routes and the page):
//! `/admin/materials/sources/{id}/reviewer…` — the preview,
//! the exact image and unit JSON per page, the send, and the job page with cancel, save and
//! discard. They reuse the route-test helpers of `material_tests.rs`/`reviewer_admin_tests.rs`
//! (owner login, CSRF token, non-owner) and the fake HTTPS provider of
//! `src/sources/reviewer/send_tests.rs`, reached through the transport the job manager was
//! opened with (`Manager::open_with_transport`). The key is a dummy; no real provider is
//! contacted.
use super::*;
use crate::assistant::download::fake_hub::{FakeHub, Reply, Seen};
use crate::assistant::download::https::{AddressPolicy, ProxyMode, Roots, Transport};
use crate::sources::reviewer::{job, settings};
use axum::http::{StatusCode, header};
use rusqlite::params;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const KEY: &str = "dummy-key-routes-0123456789abcdef";
const OTHER_KEY: &str = "another-dummy-key-routes-9876543210";
const MODEL: &str = "reviewer-route-model";
const HOST: &str = "provider.example";
const CSRF: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
/// The embedded image data of the fixture's `Picture` unit (stripped from the unit JSON).
const PICTURE_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
/// A marker in the fake provider's error body, to prove no page shows provider bodies.
const ERROR_MARKER: &str = "PROVIDER-ERROR-MARKER-7c1d";
/// A marker in the model's findings, to prove findings never reach these pages.
const FINDINGS_MARKER: &str = "FINDINGS-MARKER-9f3e";

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Every 8-character substring of `value` (the secrecy tests' search set).
fn substrings8(value: &str) -> Vec<&str> {
    let bytes = value.as_bytes();
    (0..=bytes.len() - 8)
        .map(|start| &value[start..start + 8])
        .collect()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

async fn body(response: axum::response::Response) -> String {
    String::from_utf8(
        axum::body::to_bytes(response.into_body(), 8 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

/// A request with no session cookie.
async fn anonymous(
    app: &axum::Router,
    method: &str,
    path: &str,
    form: Option<Vec<(String, String)>>,
) -> axum::response::Response {
    use tower::ServiceExt;
    let mut req = axum::http::Request::builder()
        .uri(path)
        .header("host", "127.0.0.1:3000")
        .header(crate::auth::TEST_DEADLINE_HEADER, "120")
        .method(method);
    let body = if let Some(form) = form {
        req = req
            .header("origin", "http://127.0.0.1:3000")
            .header("content-type", "application/x-www-form-urlencoded");
        serde_urlencoded::to_string(form).unwrap()
    } else {
        String::new()
    };
    app.clone()
        .oneshot(req.body(axum::body::Body::from(body)).unwrap())
        .await
        .unwrap()
}

fn png_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&vec![255; (width * height * 3) as usize])
            .unwrap();
    }
    bytes
}

/// A two-page synthetic bundle: page 1 has a `Text` unit and a `Picture` unit carrying embedded
/// image data, page 2 has one `Text` unit. `name` changes the bundle's identity (a second
/// source).
fn bundle_fixture(root: &Path, name: &str) -> (PathBuf, PathBuf) {
    use lopdf::{Document, Object, Stream, dictionary};
    let bundle = root.join(format!("bundle-{name}"));
    std::fs::create_dir(&bundle).unwrap();
    let pdf = root.join(format!("original-{name}.pdf"));
    let mut document = Document::with_version("1.5");
    let pages = document.new_object_id();
    let mut kids = Vec::new();
    for _ in 0..2 {
        let content = document.add_object(Stream::new(dictionary! {}, Vec::new()));
        let page = document.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 300.into()],
            "Contents" => content,
        });
        kids.push(Object::Reference(page));
    }
    document.objects.insert(
        pages,
        Object::Dictionary(dictionary! {"Type"=>"Pages", "Kids"=>kids, "Count"=>2}),
    );
    let catalog = document.add_object(dictionary! {"Type"=>"Catalog", "Pages"=>pages});
    document.trailer.set("Root", catalog);
    document.save(&pdf).unwrap();

    let page_one_png = png_bytes(20, 30);
    let page_two_png = png_bytes(20, 30);
    std::fs::write(bundle.join("page-1.png"), &page_one_png).unwrap();
    std::fs::write(bundle.join("page-2.png"), &page_two_png).unwrap();

    let text_html = "<p>Strength capacity +8</p>";
    let picture_html = format!(
        r#"<figure><img src="data:image/png;base64,{PICTURE_B64}" alt="armour"/><figcaption>Armour grades</figcaption></figure>"#
    );
    let raw = json!({"children":[
        {"id":"/page/0/Page/0","block_type":"Page","polygon":[[0,0],[200,0],[200,300],[0,300]],"html":"","children":[
            {"id":"/page/0/Text/1","block_type":"Text","polygon":[[10,10],[100,10],[100,40],[10,40]],"html":text_html,"children":null},
            {"id":"/page/0/Picture/2","block_type":"Picture","polygon":[[10,50],[100,50],[100,90],[10,90]],"html":picture_html,"children":null}
        ]},
        {"id":"/page/1/Page/0","block_type":"Page","polygon":[[0,0],[200,0],[200,300],[0,300]],"html":"","children":[
            {"id":"/page/1/Text/1","block_type":"Text","polygon":[[10,10],[100,10],[100,40],[10,40]],"html":"<p>Second page text</p>","children":null}
        ]}
    ]});
    let raw = serde_json::to_vec(&raw).unwrap();
    std::fs::write(bundle.join("source.json"), &raw).unwrap();
    let manifest = json!({
        "contract_version":1,"source_id":name,"title":format!("Synthetic reviewer source {name}"),
        "system_id":"mork-borg","edition":"reviewer-route-fixture","language":"en",
        "source_sha256":hash(&std::fs::read(&pdf).unwrap()),"extraction_sha256":hash(&raw),
        "extractor":{"name":"fixture","version":"1","settings":{}},
        "renderer":{"name":"fixture","version":"1","settings":{}},
        "pages":[
            {"pdf_page":1,"width_points":200,"height_points":300,"image_sha256":hash(&page_one_png),
             "units":[{"id":"/page/0/Text/1","kind":"Text","polygon":[[10,10],[100,10],[100,40],[10,40]],"html":text_html}]},
            {"pdf_page":2,"width_points":200,"height_points":300,"image_sha256":hash(&page_two_png),
             "units":[{"id":"/page/1/Text/1","kind":"Text","polygon":[[10,10],[100,10],[100,40],[10,40]],"html":"<p>Second page text</p>"}]}
        ]
    });
    std::fs::write(
        bundle.join("bundle.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    (bundle, pdf)
}

/// The page row ids of `source`, in page order.
async fn page_ids(store: &Store, source: i64) -> Vec<i64> {
    store
        .sources()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.id == source)
        .unwrap()
        .pages
        .into_iter()
        .map(|page| page.id)
        .collect()
}

/// The owner fixture with one imported two-page source.
async fn fixture_with_source() -> (
    tempfile::TempDir,
    Store,
    Vec<crate::auth::RequestAuth>,
    i64,
    Vec<i64>,
) {
    let (dir, store, auth, _clock) = fixture_with_owner(1).await;
    let (bundle, pdf) = bundle_fixture(dir.path(), "routes-one");
    let source = store.import_source(&bundle, &pdf).await.unwrap();
    let pages = page_ids(&store, source).await;
    (dir, store, auth, source, pages)
}

/// The full router with the reviewer's job manager opened over `transport`, as at startup.
async fn app_with_manager(store: Store, transport: Transport) -> (axum::Router, job::Manager) {
    let manager = job::Manager::open_with_transport(store.clone(), transport)
        .await
        .unwrap();
    let options = crate::auth::AuthOptions {
        reviewer: Some(manager.clone()),
        ..Default::default()
    };
    let app = crate::auth::app_with_options(store, options).await.unwrap();
    (app, manager)
}

/// Saves the reviewer settings pointing at the fake provider (port `port`) and writes the key.
async fn configure(store: &Store, port: u16, model: &str) {
    store.secrets().write(KEY.as_bytes()).unwrap();
    let valid = settings::validate("mistral", &format!("https://{HOST}:{port}"), model).unwrap();
    store
        .run(move |db| settings::Settings::save(db, 1, &valid))
        .await
        .unwrap();
}

/// A transport for rigs that never send: no roots, no overrides.
fn dummy_transport() -> Transport {
    Transport {
        roots: Roots::Only(vec![]),
        addresses: AddressPolicy::Any,
        lookup: None,
        overrides: HashMap::new(),
        proxy: ProxyMode::Direct,
        connect_timeout: Duration::from_secs(5),
        read_timeout: None,
        user_agent: "mimik-reviewer-route-tests".to_owned(),
    }
}

/// The transport mapping the fake provider's host to the hub, for the manager's `build`.
fn fake_transport(hub: &FakeHub) -> Transport {
    let mut overrides = HashMap::new();
    overrides.insert(HOST.to_owned(), hub.addr);
    Transport {
        roots: Roots::Only(vec![hub.ca.clone()]),
        overrides,
        ..dummy_transport()
    }
}

/// The test rig: the owner fixture with the source imported, the fake provider answering
/// `reply`, the configured reviewer and the full router with the job manager opened over the
/// fake provider's transport.
struct Rig {
    dir: tempfile::TempDir,
    store: Store,
    auth: Vec<crate::auth::RequestAuth>,
    app: axum::Router,
    manager: job::Manager,
    hub: FakeHub,
    source: i64,
    pages: Vec<i64>,
}

async fn rig_with(reply: impl FnMut(&Seen) -> Reply + Send + 'static) -> Rig {
    let (dir, store, auth, source, pages) = fixture_with_source().await;
    let hub = FakeHub::start(&[HOST], reply).await;
    let (app, manager) = app_with_manager(store.clone(), fake_transport(&hub)).await;
    configure(&store, hub.addr.port(), MODEL).await;
    Rig {
        dir,
        store,
        auth,
        app,
        manager,
        hub,
        source,
        pages,
    }
}

async fn rig() -> Rig {
    rig_with(good_reply).await
}

/// The page a request carries, read from the Mistral-shaped request body's text part.
fn requested_page(seen: &Seen) -> i64 {
    let body: Value = serde_json::from_slice(&seen.body).unwrap();
    let text = body["messages"][1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["type"] == "text")
        .unwrap()["text"]
        .as_str()
        .unwrap();
    serde_json::from_str::<Value>(text).unwrap()["pdf_page"]
        .as_i64()
        .unwrap()
}

fn block_of(page: i64) -> &'static str {
    if page == 1 {
        "/page/0/Text/1"
    } else {
        "/page/1/Text/1"
    }
}

/// A good chat reply for the requested page, citing that page's text unit, with a findings
/// marker the pages must never show.
fn good_reply(seen: &Seen) -> Reply {
    let page = requested_page(seen);
    let findings = json!({
        "summary": format!("Page {page} reviewed."),
        "issues": [{
            "block_id": block_of(page),
            "kind": "mis_extraction",
            "description": format!("Page {page}: {FINDINGS_MARKER} the capacity reads +8 instead of +3."),
            "suggested_correction": "+3",
        }],
        "needs_visual_review": false,
    });
    let body = json!({
        "id": "chatcmpl-route", "object": "chat.completion", "created": 0, "model": "reviewer-job-model",
        "choices": [{"index": 0, "message": {"role": "assistant",
            "content": [{"type": "text", "text": findings.to_string()}]}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18},
    });
    Reply::json(&body.to_string())
}

/// A reply that never completes, so a job stays running and can be cancelled mid-page.
fn stall(_seen: &Seen) -> Reply {
    Reply::Stall {
        status: 200,
        headers: vec![("content-type", "application/json".into())],
        first: Vec::new(),
        declared: None,
    }
}

fn pages_field(pages: &[i64]) -> String {
    pages
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// The preview page's binding hash, as the Send form carries it.
async fn preview_hash(rig: &Rig, query: &str) -> String {
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{}/reviewer?{query}", rig.source),
        None,
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the preview page renders"
    );
    let page = body(response).await;
    page.split("name=\"hash\" value=\"")
        .nth(1)
        .unwrap_or_else(|| panic!("the Send form carries the hash: {page}"))
        .split('"')
        .next()
        .unwrap()
        .to_owned()
}

fn send_form(hash: &str, pages: &str, confirm: bool) -> Vec<(String, String)> {
    let mut form = vec![
        ("csrf".to_owned(), CSRF.to_owned()),
        ("hash".to_owned(), hash.to_owned()),
        ("pages".to_owned(), pages.to_owned()),
    ];
    if confirm {
        form.push(("confirm".to_owned(), "yes".to_owned()));
    }
    form
}

fn job_form(job_id: i64) -> Vec<(String, String)> {
    vec![
        ("csrf".to_owned(), CSRF.to_owned()),
        ("job".to_owned(), job_id.to_string()),
    ]
}

fn send_path(rig: &Rig) -> String {
    format!("/admin/materials/sources/{}/reviewer/send", rig.source)
}

fn job_path(rig: &Rig) -> String {
    format!("/admin/materials/sources/{}/reviewer/job", rig.source)
}

/// Previews the selection and posts the send; asserts the 303 to the job page and returns the
/// job id.
async fn start_job(rig: &Rig) -> i64 {
    let hash = preview_hash(rig, "confirmed=yes").await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &send_path(rig),
        Some(send_form(&hash, &pages_field(&rig.pages), true)),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "the send redirects"
    );
    assert_eq!(
        response.headers()[header::LOCATION],
        job_path(rig),
        "the redirect target"
    );
    rig.manager.progress().await.unwrap().unwrap().id
}

/// Waits until the current job has ended.
async fn wait_done(manager: &job::Manager) -> job::JobProgress {
    for _ in 0..600 {
        if let Some(progress) = manager.progress().await.unwrap()
            && progress.state != "running"
        {
            return progress;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the job did not finish in time");
}

/// One plain SQLite query on the store's connection.
async fn q<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(&mut rusqlite::Connection) -> Result<T, rusqlite::Error> + Send + 'static,
) -> T {
    store.run(move |db| Ok(f(db)?)).await.unwrap()
}

async fn job_rows(store: &Store) -> i64 {
    q(store, |db| {
        db.query_row("SELECT count(*) FROM source_review_jobs", [], |r| r.get(0))
    })
    .await
}

async fn report_count(store: &Store, source: i64) -> i64 {
    q(store, move |db| {
        db.query_row(
            "SELECT count(*) FROM source_suggestion_reports WHERE source_id=?1",
            [source],
            |r| r.get(0),
        )
    })
    .await
}

async fn suggestion_count(store: &Store, source: i64) -> i64 {
    q(store, move |db| {
        db.query_row(
            "SELECT count(*) FROM source_suggestions WHERE source_id=?1",
            [source],
            |r| r.get(0),
        )
    })
    .await
}

/// The bodies of the read routes (preview, job page, unit JSON) and of a refused send, plus the
/// image's raw bytes — for the secrecy tests.
async fn route_bodies(rig: &Rig) -> (Vec<String>, Vec<u8>) {
    let source = rig.source;
    let mut bodies = Vec::new();
    for path in [
        format!("/admin/materials/sources/{source}/reviewer?confirmed=yes"),
        job_path(rig),
        format!(
            "/admin/materials/sources/{source}/reviewer/pages/{}/units",
            rig.pages[0]
        ),
        send_path(rig),
    ] {
        let form = if path.ends_with("/send") {
            Some(send_form(&"0".repeat(64), &pages_field(&rig.pages), true))
        } else {
            None
        };
        bodies.push(body(router_request(&rig.app, &rig.auth[0], &path, form).await).await);
    }
    let image = router_request(
        &rig.app,
        &rig.auth[0],
        &format!(
            "/admin/materials/sources/{source}/reviewer/pages/{}/image",
            rig.pages[0]
        ),
        None,
    )
    .await;
    let image_bytes = axum::body::to_bytes(image.into_body(), 8 << 20)
        .await
        .unwrap()
        .to_vec();
    (bodies, image_bytes)
}

/// Every route, GET and POST, refuses a non-owner with 403 and an anonymous session with 401,
/// exactly like the other material routes.
#[tokio::test]
async fn reviewer_routes_refuse_non_owner_and_anonymous_on_every_route() {
    let _lock = crate::auth::test_resource_lock().await;
    let (_dir, store, auth, source, pages) = fixture_with_source().await;
    let (app, _manager) = app_with_manager(store.clone(), dummy_transport()).await;
    let first = pages[0];
    let gets = [
        format!("/admin/materials/sources/{source}/reviewer?confirmed=yes"),
        format!("/admin/materials/sources/{source}/reviewer/job"),
        format!("/admin/materials/sources/{source}/reviewer/pages/{first}/image"),
        format!("/admin/materials/sources/{source}/reviewer/pages/{first}/units"),
    ];
    let posts = [
        format!("/admin/materials/sources/{source}/reviewer/send"),
        format!("/admin/materials/sources/{source}/reviewer/job/cancel"),
        format!("/admin/materials/sources/{source}/reviewer/job/save"),
        format!("/admin/materials/sources/{source}/reviewer/job/discard"),
    ];
    for path in &gets {
        assert_eq!(
            router_request(&app, &auth[1], path, None).await.status(),
            StatusCode::FORBIDDEN,
            "a player is refused on {path}"
        );
        assert_eq!(
            anonymous(&app, "GET", path, None).await.status(),
            StatusCode::UNAUTHORIZED,
            "anonymous is refused on {path}"
        );
    }
    for path in &posts {
        let form = send_form(&"0".repeat(64), "1", true);
        assert_eq!(
            router_request(&app, &auth[1], path, Some(form.clone()))
                .await
                .status(),
            StatusCode::FORBIDDEN,
            "a player is refused on {path}"
        );
        assert_eq!(
            anonymous(&app, "POST", path, Some(form)).await.status(),
            StatusCode::UNAUTHORIZED,
            "anonymous is refused on {path}"
        );
    }
    // A nonexistent source is refused like the other material routes.
    assert_eq!(
        router_request(
            &app,
            &auth[0],
            "/admin/materials/sources/999/reviewer",
            None
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(job_rows(&store).await, 0);
}

/// Posts `form` to `path` twice with the CSRF broken: once with a wrong token, once with the
/// field missing. Returns the two statuses.
async fn post_with_broken_csrf(
    rig: &Rig,
    path: &str,
    form: Vec<(String, String)>,
) -> Vec<StatusCode> {
    let mut wrong = form.clone();
    for pair in &mut wrong {
        if pair.0 == "csrf" {
            pair.1 = "b".repeat(64);
        }
    }
    let mut missing = form;
    missing.retain(|(key, _)| key != "csrf");
    [
        router_request(&rig.app, &rig.auth[0], path, Some(wrong)).await,
        router_request(&rig.app, &rig.auth[0], path, Some(missing)).await,
    ]
    .into_iter()
    .map(|response| response.status())
    .collect()
}

/// Every POST without, or with a wrong, CSRF token is refused with exactly 403 and nothing
/// changes. The send (with no job existing) writes no row and reaches no provider; the cancel
/// on a running job cancels nothing; the save and the discard on an ended job change no row
/// and store no report.
#[tokio::test]
async fn reviewer_posts_refuse_missing_or_wrong_csrf_and_change_nothing() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig_with(stall).await;
    // The send, with no job existing: a wrong and a missing token both answer 403, no row is
    // written and nothing reaches the provider.
    let hash = preview_hash(&rig, "confirmed=yes").await;
    let statuses = post_with_broken_csrf(
        &rig,
        &send_path(&rig),
        send_form(&hash, &pages_field(&rig.pages), true),
    )
    .await;
    assert_eq!(
        statuses,
        vec![StatusCode::FORBIDDEN, StatusCode::FORBIDDEN],
        "the send refuses a wrong and a missing token with exactly 403"
    );
    assert_eq!(job_rows(&rig.store).await, 0, "no row is written");
    assert!(
        rig.hub.requests().is_empty(),
        "nothing reached the provider"
    );
    // Start a job (it stalls, so it stays running).
    let job_id = start_job(&rig).await;
    assert_eq!(job_rows(&rig.store).await, 2, "one job, one row per page");
    // The cancel on the running job: 403, and the job still runs.
    let statuses = post_with_broken_csrf(
        &rig,
        &format!("{}/cancel", job_path(&rig)),
        job_form(job_id),
    )
    .await;
    assert_eq!(
        statuses,
        vec![StatusCode::FORBIDDEN, StatusCode::FORBIDDEN],
        "the cancel refuses a wrong and a missing token with exactly 403"
    );
    let progress = rig.manager.progress().await.unwrap().unwrap();
    assert_eq!(progress.state, "running", "the job was not cancelled");
    assert_eq!(progress.id, job_id);
    assert_eq!(job_rows(&rig.store).await, 2);
    // Cancel properly, then wait until the job is done.
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/cancel", job_path(&rig)),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let progress = wait_done(&rig.manager).await;
    assert_eq!(progress.state, "cancelled", "{progress:?}");
    // The save and the discard on the ended job: 403, the rows are unchanged and no report is
    // stored.
    for action in ["save", "discard"] {
        let statuses = post_with_broken_csrf(
            &rig,
            &format!("{}/{action}", job_path(&rig)),
            job_form(job_id),
        )
        .await;
        assert_eq!(
            statuses,
            vec![StatusCode::FORBIDDEN, StatusCode::FORBIDDEN],
            "{action} refuses a wrong and a missing token with exactly 403"
        );
        assert_eq!(job_rows(&rig.store).await, 2, "{action} changed no row");
        assert_eq!(
            report_count(&rig.store, rig.source).await,
            0,
            "{action} stored no report"
        );
        assert_eq!(
            suggestion_count(&rig.store, rig.source).await,
            0,
            "{action} stored no suggestion"
        );
    }
    let progress = rig.manager.progress().await.unwrap().unwrap();
    assert_eq!(progress.id, job_id, "the job is unchanged");
    assert_eq!(progress.state, "cancelled");
}

/// The preview when the reviewer is not configured (a message linking to `/admin/reviewer`
/// instead of the form), and the selection refusals (the count bound, a malformed id).
#[tokio::test]
async fn preview_page_when_not_configured_and_the_selection_refusals() {
    let _lock = crate::auth::test_resource_lock().await;
    let (_dir, store, auth, source, _pages) = fixture_with_source().await;
    let (app, _manager) = app_with_manager(store.clone(), dummy_transport()).await;
    let path = format!("/admin/materials/sources/{source}/reviewer?confirmed=yes");
    let response = router_request(&app, &auth[0], &path, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let page = body(response).await;
    assert!(page.contains("not configured"), "{page}");
    assert!(page.contains("/admin/reviewer"), "{page}");
    assert!(!page.contains("name=\"hash\""), "no Send form: {page}");
    crate::auth::nav::check::assert_header(&page, true, Some("/admin/materials"), true, "preview");
    // Configured: the selection refusals.
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port(), MODEL).await;
    let many = (1..=201)
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    for (query, expected) in [
        (
            format!("confirmed=yes&pages={many}"),
            "Select at most 200 pages.",
        ),
        ("confirmed=yes&pages=abc".to_owned(), "not a page id"),
    ] {
        let response = router_request(
            &app,
            &auth[0],
            &format!("/admin/materials/sources/{source}/reviewer?{query}"),
            None,
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{query}"
        );
        let page = body(response).await;
        assert!(page.contains(expected), "{query}: {page}");
        assert!(!page.contains("name=\"hash\""), "no preview: {page}");
    }
    // A malformed selection leaves the forms empty: the hidden `pages` field is empty and no
    // page checkbox is ticked (the default selection is not silently filled in).
    let response = router_request(
        &app,
        &auth[0],
        &format!("/admin/materials/sources/{source}/reviewer?pages=abc"),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let page = body(response).await;
    assert!(page.contains("not a page id"), "{page}");
    assert!(
        page.contains("name=\"pages\" value=\"\""),
        "the hidden pages field is empty: {page}"
    );
    assert!(!page.contains(" checked"), "no checkbox is ticked: {page}");
    assert!(!page.contains("name=\"hash\""), "no preview: {page}");
}

/// The configured preview: the header (provider, host, model, page count, text and image
/// bytes), each page with its links to the exact image and unit JSON, the no-exclusion statement
/// with the required checkbox, the instruction once, the Send form, the selection change, and
/// the needs-confirmation state.
#[tokio::test]
async fn preview_page_shows_the_header_each_page_and_the_send_form() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig().await;
    let source = rig.source;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{source}/reviewer?confirmed=yes"),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let page = body(response).await;
    crate::auth::nav::check::assert_header(&page, true, Some("/admin/materials"), true, "preview");
    assert!(page.contains("<strong>2 page(s)</strong>"), "{page}");
    assert!(page.contains("bytes"), "{page}");
    assert!(page.contains("Mistral"), "{page}");
    assert!(page.contains(HOST), "{page}");
    assert!(page.contains(MODEL), "{page}");
    for page_id in &rig.pages {
        assert!(
            page.contains(&format!(
                "/admin/materials/sources/{source}/reviewer/pages/{page_id}/image"
            )),
            "the image link of page {page_id}: {page}"
        );
        assert!(
            page.contains(&format!(
                "/admin/materials/sources/{source}/reviewer/pages/{page_id}/units"
            )),
            "the unit JSON link of page {page_id}: {page}"
        );
    }
    assert!(
        page.contains("name=\"hash\" value=\""),
        "the Send form: {page}"
    );
    assert!(
        page.contains(
            "No exclusion is recorded for this source: every page image is sent as it is"
        ),
        "{page}"
    );
    assert!(
        page.contains("name=\"confirm\" value=\"yes\" required"),
        "the required checkbox: {page}"
    );
    assert!(
        page.contains("Audit PDF extraction fidelity"),
        "the instruction: {page}"
    );
    assert!(
        page.contains(&format!(
            "action=\"/admin/materials/sources/{source}/reviewer/send\""
        )),
        "{page}"
    );
    // The selection changes through the query.
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!(
            "/admin/materials/sources/{source}/reviewer?confirmed=yes&pages={}",
            rig.pages[0]
        ),
        None,
    )
    .await;
    assert!(body(response).await.contains("<strong>1 page(s)</strong>"));
    // Without the confirmation the preview is not built: the statement, no form.
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{source}/reviewer"),
        None,
    )
    .await;
    let page = body(response).await;
    assert!(
        page.contains("No exclusion is recorded for this source"),
        "{page}"
    );
    assert!(!page.contains("name=\"hash\""), "no Send form yet: {page}");
}

/// One page's image and unit JSON exactly as sent: the right content types, `no-store`, the
/// payload's bytes (picture data stripped from the unit JSON, served as JSON), and a page of
/// another source refused.
#[tokio::test]
async fn page_image_and_units_serve_the_exact_payload_and_refuse_other_sources() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig().await;
    // A second source, for the wrong-source page ids.
    let (bundle2, pdf2) = bundle_fixture(rig.dir.path(), "routes-two");
    let other = rig.store.import_source(&bundle2, &pdf2).await.unwrap();
    let other_pages = page_ids(&rig.store, other).await;
    let source = rig.source;
    let first = rig.pages[0];
    let image = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{source}/reviewer/pages/{first}/image"),
        None,
    )
    .await;
    assert_eq!(image.status(), StatusCode::OK);
    assert_eq!(image.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(image.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(image.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    let image_bytes = axum::body::to_bytes(image.into_body(), 8 << 20)
        .await
        .unwrap();
    assert!(image_bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "a PNG");
    let units = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{source}/reviewer/pages/{first}/units"),
        None,
    )
    .await;
    assert_eq!(units.status(), StatusCode::OK);
    assert_eq!(units.headers()[header::CONTENT_TYPE], "application/json");
    assert_eq!(units.headers()[header::CACHE_CONTROL], "no-store");
    let units_text = body(units).await;
    let units: Value = serde_json::from_str(&units_text).unwrap();
    assert_eq!(units["pdf_page"], 1);
    assert!(!units_text.contains(PICTURE_B64), "no embedded image data");
    assert!(
        !units_text.contains("\"images\""),
        "no images object: {units_text}"
    );
    assert!(units_text.contains("Strength capacity +8"));
    // A page of another source (or a missing one) is refused.
    for page in [other_pages[0], 999_999] {
        for suffix in ["image", "units"] {
            let response = router_request(
                &rig.app,
                &rig.auth[0],
                &format!("/admin/materials/sources/{source}/reviewer/pages/{page}/{suffix}"),
                None,
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "page {page} of another source is refused"
            );
        }
    }
}

/// The send starts the job and redirects to the job page, which shows the progress (the cancel
/// form, the refresh and the reload link while running; the page states when done) and never the
/// findings; the source page links to the preview and to the job page.
#[tokio::test]
async fn send_starts_the_job_and_the_job_page_shows_progress() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig_with(stall).await;
    let source = rig.source;
    // The source page links to the preview.
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{source}"),
        None,
    )
    .await;
    let page = body(response).await;
    assert!(
        page.contains(&format!("/admin/materials/sources/{source}/reviewer")),
        "the preview link: {page}"
    );
    assert!(!page.contains("/reviewer/job"), "no job yet: {page}");
    let job_id = start_job(&rig).await;
    // While the job runs: the cancel form, the refresh, the reload link.
    let response = router_request(&rig.app, &rig.auth[0], &job_path(&rig), None).await;
    let text = body(response).await;
    assert!(text.contains("running"), "{text}");
    assert!(text.contains("0 / 2 pages done"), "{text}");
    assert!(text.contains("reviewer/job/cancel"), "{text}");
    assert!(
        text.contains("http-equiv=\"refresh\""),
        "the no-JS refresh: {text}"
    );
    assert!(text.contains("Reload"), "{text}");
    // The source page now links to the job page too.
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{source}"),
        None,
    )
    .await;
    assert!(
        body(response).await.contains("/reviewer/job"),
        "the job link"
    );
    // Cancel, then the ended job page: the page states, the save and discard forms, no findings.
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/cancel", job_path(&rig)),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let progress = wait_done(&rig.manager).await;
    assert_eq!(progress.state, "cancelled", "{progress:?}");
    let response = router_request(&rig.app, &rig.auth[0], &job_path(&rig), None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = body(response).await;
    assert!(text.contains("cancelled"), "{text}");
    assert!(text.contains("PDF page 1"), "{text}");
    assert!(text.contains("reviewer/job/save"), "{text}");
    assert!(text.contains("reviewer/job/discard"), "{text}");
    assert!(
        !text.contains("reviewer/job/cancel"),
        "no cancel form: {text}"
    );
    assert!(!text.contains(FINDINGS_MARKER), "no findings text: {text}");
    assert!(
        !text.contains("http-equiv=\"refresh\""),
        "no refresh when ended: {text}"
    );
}

/// Save stores one report and redirects to the review screen, which announces it after checking
/// the database; a hand-made link claims nothing, and the job page says no job exists after.
#[tokio::test]
async fn save_stores_the_report_with_a_notice_on_the_review_screen() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig().await;
    let source = rig.source;
    let job_id = start_job(&rig).await;
    let progress = wait_done(&rig.manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert_eq!(progress.done, 2);
    assert_eq!(rig.hub.requests().len(), 2);
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/save", job_path(&rig)),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        location.starts_with(&format!("/admin/materials/sources/{source}/review?report=")),
        "{location}"
    );
    let report: i64 = location.rsplit('=').next().unwrap().parse().unwrap();
    assert!(report > 0);
    assert_eq!(report_count(&rig.store, source).await, 1);
    assert_eq!(suggestion_count(&rig.store, source).await, 2);
    assert_eq!(job_rows(&rig.store).await, 0, "the rows go with the save");
    assert!(rig.manager.progress().await.unwrap().is_none());
    // The review screen announces the stored report (checked against the database).
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{source}/review?report={report}"),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let page = body(response).await;
    assert!(
        page.contains(&format!("suggestion report #{report} with 2 issue(s)")),
        "{page}"
    );
    // A hand-made link must not claim a save that did not happen.
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{source}/review?report=999"),
        None,
    )
    .await;
    assert!(!body(response).await.contains("suggestion report #999"));
    // The job page now says no job exists.
    let response = router_request(&rig.app, &rig.auth[0], &job_path(&rig), None).await;
    assert!(body(response).await.contains("No review job exists"));
}

/// A send without the no-exclusion confirmation on a source without exclusions is refused and no
/// row is written.
#[tokio::test]
async fn send_without_the_exclusion_confirmation_is_refused() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig().await;
    let hash = preview_hash(&rig, "confirmed=yes").await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &send_path(&rig),
        Some(send_form(&hash, &pages_field(&rig.pages), false)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let page = body(response).await;
    assert!(
        page.contains("No exclusion is recorded for this source: confirm that every page image is sent as it is"),
        "{page}"
    );
    assert_eq!(job_rows(&rig.store).await, 0, "no row is written");
    assert_eq!(rig.hub.requests().len(), 0, "nothing was sent");
}

/// A stale binding hash (the settings or the key changed after the preview) re-renders the
/// preview with the fixed message and nothing is sent.
#[tokio::test]
async fn a_stale_binding_hash_re_renders_the_preview_and_sends_nothing() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig().await;
    let hash = preview_hash(&rig, "confirmed=yes").await;
    // The settings change after the preview.
    let valid = settings::validate(
        "mistral",
        &format!("https://{HOST}:{}", rig.hub.addr.port()),
        "another-model",
    )
    .unwrap();
    rig.store
        .run(move |db| settings::Settings::save(db, 1, &valid))
        .await
        .unwrap();
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &send_path(&rig),
        Some(send_form(&hash, &pages_field(&rig.pages), true)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let page = body(response).await;
    assert!(page.contains("changed since the preview"), "{page}");
    // The re-rendered preview carries a fresh hash (the owner sees the fresh preview).
    let fresh = page
        .split("name=\"hash\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    assert_ne!(fresh, hash, "the re-rendered hash is fresh");
    assert_eq!(job_rows(&rig.store).await, 0);
    assert_eq!(rig.hub.requests().len(), 0);
    // The key rotation changes the binding too.
    let hash = preview_hash(&rig, "confirmed=yes").await;
    rig.store.secrets().write(OTHER_KEY.as_bytes()).unwrap();
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &send_path(&rig),
        Some(send_form(&hash, &pages_field(&rig.pages), true)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body(response).await.contains("changed since the preview"));
    assert_eq!(job_rows(&rig.store).await, 0);
    assert_eq!(rig.hub.requests().len(), 0);
}

/// A page id of another source in this source's selection is refused, on GET and POST.
#[tokio::test]
async fn wrong_source_pages_are_refused() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig().await;
    let (bundle2, pdf2) = bundle_fixture(rig.dir.path(), "routes-two");
    let other = rig.store.import_source(&bundle2, &pdf2).await.unwrap();
    let other_page = page_ids(&rig.store, other).await[0];
    let source = rig.source;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{source}/reviewer?confirmed=yes&pages={other_page}"),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let page = body(response).await;
    assert!(page.contains("outside the source"), "{page}");
    assert!(!page.contains("name=\"hash\""), "no preview: {page}");
    let hash = preview_hash(&rig, "confirmed=yes").await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &send_path(&rig),
        Some(send_form(
            &hash,
            &format!("{other_page},{}", pages_field(&rig.pages)),
            true,
        )),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(job_rows(&rig.store).await, 0, "no job for a foreign page");
    assert_eq!(rig.hub.requests().len(), 0);
}

/// A job id of another source, a stale id, or a wrong current id is refused under this source's
/// paths, and the other source's job page redirects to its own source.
#[tokio::test]
async fn wrong_source_and_stale_job_ids_are_refused() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig_with(stall).await;
    let (bundle2, pdf2) = bundle_fixture(rig.dir.path(), "routes-two");
    let other = rig.store.import_source(&bundle2, &pdf2).await.unwrap();
    // Start a job on the other source (it stalls, so it stays running).
    let other_rig_pages = page_ids(&rig.store, other).await;
    let hash = preview_hash_other(&rig, other, "confirmed=yes").await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{other}/reviewer/send"),
        Some(send_form(&hash, &pages_field(&other_rig_pages), true)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let job_id = rig.manager.progress().await.unwrap().unwrap().id;
    assert_eq!(rig.manager.progress().await.unwrap().unwrap().source, other);
    // This source's job page redirects to the job's own source.
    let response = router_request(&rig.app, &rig.auth[0], &job_path(&rig), None).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/admin/materials/sources/{other}/reviewer/job")
    );
    // The other source's job id under this source's paths is refused, and the job is unchanged.
    for action in ["cancel", "save", "discard"] {
        let response = router_request(
            &rig.app,
            &rig.auth[0],
            &format!("{}/{action}", job_path(&rig)),
            Some(job_form(job_id)),
        )
        .await;
        assert!(
            response.status().is_client_error(),
            "{action} with the other source's job id refused {}",
            response.status()
        );
    }
    let progress = rig.manager.progress().await.unwrap().unwrap();
    assert_eq!(progress.state, "running", "the job was not cancelled");
    assert_eq!(progress.id, job_id);
    assert_eq!(job_rows(&rig.store).await, 2);
    assert_eq!(report_count(&rig.store, other).await, 0);
    // Cancel and discard the job through its own source; a stale id is refused afterwards.
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{other}/reviewer/job/cancel"),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    wait_done(&rig.manager).await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{other}/reviewer/job/discard"),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(job_rows(&rig.store).await, 0);
    for action in ["cancel", "save", "discard"] {
        let response = router_request(
            &rig.app,
            &rig.auth[0],
            &format!("/admin/materials/sources/{other}/reviewer/job/{action}"),
            Some(job_form(job_id)),
        )
        .await;
        assert!(
            response.status().is_client_error(),
            "a stale job id is refused on {action}: {}",
            response.status()
        );
    }
}

/// A wrong id that is not the current job is refused: start another job, then cancel with the
/// old id.
#[tokio::test]
async fn a_wrong_current_job_id_is_refused() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig_with(stall).await;
    let first = start_job(&rig).await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/cancel", job_path(&rig)),
        Some(job_form(first)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    wait_done(&rig.manager).await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/discard", job_path(&rig)),
        Some(job_form(first)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let second = start_job(&rig).await;
    assert_ne!(second, first);
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/cancel", job_path(&rig)),
        Some(job_form(first)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(rig.manager.progress().await.unwrap().unwrap().id, second);
}

/// A second send while a job runs, or while an unsaved job exists, is refused with the fixed
/// message and a link to the job page.
#[tokio::test]
async fn a_second_send_while_a_job_runs_or_is_unsaved_is_refused_with_a_link() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig_with(stall).await;
    let job_id = start_job(&rig).await;
    // While the job runs.
    let hash = preview_hash(&rig, "confirmed=yes").await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &send_path(&rig),
        Some(send_form(&hash, &pages_field(&rig.pages), true)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let page = body(response).await;
    assert!(page.contains("A review job is already running."), "{page}");
    assert!(
        page.contains(&format!(
            "/admin/materials/sources/{}/reviewer/job",
            rig.source
        )),
        "the link to the job page: {page}"
    );
    assert_eq!(job_rows(&rig.store).await, 2, "still one job");
    // Cancel; the ended but unsaved job blocks the next send with its own message.
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/cancel", job_path(&rig)),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let progress = wait_done(&rig.manager).await;
    assert_eq!(progress.state, "cancelled");
    let hash = preview_hash(&rig, "confirmed=yes").await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &send_path(&rig),
        Some(send_form(&hash, &pages_field(&rig.pages), true)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let page = body(response).await;
    assert!(
        page.contains("Save or discard the previous review first."),
        "{page}"
    );
    assert!(page.contains("/reviewer/job"), "the link: {page}");
    assert_eq!(job_rows(&rig.store).await, 2, "still the one job");
    // Discard frees the slot; the job page says no job exists.
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/discard", job_path(&rig)),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(job_rows(&rig.store).await, 0);
    let response = router_request(&rig.app, &rig.auth[0], &job_path(&rig), None).await;
    assert!(body(response).await.contains("No review job exists"));
}

/// Two concurrent sends start at most one job.
#[tokio::test]
async fn two_concurrent_sends_start_at_most_one_job() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig_with(stall).await;
    let hash = preview_hash(&rig, "confirmed=yes").await;
    let form = send_form(&hash, &pages_field(&rig.pages), true);
    let path = send_path(&rig);
    let app2 = rig.app.clone();
    let auth2 = rig.auth[0].clone();
    let (first, second) = tokio::join!(
        router_request(&rig.app, &rig.auth[0], &path, Some(form.clone())),
        router_request(&app2, &auth2, &path, Some(form))
    );
    let statuses = [first.status(), second.status()];
    assert_eq!(
        statuses
            .iter()
            .filter(|status| status.as_u16() == StatusCode::SEE_OTHER.as_u16())
            .count(),
        1,
        "exactly one send started a job: {statuses:?}"
    );
    assert!(
        statuses
            .iter()
            .any(|status| status.as_u16() == StatusCode::UNPROCESSABLE_ENTITY.as_u16()),
        "the other send was refused: {statuses:?}"
    );
    assert_eq!(job_rows(&rig.store).await, 2, "one job, one row per page");
    assert_eq!(
        rig.manager.progress().await.unwrap().map(|p| p.done),
        Some(0)
    );
}

/// Cancel during a send, then save, keeps the succeeded pages: the report stores the one
/// succeeded page's issues.
#[tokio::test]
async fn cancel_during_a_send_then_save_keeps_the_succeeded_pages() {
    let _lock = crate::auth::test_resource_lock().await;
    // Page 1 gets a good reply, page 2 stalls.
    let rig = rig_with(|seen| {
        if requested_page(seen) == 1 {
            good_reply(seen)
        } else {
            stall(seen)
        }
    })
    .await;
    let job_id = start_job(&rig).await;
    // Wait until page 1 succeeded and page 2 is in flight, then cancel.
    let mut in_flight = false;
    for _ in 0..600 {
        let progress = rig.manager.progress().await.unwrap().unwrap();
        if progress.pages[0].page_state == "succeeded" && rig.hub.requests().len() >= 2 {
            in_flight = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        in_flight,
        "page 1 succeeded and page 2 was in flight before the cancel"
    );
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/cancel", job_path(&rig)),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let progress = wait_done(&rig.manager).await;
    assert_eq!(progress.state, "cancelled", "{progress:?}");
    assert_eq!(progress.pages[0].page_state, "succeeded");
    assert_eq!(progress.pages[1].page_state, "cancelled");
    // Save stores the succeeded page's report.
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/save", job_path(&rig)),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned();
    let report: i64 = location.rsplit('=').next().unwrap().parse().unwrap();
    assert!(report > 0, "a report was stored: {location}");
    assert_eq!(report_count(&rig.store, rig.source).await, 1);
    assert_eq!(
        suggestion_count(&rig.store, rig.source).await,
        1,
        "one page's issues"
    );
    assert_eq!(job_rows(&rig.store).await, 0);
}

/// No page shows the provider's error body: the fake provider answers 500 with a marker in the
/// body, every page fails with the fixed status message, and no response holds the marker. With
/// no succeeded page, save says no report was stored.
#[tokio::test]
async fn provider_error_bodies_never_reach_a_response() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig_with(|_| Reply::Full {
        status: 500,
        headers: vec![("content-type", "application/json".into())],
        body: format!(r#"{{"error":{{"message":"{ERROR_MARKER}"}}}}"#).into_bytes(),
    })
    .await;
    let job_id = start_job(&rig).await;
    let progress = wait_done(&rig.manager).await;
    // The job ran to the end (its own state); every page failed with the fixed status message.
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    for page in &progress.pages {
        assert_eq!(
            page.failure.as_deref(),
            Some("the provider failed (HTTP 5xx)"),
            "the fixed failure only: {page:?}"
        );
    }
    let (mut bodies, image_bytes) = route_bodies(&rig).await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/save", job_path(&rig)),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        location.ends_with("saved=none"),
        "no report was stored: {location}"
    );
    bodies.push(location.clone());
    // The review screen's notice for `saved=none` is neutral (the flag is forgeable by a
    // hand-made link, so it must not claim a save happened); `report=0` says nothing now.
    let saved_none = body(
        router_request(
            &rig.app,
            &rig.auth[0],
            &format!("/admin/materials/sources/{}/review?saved=none", rig.source),
            None,
        )
        .await,
    )
    .await;
    assert!(
        saved_none.contains("No suggestion report is attached to this notice."),
        "{saved_none}"
    );
    assert!(
        !saved_none.contains("stored no report"),
        "no save claim: {saved_none}"
    );
    let report_zero = body(
        router_request(
            &rig.app,
            &rig.auth[0],
            &format!("/admin/materials/sources/{}/review?report=0", rig.source),
            None,
        )
        .await,
    )
    .await;
    assert!(
        !report_zero.contains("stored no report"),
        "a hand-made report=0 claims nothing: {report_zero}"
    );
    bodies.push(saved_none);
    bodies.push(report_zero);
    assert_eq!(report_count(&rig.store, rig.source).await, 0);
    assert_eq!(job_rows(&rig.store).await, 0);
    for text in &bodies {
        assert!(
            !text.contains(ERROR_MARKER),
            "a provider error body leaked: {text}"
        );
        assert!(!text.contains(FINDINGS_MARKER), "findings leaked: {text}");
    }
    assert!(!contains(&image_bytes, ERROR_MARKER.as_bytes()));
}

/// No response body contains the API key or any 8-character substring of it.
#[tokio::test]
async fn no_response_contains_the_key_substrings() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig().await;
    let job_id = start_job(&rig).await;
    wait_done(&rig.manager).await;
    let (mut bodies, image_bytes) = route_bodies(&rig).await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/save", job_path(&rig)),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    bodies.push(
        response.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .to_owned(),
    );
    let report: i64 = bodies
        .last()
        .unwrap()
        .rsplit('=')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    bodies.push(
        body(
            router_request(
                &rig.app,
                &rig.auth[0],
                &format!(
                    "/admin/materials/sources/{}/review?report={report}",
                    rig.source
                ),
                None,
            )
            .await,
        )
        .await,
    );
    for text in &bodies {
        for piece in substrings8(KEY) {
            assert!(!text.contains(piece), "a response holds {piece:?}: {text}");
        }
    }
    for piece in substrings8(KEY) {
        assert!(
            !contains(&image_bytes, piece.as_bytes()),
            "the image body holds {piece:?}"
        );
    }
}

/// Oversized POST bodies are refused by the routers' body limits.
#[tokio::test]
async fn oversized_post_bodies_are_refused_by_the_body_limit() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig().await;
    // Over the send router's 16 KiB: a 20 KiB junk field.
    let mut form = send_form(&"0".repeat(64), "1", true);
    form.push(("junk".to_owned(), "x".repeat(20 * 1024)));
    let response = router_request(&rig.app, &rig.auth[0], &send_path(&rig), Some(form)).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    // Over the job routers' 1 KiB: a 2 KiB junk field.
    for action in ["cancel", "save", "discard"] {
        let mut form = job_form(1);
        form.push(("junk".to_owned(), "x".repeat(2 * 1024)));
        let response = router_request(
            &rig.app,
            &rig.auth[0],
            &format!("{}/{action}", job_path(&rig)),
            Some(form),
        )
        .await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE, "{action}");
    }
    assert_eq!(job_rows(&rig.store).await, 0, "nothing changed");
    assert_eq!(rig.hub.requests().len(), 0);
}

/// Model names and page labels are escaped on the pages.
#[tokio::test]
async fn model_names_and_page_labels_are_escaped_on_the_pages() {
    let _lock = crate::auth::test_resource_lock().await;
    let (_dir, store, auth, source, pages) = fixture_with_source().await;
    let (app, _manager) = app_with_manager(store.clone(), dummy_transport()).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    let model = "Bad<script>alert(1)</script>";
    configure(&store, hub.addr.port(), model).await;
    let first = pages[0];
    q(&store, move |db| {
        db.execute(
            "UPDATE source_pages SET printed_label=?1, revision=revision+1 WHERE id=?2",
            params!["<b>label</b>", first],
        )
    })
    .await;
    let response = router_request(
        &app,
        &auth[0],
        &format!("/admin/materials/sources/{source}/reviewer?confirmed=yes"),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let page = body(response).await;
    // Askama escapes to numeric character references.
    assert!(
        page.contains("Bad&#60;script&#62;alert(1)&#60;/script&#62;"),
        "the model name is escaped: {page}"
    );
    assert!(!page.contains("Bad<script>"), "{page}");
    assert!(
        page.contains("&#60;b&#62;label&#60;/b&#62;"),
        "the page label is escaped: {page}"
    );
    assert!(!page.contains("<b>label</b>"), "{page}");
}

/// The preview page of another source, for the wrong-source job tests.
async fn preview_hash_other(rig: &Rig, other: i64, query: &str) -> String {
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{other}/reviewer?{query}"),
        None,
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the other source's preview renders"
    );
    let page = body(response).await;
    page.split("name=\"hash\" value=\"")
        .nth(1)
        .unwrap_or_else(|| panic!("the Send form carries the hash: {page}"))
        .split('"')
        .next()
        .unwrap()
        .to_owned()
}

/// Revokes the owner's session, as a logout does.
async fn revoke_owner(store: &Store) {
    q(store, |db| {
        db.execute(
            "UPDATE auth_sessions SET state='revoked',payload=NULL WHERE account_id=1",
            [],
        )?;
        Ok(())
    })
    .await;
}

/// A session revoked while a send is held between the confirmation and the row insert refuses
/// the start inside the insert transaction: the response is 403, no row exists, nothing reached
/// the provider, and the control slot is free (no job ever ran).
#[tokio::test]
async fn a_session_revoked_during_a_held_send_refuses_the_start_with_nothing_written() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig_with(stall).await;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    rig.manager.arm_pre_insert_hold(job::Hold {
        entered: entered_tx,
        release: release_rx,
    });
    let hash = preview_hash(&rig, "confirmed=yes").await;
    let app = rig.app.clone();
    let auth = rig.auth[0].clone();
    let path = send_path(&rig);
    let form = send_form(&hash, &pages_field(&rig.pages), true);
    let request = tokio::spawn(async move { router_request(&app, &auth, &path, Some(form)).await });
    // The job task is held between the confirmation and the row insert.
    entered_rx.await.unwrap();
    revoke_owner(&rig.store).await;
    release_tx.send(()).unwrap();
    let response = request.await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "the recheck inside the insert transaction refuses the write"
    );
    assert_eq!(job_rows(&rig.store).await, 0, "no row was written");
    assert!(
        rig.hub.requests().is_empty(),
        "nothing reached the provider"
    );
    assert!(
        rig.manager.progress().await.unwrap().is_none(),
        "no job exists; the control slot is free"
    );
}

/// A session revoked while a save is held before its write transaction refuses the save inside
/// the `import_with` transaction: the response is 403, the job rows are unchanged and no report
/// or suggestion is stored.
#[tokio::test]
async fn a_session_revoked_during_a_held_save_refuses_the_save_with_nothing_written() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig().await;
    let job_id = start_job(&rig).await;
    let progress = wait_done(&rig.manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    rig.manager.arm_write_hold(job::Hold {
        entered: entered_tx,
        release: release_rx,
    });
    let app = rig.app.clone();
    let auth = rig.auth[0].clone();
    let path = format!("{}/save", job_path(&rig));
    let form = job_form(job_id);
    let request = tokio::spawn(async move { router_request(&app, &auth, &path, Some(form)).await });
    entered_rx.await.unwrap();
    revoke_owner(&rig.store).await;
    release_tx.send(()).unwrap();
    let response = request.await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "the recheck inside the save transaction refuses the write"
    );
    assert_eq!(job_rows(&rig.store).await, 2, "the job rows are unchanged");
    assert_eq!(
        report_count(&rig.store, rig.source).await,
        0,
        "no report was stored"
    );
    assert_eq!(
        suggestion_count(&rig.store, rig.source).await,
        0,
        "no suggestion was stored"
    );
    let progress = rig.manager.progress().await.unwrap().unwrap();
    assert_eq!(progress.id, job_id, "the job is unchanged");
    assert_eq!(progress.state, "succeeded");
}

/// A session revoked while a discard is held before its write transaction refuses the discard
/// inside the delete transaction: the response is 403 and the job rows are unchanged.
#[tokio::test]
async fn a_session_revoked_during_a_held_discard_refuses_the_discard_with_nothing_written() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig().await;
    let job_id = start_job(&rig).await;
    let progress = wait_done(&rig.manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    rig.manager.arm_write_hold(job::Hold {
        entered: entered_tx,
        release: release_rx,
    });
    let app = rig.app.clone();
    let auth = rig.auth[0].clone();
    let path = format!("{}/discard", job_path(&rig));
    let form = job_form(job_id);
    let request = tokio::spawn(async move { router_request(&app, &auth, &path, Some(form)).await });
    entered_rx.await.unwrap();
    revoke_owner(&rig.store).await;
    release_tx.send(()).unwrap();
    let response = request.await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "the recheck inside the delete transaction refuses the write"
    );
    assert_eq!(job_rows(&rig.store).await, 2, "the job rows are unchanged");
    let progress = rig.manager.progress().await.unwrap().unwrap();
    assert_eq!(progress.id, job_id, "the job is unchanged");
    assert_eq!(progress.state, "succeeded");
}

/// Extends the imported source to `count` pages, cheaply: every page past the imported two
/// copies page 1's PNG and gets a matching entry in `prepared_json` and a page block in
/// `raw_json` (the import contract caps a bundle at 64 pages, so a larger source is extended
/// directly in the test store).
async fn extend_source_to(store: &Store, source: i64, count: usize) {
    let (png, prepared, raw) = q(store, move |db| {
        let png: Vec<u8> = db.query_row(
            "SELECT png FROM source_pages WHERE source_id=?1 AND pdf_page=1",
            [source],
            |row| row.get(0),
        )?;
        let prepared: Vec<u8> = db.query_row(
            "SELECT prepared_json FROM sources WHERE id=?1",
            [source],
            |row| row.get(0),
        )?;
        let raw: Vec<u8> = db.query_row(
            "SELECT raw_json FROM sources WHERE id=?1",
            [source],
            |row| row.get(0),
        )?;
        Ok((
            png,
            String::from_utf8(prepared).unwrap(),
            String::from_utf8(raw).unwrap(),
        ))
    })
    .await;
    let mut prepared: Value = serde_json::from_str(&prepared).unwrap();
    let mut raw: Value = serde_json::from_str(&raw).unwrap();
    let page_entry = prepared["pages"][0].clone();
    let block = raw["children"][0].clone();
    for pdf_page in 3..=count {
        let mut entry = page_entry.clone();
        entry["pdf_page"] = json!(pdf_page);
        prepared
            .as_object_mut()
            .unwrap()
            .get_mut("pages")
            .unwrap()
            .as_array_mut()
            .unwrap()
            .push(entry);
        let mut node = block.clone();
        let index = pdf_page - 1;
        node["id"] = json!(format!("/page/{index}/Page/0"));
        node["children"][0]["id"] = json!(format!("/page/{index}/Text/1"));
        raw.as_object_mut()
            .unwrap()
            .get_mut("children")
            .unwrap()
            .as_array_mut()
            .unwrap()
            .push(node);
    }
    let prepared = prepared.to_string();
    let raw = raw.to_string();
    q(store, move |db| {
        // The imported source is finalized; its immutability triggers are dropped here only, in
        // this test store, so the extra pages can be inserted directly.
        db.execute_batch(
            "DROP TRIGGER pages_finalized_insert; DROP TRIGGER sources_finalized_update; \
             DROP TRIGGER source_suggestion_bounds_source_update;",
        )?;
        let png: &[u8] = &png;
        for pdf_page in 3..=count {
            db.execute(
                "INSERT INTO source_pages(source_id,pdf_page,png,printed_label,complete,revision)
                 VALUES(?1,?2,?3,'',0,1)",
                params![source, pdf_page, png],
            )?;
        }
        db.execute(
            "UPDATE sources SET prepared_json=?1, raw_json=?2 WHERE id=?3",
            params![prepared.as_bytes(), raw.as_bytes(), source],
        )?;
        Ok(())
    })
    .await;
}

/// A source with more than 200 incomplete pages gets a working preview of the first 200 (the
/// default batch), says how many incomplete pages exist, and offers a next-batch link that
/// selects the following ones. (An explicit selection over 200 is still refused — covered by
/// `preview_page_when_not_configured_and_the_selection_refusals`.)
#[tokio::test]
async fn a_large_source_previews_the_first_200_incomplete_pages_and_the_next_batch_link() {
    let _lock = crate::auth::test_resource_lock().await;
    let (dir, store, auth, _clock) = fixture_with_owner(1).await;
    let (bundle, pdf) = bundle_fixture(dir.path(), "many");
    let source = store.import_source(&bundle, &pdf).await.unwrap();
    extend_source_to(&store, source, 210).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    let (app, _manager) = app_with_manager(store.clone(), fake_transport(&hub)).await;
    configure(&store, hub.addr.port(), MODEL).await;
    // The default selection is the first 200 incomplete pages: the preview builds.
    let response = router_request(
        &app,
        &auth[0],
        &format!("/admin/materials/sources/{source}/reviewer?confirmed=yes"),
        None,
    )
    .await;
    let status = response.status();
    let page = body(response).await;
    assert_eq!(status, StatusCode::OK, "the first batch previews: {page}");
    assert!(page.contains("<strong>200 page(s)</strong>"), "{page}");
    assert!(page.contains("210 incomplete page(s)"), "{page}");
    assert!(page.contains("starting at the first"), "{page}");
    // The next-batch link: the next incomplete pages after the last selected one (PDF page 200).
    assert!(
        page.contains("reviewer?after=200&amp;confirmed=yes"),
        "the next-batch link: {page}"
    );
    // Following it (no `pages` field, so the default batch after PDF page 200) selects the rest.
    let response = router_request(
        &app,
        &auth[0],
        &format!("/admin/materials/sources/{source}/reviewer?confirmed=yes&after=200"),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let page = body(response).await;
    assert!(page.contains("<strong>10 page(s)</strong>"), "{page}");
    assert!(page.contains("after PDF page 200"), "{page}");
    assert!(!page.contains("Next batch"), "no further batch: {page}");
}

/// The one-at-a-time refusal links to the current job whatever its source: the job page of this
/// source redirects to the job's own source.
#[tokio::test]
async fn the_one_at_a_time_refusal_links_the_current_job_whatever_its_source() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig_with(stall).await;
    let (bundle2, pdf2) = bundle_fixture(rig.dir.path(), "routes-other-job");
    let other = rig.store.import_source(&bundle2, &pdf2).await.unwrap();
    let other_pages = page_ids(&rig.store, other).await;
    let hash = preview_hash_other(&rig, other, "confirmed=yes").await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("/admin/materials/sources/{other}/reviewer/send"),
        Some(send_form(&hash, &pages_field(&other_pages), true)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    // A send on this source is refused (the other source's job runs), and the refusal links to
    // this source's job page.
    let hash = preview_hash(&rig, "confirmed=yes").await;
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &send_path(&rig),
        Some(send_form(&hash, &pages_field(&rig.pages), true)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let page = body(response).await;
    assert!(page.contains("A review job is already running."), "{page}");
    assert!(
        page.contains(&format!(
            "/admin/materials/sources/{}/reviewer/job",
            rig.source
        )),
        "the link to the current job whatever its source: {page}"
    );
    assert_eq!(job_rows(&rig.store).await, 2);
}

/// A `running` row with no live task behind it (stuck) shows the discard form and no refresh on
/// the job page, and the discard settles and deletes the orphaned row.
#[tokio::test]
async fn a_stuck_running_row_shows_the_discard_form_and_discards() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig_with(stall).await;
    let source = rig.source;
    let pages = rig.pages.clone();
    let job_id = q(&rig.store, move |db| {
        let id: i64 = db.query_row(
            "UPDATE source_review_job_ids SET last_id=last_id+1 WHERE singleton=1 RETURNING last_id",
            [],
            |row| row.get(0),
        )?;
        let (bundle_hash, pdf_hash): (String, String) = db.query_row(
            "SELECT bundle_hash,pdf_hash FROM sources WHERE id=?1",
            [source],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let now: i64 = db.query_row("SELECT mimik_auth_now()", [], |row| row.get(0))?;
        for (index, page_id) in pages.iter().enumerate() {
            let pdf_page = i64::try_from(index).unwrap() + 1;
            db.execute(
                "INSERT INTO source_review_jobs
                 (id,source_id,binding_hash,bundle_hash,pdf_hash,endpoint,requested_model,state,created_at,started_at,page_id,pdf_page,payload_hash,page_state)
                 VALUES(?1,?2,?3,?4,?5,'https://provider.example','model','running',?6,?6,?7,?8,?9,'pending')",
                params![
                    id,
                    source,
                    "0".repeat(64),
                    bundle_hash,
                    pdf_hash,
                    now,
                    page_id,
                    pdf_page,
                    "0".repeat(64)
                ],
            )?;
        }
        Ok(id)
    })
    .await;
    // The job page: `running`, but no live task — the discard form, no cancel form, no refresh.
    let response = router_request(&rig.app, &rig.auth[0], &job_path(&rig), None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = body(response).await;
    assert!(text.contains("running"), "{text}");
    assert!(
        text.contains("reviewer/job/discard"),
        "the discard form: {text}"
    );
    assert!(
        !text.contains("reviewer/job/cancel"),
        "no cancel form: {text}"
    );
    assert!(
        !text.contains("http-equiv=\"refresh\""),
        "no refresh: {text}"
    );
    assert!(text.contains("No job task is behind this row"), "{text}");
    // The discard settles and deletes the orphaned row.
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/discard", job_path(&rig)),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(job_rows(&rig.store).await, 0);
    assert!(rig.manager.progress().await.unwrap().is_none());
}

/// While the settle is held between its row update and its slot clear, the job page does not
/// show the stuck view: the progress and the liveness are read together under the manager's
/// control lock (`progress_with_liveness`), so the finishing job shows its ended state with
/// the save and discard forms, not the discard-only stuck view.
#[tokio::test]
async fn a_job_held_mid_settle_does_not_show_the_stuck_view_on_the_job_page() {
    let _lock = crate::auth::test_resource_lock().await;
    let rig = rig().await;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    rig.manager.arm_settle_hold(job::Hold {
        entered: entered_tx,
        release: release_rx,
    });
    let job_id = start_job(&rig).await;
    // The job finishes; the settle parks between its row update and the slot clear.
    entered_rx.await.unwrap();
    // The job page while the hold is set: the ended state, the save and discard forms, no stuck
    // view, no cancel form, no refresh.
    let response = router_request(&rig.app, &rig.auth[0], &job_path(&rig), None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = body(response).await;
    assert!(text.contains("succeeded"), "{text}");
    assert!(text.contains("reviewer/job/save"), "the save form: {text}");
    assert!(
        text.contains("reviewer/job/discard"),
        "the discard form: {text}"
    );
    assert!(
        !text.contains("reviewer/job/cancel"),
        "no cancel form: {text}"
    );
    assert!(
        !text.contains("No job task is behind this row"),
        "no stuck view: {text}"
    );
    assert!(
        !text.contains("http-equiv=\"refresh\""),
        "no refresh: {text}"
    );
    release_tx.send(()).unwrap();
    let progress = wait_done(&rig.manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert_eq!(progress.id, job_id);
    let response = router_request(
        &rig.app,
        &rig.auth[0],
        &format!("{}/discard", job_path(&rig)),
        Some(job_form(job_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(job_rows(&rig.store).await, 0);
}
