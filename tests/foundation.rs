use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use mimik::{CharacterInput, Store, app};
use tower::ServiceExt;

fn input() -> CharacterInput {
    CharacterInput {
        name: "  Elara  ".into(),
        system_id: "dnd".into(),
        edition: "Example edition".into(),
        notes: "A character record, not validated game stats.".into(),
        revision: 0,
    }
}

#[tokio::test]
async fn persists_across_reopen_and_rejects_stale_updates() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("characters.sqlite3");
    let store = Store::open(&path).unwrap();
    let created = store.create(input()).await.unwrap();
    assert_eq!(created.input.name, "Elara");
    assert_eq!(created.input.revision, 1);
    let mut edit = created.input.clone();
    edit.notes = "New notes".into();
    let saved = store.update(created.id, edit.clone()).await.unwrap();
    assert_eq!(saved.input.revision, 2);
    assert!(matches!(
        store.update(created.id, edit).await,
        Err(mimik::AppError::Conflict)
    ));
    drop(store);
    let reopened = Store::open(&path).unwrap();
    assert_eq!(
        reopened.get(created.id).await.unwrap().input.notes,
        "New notes"
    );
    assert_eq!(reopened.list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn invalid_records_and_edition_changes_do_not_modify_storage() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("test.sqlite3")).unwrap();
    let mut invalid = input();
    invalid.name = "   ".into();
    assert!(matches!(
        store.create(invalid).await,
        Err(mimik::AppError::Invalid(_))
    ));
    let mut unknown = input();
    unknown.system_id = "Not a slug!".into();
    assert!(matches!(
        store.create(unknown).await,
        Err(mimik::AppError::Invalid(_))
    ));
    assert!(store.list().await.unwrap().is_empty());
    let created = store.create(input()).await.unwrap();
    let mut wrong_edition = created.input.clone();
    wrong_edition.edition = "Different edition".into();
    assert!(matches!(
        store.update(created.id, wrong_edition).await,
        Err(mimik::AppError::Invalid(_))
    ));
    assert_eq!(store.get(created.id).await.unwrap().input.revision, 1);
}

fn post(uri: &str, body: &str, htmx: bool) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("host", "127.0.0.1:3000")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("hx-request", if htmx { "true" } else { "false" })
        .body(Body::from(body.to_owned()))
        .unwrap()
}

#[tokio::test]
async fn web_flow_escapes_input_and_returns_htmx_fragment_with_fresh_revision() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("test.sqlite3")).unwrap();
    let router = app(store.clone());
    // Legacy records remain editable; new HTTP creation is capability-gated separately.
    store
        .create(CharacterInput {
            name: "Elara".into(),
            system_id: "dnd".into(),
            edition: "Example".into(),
            notes: "<script>bad</script>".into(),
            revision: 0,
        })
        .await
        .unwrap();
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/characters/1")
                .header("host", "127.0.0.1:3000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 100_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!html.contains("<script>bad</script>"));
    assert!(html.contains("Legacy record"));
    assert!(html.contains("hx-post="));
    let response = router
        .clone()
        .oneshot(post(
            "/characters/1",
            "name=Elara&system_id=dnd&edition=Example&notes=updated&revision=1",
            true,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(response.into_body(), 100_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("Saved on this device."));
    assert!(html.contains("name=\"revision\" value=\"2\""));
    assert!(!html.contains("<!doctype"));
    let response = router
        .oneshot(post(
            "/characters/1",
            "name=Elara&system_id=dnd&edition=Example&notes=unsaved+notes&revision=1",
            true,
        ))
        .await
        .unwrap();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 100_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("another tab"));
    assert!(html.contains("unsaved notes"));
    assert_eq!(store.get(1).await.unwrap().input.notes, "updated");
}

#[tokio::test]
async fn missing_characters_and_cross_site_writes_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("test.sqlite3")).unwrap();
    let router = app(store.clone());
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/characters/99")
                .header("host", "127.0.0.1:3000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    store.create(input()).await.unwrap();
    let mut request = post(
        "/characters/1",
        "name=Elara&system_id=dnd&edition=Example&notes=changed&revision=1",
        false,
    );
    request
        .headers_mut()
        .insert("origin", "https://other.example".parse().unwrap());
    request
        .headers_mut()
        .insert("host", "127.0.0.1:3000".parse().unwrap());
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        store.get(1).await.unwrap().input.notes,
        "A character record, not validated game stats."
    );
}

#[tokio::test]
async fn home_and_browser_assets_are_available_locally() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("test.sqlite3")).unwrap();
    let router = app(store);
    for uri in ["/", "/assets/app.css", "/assets/htmx.min.js"] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("host", "127.0.0.1:3000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            !to_bytes(response.into_body(), 100_000)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

/// Re-review (Space Bunny N2): the legacy editor's notes keep leading newlines through a
/// reload, a stale (rejected) save and an unchanged save. Its revision is an integer, so a
/// malformed one is refused before any echo (N6).
#[tokio::test]
async fn legacy_editor_notes_keep_leading_newlines() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("test.sqlite3")).unwrap();
    let router = app(store.clone());
    let mut record = input();
    record.notes = "\n\nlegacy notes".into();
    store.create(record).await.unwrap();
    let notes = |html: &str| -> String {
        scraper::Html::parse_document(html)
            .select(&scraper::Selector::parse("textarea[name=notes]").unwrap())
            .next()
            .unwrap()
            .text()
            .collect()
    };
    let read = |response: axum::response::Response| async move {
        String::from_utf8(
            to_bytes(response.into_body(), 1_000_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    };
    let get = Request::builder()
        .uri("/characters/1")
        .header("host", "127.0.0.1:3000")
        .body(Body::empty())
        .unwrap();
    let page = read(router.clone().oneshot(get).await.unwrap()).await;
    assert_eq!(notes(&page), "\n\nlegacy notes", "reload");
    let form = |revision: &str| {
        serde_urlencoded::to_string([
            ("name", "Elara"),
            ("system_id", "dnd"),
            ("edition", "Example edition"),
            ("notes", "\n\nlegacy notes"),
            ("revision", revision),
        ])
        .unwrap()
    };
    let response = router
        .clone()
        .oneshot(post("/characters/1", &form("1"), false))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "unchanged non-htmx save"
    );
    assert_eq!(
        store.get(1).await.unwrap().input.notes,
        "\n\nlegacy notes",
        "unchanged save"
    );
    let stale = read(
        router
            .clone()
            .oneshot(post("/characters/1", &form("1"), false))
            .await
            .unwrap(),
    )
    .await;
    assert!(stale.contains("another tab"));
    assert_eq!(notes(&stale), "\n\nlegacy notes", "rejected save");
    let quotes = "\"".repeat(10_000);
    let response = router
        .oneshot(post("/characters/1", &form(&quotes), false))
        .await
        .unwrap();
    assert!(response.status().is_client_error());
    assert!(
        read(response).await.matches("&#34;").count() < 64,
        "revision not echoed"
    );
}

/// Last review (Space Bunny F1): legacy editor notes submitted with CR LF line breaks are
/// normalised to LF before validation, so 20,000 typed characters are accepted.
#[tokio::test]
async fn legacy_editor_crlf_notes_at_the_limit_are_stored_as_lf() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("test.sqlite3")).unwrap();
    let router = app(store.clone());
    store.create(input()).await.unwrap();
    let notes = "n\n".repeat(10_000);
    let body = serde_urlencoded::to_string([
        ("name", "Elara"),
        ("system_id", "dnd"),
        ("edition", "Example edition"),
        ("notes", &notes.replace('\n', "\r\n")),
        ("revision", "1"),
    ])
    .unwrap();
    let response = router
        .oneshot(post("/characters/1", &body, false))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(store.get(1).await.unwrap().input.notes, notes);
}

/// ASSIST-L13: a legacy character name holding a line break (the name refuses only empty and
/// over-long values) is shown in a textarea, so the next save keeps the break.
#[tokio::test]
async fn legacy_editor_name_keeps_a_line_break() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("test.sqlite3")).unwrap();
    let router = app(store.clone());
    let mut record = input();
    record.name = "Two\nlines".into();
    store.create(record).await.unwrap();
    let get = Request::builder()
        .uri("/characters/1")
        .header("host", "127.0.0.1:3000")
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(get).await.unwrap();
    let page = String::from_utf8(
        to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let name: String = scraper::Html::parse_document(&page)
        .select(&scraper::Selector::parse("textarea[name=name]").unwrap())
        .next()
        .unwrap_or_else(|| panic!("no name textarea: {page}"))
        .text()
        .collect();
    assert_eq!(name, "Two\nlines");
    // The textarea posts CR LF; the name is stored with LF.
    let form = serde_urlencoded::to_string([
        ("name", "Two\r\nlines"),
        ("system_id", "dnd"),
        ("edition", "Example edition"),
        ("notes", ""),
        ("revision", "1"),
    ])
    .unwrap();
    let response = router
        .oneshot(post("/characters/1", &form, false))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(store.get(1).await.unwrap().input.name, "Two\nlines");
}
