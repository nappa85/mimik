//! The send path's tests (docs/api-reviewer-plan.md, slice (b) part 1): the page payload, the
//! binding hash, the job and the report. They reuse the fake HTTPS provider of the transport
//! tests, the bundle/import helpers of `tests/support/source_fixture.rs` (the fixture below is
//! the same shape with a `Picture` unit and a second page) and a synthetic source with
//! exclusions. The key is a dummy; no real provider is contacted and no environment key is
//! read.
use super::{
    Provider, ReviewError, Reviewer, binding,
    job::{self, Manager},
    key, payload, settings,
};
use crate::Store;
use crate::assistant::download::fake_hub::{FakeHub, Reply, Seen};
use crate::assistant::download::https::{AddressPolicy, Https, ProxyMode, Roots, Transport};
use crate::sources::region;
use crate::sources::{PageSummary, UnitReview};
use base64::Engine;
use rusqlite::params;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const KEY: &str = "dummy-key-sendpath-0123456789abcdef";
const MODEL: &str = "reviewer-send-model";
const HOST: &str = "provider.example";
/// The embedded image data of the fixture's `Picture` unit.
const PICTURE_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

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

fn png_bytes(width: u32, height: u32, row_byte: impl Fn(u32) -> u8) -> Vec<u8> {
    let mut pixels = vec![0; (width * height * 3) as usize];
    for y in 0..height {
        let byte = row_byte(y);
        for x in 0..width {
            let start = ((y * width + x) * 3) as usize;
            pixels[start] = byte;
            pixels[start + 1] = byte;
            pixels[start + 2] = byte;
        }
    }
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&pixels)
            .unwrap();
    }
    bytes
}

fn picture_html() -> String {
    format!(
        r#"<figure><img src="data:image/png;base64,{PICTURE_B64}" alt="armour"/><figcaption>Armour grades</figcaption></figure>"#
    )
}

/// A two-page synthetic source: page 1 has a `Text` unit and a `Picture` unit carrying
/// embedded image data, page 2 has one `Text` unit. With `big`, page 1's PNG is 4000x3000
/// (12,000,000 pixels, at the import bound) on a 400x300 point page. With `outside_group`,
/// page 1 also has a `Group` node whose polygon starts 5 points left of the 200x300 point page.
fn bundle_fixture(root: &Path, big: bool, outside_group: bool) -> (PathBuf, PathBuf) {
    use lopdf::{Document, Object, Stream, dictionary};
    let bundle = root.join("bundle");
    std::fs::create_dir(&bundle).unwrap();
    let pdf = root.join("original.pdf");
    let (width, height, points) = if big {
        (4000, 3000, (400.0, 300.0))
    } else {
        (20, 30, (200.0, 300.0))
    };
    let mut document = Document::with_version("1.5");
    let pages = document.new_object_id();
    let mut kids = Vec::new();
    for media in [points, (200.0, 300.0)] {
        let content = document.add_object(Stream::new(dictionary! {}, Vec::new()));
        let page = document.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages,
            "MediaBox" => vec![0.into(), 0.into(), media.0.into(), media.1.into()],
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

    let page_one_png = png_bytes(width, height, |_| 255);
    let page_two_png = png_bytes(20, 30, |_| 255);
    std::fs::write(bundle.join("page-1.png"), &page_one_png).unwrap();
    std::fs::write(bundle.join("page-2.png"), &page_two_png).unwrap();

    let text_polygon = json!([[10, 10], [100, 10], [100, 40], [10, 40]]);
    let picture_polygon = json!([[10, 50], [100, 50], [100, 90], [10, 90]]);
    let group_polygon = json!([[-5, 10], [100, 10], [100, 40], [-5, 40]]);
    let text_html = "<p>Strength capacity +8</p>";
    let mut page_one_children = json!([
        {"id":"/page/0/Text/1","block_type":"Text","polygon":text_polygon,"html":text_html,"children":null},
        {"id":"/page/0/Picture/2","block_type":"Picture","polygon":picture_polygon,"html":picture_html(),"children":null}
    ]);
    if outside_group {
        page_one_children.as_array_mut().unwrap().push(json!({
            "id":"/page/0/Group/3","block_type":"Group","polygon":group_polygon,"html":"<p>grouped</p>","children":null
        }));
    }
    let raw = json!({"children":[
        {"id":"/page/0/Page/0","block_type":"Page","polygon":[[0,0],[points.0,0],[points.0,points.1],[0,points.1]],"html":"","children":page_one_children},
        {"id":"/page/1/Page/0","block_type":"Page","polygon":[[0,0],[200,0],[200,300],[0,300]],"html":"","children":[
            {"id":"/page/1/Text/1","block_type":"Text","polygon":[[10,10],[100,10],[100,40],[10,40]],"html":"<p>Second page text</p>","children":null}
        ]}
    ]});
    let raw = serde_json::to_vec(&raw).unwrap();
    std::fs::write(bundle.join("source.json"), &raw).unwrap();
    let manifest = json!({
        "contract_version":1,"source_id":"synthetic-reviewer","title":"Synthetic reviewer source",
        "system_id":"mork-borg","edition":"reviewer-fixture","language":"en",
        "source_sha256":hash(&std::fs::read(&pdf).unwrap()),"extraction_sha256":hash(&raw),
        "extractor":{"name":"fixture","version":"1","settings":{}},
        "renderer":{"name":"fixture","version":"1","settings":{}},
        "pages":[
            {"pdf_page":1,"width_points":points.0,"height_points":points.1,"image_sha256":hash(&page_one_png),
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

/// A store with the fixture source imported; returns the store, the source id and the page row
/// ids in page order.
async fn store_with_source(dir: &Path, big: bool) -> (Store, i64, Vec<i64>) {
    store_with_source_variant(dir, big, false).await
}

/// [`store_with_source`], with the fixture's extra out-of-page `Group` node on page 1.
async fn store_with_source_outside_group(dir: &Path) -> (Store, i64, Vec<i64>) {
    store_with_source_variant(dir, false, true).await
}

async fn store_with_source_variant(
    dir: &Path,
    big: bool,
    outside_group: bool,
) -> (Store, i64, Vec<i64>) {
    let (bundle, pdf) = bundle_fixture(dir, big, outside_group);
    let store = Store::open(&dir.join("send.sqlite3")).unwrap();
    let source = store.import_source(&bundle, &pdf).await.unwrap();
    let pages = store
        .sources()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.id == source)
        .unwrap()
        .pages
        .into_iter()
        .map(|PageSummary { id, .. }| id)
        .collect::<Vec<_>>();
    (store, source, pages)
}

/// Saves the reviewer settings pointing at the fake provider and writes the dummy key.
async fn configure(store: &Store, port: u16) {
    store.secrets().write(KEY.as_bytes()).unwrap();
    let valid = settings::validate("mistral", &format!("https://{HOST}:{port}"), MODEL).unwrap();
    store
        .run(move |db| settings::Settings::save(db, 1, &valid))
        .await
        .unwrap();
}

/// A reviewer over the fake provider's transport, like the transport tests build it.
fn test_reviewer(hub: &FakeHub) -> Reviewer {
    reviewer_with(hub, MODEL, hub.addr.port())
}

/// A reviewer over the fake provider's transport with an explicit model and base-URL port.
fn reviewer_with(hub: &FakeHub, model: &str, port: u16) -> Reviewer {
    let mut overrides = HashMap::new();
    overrides.insert(HOST.to_owned(), hub.addr);
    let transport = Transport {
        roots: Roots::Only(vec![hub.ca.clone()]),
        addresses: AddressPolicy::Any,
        lookup: None,
        overrides,
        proxy: ProxyMode::Direct,
        connect_timeout: Duration::from_secs(5),
        read_timeout: None,
        user_agent: "mimik-reviewer-send-test".to_owned(),
    };
    Reviewer::new(
        Provider::Mistral,
        &format!("https://{HOST}:{port}"),
        KEY,
        model,
        Https::new(&transport).unwrap(),
    )
    .unwrap()
}

/// A mutable exclusion lookup for the tests: the source's exclusion boxes by PDF page.
struct TestExclusions(Mutex<BTreeMap<i64, Vec<region::ExclusionBox>>>);

impl binding::SourceExclusions for TestExclusions {
    fn of(
        &self,
        _db: &rusqlite::Connection,
        _source: i64,
    ) -> Result<BTreeMap<i64, Vec<region::ExclusionBox>>, crate::AppError> {
        Ok(self.0.lock().unwrap().clone())
    }
}

/// An exclusion lookup that reports the boxes only once a job page has succeeded: the
/// exclusion "changes" mid-job, after page 1 is done and before page 2 is rebuilt.
struct AfterFirstSuccess(BTreeMap<i64, Vec<region::ExclusionBox>>);

impl binding::SourceExclusions for AfterFirstSuccess {
    fn of(
        &self,
        db: &rusqlite::Connection,
        _source: i64,
    ) -> Result<BTreeMap<i64, Vec<region::ExclusionBox>>, crate::AppError> {
        let succeeded: i64 = db.query_row(
            "SELECT count(*) FROM source_review_jobs WHERE page_state='succeeded'",
            [],
            |row| row.get(0),
        )?;
        Ok(if succeeded > 0 {
            self.0.clone()
        } else {
            BTreeMap::new()
        })
    }
}

fn no_exclusions() -> Arc<TestExclusions> {
    Arc::new(TestExclusions(Mutex::new(BTreeMap::new())))
}

/// The no-op write recheck the backend's own tests pass into the manager's writes (the routes
/// pass the session recheck).
fn noop_recheck() -> job::WriteRecheck {
    Arc::new(|_| Ok(()))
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

/// A good chat reply for the requested page, citing that page's text unit.
fn good_reply(seen: &Seen) -> Reply {
    let page = requested_page(seen);
    let findings = json!({
        "summary": format!("Page {page} reviewed."),
        "issues": [{
            "block_id": block_of(page),
            "kind": "mis_extraction",
            "description": format!("Page {page}: the capacity reads +8 instead of +3."),
            "suggested_correction": "+3",
        }],
        "needs_visual_review": false,
    });
    chat_reply(&findings.to_string(), "reviewer-job-model")
}

fn chat_reply(text: &str, model: &str) -> Reply {
    Reply::json(&chat_body(text, model))
}

/// The chat-completion reply body carrying `text` as the answer and `model` as the reply's
/// model name.
fn chat_body(text: &str, model: &str) -> String {
    json!({
        "id": "chatcmpl-send", "object": "chat.completion", "created": 0, "model": model,
        "choices": [{"index": 0, "message": {"role": "assistant",
            "content": [{"type": "text", "text": text}]}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18},
    })
    .to_string()
}

/// A good chat reply for the requested page, naming `model` as the reply's model.
fn good_reply_with_model(seen: &Seen, model: &str) -> Reply {
    let page = requested_page(seen);
    let findings = json!({
        "summary": format!("Page {page} reviewed."),
        "issues": [{
            "block_id": block_of(page),
            "kind": "mis_extraction",
            "description": format!("Page {page}: the capacity reads +8 instead of +3."),
            "suggested_correction": "+3",
        }],
        "needs_visual_review": false,
    });
    chat_reply(&findings.to_string(), model)
}

/// Waits until the job is not running any more and returns its progress.
async fn wait_done(manager: &Manager) -> job::JobProgress {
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

/// Runs one plain SQLite query on the store's connection and unwraps it.
async fn q<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(&mut rusqlite::Connection) -> Result<T, rusqlite::Error> + Send + 'static,
) -> T {
    store.run(move |db| Ok(f(db)?)).await.unwrap()
}

async fn payload_of(store: &Store, source: i64, page_id: i64) -> payload::PagePayload {
    let exclusions: Arc<dyn binding::SourceExclusions> = no_exclusions();
    payload::page_payload(store, source, page_id, Provider::Mistral, &exclusions)
        .await
        .unwrap()
}

/// A group node whose polygon extends slightly past the page still builds a payload when the
/// page has no exclusion boxes (the polygon check is skipped entirely then); with boxes the
/// coordinates are clamped to the page instead of refusing the node.
#[tokio::test]
async fn a_polygon_slightly_outside_the_page_builds_a_payload() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source_outside_group(dir.path()).await;
    // No exclusions: the polygon check is skipped entirely, the node is sent, the payload
    // builds (before the fix this failed the whole payload on the out-of-page coordinate).
    let payload = payload_of(&store, source, pages[0]).await;
    assert!(
        payload.units_json.contains("/page/0/Group/3"),
        "{}",
        payload.units_json
    );
    assert_eq!(
        payload.hash,
        payload::payload_hash(&payload.image, &payload.units_json)
    );
    // With an exclusion box elsewhere on the page, the same polygon is clamped to the page
    // (not refused), and the box below it does not cover it.
    let boxed: Arc<dyn binding::SourceExclusions> = Arc::new(TestExclusions(Mutex::new(
        BTreeMap::from([(1, vec![[10.0, 50.0, 100.0, 90.0]])]),
    )));
    let with_box = payload::page_payload(&store, source, pages[0], Provider::Mistral, &boxed)
        .await
        .unwrap();
    assert!(
        with_box.units_json.contains("/page/0/Group/3"),
        "{}",
        with_box.units_json
    );
}

async fn preview_of(
    store: &Store,
    source: i64,
    pages: &[i64],
    exclusions: Arc<dyn binding::SourceExclusions>,
    confirmed: bool,
) -> Result<binding::Preview, crate::AppError> {
    let key_identity = key::key_identity(store).await.unwrap().unwrap();
    binding::preview(store, &key_identity, source, pages, &exclusions, confirmed).await
}

async fn confirm_of(
    store: &Store,
    key_identity: &key::KeyIdentity,
    source: i64,
    pages: &[i64],
    hash: &str,
    exclusions: Arc<dyn binding::SourceExclusions>,
) -> Result<binding::Preview, crate::AppError> {
    binding::confirm(store, key_identity, source, pages, hash, &exclusions, true).await
}

// --------------------------------------------------------------------------- payload

#[tokio::test]
async fn payload_strips_picture_data_and_is_revision_one_only() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let first_page = pages[0];
    let payload = payload_of(&store, source, first_page).await;
    // The picture's image data is in neither the unit JSON nor its html.
    assert!(
        !payload.units_json.contains(PICTURE_B64),
        "the payload carries image data"
    );
    assert!(
        !payload.units_json.contains("base64,"),
        "{}",
        payload.units_json
    );
    let units: Value = serde_json::from_str(&payload.units_json).unwrap();
    let picture = &units["extracted_page"]["children"][1];
    assert_eq!(picture["block_type"], "Picture");
    assert!(!picture["html"].as_str().unwrap().contains(PICTURE_B64));
    assert!(picture["html"].as_str().unwrap().contains("Armour grades"));
    // The text unit is sent as it is.
    assert_eq!(
        units["extracted_page"]["children"][0]["html"],
        "<p>Strength capacity +8</p>"
    );
    assert_eq!(payload.pdf_page, 1);
    // The hash is over exactly the bytes that go out.
    assert_eq!(
        payload.hash,
        payload::payload_hash(&payload.image, &payload.units_json)
    );

    // An owner edit to a unit (revision 2, corrected) does not change the payload.
    let unit_id: i64 = q(&store, move |db| {
        db.query_row(
            "SELECT id FROM source_units WHERE page_id=?1 AND block_id='/page/0/Text/1'",
            [first_page],
            |row| row.get(0),
        )
    })
    .await;
    store
        .review_source_unit(
            first_page,
            unit_id,
            UnitReview {
                revision: 1,
                state: "corrected".into(),
                correction: "Owner's correction".into(),
                actor: "owner".into(),
                rationale: "Owner rationale".into(),
            },
        )
        .await
        .unwrap();
    let rebuilt = payload_of(&store, source, first_page).await;
    assert_eq!(
        rebuilt.hash, payload.hash,
        "an owner edit must not change the payload"
    );
    // A rejected unit is still sent.
    store
        .review_source_unit(
            first_page,
            unit_id,
            UnitReview {
                revision: 2,
                state: "rejected".into(),
                correction: String::new(),
                actor: "owner".into(),
                rationale: "Owner rationale".into(),
            },
        )
        .await
        .unwrap();
    let rebuilt = payload_of(&store, source, first_page).await;
    assert_eq!(rebuilt.hash, payload.hash, "a rejected unit is still sent");
}

#[tokio::test]
async fn payload_downscales_the_image_to_the_provider_bound() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), true).await;
    let payload = payload_of(&store, source, pages[0]).await;
    let reader = png::Decoder::new(std::io::Cursor::new(&payload.image))
        .read_info()
        .unwrap();
    let info = reader.info().clone();
    assert!(
        u64::from(info.width) * u64::from(info.height)
            <= u64::from(Provider::Mistral.image_max_pixels()),
        "{}x{} exceeds the pixel bound",
        info.width,
        info.height
    );
    assert!(info.width < 4000, "the image was not downscaled");
    assert!(payload.image.len() <= Provider::Mistral.image_max_bytes());
    // The stored image itself is at the import bound and passes validation.
    assert_eq!(4000_u64 * 3000_u64, 12_000_000);
}

#[tokio::test]
async fn exclusions_are_blacked_out_of_the_image_and_removed_from_the_units() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    // The box covers the Picture unit's polygon [10,50]-[100,90] on a 200x300 point page
    // rendered at 20x30 pixels.
    let exclusions: Arc<dyn binding::SourceExclusions> = Arc::new(TestExclusions(Mutex::new(
        BTreeMap::from([(1, vec![[10.0, 50.0, 100.0, 90.0]])]),
    )));
    let first_page = pages[0];
    let payload = payload::page_payload(&store, source, first_page, Provider::Mistral, &exclusions)
        .await
        .unwrap();
    // The excluded unit is removed from the payload's JSON.
    assert!(
        !payload.units_json.contains("/page/0/Picture/2"),
        "{}",
        payload.units_json
    );
    assert!(payload.units_json.contains("/page/0/Text/1"));
    // The excluded region is black in the image: box [10,50,100,90] of 200x300 points maps to
    // pixels x in [1,10), y in [5,9) of the 20x30 image.
    let mut reader = png::Decoder::new(std::io::Cursor::new(&payload.image))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    reader.next_frame(&mut pixels).unwrap();
    let pixel = |x: usize, y: usize| &pixels[(y * 20 + x) * 3..(y * 20 + x) * 3 + 3];
    assert_eq!(pixel(5, 7), &[0, 0, 0], "the excluded region is black");
    assert_eq!(pixel(0, 0), &[255, 255, 255], "the rest is untouched");
    assert_eq!(pixel(15, 25), &[255, 255, 255]);
    // Without exclusions the Picture unit is sent (stripped).
    let plain = payload_of(&store, source, first_page).await;
    assert!(plain.units_json.contains("/page/0/Picture/2"));
    assert_ne!(plain.hash, payload.hash);
}

#[tokio::test]
async fn a_source_without_exclusions_needs_the_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    configure(&store, 443).await;
    let missing = preview_of(&store, source, &pages, no_exclusions(), false).await;
    let error = missing.unwrap_err().to_string();
    assert!(error.contains("No exclusion is recorded"), "{error}");
    assert!(!error.contains(KEY));
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    assert_eq!(preview.page_count, 2);
    assert!(preview.text_bytes > 0 && preview.image_bytes > 0);
    // With exclusions recorded, no confirmation is needed.
    let exclusions: Arc<dyn binding::SourceExclusions> = Arc::new(TestExclusions(Mutex::new(
        BTreeMap::from([(1, vec![[10.0, 50.0, 100.0, 90.0]])]),
    )));
    let preview = preview_of(&store, source, &pages, exclusions.clone(), false)
        .await
        .unwrap();
    assert_eq!(preview.page_count, 2);
    // The preview keeps only hashes and sizes: the excluded unit is gone from the page's
    // payload, rebuilt on demand from the rows.
    let rebuilt = payload::page_payload(
        &store,
        source,
        preview.pages[0].page_id,
        Provider::Mistral,
        &exclusions,
    )
    .await
    .unwrap();
    assert!(!rebuilt.units_json.contains("/page/0/Picture/2"));
    assert_eq!(rebuilt.hash, preview.pages[0].hash);
}

// --------------------------------------------------------------------------- binding

#[tokio::test]
async fn confirm_rebuilds_and_refuses_every_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    configure(&store, 443).await;
    let exclusions = no_exclusions();
    let preview = preview_of(&store, source, &pages, exclusions.clone(), true)
        .await
        .unwrap();
    let key_identity = key::key_identity(&store).await.unwrap().unwrap();

    // The round trip holds.
    let confirmed = confirm_of(
        &store,
        &key_identity,
        source,
        &pages,
        &preview.hash,
        exclusions.clone(),
    )
    .await
    .unwrap();
    assert_eq!(confirmed.hash, preview.hash);
    // The default selection is the first batch of the pages that are not complete.
    let default = store
        .run(move |db| binding::default_pages(db, source, 0))
        .await
        .unwrap();
    assert_eq!(default.pages, pages);
    assert_eq!(default.incomplete_total, 2);
    assert!(!default.has_more);

    // A wrong hash is refused.
    let wrong = confirm_of(
        &store,
        &key_identity,
        source,
        &pages,
        "0000000000000000000000000000000000000000000000000000000000000000",
        exclusions.clone(),
    )
    .await;
    assert!(wrong.is_err(), "a wrong hash must be refused");

    // A changed setting is refused.
    let other = settings::validate("mistral", "https://api.mistral.ai", "other-model").unwrap();
    store
        .run(move |db| settings::Settings::save(db, 1, &other))
        .await
        .unwrap();
    let refused = confirm_of(
        &store,
        &key_identity,
        source,
        &pages,
        &preview.hash,
        exclusions.clone(),
    )
    .await;
    assert!(refused.is_err(), "a changed setting must be refused");
    configure(&store, 443).await;

    // A changed exclusion set is refused.
    let changed: Arc<dyn binding::SourceExclusions> = Arc::new(TestExclusions(Mutex::new(
        BTreeMap::from([(1, vec![[10.0, 50.0, 100.0, 90.0]])]),
    )));
    let refused = confirm_of(
        &store,
        &key_identity,
        source,
        &pages,
        &preview.hash,
        changed,
    )
    .await;
    assert!(refused.is_err(), "a changed exclusion set must be refused");
}

#[tokio::test]
async fn confirm_ignores_owner_edits_but_refuses_a_changed_key() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    configure(&store, 443).await;
    let exclusions = no_exclusions();
    let key_identity = key::key_identity(&store).await.unwrap().unwrap();
    let first_page = pages[0];

    // An owner edit to a unit does not change the binding (revision 1 is sent).
    let before_edit = preview_of(&store, source, &pages, exclusions.clone(), true)
        .await
        .unwrap();
    let unit_id: i64 = q(&store, move |db| {
        db.query_row(
            "SELECT id FROM source_units WHERE page_id=?1 AND block_id='/page/0/Text/1'",
            [first_page],
            |row| row.get(0),
        )
    })
    .await;
    store
        .review_source_unit(
            first_page,
            unit_id,
            UnitReview {
                revision: 1,
                state: "corrected".into(),
                correction: "Owner's correction".into(),
                actor: "owner".into(),
                rationale: "Owner rationale".into(),
            },
        )
        .await
        .unwrap();
    let after_edit = preview_of(&store, source, &pages, exclusions.clone(), true)
        .await
        .unwrap();
    assert_eq!(
        after_edit.hash, before_edit.hash,
        "an owner edit must not change the payload hash"
    );
    let confirmed = confirm_of(
        &store,
        &key_identity,
        source,
        &pages,
        &before_edit.hash,
        exclusions.clone(),
    )
    .await
    .unwrap();
    assert_eq!(confirmed.hash, before_edit.hash);

    // A changed key is refused (last: replacing the key file changes its identity for good):
    // confirming with the key file's new identity no longer matches the preview's hash.
    store
        .secrets()
        .write(b"another-dummy-key-not-a-secret-9876543210")
        .unwrap();
    let new_identity = key::key_identity(&store).await.unwrap().unwrap();
    assert_ne!(new_identity, key_identity);
    let refused = confirm_of(
        &store,
        &new_identity,
        source,
        &pages,
        &before_edit.hash,
        exclusions,
    )
    .await;
    assert!(refused.is_err(), "a changed key must be refused");
}

// --------------------------------------------------------------------------- transport additions

/// A 429 with `Retry-After` is reported with the asked wait, so the job can honour it within the
/// page budget; the fixed status message is unchanged.
#[tokio::test]
async fn attempt_reports_the_retry_after_of_a_429() {
    let hub = FakeHub::start(&[HOST], |_| Reply::Full {
        status: 429,
        headers: vec![
            ("content-type", "application/json".into()),
            ("retry-after", "2".into()),
        ],
        body: br#"{"error":{"message":"slow down"}}"#.to_vec(),
    })
    .await;
    let reviewer = test_reviewer(&hub);
    let image = super::TEST_PAGE_PNG.to_vec();
    let attempt = reviewer
        .attempt(Duration::from_secs(10), &image, "{}")
        .await;
    assert_eq!(attempt.reply.unwrap_err(), ReviewError::Status(429));
    assert_eq!(attempt.retry_after, Some(Duration::from_secs(2)));
    assert_eq!(hub.requests().len(), 1);
    // A 401 stays a fixed message with no wait.
    hub.respond(|_| Reply::status(401));
    let attempt = reviewer
        .attempt(Duration::from_secs(10), &image, "{}")
        .await;
    let error = attempt.reply.unwrap_err();
    assert_eq!(error, ReviewError::Status(401));
    assert_eq!(
        error.to_string(),
        "the provider rejected the API key (HTTP 401/403)"
    );
    assert_eq!(attempt.retry_after, None);
}

// --------------------------------------------------------------------------- job

/// Starts a job on both pages over the fake provider and waits for it.
async fn run_job_over_hub(
    store: &Store,
    source: i64,
    pages: Vec<i64>,
    exclusions: Arc<TestExclusions>,
    reviewer: Reviewer,
) -> (Manager, i64) {
    let manager = Manager::with_exclusions(store.clone(), exclusions)
        .await
        .unwrap();
    let preview = preview_of(store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let job_id = manager
        .start_with_reviewer(
            reviewer,
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    (manager, job_id)
}

#[tokio::test]
async fn job_runs_pages_in_order_and_saves_one_v2_report() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages.clone(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert_eq!(progress.done, 2);
    assert!(
        progress.pages.iter().all(|p| p.page_state == "succeeded"),
        "{progress:?}"
    );
    // Pages ran in order, one request per page.
    let requests = hub.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requested_page(&requests[0]), 1);
    assert_eq!(requested_page(&requests[1]), 2);
    // The stored rows carry the findings, the model the reply named and the usage.
    let (findings, model, usage): (String, Option<String>, Option<String>) = q(&store, move |db| {
        db.query_row(
            "SELECT findings,returned_model,usage FROM source_review_jobs WHERE id=?1 AND pdf_page=1",
            [job_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, Option<String>>(2)?)),
        )
    })
    .await;
    let findings: Value = serde_json::from_str(&findings).unwrap();
    assert_eq!(findings["issues"][0]["action"], "correction");
    assert_eq!(findings["issues"][0]["block_id"], "/page/0/Text/1");
    assert_eq!(model.as_deref(), Some("reviewer-job-model"));
    let usage: Value = serde_json::from_str(&usage.unwrap()).unwrap();
    assert_eq!(usage["total_tokens"], 18);
    assert!(
        usage.get("cost").is_none(),
        "only integers are stored: {usage}"
    );

    // Saving builds one v2 report of the succeeded pages and deletes the rows.
    let summary = manager
        .save(job_id, noop_recheck())
        .await
        .unwrap()
        .expect("a report is saved");
    assert_eq!(summary.counts.get("correction"), Some(&2));
    assert!(!summary.repeat);
    let report: (String, i64, String, String) = q(&store, move |db| {
        db.query_row(
            "SELECT origin,schema_version,binding,created_at FROM source_suggestion_reports WHERE source_id=?1",
            [source],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?)),
        )
    })
    .await;
    assert_eq!(report.0, format!("reviewer:{MODEL}"));
    assert_eq!(report.1, 2);
    assert_eq!(report.2, "bundle");
    // The report's suggestions carry the bundle hash and the report id.
    let suggestions: (i64, i64) = q(&store, move |db| {
        let mut query = db
            .prepare("SELECT count(*),count(DISTINCT report_id) FROM source_suggestions WHERE source_id=?1")
            .unwrap();
        query.query_row([source], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
    })
    .await;
    assert_eq!(suggestions, (2, 1), "two suggestions of one report");
    // The rows are gone.
    assert!(manager.progress().await.unwrap().is_none());
    // No key substring in the report, the suggestions or any stored text.
    let stored = q(&store, move |db| {
            let mut out = String::new();
            let mut query = db
                .prepare("SELECT origin||'|'||COALESCE(rationale,'')||'|'||COALESCE(suggested_text,'') FROM source_suggestions WHERE source_id=?1")
                .unwrap();
            let rows = query.query_map([source], |row| row.get::<_, String>(0)).unwrap();
            for row in rows {
                out.push_str(&row.unwrap());
            }
            let mut query = db
                .prepare("SELECT origin FROM source_suggestion_reports WHERE source_id=?1")
                .unwrap();
            let rows = query.query_map([source], |row| row.get::<_, String>(0)).unwrap();
            for row in rows {
                out.push_str(&row.unwrap());
            }
            Ok(out)
    })
    .await;
    for piece in substrings8(KEY) {
        assert!(!stored.contains(piece), "the report holds {piece:?}");
    }
}

#[tokio::test]
async fn only_one_job_runs_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    // The first job stalls on its first page and stays running.
    let hub = FakeHub::start(&[HOST], |_| Reply::Stall {
        status: 200,
        headers: vec![("content-type", "application/json".into())],
        first: b"{\"partial\"".to_vec(),
        declared: None,
    })
    .await;
    configure(&store, hub.addr.port()).await;
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages.clone(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    // Wait until the first page is running.
    for _ in 0..600 {
        if let Some(progress) = manager.progress().await.unwrap()
            && progress.pages.iter().any(|p| p.page_state == "running")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A second job is refused while one runs.
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let refused = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await;
    let error = refused.unwrap_err().to_string();
    assert!(error.contains("already running"), "{error}");
    // Cancel, wait for the end, discard the cancelled job's rows, then a new job can start.
    assert!(manager.cancel(job_id).await);
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "cancelled");
    assert!(
        progress.pages.iter().all(|p| p.page_state == "cancelled"),
        "{progress:?}"
    );
    manager.discard(job_id, noop_recheck()).await.unwrap();
    hub.respond(good_reply);
    let (_manager2, job_id2) = run_job_over_hub(
        &store,
        source,
        pages.clone(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded");
    assert_eq!(progress.id, job_id2);
}

#[tokio::test]
async fn cancel_during_a_page_keeps_nothing_and_saves_no_report() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], |_| Reply::Stall {
        status: 200,
        headers: vec![("content-type", "application/json".into())],
        first: b"{\"partial\"".to_vec(),
        declared: None,
    })
    .await;
    configure(&store, hub.addr.port()).await;
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages.clone(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    for _ in 0..600 {
        if let Some(progress) = manager.progress().await.unwrap()
            && progress.pages.iter().any(|p| p.page_state == "running")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(manager.cancel(job_id).await);
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "cancelled", "{progress:?}");
    assert!(
        progress.pages.iter().all(|p| p.page_state == "cancelled"),
        "{progress:?}"
    );
    // No page succeeded: saving stores no report and deletes the rows.
    let saved = manager.save(job_id, noop_recheck()).await.unwrap();
    assert!(saved.is_none(), "no succeeded page, no report");
    assert!(manager.progress().await.unwrap().is_none());
    let reports: i64 = q(&store, move |db| {
        db.query_row(
            "SELECT count(*) FROM source_suggestion_reports WHERE source_id=?1",
            [source],
            |row| row.get(0),
        )
    })
    .await;
    assert_eq!(reports, 0);
}

#[tokio::test]
async fn a_429_with_retry_after_is_retried_once_within_the_page() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let calls = Arc::new(Mutex::new(0_usize));
    let hub = FakeHub::start(&[HOST], {
        let calls = calls.clone();
        move |seen| {
            let mut count = calls.lock().unwrap();
            *count += 1;
            if *count == 1 {
                Reply::Full {
                    status: 429,
                    headers: vec![
                        ("content-type", "application/json".into()),
                        ("retry-after", "1".into()),
                    ],
                    body: br#"{"error":{"message":"rate limited"}}"#.to_vec(),
                }
            } else {
                good_reply(seen)
            }
        }
    })
    .await;
    configure(&store, hub.addr.port()).await;
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages[..1].to_vec(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert_eq!(progress.pages[0].page_state, "succeeded");
    assert_eq!(*calls.lock().unwrap(), 2, "one retry on the 429");
    assert_eq!(hub.requests().len(), 2);
    manager.discard(job_id, noop_recheck()).await.unwrap();
    assert!(manager.progress().await.unwrap().is_none());
}

#[tokio::test]
async fn other_failures_fail_the_page_with_the_fixed_message() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], |_| Reply::Full {
        status: 401,
        headers: vec![("content-type", "application/json".into())],
        body: format!(r#"{{"error":{{"message":"bad key {KEY}; provider secret"}}}}"#).into_bytes(),
    })
    .await;
    configure(&store, hub.addr.port()).await;
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages.clone(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    let progress = wait_done(&manager).await;
    assert_eq!(
        progress.state, "succeeded",
        "the job ran to its end: {progress:?}"
    );
    for page in &progress.pages {
        assert_eq!(page.page_state, "failed");
        assert_eq!(
            page.failure.as_deref(),
            Some("the provider rejected the API key (HTTP 401/403)"),
            "{page:?}"
        );
    }
    // No key substring in any job row.
    let rows = q(&store, move |db| {
            let mut out = String::new();
            let mut query = db
                .prepare("SELECT COALESCE(binding_hash,'')||COALESCE(reason,'')||COALESCE(failure,'')||COALESCE(findings,'')||COALESCE(returned_model,'')||COALESCE(usage,'') FROM source_review_jobs WHERE id=?1")
                .unwrap();
            let rows = query.query_map([job_id], |row| row.get::<_, String>(0)).unwrap();
            for row in rows {
                out.push_str(&row.unwrap());
            }
            Ok(out)
    })
    .await;
    for piece in substrings8(KEY) {
        assert!(!rows.contains(piece), "a job row holds {piece:?}");
    }
    assert!(
        !rows.contains("provider secret"),
        "the provider body is never stored: {rows}"
    );
    // Nothing succeeded: no report, rows deleted on save.
    assert!(
        manager
            .save(job_id, noop_recheck())
            .await
            .unwrap()
            .is_none()
    );
    assert!(manager.progress().await.unwrap().is_none());
}

#[tokio::test]
async fn the_issue_cap_fails_the_later_pages_with_report_full() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let calls = Arc::new(Mutex::new(0_usize));
    let hub = FakeHub::start(&[HOST], {
        let calls = calls.clone();
        move |seen| {
            let page = requested_page(seen);
            let mut count = calls.lock().unwrap();
            *count += 1;
            let issues = if page == 1 {
                (0..5000)
                    .map(|index| {
                        json!({
                            "block_id": block_of(1), "kind": "k",
                            "description": format!("issue {index}"),
                            "suggested_correction": null,
                        })
                    })
                    .collect::<Vec<_>>()
            } else {
                vec![json!({
                    "block_id": block_of(2), "kind": "k",
                    "description": "one more", "suggested_correction": null,
                })]
            };
            let findings = json!({
                "summary": format!("Page {page}."),
                "issues": issues,
                "needs_visual_review": false,
            });
            chat_reply(&findings.to_string(), "reviewer-job-model")
        }
    })
    .await;
    configure(&store, hub.addr.port()).await;
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages.clone(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    let progress = wait_done(&manager).await;
    assert_eq!(progress.pages[0].page_state, "succeeded", "{progress:?}");
    assert_eq!(progress.pages[1].page_state, "failed");
    assert_eq!(
        progress.pages[1].failure.as_deref(),
        Some(job::REPORT_FULL),
        "{progress:?}"
    );
    // Saving keeps the succeeded page's 5,000 issues (the cap is 5,000, not below it).
    let summary = manager.save(job_id, noop_recheck()).await.unwrap().unwrap();
    assert_eq!(summary.counts.get("note"), Some(&5000));
}

#[tokio::test]
async fn an_exclusion_change_mid_job_fails_that_page_only() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    // The exclusion on page 2 appears only once a page has succeeded, so the preview and
    // page 1's rebuild see none and page 2's rebuild sees it.
    let exclusions: Arc<dyn binding::SourceExclusions> = Arc::new(AfterFirstSuccess(
        BTreeMap::from([(2, vec![[10.0, 10.0, 100.0, 40.0]])]),
    ));
    let manager = Manager::with_exclusions(store.clone(), exclusions.clone())
        .await
        .unwrap();
    let preview = preview_of(&store, source, &pages, exclusions.clone(), true)
        .await
        .unwrap();
    let _job_id = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    let progress = wait_done(&manager).await;
    assert_eq!(progress.pages[0].page_state, "succeeded", "{progress:?}");
    assert_eq!(progress.pages[1].page_state, "failed");
    assert_eq!(
        progress.pages[1].failure.as_deref(),
        Some(job::PAGE_CHANGED),
        "{progress:?}"
    );
    // Only one request went out (page 1); the changed page was never sent.
    assert_eq!(hub.requests().len(), 1);
}

#[tokio::test]
async fn startup_marks_a_running_job_interrupted_and_keeps_its_succeeded_pages() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    configure(&store, 443).await;
    // A job that was running when the process stopped: one succeeded page, one running.
    let exclusions = no_exclusions();
    let preview = preview_of(&store, source, &pages, exclusions.clone(), true)
        .await
        .unwrap();
    let job_id = store
        .run({
            let rows = preview
                .pages
                .iter()
                .map(|page| (page.page_id, page.pdf_page, page.hash.clone()))
                .collect::<Vec<_>>();
            let binding_hash = preview.hash.clone();
            let endpoint = format!("https://{HOST}:443");
            let requested_model = MODEL.to_owned();
            move |db| {
                let tx = db.transaction()?;
                let now: i64 = tx.query_row("SELECT mimik_auth_now()", [], |row| row.get(0))?;
                let id = job::next_job_id(&tx)?;
                let (bundle_hash, pdf_hash) = payload::source_hashes(&tx, source)?;
                for (index, (page_id, pdf_page, hash)) in rows.iter().enumerate() {
                    let (state, findings) = if index == 0 {
                        (
                            "succeeded",
                            Some(
                                json!({
                                    "summary": "Page 1 reviewed.",
                                    "needs_visual_review": false,
                                    "issues": [{
                                        "block_id": "/page/0/Text/1", "kind": "mis_extraction",
                                        "description": "The capacity reads +8 instead of +3.",
                                        "suggested_correction": "+3", "action": "correction",
                                    }],
                                })
                                .to_string(),
                            ),
                        )
                    } else {
                        ("running", None)
                    };
                    tx.execute(
                        "INSERT INTO source_review_jobs
                         (id,source_id,binding_hash,bundle_hash,pdf_hash,endpoint,requested_model,state,created_at,started_at,page_id,pdf_page,payload_hash,page_state,findings)
                         VALUES(?1,?2,?3,?4,?5,?6,?7,'running',?8,?8,?9,?10,?11,?12,?13)",
                        params![
                            id,
                            source,
                            binding_hash,
                            bundle_hash,
                            pdf_hash,
                            endpoint,
                            requested_model,
                            now,
                            page_id,
                            pdf_page,
                            hash,
                            state,
                            findings
                        ],
                    )?;
                }
                tx.commit()?;
                Ok(id)
            }
        })
        .await
        .unwrap();
    // Startup: a new manager marks it interrupted.
    let manager = Manager::with_exclusions(store.clone(), no_exclusions())
        .await
        .unwrap();
    let progress = manager.progress().await.unwrap().unwrap();
    assert_eq!(progress.state, "interrupted", "{progress:?}");
    assert_eq!(progress.reason.as_deref(), Some(job::INTERRUPTED));
    assert_eq!(progress.pages[0].page_state, "succeeded");
    // The pages that never finished are cancelled in the same transaction, not left
    // pending or running.
    assert_eq!(progress.pages[1].page_state, "cancelled");
    // Its succeeded page can still be saved as a report.
    let summary = manager.save(job_id, noop_recheck()).await.unwrap().unwrap();
    assert_eq!(summary.counts.get("correction"), Some(&1));
    let origin: String = q(&store, move |db| {
        db.query_row(
            "SELECT origin FROM source_suggestion_reports WHERE source_id=?1",
            [source],
            |row| row.get(0),
        )
    })
    .await;
    assert_eq!(origin, format!("reviewer:{MODEL}"));
    assert!(manager.progress().await.unwrap().is_none());
}

/// The `artifact_sha256` of a saved job report holds `page-N.payload` entries: check it through
/// the report `save` builds (`job::prepare_report` from the rows).
#[tokio::test]
async fn a_saved_report_names_its_page_payload_hashes() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let expected = preview
        .pages
        .iter()
        .map(|page| (page.pdf_page, page.hash.clone()))
        .collect::<BTreeMap<_, _>>();
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages.clone(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    wait_done(&manager).await;
    // The rows are still there until save; build the report from them exactly as `save` does.
    let report = store
        .run(move |db| job::prepare_report(db, job_id))
        .await
        .unwrap()
        .expect("the report is built")
        .1;
    assert_eq!(report.schema_version, 2);
    assert_eq!(report.state, "model_suggestions_not_verified");
    assert!(report.tool.is_none());
    assert!(report.endpoint.is_some() && report.requested_model.is_some());
    let artifacts = report.artifact_sha256.unwrap();
    assert_eq!(artifacts.len(), 2);
    for (pdf_page, hash) in &expected {
        assert_eq!(artifacts[&format!("page-{pdf_page}.payload")], *hash);
    }
    manager.discard(job_id, noop_recheck()).await.unwrap();
}

/// The image the request carries is the payload's (downscaled) image, exactly once as base64.
#[tokio::test]
async fn the_request_carries_the_payload_image_and_units() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    let (manager, _job_id) = run_job_over_hub(
        &store,
        source,
        pages[..1].to_vec(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    wait_done(&manager).await;
    let payload = payload_of(&store, source, pages[0]).await;
    let request = &hub.requests()[0];
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    let text = body["messages"][1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["type"] == "text")
        .unwrap()["text"]
        .as_str()
        .unwrap();
    assert_eq!(
        text, payload.units_json,
        "the units go out exactly as built"
    );
    let image = &body["messages"][1]["content"][1]["image_url"]["url"]
        .as_str()
        .unwrap();
    let expected = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&payload.image)
    );
    assert_eq!(image, &expected, "the downscaled payload image goes out");
    // The key is only in the auth header.
    assert_eq!(
        request
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap(),
        format!("Bearer {KEY}")
    );
    for (name, value) in &request.headers {
        if name.as_str() != "authorization" {
            assert!(
                !value.to_str().unwrap_or("").contains(KEY),
                "{name} carries the key"
            );
        }
    }
}

// --------------------------------------------------------------------------- regression tests
// (coordinator's diff read, slice (b) part 1b): each test below failed before its fix.

/// A reply citing a non-unit block id (the page node's own id) with a correction text becomes a
/// note, not a correction: only an id that resolves to an extracted revision-1 unit can be a
/// correction, so the page still succeeds and its second, unit-cited issue is the correction.
#[tokio::test]
async fn a_correction_on_a_non_unit_block_id_becomes_a_note_and_the_page_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], |seen| {
        let page = requested_page(seen);
        let findings = json!({
            "summary": format!("Page {page} reviewed."),
            "issues": [
                {
                    "block_id": "/page/0/Page/0", "kind": "layout",
                    "description": "The page header sits too low.",
                    "suggested_correction": "Move the header up.",
                },
                {
                    "block_id": block_of(page), "kind": "mis_extraction",
                    "description": "The capacity reads +8 instead of +3.",
                    "suggested_correction": "+3",
                },
            ],
            "needs_visual_review": false,
        });
        chat_reply(&findings.to_string(), "reviewer-job-model")
    })
    .await;
    configure(&store, hub.addr.port()).await;
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages[..1].to_vec(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert_eq!(
        progress.pages[0].page_state, "succeeded",
        "the page-node issue must not fail the page: {progress:?}"
    );
    let findings: String = q(&store, move |db| {
        db.query_row(
            "SELECT findings FROM source_review_jobs WHERE id=?1 AND pdf_page=1",
            [job_id],
            |r| r.get(0),
        )
    })
    .await;
    let findings: Value = serde_json::from_str(&findings).unwrap();
    assert_eq!(findings["issues"][0]["block_id"], "/page/0/Page/0");
    assert_eq!(findings["issues"][0]["action"], "note", "{findings}");
    assert_eq!(findings["issues"][1]["block_id"], "/page/0/Text/1");
    assert_eq!(findings["issues"][1]["action"], "correction", "{findings}");
    // The saved report counts one note and one correction.
    let summary = manager
        .save(job_id, noop_recheck())
        .await
        .unwrap()
        .expect("the page succeeded, so a report is saved");
    assert_eq!(summary.counts.get("note"), Some(&1));
    assert_eq!(summary.counts.get("correction"), Some(&1));
}

/// Pages selected in reverse order still run in page order and save: the preview, the start,
/// the mid-job recheck and the save all use one canonical order (by PDF page).
#[tokio::test]
async fn pages_selected_in_reverse_order_run_in_page_order_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    // A page outside the source and a duplicate are still refused.
    let outside = preview_of(&store, source, &[pages[0], 999_999], no_exclusions(), true).await;
    assert!(outside.is_err(), "a page outside the source is refused");
    let duplicate = preview_of(&store, source, &[pages[0], pages[0]], no_exclusions(), true).await;
    assert!(duplicate.is_err(), "a duplicate page is refused");
    // The reversed selection.
    let reversed: Vec<i64> = pages.iter().rev().copied().collect();
    let manager = Manager::with_exclusions(store.clone(), no_exclusions())
        .await
        .unwrap();
    let preview = preview_of(&store, source, &reversed, no_exclusions(), true)
        .await
        .unwrap();
    assert_eq!(preview.page_count, 2);
    assert_eq!(
        preview
            .pages
            .iter()
            .map(|page| page.pdf_page)
            .collect::<Vec<_>>(),
        vec![1, 2],
        "the preview lists the selected pages in page order whatever the caller's order"
    );
    let job_id = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &reversed,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert!(
        progress
            .pages
            .iter()
            .all(|page| page.page_state == "succeeded"),
        "{progress:?}"
    );
    // The pages ran in page order, one request each.
    let requests = hub.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requested_page(&requests[0]), 1);
    assert_eq!(requested_page(&requests[1]), 2);
    // And the job saves.
    let summary = manager
        .save(job_id, noop_recheck())
        .await
        .unwrap()
        .expect("the reversed selection saves");
    assert_eq!(summary.counts.get("correction"), Some(&2));
    assert!(manager.progress().await.unwrap().is_none());
}

/// A job whose page work panics ends failed with the fixed reason, its pages are settled, and
/// the manager's slot is released: a new job can start once the rows are gone.
#[tokio::test]
async fn a_panicking_job_ends_failed_and_a_new_job_can_start() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    // The panic flag is this manager's own, so a parallel job test cannot consume it.
    let manager = Manager::panicking(store.clone(), no_exclusions())
        .await
        .unwrap();
    let job_id = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "failed", "{progress:?}");
    assert_eq!(
        progress.reason.as_deref(),
        Some(job::PANICKED),
        "{progress:?}"
    );
    assert!(
        progress
            .pages
            .iter()
            .all(|page| page.page_state == "cancelled"),
        "{progress:?}"
    );
    // No request went out for the panicked page.
    assert!(hub.requests().is_empty());
    // The rows go, then the slot is free: a new job starts on the same manager and runs.
    manager.discard(job_id, noop_recheck()).await.unwrap();
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let job_id2 = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert_eq!(progress.id, job_id2);
    manager.discard(job_id2, noop_recheck()).await.unwrap();
}

/// `start` refuses while any job's rows still exist — not only while a task runs: a finished
/// but unsaved job is not orphaned behind a new one ("save or discard the previous review
/// first").
#[tokio::test]
async fn start_refuses_while_a_finished_unsaved_job_still_has_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages.clone(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    // The finished job's rows are still there: a new start is refused.
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let refused = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await;
    let error = refused.unwrap_err().to_string();
    assert!(error.contains("previous review"), "{error}");
    // Saving the previous review frees the start again.
    manager.save(job_id, noop_recheck()).await.unwrap();
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let job_id2 = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert_eq!(progress.id, job_id2);
    manager.discard(job_id2, noop_recheck()).await.unwrap();
}

/// The key rotating and the settings changing after a job do not lose its succeeded pages:
/// the save still works and the report names the job's own model and endpoint.
#[tokio::test]
async fn a_rotated_key_and_changed_settings_do_not_lose_the_succeeded_pages() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    let port = hub.addr.port();
    configure(&store, port).await;
    // The base URL as the settings row stores it (a parsed URL, so with its path).
    let expected_endpoint: String = q(&store, |db| {
        db.query_row(
            "SELECT base_url FROM reviewer_settings WHERE id=1",
            [],
            |row| row.get(0),
        )
    })
    .await;
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages.clone(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    // The key rotates and the settings change after the job finished.
    store
        .secrets()
        .write(b"another-dummy-key-not-a-secret-9876543210")
        .unwrap();
    let other =
        settings::validate("mistral", &format!("https://{HOST}:4443"), "other-model").unwrap();
    store
        .run(move |db| settings::Settings::save(db, 1, &other))
        .await
        .unwrap();
    // The job's rows carry the endpoint and model it started with, not the new settings.
    let (endpoint, requested_model): (String, String) = q(&store, move |db| {
        db.query_row(
            "SELECT endpoint,requested_model FROM source_review_jobs WHERE id=?1 LIMIT 1",
            [job_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
    })
    .await;
    assert_eq!(endpoint, expected_endpoint);
    assert_eq!(requested_model, MODEL);
    // The report `save` builds names the job's endpoint and model, not the new settings.
    let report = store
        .run(move |db| job::prepare_report(db, job_id))
        .await
        .unwrap()
        .expect("the report is built");
    assert_eq!(
        report.1.endpoint.as_deref(),
        Some(expected_endpoint.as_str())
    );
    assert_eq!(report.1.requested_model.as_deref(), Some(MODEL));
    // Saving still works, and the report's origin names the job's model, not the new one.
    let summary = manager
        .save(job_id, noop_recheck())
        .await
        .unwrap()
        .expect("the report is saved after the key rotated");
    assert_eq!(summary.counts.get("correction"), Some(&2));
    let origin: String = q(&store, move |db| {
        db.query_row(
            "SELECT origin FROM source_suggestion_reports WHERE source_id=?1",
            [source],
            |row| row.get(0),
        )
    })
    .await;
    assert_eq!(
        origin,
        format!("reviewer:{MODEL}"),
        "not the new settings' model"
    );
    assert!(manager.progress().await.unwrap().is_none());
}

// --------------------------------------------------------------------------- part 1c regression tests
// (the independent review's findings): each test below failed before its fix.

/// A large page selection does not hold the store lock while its images are prepared: only the
/// rows are read under the lock, the preparation runs off it (one blocking job under the region
/// permit, held here through the test hook), so another task's `Store::run` completes while the
/// preparation is in progress.
#[tokio::test]
async fn a_large_selection_does_not_hold_the_store_lock_while_preparing_images() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), true).await;
    configure(&store, 443).await;
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    store.arm_prepare_hold(payload::PrepareHold {
        entered: entered_tx,
        release: release_rx,
    });
    let key_identity = key::key_identity(&store).await.unwrap().unwrap();
    let store2 = store.clone();
    let exclusions: Arc<dyn binding::SourceExclusions> = no_exclusions();
    let preview_task = tokio::spawn(async move {
        binding::preview(&store2, &key_identity, source, &pages, &exclusions, true).await
    });
    // The preparation has started and is held now (the receiving end runs on a blocking
    // thread so this test's runtime stays free).
    let entered =
        tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(60)))
            .await
            .unwrap();
    assert!(entered.is_ok(), "the preparation did not start in time");
    // While the preparation is held, the store lock is free: another task's Store::run
    // completes (before the fix the preparation ran under the lock and this timed out).
    let ran = tokio::time::timeout(
        Duration::from_secs(60),
        store.run(|db| {
            Ok(db.query_row("SELECT count(*) FROM source_pages", [], |r| {
                r.get::<_, i64>(0)
            })?)
        }),
    )
    .await;
    release_tx.send(()).unwrap();
    assert!(
        ran.is_ok(),
        "Store::run was blocked behind the held image preparation"
    );
    let preview = preview_task.await.unwrap().unwrap();
    assert_eq!(preview.page_count, 2);
    assert!(preview.text_bytes > 0 && preview.image_bytes > 0);
}

/// A job whose rows are `running` with no task behind them (a `start` future dropped before the
/// task spawned left them so) can be discarded — its id is not the one in the control slot, so
/// the row is an orphan — and a new job can start on the same manager afterwards.
#[tokio::test]
async fn an_orphaned_running_job_can_be_discarded_and_a_new_job_can_start() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    let manager = Manager::with_exclusions(store.clone(), no_exclusions())
        .await
        .unwrap();
    // The rows of a job whose caller was dropped before the task ran: running, pages pending,
    // control slot empty.
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let job_id = store
        .run({
            let rows = preview
                .pages
                .iter()
                .map(|page| (page.page_id, page.pdf_page, page.hash.clone()))
                .collect::<Vec<_>>();
            let binding_hash = preview.hash.clone();
            let endpoint = format!("https://{HOST}:443");
            let requested_model = MODEL.to_owned();
            move |db| {
                let tx = db.transaction()?;
                let now: i64 = tx.query_row("SELECT mimik_auth_now()", [], |row| row.get(0))?;
                let id = job::next_job_id(&tx)?;
                let (bundle_hash, pdf_hash) = payload::source_hashes(&tx, source)?;
                for (page_id, pdf_page, hash) in &rows {
                    tx.execute(
                        "INSERT INTO source_review_jobs
                         (id,source_id,binding_hash,bundle_hash,pdf_hash,endpoint,requested_model,state,created_at,started_at,page_id,pdf_page,payload_hash,page_state)
                         VALUES(?1,?2,?3,?4,?5,?6,?7,'running',?8,?8,?9,?10,?11,'pending')",
                        params![
                            id,
                            source,
                            binding_hash,
                            bundle_hash,
                            pdf_hash,
                            endpoint,
                            requested_model,
                            now,
                            page_id,
                            pdf_page,
                            hash
                        ],
                    )?;
                }
                tx.commit()?;
                Ok(id)
            }
        })
        .await
        .unwrap();
    let progress = manager.progress().await.unwrap().unwrap();
    assert_eq!(progress.state, "running", "{progress:?}");
    assert!(progress.pages.iter().all(|p| p.page_state == "pending"));
    // Discard accepts the orphaned running row (no task is behind it) and deletes it.
    manager.discard(job_id, noop_recheck()).await.unwrap();
    assert!(manager.progress().await.unwrap().is_none());
    // A new job can start on the same manager and runs to its end.
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let job_id2 = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert_eq!(progress.id, job_id2);
    assert!(job_id2 > job_id, "job ids are never reused after a delete");
    manager.discard(job_id2, noop_recheck()).await.unwrap();
}

/// Saving twice cannot store two reports: the report's `created_at` — and so its digest — comes
/// from the rows' stored `created_at`, not the wall clock, and the rows are deleted in the same
/// transaction as the report's insert, so the second import of the same job's report is a
/// repeat, not a second report.
#[tokio::test]
async fn saving_twice_cannot_store_two_reports() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages.clone(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    // Pin the rows' created_at to a distinctive value: the report's created_at must follow the
    // rows, not the current time (before the fix it was the wall clock).
    q(&store, move |db| {
        db.execute(
            "UPDATE source_review_jobs SET created_at=?1 WHERE id=?2",
            params![1_234_567_890_i64, job_id],
        )
    })
    .await;
    let (report_source, report, digest) = store
        .run(move |db| job::prepare_report(db, job_id))
        .await
        .unwrap()
        .expect("the report is built");
    assert_eq!(report.created_at, "2009-02-13T23:31:30Z");
    // A first import of the job's report (as a save whose row delete never ran) stores it.
    let first = store
        .run(move |db| crate::sources::reports::import(db, report_source, &report, &digest))
        .await
        .unwrap();
    assert!(!first.repeat);
    // Saving the job now — its rows are still there — imports the same digest: a repeat, one
    // report only, and the rows go with the save.
    let second = manager.save(job_id, noop_recheck()).await.unwrap().unwrap();
    assert!(second.repeat, "the same job's report is a repeat");
    let reports: i64 = q(&store, move |db| {
        db.query_row(
            "SELECT count(*) FROM source_suggestion_reports WHERE source_id=?1",
            [source],
            |r| r.get(0),
        )
    })
    .await;
    assert_eq!(reports, 1, "saving twice stored two reports");
    assert!(manager.progress().await.unwrap().is_none());
}

// --------------------------------------------------------------------------- part 1d regression tests
// (the coordinator's diff-read findings): each test below failed before its fix.

/// A start with no settings row stored succeeds: the defaults are the default provider and
/// base URL, and `Settings::load` yields the base URL as the validated `Url` serializes it (a
/// bare host gains its trailing slash), so the settings-race check in `begin` compares equal
/// strings. The fake provider is reached only through the reviewer's transport (the override
/// maps the default host to the fake server); no settings row points at it.
#[tokio::test]
async fn a_start_with_no_settings_row_uses_the_default_provider_and_base_url() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&["api.mistral.ai"], good_reply).await;
    // The key is set, but no settings row is stored: provider, base URL and model are defaults.
    store.secrets().write(KEY.as_bytes()).unwrap();
    let mut overrides = HashMap::new();
    overrides.insert("api.mistral.ai".to_owned(), hub.addr);
    let transport = Transport {
        roots: Roots::Only(vec![hub.ca.clone()]),
        addresses: AddressPolicy::Any,
        lookup: None,
        overrides,
        proxy: ProxyMode::Direct,
        connect_timeout: Duration::from_secs(5),
        read_timeout: None,
        user_agent: "mimik-reviewer-send-test".to_owned(),
    };
    // The reviewer carries the default base URL and the default (empty) model; only its
    // transport points at the fake provider.
    let reviewer = Reviewer::new(
        Provider::Mistral,
        Provider::Mistral.default_base_url(),
        KEY,
        "",
        Https::new(&transport).unwrap(),
    )
    .unwrap();
    let manager = Manager::with_exclusions(store.clone(), no_exclusions())
        .await
        .unwrap();
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    // Before the fix the start was refused here: the default base URL ("https://api.mistral.ai")
    // never matched the reviewer's Url ("https://api.mistral.ai/").
    let job_id = manager
        .start_with_reviewer(
            reviewer,
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert_eq!(progress.id, job_id);
    assert_eq!(hub.requests().len(), 2);
    // The rows — and so the saved report — carry the same endpoint string the check compared.
    let endpoint: String = q(&store, move |db| {
        db.query_row(
            "SELECT endpoint FROM source_review_jobs WHERE id=?1 LIMIT 1",
            [job_id],
            |row| row.get(0),
        )
    })
    .await;
    assert_eq!(endpoint, "https://api.mistral.ai/");
}

/// A `discard` that lands between the job task's row insert and its control-slot fill — the
/// `start` future was dropped there — refuses with "still running" and never deletes the job:
/// the task holds the control lock across the insert and the fill, so the discard waits for that
/// lock and then sees the slot filled. The job whose task filled the slot then runs to its end.
#[tokio::test]
async fn a_discard_between_the_insert_and_the_slot_fill_refuses_and_the_job_runs() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    let manager = Manager::with_exclusions(store.clone(), no_exclusions())
        .await
        .unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    manager.arm_insert_fill_hold(job::InsertFillHold {
        entered: entered_tx,
        release: release_rx,
    });
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    // Start the job; the task signals once its rows are inserted and then holds before the fill.
    let handle = tokio::spawn({
        let manager = manager.clone();
        let reviewer = test_reviewer(&hub);
        let hash = preview.hash.clone();
        async move {
            manager
                .start_with_reviewer(reviewer, source, &pages, &hash, true, noop_recheck())
                .await
        }
    });
    entered_rx.await.unwrap();
    // Drop the `start` future there: its locks go, the task is still held between the insert
    // and the fill.
    handle.abort();
    // Await the aborted handle and confirm it really was cancelled before the discard runs.
    let join_error = handle
        .await
        .expect_err("the aborted start future returns a JoinError");
    assert!(
        join_error.is_cancelled(),
        "the aborted start future was cancelled"
    );
    let job_id: i64 = q(&store, |db| {
        db.query_row("SELECT max(id) FROM source_review_jobs", [], |row| {
            row.get(0)
        })
    })
    .await;
    let progress = manager.progress().await.unwrap().unwrap();
    assert_eq!(progress.state, "running", "{progress:?}");
    assert_eq!(progress.id, job_id);
    // The discard in the window: it must refuse (or wait) and never delete this job.
    let discard = tokio::spawn({
        let manager = manager.clone();
        async move { manager.discard(job_id, noop_recheck()).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    release_tx.send(()).unwrap();
    let result = discard.await.unwrap();
    let error = result.unwrap_err().to_string();
    assert!(error.contains("still running"), "{error}");
    // The job whose task then filled the slot runs to its end, sending its pages.
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert_eq!(progress.id, job_id);
    assert_eq!(hub.requests().len(), 2);
}

/// The preview's per-page hash and sizes are the ones the page's full payload carries when it is
/// rebuilt on demand: the summary path computes each page's hash and sizes from the same payload
/// the job sends, one page at a time inside the blocking job (each image dropped before the next
/// page is built).
#[tokio::test]
async fn the_preview_summaries_match_the_pages_rebuilt_on_demand() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    configure(&store, 443).await;
    let exclusions: Arc<dyn binding::SourceExclusions> = Arc::new(TestExclusions(Mutex::new(
        BTreeMap::from([(1, vec![[10.0, 50.0, 100.0, 90.0]])]),
    )));
    let preview = preview_of(&store, source, &pages, exclusions.clone(), false)
        .await
        .unwrap();
    assert_eq!(preview.page_count, 2);
    for page in &preview.pages {
        let rebuilt =
            payload::page_payload(&store, source, page.page_id, Provider::Mistral, &exclusions)
                .await
                .unwrap();
        assert_eq!(rebuilt.hash, page.hash, "pdf_page {}", page.pdf_page);
        assert_eq!(
            rebuilt.units_json.len(),
            page.text_bytes,
            "pdf_page {}",
            page.pdf_page
        );
        assert_eq!(
            rebuilt.image.len(),
            page.image_bytes,
            "pdf_page {}",
            page.pdf_page
        );
    }
    assert_eq!(
        preview.text_bytes,
        preview.pages.iter().map(|p| p.text_bytes).sum::<usize>()
    );
    assert_eq!(
        preview.image_bytes,
        preview.pages.iter().map(|p| p.image_bytes).sum::<usize>()
    );
}

// --------------------------------------------------------------------------- part 1e regression tests
// (the follow-up review's findings): each test below failed before its fix, or locks in the
// behavior the review found missing.

/// While a reviewer preparation is held (the per-store hold), the region job permit is still
/// free: the reviewer's preparation takes its own semaphore, not the region `JOBS` permit, so
/// an owner region preview is not starved behind a large selection (before the fix the
/// preparation held the region permit and `region::admit()` returned `None` here).
#[tokio::test]
async fn a_held_reviewer_preparation_leaves_the_region_permit_free() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    configure(&store, 443).await;
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    store.arm_prepare_hold(payload::PrepareHold {
        entered: entered_tx,
        release: release_rx,
    });
    let key_identity = key::key_identity(&store).await.unwrap().unwrap();
    let store2 = store.clone();
    let exclusions: Arc<dyn binding::SourceExclusions> = no_exclusions();
    let preview_task = tokio::spawn(async move {
        binding::preview(&store2, &key_identity, source, &pages, &exclusions, true).await
    });
    let entered =
        tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(60)))
            .await
            .unwrap();
    assert!(entered.is_ok(), "the preparation did not start in time");
    // While the preparation is held, the region permit is still available. Retry briefly in
    // case a parallel test holds it for a moment; before the fix this never succeeds while the
    // reviewer preparation is held.
    let mut permit = None;
    for _ in 0..100 {
        if let Some(found) = region::admit() {
            permit = Some(found);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    release_tx.send(()).unwrap();
    let preview = preview_task.await.unwrap().unwrap();
    assert_eq!(preview.page_count, 2);
    assert!(
        permit.is_some(),
        "the held reviewer preparation took the region permit"
    );
    drop(permit);
}

/// Characterization of the per-page preview path (the peak memory cannot be observed in a
/// test): the page rows — the stored PNGs — are read one page at a time, each in its own short
/// `store.run`, after the shared parse, not all up front in `read_preview`. While the first
/// preparation is held, page 2's stored PNG is replaced by an over-bound blob: the preview then
/// fails reading page 2's row (before the fix both PNGs were read up front, so the preview
/// succeeded anyway).
#[tokio::test]
async fn the_preview_reads_each_pages_row_per_page_not_all_up_front() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    configure(&store, 443).await;
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    store.arm_prepare_hold(payload::PrepareHold {
        entered: entered_tx,
        release: release_rx,
    });
    let key_identity = key::key_identity(&store).await.unwrap().unwrap();
    let store2 = store.clone();
    let second_page = pages[1];
    let exclusions: Arc<dyn binding::SourceExclusions> = no_exclusions();
    let preview_task = tokio::spawn(async move {
        binding::preview(&store2, &key_identity, source, &pages, &exclusions, true).await
    });
    let entered =
        tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(60)))
            .await
            .unwrap();
    assert!(entered.is_ok(), "the preparation did not start in time");
    // Page 2's row is read only after the hold: make its stored PNG over the read bound now
    // (the finalization trigger is dropped on this test store to simulate the row changing).
    q(&store, move |db| {
        db.execute_batch("DROP TRIGGER pages_finalized_update")?;
        db.execute(
            "UPDATE source_pages SET png=zeroblob(13000000) WHERE id=?1",
            [second_page],
        )
    })
    .await;
    release_tx.send(()).unwrap();
    let result = preview_task.await.unwrap();
    assert!(
        result.is_err(),
        "page 2's row is read per page after the shared parse, so the over-bound PNG fails the preview"
    );
}

/// A bundle change after the job makes `save` refuse, and the report `save` builds uses the
/// job rows' stored hashes, not the source's current ones.
#[tokio::test]
async fn a_bundle_change_after_the_job_refuses_the_save_and_the_report_uses_the_stored_hashes() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages.clone(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    // The hashes the job's rows store at start.
    let (stored_bundle, stored_pdf): (String, String) = q(&store, move |db| {
        db.query_row(
            "SELECT bundle_hash,pdf_hash FROM source_review_jobs WHERE id=?1 LIMIT 1",
            [job_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    })
    .await;
    // The report `save` builds names the stored hashes, not the source's current ones.
    let report = store
        .run(move |db| job::prepare_report(db, job_id))
        .await
        .unwrap()
        .expect("the report is built")
        .1;
    assert_eq!(
        report.bundle_sha256.as_deref(),
        Some(stored_bundle.as_str())
    );
    assert_eq!(report.source_sha256, stored_pdf);
    // The source's bundle changes after the job (a re-import replaced it; the finalization and
    // page-bounds triggers are dropped on this test store to simulate the change).
    q(&store, move |db| {
        db.execute_batch(
            "DROP TRIGGER sources_finalized_update; DROP TRIGGER source_suggestion_bounds_source_identity; DROP TRIGGER sources_registered_update",
        )?;
        db.execute(
            "UPDATE sources SET bundle_hash=?1 WHERE id=?2",
            params!["f".repeat(64), source],
        )
    })
    .await;
    // `save` refuses: the only recheck at save time is the bundle binding against the
    // source's current bundle.
    let refused = manager.save(job_id, noop_recheck()).await;
    let error = refused.unwrap_err().to_string();
    assert!(error.contains("binding"), "{error}");
    // The failed save rolled back: the job's rows are still there.
    assert!(manager.progress().await.unwrap().is_some());
}

/// A returned model over 200 bytes, or containing a NUL, still succeeds: it is stored truncated
/// to 200 bytes on a char boundary (NULs dropped first), so a long or dirty model name cannot
/// fail the page.
#[tokio::test]
async fn a_returned_model_over_200_bytes_or_with_a_nul_is_stored_bounded() {
    for model in ["m".repeat(300), format!("mo\0del-{}", "x".repeat(250))] {
        let dir = tempfile::tempdir().unwrap();
        let (store, source, pages) = store_with_source(dir.path(), false).await;
        let reply_model = model.clone();
        let hub = FakeHub::start(&[HOST], move |seen| {
            good_reply_with_model(seen, &reply_model)
        })
        .await;
        configure(&store, hub.addr.port()).await;
        let (manager, job_id) = run_job_over_hub(
            &store,
            source,
            pages[..1].to_vec(),
            no_exclusions(),
            test_reviewer(&hub),
        )
        .await;
        let progress = wait_done(&manager).await;
        assert_eq!(progress.state, "succeeded", "{progress:?}");
        assert_eq!(
            progress.pages[0].page_state, "succeeded",
            "the page succeeds: {progress:?}"
        );
        let stored: Option<String> = q(&store, move |db| {
            db.query_row(
                "SELECT returned_model FROM source_review_jobs WHERE id=?1 AND pdf_page=1",
                [job_id],
                |row| row.get(0),
            )
        })
        .await;
        let stored = stored.expect("the reply's model is stored");
        let clean: String = model.chars().filter(|c| *c != '\0').collect();
        let expected = if clean.len() <= 200 {
            clean.clone()
        } else {
            clean[..200].to_owned()
        };
        assert_eq!(stored, expected, "model {model:?}");
        assert!(stored.len() <= 200 && !stored.contains('\0'));
        manager.discard(job_id, noop_recheck()).await.unwrap();
    }
}

/// Re-serialized findings over the 4 MiB column bound fail that page with `REPLY_TOO_LARGE` and
/// leave the other pages unaffected: the reply fits the 4 MiB wire bound, but the findings the
/// job re-serializes (each issue gains its `action` field) exceed the 4 MiB column bound.
#[tokio::test]
async fn re_serialized_findings_over_the_4_mib_bound_fail_only_that_page_with_reply_too_large() {
    // A description length where the wire reply fits the 4 MiB reply bound but the
    // re-serialized findings do not fit the 4 MiB column bound.
    let mut huge_body = None;
    for description_len in 700..900_usize {
        let description = "d".repeat(description_len);
        let issues: Vec<Value> = (0..5000)
            .map(|_| {
                json!({
                    "block_id": null,
                    "kind": "k",
                    "description": description,
                    "suggested_correction": null,
                })
            })
            .collect();
        let findings = json!({
            "summary": "big",
            "issues": issues,
            "needs_visual_review": false,
        });
        let body = chat_body(&findings.to_string(), "reviewer-job-model");
        // What `handle_reply` re-serializes: every issue gains its `action`.
        let mut reserialized = findings.clone();
        for issue in reserialized["issues"].as_array_mut().unwrap() {
            issue
                .as_object_mut()
                .unwrap()
                .insert("action".to_owned(), json!("note"));
        }
        if body.len() <= 4 * 1024 * 1024 && reserialized.to_string().len() > 4 * 1024 * 1024 {
            huge_body = Some(body);
            break;
        }
    }
    let huge_body =
        huge_body.expect("a description length exists where the wire fits but the findings do not");
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let calls = Arc::new(Mutex::new(0_usize));
    let hub = FakeHub::start(&[HOST], {
        let calls = calls.clone();
        move |seen| {
            let mut count = calls.lock().unwrap();
            *count += 1;
            if *count == 1 {
                Reply::json(&huge_body)
            } else {
                good_reply(seen)
            }
        }
    })
    .await;
    configure(&store, hub.addr.port()).await;
    let (manager, job_id) = run_job_over_hub(
        &store,
        source,
        pages.clone(),
        no_exclusions(),
        test_reviewer(&hub),
    )
    .await;
    let progress = wait_done(&manager).await;
    assert_eq!(
        progress.state, "succeeded",
        "the job ran to its end: {progress:?}"
    );
    assert_eq!(progress.pages[0].page_state, "failed", "{progress:?}");
    assert_eq!(
        progress.pages[0].failure.as_deref(),
        Some(job::REPLY_TOO_LARGE),
        "{progress:?}"
    );
    assert_eq!(
        progress.pages[1].page_state, "succeeded",
        "the other page is unaffected: {progress:?}"
    );
    assert_eq!(hub.requests().len(), 2);
    // Saving keeps the unaffected page only.
    let summary = manager
        .save(job_id, noop_recheck())
        .await
        .unwrap()
        .expect("the other page succeeded, so a report is saved");
    assert_eq!(summary.counts.get("correction"), Some(&1));
}

/// A raw-JSON failure at job start (the extraction became unreadable between the confirmation
/// and the job task's read) settles the job with `SOURCE_UNREADABLE`: no page is sent.
#[tokio::test]
async fn a_raw_json_failure_at_job_start_settles_the_job_source_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    let manager = Manager::with_exclusions(store.clone(), no_exclusions())
        .await
        .unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    manager.arm_insert_fill_hold(job::InsertFillHold {
        entered: entered_tx,
        release: release_rx,
    });
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    // Start the job; the task signals once its rows are inserted and then holds before the fill.
    let handle = tokio::spawn({
        let manager = manager.clone();
        let reviewer = test_reviewer(&hub);
        let hash = preview.hash.clone();
        async move {
            manager
                .start_with_reviewer(reviewer, source, &pages, &hash, true, noop_recheck())
                .await
        }
    });
    entered_rx.await.unwrap();
    // The extraction turns unreadable after the confirmation, before the job task reads it
    // (the finalization trigger is dropped on this test store to simulate the change).
    q(&store, move |db| {
        db.execute_batch("DROP TRIGGER sources_finalized_update")?;
        db.execute(
            "UPDATE sources SET raw_json='{corrupt' WHERE id=?1",
            [source],
        )
    })
    .await;
    release_tx.send(()).unwrap();
    let job_id = handle.await.unwrap().unwrap();
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "failed", "{progress:?}");
    assert_eq!(
        progress.reason.as_deref(),
        Some(job::SOURCE_UNREADABLE),
        "{progress:?}"
    );
    assert!(
        progress
            .pages
            .iter()
            .all(|page| page.page_state == "cancelled"),
        "{progress:?}"
    );
    assert!(hub.requests().is_empty(), "no page was sent");
    manager.discard(job_id, noop_recheck()).await.unwrap();
}

/// The settings race in `begin`: a reviewer whose model or base URL differs from the confirmed
/// preview is refused, and no job rows are left behind.
#[tokio::test]
async fn a_reviewer_whose_model_or_base_url_differs_from_the_confirmed_preview_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    let manager = Manager::with_exclusions(store.clone(), no_exclusions())
        .await
        .unwrap();
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    // A different model (the settings changed between the preview and the start).
    let refused = manager
        .start_with_reviewer(
            reviewer_with(&hub, "another-model", hub.addr.port()),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await;
    let error = refused.unwrap_err().to_string();
    assert!(error.contains("changed since the preview"), "{error}");
    // A different base URL.
    let refused = manager
        .start_with_reviewer(
            reviewer_with(&hub, MODEL, hub.addr.port() + 1),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await;
    let error = refused.unwrap_err().to_string();
    assert!(error.contains("changed since the preview"), "{error}");
    // No job rows were left behind by the refusals.
    assert!(manager.progress().await.unwrap().is_none());
    // The matching reviewer still starts.
    let job_id = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert_eq!(progress.id, job_id);
    manager.discard(job_id, noop_recheck()).await.unwrap();
}

/// `settle_job`'s retry: with the test hook failing the first settle once, the job still
/// settles (its rows reach their final state) and the manager's slot is released — a new job
/// starts on the same manager once the rows are gone.
#[tokio::test]
async fn a_failed_first_settle_is_retried_and_the_job_settles_and_the_slot_is_released() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    // The hook is this manager's own, so a parallel job test cannot consume it.
    let manager = Manager::failing_settle(store.clone(), no_exclusions())
        .await
        .unwrap();
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let job_id = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    let progress = wait_done(&manager).await;
    assert_eq!(
        progress.state, "succeeded",
        "the retried settle settled the job: {progress:?}"
    );
    assert!(
        progress
            .pages
            .iter()
            .all(|page| page.page_state == "succeeded"),
        "{progress:?}"
    );
    // The slot is released: after the rows are discarded, a new job starts on the same manager.
    manager.discard(job_id, noop_recheck()).await.unwrap();
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let job_id2 = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert_eq!(progress.id, job_id2);
    manager.discard(job_id2, noop_recheck()).await.unwrap();
}

/// `cancel(id)` cancels only the job with that id, compared with the running slot under the
/// control lock: a job that ended and a new one that started between the check and the cancel
/// is not cancelled by the old id.
#[tokio::test]
async fn cancel_by_id_only_cancels_that_job() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], |_| Reply::Stall {
        status: 200,
        headers: vec![("content-type", "application/json".into())],
        first: Vec::new(),
        declared: None,
    })
    .await;
    configure(&store, hub.addr.port()).await;
    let manager = Manager::with_exclusions(store.clone(), no_exclusions())
        .await
        .unwrap();
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let first = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    assert!(manager.cancel(first).await, "the running job is cancelled");
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "cancelled", "{progress:?}");
    manager.discard(first, noop_recheck()).await.unwrap();
    // A second job starts; the old id no longer cancels anything.
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let second = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    assert_ne!(second, first);
    assert!(
        !manager.cancel(first).await,
        "the ended job's id cancels nothing"
    );
    let progress = manager.progress().await.unwrap().unwrap();
    assert_eq!(progress.id, second);
    assert_eq!(progress.state, "running", "the second job still runs");
    assert!(manager.cancel(second).await, "the second job is cancelled");
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "cancelled", "{progress:?}");
    assert_eq!(progress.id, second);
    manager.discard(second, noop_recheck()).await.unwrap();
}

// --------------------------------------------------------------------------- part 2c regression tests
// (the slice (b) part 2c follow-up review's findings): each test below failed before its fix,
// or locks in the behavior the review found missing.

/// A reply that never completes, so a job stays running and can be held mid-read.
fn stall_reply(_seen: &Seen) -> Reply {
    Reply::Stall {
        status: 200,
        headers: vec![("content-type", "application/json".into())],
        first: Vec::new(),
        declared: None,
    }
}

/// The job page's read (`progress_with_liveness`) holds the control lock across the progress
/// read, so both readings come from the same moment: while the read is in flight (parked on the
/// store lock), the control lock stays held and a separate liveness read waits for it. Before
/// the fix the page read `progress()` and then `is_live()` as two separate steps, so the
/// liveness read completed while the progress read was still in flight, and a `settle_job`
/// landing between the two showed the finishing job as stuck.
#[tokio::test]
async fn the_job_page_read_holds_the_control_lock_across_the_progress_read() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], stall_reply).await;
    configure(&store, hub.addr.port()).await;
    let manager = Manager::with_exclusions(store.clone(), no_exclusions())
        .await
        .unwrap();
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let job_id = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    let progress = manager.progress().await.unwrap().unwrap();
    assert_eq!(progress.state, "running", "{progress:?}");

    // Hold the store lock from this test, so the page read parks inside it after taking the
    // control lock.
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let lock_store = store.clone();
    let lock_task = tokio::spawn(async move {
        lock_store
            .run(move |_db| {
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .await
    });
    tokio::task::spawn_blocking(move || held_rx.recv_timeout(Duration::from_secs(60)))
        .await
        .unwrap()
        .unwrap();

    // The page read: it takes the control lock, then parks on the held store lock.
    let read_manager = manager.clone();
    let read = tokio::spawn(async move { read_manager.progress_with_liveness().await });
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // While the read is in flight, a separate liveness read must wait for the control lock the
    // read holds (before the fix it completed at once).
    let in_flight = tokio::time::timeout(Duration::from_millis(200), manager.is_live(job_id)).await;
    assert!(
        in_flight.is_err(),
        "a separate liveness read completed while the page read was in flight: the page read does not hold the control lock"
    );

    // Release the store lock: the page read completes with both readings from the same moment.
    release_tx.send(()).unwrap();
    lock_task.await.unwrap().unwrap();
    let (progress, live) = read.await.unwrap().unwrap().unwrap();
    assert_eq!(progress.state, "running", "{progress:?}");
    assert!(live, "the slot is filled while the job runs: {progress:?}");
    assert!(manager.is_live(job_id).await);

    assert!(manager.cancel(job_id).await);
    let progress = wait_done(&manager).await;
    assert_eq!(progress.state, "cancelled", "{progress:?}");
    manager.discard(job_id, noop_recheck()).await.unwrap();
}

/// While `settle_job` is held between its row update and its slot clear, the job page's read
/// must not show the finishing job as stuck: the rows are already settled and the slot is still
/// filled, and `progress_with_liveness` reads both under the control lock, so both readings come
/// from the same moment.
#[tokio::test]
async fn a_job_held_mid_settle_does_not_read_as_stuck() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, pages) = store_with_source(dir.path(), false).await;
    let hub = FakeHub::start(&[HOST], good_reply).await;
    configure(&store, hub.addr.port()).await;
    let manager = Manager::with_exclusions(store.clone(), no_exclusions())
        .await
        .unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    manager.arm_settle_hold(job::Hold {
        entered: entered_tx,
        release: release_rx,
    });
    let preview = preview_of(&store, source, &pages, no_exclusions(), true)
        .await
        .unwrap();
    let job_id = manager
        .start_with_reviewer(
            test_reviewer(&hub),
            source,
            &pages,
            &preview.hash,
            true,
            noop_recheck(),
        )
        .await
        .unwrap();
    // The job finishes; the settle parks between its row update and the slot clear.
    entered_rx.await.unwrap();
    // While the hold is set, the page's read is not stuck: the rows say the job has ended and the
    // slot is still filled.
    let (progress, live) = manager.progress_with_liveness().await.unwrap().unwrap();
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert!(
        live,
        "the slot is still filled while the settle is held: {progress:?}"
    );
    assert!(
        progress.state != "running" || live,
        "a finishing job read as stuck: {progress:?}"
    );
    release_tx.send(()).unwrap();
    // Wait until the settle has cleared the slot.
    let mut cleared = false;
    for _ in 0..600 {
        if !manager.is_live(job_id).await {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(cleared, "the settle did not clear the slot in time");
    // Once the slot is cleared, the same read sees the ended job with no live task — still not
    // stuck, because the state is no longer `running`.
    let (progress, live) = manager.progress_with_liveness().await.unwrap().unwrap();
    assert_eq!(progress.state, "succeeded", "{progress:?}");
    assert!(!live);
    assert!(
        progress.state != "running" || live,
        "a finishing job read as stuck: {progress:?}"
    );
    manager.discard(job_id, noop_recheck()).await.unwrap();
}

/// The test constructor `open_with_transport` creates a non-singleton manager and never touches
/// the process-wide `MANAGER_OPEN` guard, so a route test whose stalled job keeps its manager
/// alive until its test runtime is dropped cannot make another test's `open_with_transport`
/// fail with `Conflict`. Production's `open` keeps the guard: a second `open` while one is
/// alive is refused.
#[tokio::test]
async fn open_with_transport_managers_do_not_take_the_singleton_guard_but_open_does() {
    let _lock = crate::auth::test_resource_lock().await;
    let dir = tempfile::tempdir().unwrap();
    let (store, _source, _pages) = store_with_source(dir.path(), false).await;
    let transport = || Transport {
        roots: Roots::Only(vec![]),
        addresses: AddressPolicy::Any,
        lookup: None,
        overrides: HashMap::new(),
        proxy: ProxyMode::Direct,
        connect_timeout: Duration::from_secs(5),
        read_timeout: None,
        user_agent: "mimik-reviewer-send-test".to_owned(),
    };
    // Two test managers at once: before the fix the second `open_with_transport` got `Conflict`.
    let first = Manager::open_with_transport(store.clone(), transport())
        .await
        .unwrap();
    let second = Manager::open_with_transport(store.clone(), transport())
        .await
        .unwrap();
    drop(first);
    drop(second);
    // Production's `open` still refuses a second manager while one is alive.
    let third = Manager::open(store.clone()).await.unwrap();
    let fourth = Manager::open(store.clone()).await;
    assert!(
        matches!(fourth, Err(crate::AppError::Conflict)),
        "the second `open` must be refused"
    );
    drop(third);
}

/// `default_pages` propagates a database error from its `has_more` probe instead of reading it
/// as "no next batch": the authorizer below denies the probe's read of `source_pages.pdf_page`
/// (the probe is the only statement that reads `pdf_page` without reading `id`, unlike the
/// batch query), the EXISTS query fails, and the error must come back.
#[tokio::test]
async fn default_pages_propagates_a_has_more_database_error() {
    let dir = tempfile::tempdir().unwrap();
    let (store, source, _pages) = store_with_source(dir.path(), false).await;
    // Per-statement state: whether the statement being prepared has read `source_pages.id`.
    let id_read = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sink = id_read.clone();
    let result = store
        .run(move |db| {
            db.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                match ctx.action {
                    rusqlite::hooks::AuthAction::Select => {
                        sink.store(false, std::sync::atomic::Ordering::Release);
                    }
                    rusqlite::hooks::AuthAction::Read {
                        table_name,
                        column_name,
                    } if table_name == "source_pages" && column_name == "id" => {
                        sink.store(true, std::sync::atomic::Ordering::Release);
                    }
                    rusqlite::hooks::AuthAction::Read {
                        table_name,
                        column_name,
                    } if table_name == "source_pages"
                        && column_name == "pdf_page"
                        && !sink.load(std::sync::atomic::Ordering::Acquire) =>
                    {
                        // A statement reading `pdf_page` without `id` is the `has_more` probe.
                        return rusqlite::hooks::Authorization::Deny;
                    }
                    _ => {}
                }
                rusqlite::hooks::Authorization::Allow
            }))
            .unwrap();
            let result = binding::default_pages(db, source, 0);
            db.authorizer(
                None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
            )
            .unwrap();
            result
        })
        .await;
    assert!(
        result.is_err(),
        "the has_more probe's error must propagate, not become has_more=false: {result:?}"
    );
}
