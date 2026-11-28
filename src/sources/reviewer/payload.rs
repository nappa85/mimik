//! One page's payload to the provider (docs/api-reviewer-plan.md, "What is sent, per page"):
//! the page's stored review PNG, downscaled through the bounded decode and encode of
//! `src/sources/region.rs` to the provider's image limit with the source's exclusion regions
//! blacked out, and the page's extracted units at revision 1, rebuilt from `raw_json` with every
//! node's `images` object dropped and every node's `html` stripped of its `data:image/…` URLs.
//! The payload hash is a SHA-256 over exactly the bytes
//! that go out: the image, the unit JSON and the fixed instruction. `tools/review_extraction.py`
//! (`page_blocks`, `main`) sends the same page content by hand.
//!
//! Only the rows are read under the store lock ([`page_row`], [`raw_json`]); the preparation —
//! the PNG decode, resample and encode loop and the raw-JSON parse — runs off the lock on a
//! blocking thread under the reviewer's own preparation permit ([`super::preparation_permit`],
//! see [`off_lock`]), taken per page, not per selection, so a preview and a running job
//! interleave and neither holds the region job slot. `raw_json` is parsed once per preview,
//! confirm or job ([`RawDocument`]), never once per page. A preview reads the settings, the
//! bundle, the exclusions and the raw JSON once, then each page's row (its stored PNG) in its
//! own short `store.run` and builds that page's summary off the lock with the shared parsed
//! document ([`build_page_summaries`]), dropping the PNG and the payload before the next page,
//! so the peak is one source PNG plus one prepared image. The preview keeps each page's hash
//! and sizes, not its bytes: the summaries are built one page at a time, and the image is
//! rebuilt when the page is sent or shown ([`page_payload`], [`build_page_off_lock`]).
#[cfg(test)]
use super::binding::SourceExclusions;
use super::{Provider, prompt};
use crate::AppError;
use crate::sources::region;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The most bytes of `raw_json` the payload builder reads (the importer's own bound).
const RAW_LIMIT: i64 = 33_554_432;
/// The most bytes of a stored page PNG the payload builder reads (the import bound, 12 MiB).
const PNG_LIMIT: i64 = 12 * 1024 * 1024;
/// The most bytes of the page's unit JSON the payload carries.
const UNITS_LIMIT: usize = 8 * 1024 * 1024;

/// One page's payload: the bytes that go out and their hash.
#[derive(Clone, Debug)]
pub struct PagePayload {
    /// The page row's id.
    pub page_id: i64,
    /// The one-based PDF page number.
    pub pdf_page: i64,
    /// The downscaled review PNG, exclusions blacked out.
    pub image: Vec<u8>,
    /// The page's revision-1 extracted units as JSON text, picture data stripped, excluded
    /// units removed.
    pub units_json: String,
    /// SHA-256 over the image, the unit JSON and the instruction: exactly the bytes that go out.
    pub hash: String,
}

/// The SHA-256 over exactly the bytes that go out for one page: the image, the unit JSON and
/// the fixed instruction, in that order.
pub(crate) fn payload_hash(image: &[u8], units_json: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(image);
    hasher.update(units_json.as_bytes());
    hasher.update(prompt::INSTRUCTION.as_bytes());
    hex::encode(hasher.finalize())
}

fn invalid() -> AppError {
    AppError::Invalid("Invalid or inconsistent source for the reviewer payload.")
}

/// Removes embedded image data (`data:image/…` URLs) from a unit's HTML: the page image
/// carries the picture, the block payload must not repeat it. Only the URL itself is removed,
/// from `data:image/` (matched case-insensitively) to the end of that attribute value — the end
/// of the base64 run for a `;base64,` URL, else the closing quote (or the first whitespace,
/// `<`, `>` or quote character of an unquoted value) — so text after the URL survives, also
/// for a non-base64 `data:image/svg+xml,…` URL whose payload carries the other quote character.
fn strip_image_data(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = find_image_marker(rest) {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        // The attribute value the URL sits in is quoted only when the byte right before the
        // marker is a quote and an `=` (optional whitespace) precedes that quote; the value
        // then runs to the matching quote (scanned from the marker, so a quote of the other
        // kind inside the URL does not end it). Otherwise the value is unquoted and ends at
        // the first whitespace, `<`, `>` or quote character.
        let before = &rest[..start];
        let opening_quote = match before.as_bytes().last() {
            Some(quote @ (b'"' | b'\''))
                if before[..before.len() - 1].trim_end().ends_with('=') =>
            {
                Some(*quote)
            }
            _ => None,
        };
        let value_end = match opening_quote {
            Some(quote) => after
                .bytes()
                .position(|b| b == quote)
                .unwrap_or(after.len()),
            None => after
                .bytes()
                .position(|b| {
                    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'<' | b'>' | b'"' | b'\'')
                })
                .unwrap_or(after.len()),
        };
        let value = &after[..value_end];
        let end = if let Some(marker) = value.find(";base64,") {
            // A base64 data URL runs to the end of its base64 payload.
            let payload = &value[marker + ";base64,".len()..];
            let taken = payload
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/' || *b == b'=')
                .count();
            marker + ";base64,".len() + taken
        } else {
            value_end
        };
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// The byte position of the next `data:image/` marker in `haystack`, matched
/// case-insensitively.
fn find_image_marker(haystack: &str) -> Option<usize> {
    haystack
        .as_bytes()
        .windows(b"data:image/".len())
        .position(|window| window.eq_ignore_ascii_case(b"data:image/"))
}

/// Cleans one node of the raw page tree for the payload: a node whose polygon an exclusion box
/// covers is removed with its subtree, every node's `images` object (Marker's name → base64) is
/// dropped, and every node's `html` has its embedded `data:image/…` URLs stripped (the page
/// image carries the picture; the block payload must not repeat it — both the node's JSON and
/// its `html` field go out stripped). Returns the cleaned node, or `None` when the node is
/// excluded.
fn clean_node(
    node: &Value,
    exclusions: &[region::ExclusionBox],
    width_points: f64,
    height_points: f64,
    is_root: bool,
) -> Result<Option<Value>, AppError> {
    // The root page node spans the whole page, so its bounding box always overlaps an
    // exclusion; it is never dropped, only its covered children are.
    if !is_root
        && let Some(polygon) = node.get("polygon")
        && covered_by_exclusion(polygon, exclusions, width_points, height_points)?
    {
        return Ok(None);
    }
    let mut cleaned = serde_json::Map::new();
    for (key, value) in node.as_object().ok_or_else(invalid)? {
        if key == "images" {
            // The node's embedded images never go out; the page image carries them.
            continue;
        }
        if key == "children" {
            let mut children = Vec::new();
            // A leaf's `children` is null or absent, not an empty array.
            for child in value.as_array().unwrap_or(&Vec::new()) {
                if let Some(child) =
                    clean_node(child, exclusions, width_points, height_points, false)?
                {
                    children.push(child);
                }
            }
            cleaned.insert(key.clone(), Value::Array(children));
        } else if key == "html"
            && let Some(html) = value.as_str()
        {
            cleaned.insert(key.clone(), Value::String(strip_image_data(html)));
        } else {
            cleaned.insert(key.clone(), value.clone());
        }
    }
    Ok(Some(Value::Object(cleaned)))
}

/// Whether an exclusion box covers the node's polygon (bounding-box intersection: any overlap
/// removes the node, so no excluded content reaches the payload in text either). A page with
/// no exclusion boxes skips the check entirely; with boxes, coordinates slightly outside the
/// page are clamped to it instead of refusing the node.
fn covered_by_exclusion(
    polygon: &Value,
    exclusions: &[region::ExclusionBox],
    width_points: f64,
    height_points: f64,
) -> Result<bool, AppError> {
    if exclusions.is_empty() {
        return Ok(false);
    }
    let Some(points) = polygon.as_array() else {
        return Ok(false);
    };
    let coordinates = |index: usize| -> Result<(f64, f64), AppError> {
        let min = points
            .iter()
            .filter_map(|p| p[index].as_f64())
            .reduce(f64::min)
            .ok_or_else(invalid)?;
        let max = points
            .iter()
            .filter_map(|p| p[index].as_f64())
            .reduce(f64::max)
            .ok_or_else(invalid)?;
        Ok((min, max))
    };
    let (xs, xe) = coordinates(0)?;
    let (ys, ye) = coordinates(1)?;
    // Clamped to the page: a polygon slightly outside it is not an error, only its on-page
    // part can be covered.
    let xs = xs.clamp(0.0, width_points);
    let xe = xe.clamp(0.0, width_points);
    let ys = ys.clamp(0.0, height_points);
    let ye = ye.clamp(0.0, height_points);
    Ok(exclusions
        .iter()
        .any(|box_| box_[0] < xe && box_[2] > xs && box_[1] < ye && box_[3] > ys))
}

/// One page's stored rows the payload needs, read under the store lock: the review PNG (at
/// most [`PNG_LIMIT`]), the page's one-based PDF page number and its geometry in points.
#[derive(Clone, Debug)]
pub(crate) struct PageRow {
    pub page_id: i64,
    pub pdf_page: i64,
    pub png: Vec<u8>,
    pub width_points: f64,
    pub height_points: f64,
}

/// A test hold on the payload preparation: `entered` is signalled when a preparation starts,
/// then it waits for `release`. Armed per store through `Store::arm_prepare_hold`, so parallel
/// tests cannot consume each other's hold. Test builds only: the field that carries it on
/// `Store` and `Store::take_prepare_hold` exist only under `cfg(test)`.
#[cfg(test)]
pub(crate) struct PrepareHold {
    pub(crate) entered: std::sync::mpsc::Sender<()>,
    pub(crate) release: std::sync::mpsc::Receiver<()>,
}

/// Reads one page's rows (its review PNG, geometry and PDF page number), bounded, under the
/// store lock.
///
/// # Errors
/// The page is missing or not a page of the source, its stored PNG is over its bound, or a
/// storage failure.
pub(crate) fn page_row(db: &Connection, source: i64, page_id: i64) -> Result<PageRow, AppError> {
    let (pdf_page, png, width_points, height_points): (i64, Vec<u8>, f64, f64) = db
        .query_row(
            "SELECT p.pdf_page,
                    CASE WHEN length(p.png)<=?3 THEN p.png END,
                    json_extract(g.value,'$.width_points'),
                    json_extract(g.value,'$.height_points')
             FROM source_pages p
             JOIN sources s ON s.id=p.source_id
             LEFT JOIN json_each(CASE WHEN length(s.prepared_json)<=8388608 AND json_valid(s.prepared_json) THEN s.prepared_json ELSE '{}' END,'$.pages') g
               ON json_extract(g.value,'$.pdf_page')=p.pdf_page
             WHERE p.id=?1 AND p.source_id=?2",
            params![page_id, source, PNG_LIMIT],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?
        .ok_or(AppError::SourceNotFound)?;
    Ok(PageRow {
        page_id,
        pdf_page,
        png,
        width_points,
        height_points,
    })
}

/// The source's raw extraction, bounded; read once per preview, confirm or job — not once per
/// page — under the store lock, parsed off it.
///
/// # Errors
/// The source is missing, its raw extraction is over its byte limit, or a storage failure.
pub(crate) fn raw_json(db: &Connection, source: i64) -> Result<Vec<u8>, AppError> {
    let raw: Option<Vec<u8>> = db
        .query_row(
            "SELECT CASE WHEN length(raw_json)<=?1 THEN raw_json END FROM sources WHERE id=?2",
            params![RAW_LIMIT, source],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(AppError::SourceNotFound)?;
    raw.ok_or_else(invalid)
}

/// The parsed raw extraction, parsed once per preview, confirm or job and shared by every
/// page's payload (parsing up to 32 MiB per page is what this avoids).
pub(crate) struct RawDocument {
    document: Value,
}

impl RawDocument {
    /// Parses the raw extraction.
    ///
    /// # Errors
    /// The raw extraction does not parse.
    pub(crate) fn parse(raw: &[u8]) -> Result<Self, AppError> {
        Ok(Self {
            document: serde_json::from_slice(raw).map_err(|_| invalid())?,
        })
    }

    /// Drops every node's `images` object from the parsed document. The images are never sent
    /// ([`clean_node`] drops them anyway), so a job that keeps the document for its whole run
    /// does not hold the embedded base64 images for hours.
    pub(crate) fn drop_images(&mut self) {
        fn drop_from(node: &mut Value) {
            if let Some(object) = node.as_object_mut() {
                object.remove("images");
                if let Some(children) = object.get_mut("children").and_then(Value::as_array_mut) {
                    for child in children {
                        drop_from(child);
                    }
                }
            }
        }
        drop_from(&mut self.document);
    }

    /// The parsed document, for the report context built from the same parse.
    pub(crate) fn value(&self) -> &Value {
        &self.document
    }

    /// The page node of the one-based `pdf_page`: present exactly once, with id prefix
    /// `/page/{pdf_page-1}/Page/` and `block_type` `Page`.
    fn page_node(&self, pdf_page: i64) -> Result<&Value, AppError> {
        let prefix = format!("/page/{}/Page/", pdf_page - 1);
        let pages = self.document["children"].as_array().ok_or_else(invalid)?;
        let mut page_node = None;
        for candidate in pages {
            if candidate["id"]
                .as_str()
                .is_some_and(|id| id.starts_with(&prefix))
            {
                if page_node.is_some() {
                    return Err(invalid());
                }
                page_node = Some(candidate);
            }
        }
        let page_node = page_node.ok_or_else(invalid)?;
        if page_node["block_type"].as_str() != Some("Page") {
            return Err(invalid());
        }
        Ok(page_node)
    }
}

/// Builds one page's payload from its read rows and the shared parsed raw extraction: the
/// image prepared (bounded decode, exclusions blacked out, resample, encode loop) and the unit
/// JSON cleaned, then the payload hash over exactly the bytes that go out. This is the heavy
/// work that runs off the store lock, on a blocking thread under the reviewer's preparation
/// permit (see [`off_lock`]).
fn build_page(
    row: &PageRow,
    exclusions: &[region::ExclusionBox],
    document: &RawDocument,
    provider: Provider,
) -> Result<PagePayload, AppError> {
    let image = region::prepare(
        &row.png,
        row.width_points,
        row.height_points,
        provider.image_max_pixels(),
        provider.image_max_bytes(),
        exclusions,
    )?;
    // The page's extracted units at revision 1, rebuilt from the immutable raw extraction (the
    // same page block tree `tools/review_extraction.py` sends): an owner edit bumps the stored
    // row's revision and never changes this; owner units are not in `raw_json` at all; rejected
    // units are included.
    let cleaned = clean_node(
        document.page_node(row.pdf_page)?,
        exclusions,
        row.width_points,
        row.height_points,
        true,
    )?
    .ok_or_else(invalid)?;
    let units_json = serde_json::to_string(&json!({
        "pdf_page": row.pdf_page,
        "extracted_page": cleaned,
    }))
    .map_err(|_| invalid())?;
    if units_json.len() > UNITS_LIMIT {
        return Err(invalid());
    }
    let hash = payload_hash(&image, &units_json);
    Ok(PagePayload {
        page_id: row.page_id,
        pdf_page: row.pdf_page,
        image,
        units_json,
        hash,
    })
}

/// Runs `work` off the store lock, on a blocking thread that owns the reviewer's own
/// preparation permit ([`super::preparation_permit`]) for the duration of the one preparation
/// — one page's payload or summary build, one raw parse — so the PNG decode, resample, encode
/// loop and raw-JSON parse never hold the database mutex, and the region job slot
/// (`sources::region::admit`) stays free for owner region previews. The permit is taken per
/// page, not per selection, so a preview and a running job interleave.
pub(crate) async fn off_lock<T: Send + 'static>(
    store: &crate::Store,
    work: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    let permit = super::preparation_permit().await;
    // Test builds only: the armed preparation hold (the field and `Store::take_prepare_hold`
    // exist only under `cfg(test)`); a non-test build does not otherwise use the store here.
    #[cfg(test)]
    let hold = store.take_prepare_hold();
    #[cfg(not(test))]
    let _ = store;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        #[cfg(test)]
        if let Some(hold) = hold {
            let _ = hold.entered.send(());
            let _ = hold.release.recv();
        }
        work()
    })
    .await
    .map_err(|_| AppError::Worker)?
}

/// One page's summary for the preview: its identity, its payload hash and its sizes — not its
/// bytes.
#[derive(Clone, Debug)]
pub(crate) struct PageSummary {
    /// The page row's id.
    pub page_id: i64,
    /// The one-based PDF page number.
    pub pdf_page: i64,
    /// SHA-256 over exactly the bytes that go out.
    pub hash: String,
    /// The bytes of the page's unit JSON.
    pub text_bytes: usize,
    /// The bytes of the page's (downscaled) image.
    pub image_bytes: usize,
}

/// One selected page of a preview, as [`super::binding::read_preview`] read it: its row id and
/// its exclusion boxes (the PDF page number comes back with the page's row). The page's stored
/// PNG is deliberately not read here — it is read per page, in its own short `store.run`, when
/// the page is built.
#[derive(Clone, Debug)]
pub(crate) struct SelectedPage {
    pub page_id: i64,
    pub exclusions: Vec<region::ExclusionBox>,
}

/// Builds one page's summary from its freshly read row and the shared parsed raw extraction,
/// off the store lock under the per-page preparation permit. The payload (the PNG and the unit
/// JSON included) is dropped when the summary is taken.
fn build_page_summary(
    row: &PageRow,
    exclusions: &[region::ExclusionBox],
    document: &RawDocument,
    provider: Provider,
) -> Result<PageSummary, AppError> {
    let payload = build_page(row, exclusions, document, provider)?;
    Ok(PageSummary {
        page_id: payload.page_id,
        pdf_page: payload.pdf_page,
        hash: payload.hash,
        text_bytes: payload.units_json.len(),
        image_bytes: payload.image.len(),
    })
}

/// Builds every selected page's summary, one page at a time. The raw extraction is parsed once
/// for every page, off the store lock under the preparation permit, with every node's `images`
/// object dropped from the document. Then, per page: the page's row (its stored PNG) is read in
/// its own short `store.run`, and the page's summary is built off the lock under its own
/// per-page preparation permit with the shared parsed document — the PNG and the payload are
/// dropped before the next page, so at most one source PNG plus one prepared image is in memory
/// at a time (the job path builds one page at a time the same way, [`build_page_off_lock`]).
pub(crate) async fn build_page_summaries(
    store: &crate::Store,
    source: i64,
    pages: Vec<SelectedPage>,
    raw: Vec<u8>,
    provider: Provider,
) -> Result<Vec<PageSummary>, AppError> {
    let document = std::sync::Arc::new(
        off_lock(store, move || {
            let mut document = RawDocument::parse(&raw)?;
            document.drop_images();
            Ok(document)
        })
        .await?,
    );
    let mut summaries = Vec::with_capacity(pages.len());
    for page in pages {
        let page_id = page.page_id;
        let exclusions = page.exclusions.clone();
        let row = store.run(move |db| page_row(db, source, page_id)).await?;
        let document = document.clone();
        let summary = off_lock(store, move || {
            build_page_summary(&row, &exclusions, &document, provider)
        })
        .await?;
        summaries.push(summary);
    }
    Ok(summaries)
}

/// Builds one page's payload off the store lock from its freshly read row and the job's shared
/// parsed raw extraction (parsed once per job, not per page), under its own per-page preparation
/// permit ([`off_lock`]).
pub(crate) async fn build_page_off_lock(
    store: &crate::Store,
    row: PageRow,
    exclusions: Vec<region::ExclusionBox>,
    document: std::sync::Arc<RawDocument>,
    provider: Provider,
) -> Result<PagePayload, AppError> {
    off_lock(store, move || {
        build_page(&row, &exclusions, &document, provider)
    })
    .await
}

/// Rebuilds one page's full payload on demand — a preview keeps only each page's hash and
/// sizes; the image and unit JSON are rebuilt when the page is sent (the job does, just before
/// the send, through [`build_page_off_lock`]) or shown. The rows are read under the store lock,
/// the preparation runs off it. Test-only until part 2's preview page calls it per page.
///
/// # Errors
/// The source or page is missing, its stored artifacts are oversized or inconsistent, the raw
/// extraction does not hold the page, or the image cannot be prepared under the provider's
/// bounds.
#[cfg(test)]
pub(crate) async fn page_payload(
    store: &crate::Store,
    source: i64,
    page_id: i64,
    provider: Provider,
    exclusions: &std::sync::Arc<dyn SourceExclusions>,
) -> Result<PagePayload, AppError> {
    let exclusions = exclusions.clone();
    let (row, page_boxes, raw) = store
        .run(move |db| {
            let row = page_row(db, source, page_id)?;
            let boxes = exclusions.of(db, source)?;
            let page_boxes = boxes.get(&row.pdf_page).cloned().unwrap_or_default();
            let raw = raw_json(db, source)?;
            Ok((row, page_boxes, raw))
        })
        .await?;
    // The raw extraction is parsed off the store lock, once for this one page.
    let document = std::sync::Arc::new(off_lock(store, move || RawDocument::parse(&raw)).await?);
    build_page_off_lock(store, row, page_boxes, document, provider).await
}

/// The source's bundle hash and PDF hash, for the binding.
pub(crate) fn source_hashes(db: &Connection, source: i64) -> Result<(String, String), AppError> {
    db.query_row(
        "SELECT bundle_hash,pdf_hash FROM sources WHERE id=?1",
        [source],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .ok_or(AppError::SourceNotFound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_image_data_is_stripped_from_the_html() {
        let html = r#"<figure><img src="data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==" alt="x"/>caption</figure>"#;
        let stripped = strip_image_data(html);
        assert!(!stripped.contains("iVBORw0KGgo"), "{stripped}");
        assert!(!stripped.contains("base64,"), "{stripped}");
        assert!(stripped.contains("caption"), "{stripped}");
        // No image data at all, and data URLs of other kinds, pass through untouched.
        assert_eq!(strip_image_data("<p>plain</p>"), "<p>plain</p>");
        assert_eq!(
            strip_image_data(r#"<a href="data:text/plain;base64,AAAA">l</a>"#),
            r#"<a href="data:text/plain;base64,AAAA">l</a>"#
        );
    }

    /// A non-base64 data URL (`data:image/svg+xml,…`) is removed only up to the end of its
    /// attribute value: the text after it survives.
    #[test]
    fn a_non_base64_data_url_removes_only_the_url() {
        let html = r#"<img src="data:image/svg+xml,%3Csvg%20xmlns=%22x%22%3E%3C/svg%3E" alt="a"/>and text after"#;
        assert_eq!(
            strip_image_data(html),
            r#"<img src="" alt="a"/>and text after"#
        );
        // An unquoted attribute value ends at the first whitespace or `>`.
        assert_eq!(
            strip_image_data(r"<img src=data:image/svg+xml,%3Csvg%3E tail"),
            "<img src= tail"
        );
        // A base64 URL in an unquoted value ends with its base64 run.
        assert_eq!(
            strip_image_data(r"<img src=data:image/png;base64,AAAA>tail"),
            "<img src=>tail"
        );
        // A base64 marker later in the document does not extend an earlier URL.
        assert_eq!(
            strip_image_data(r#"<img src="data:image/svg+xml,%3Csvg%3E"/> then base64,AAAA"#),
            r#"<img src=""/> then base64,AAAA"#
        );
    }

    /// The `data:image/` marker is matched case-insensitively, so a mixed-case URL is removed
    /// like any other.
    #[test]
    fn the_marker_matches_case_insensitively() {
        let html = r#"<img SRC="Data:Image/PNG;base64,AAAA" alt="x"/>tail"#;
        let stripped = strip_image_data(html);
        assert!(
            !stripped.to_ascii_lowercase().contains("data:image/"),
            "{stripped}"
        );
        assert!(!stripped.contains("AAAA"), "{stripped}");
        assert!(stripped.contains("tail"), "{stripped}");
        assert!(stripped.contains(r#"alt="x""#), "{stripped}");
        let mixed = r#"<img src="data:IMAGE/svg+xml,%3Csvg%3E"/>after"#;
        assert_eq!(strip_image_data(mixed), r#"<img src=""/>after"#);
    }

    /// A quoted attribute value runs to its matching quote, so a `data:image/svg+xml,…` URL
    /// whose SVG uses the other quote character inside a double-quoted value is removed in
    /// full, and the text after the attribute survives.
    #[test]
    fn a_quoted_svg_data_url_with_the_other_quote_inside_is_removed_in_full() {
        let html = r#"<img src="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'><rect width='1'/></svg>" alt="x"/>after"#;
        assert_eq!(strip_image_data(html), r#"<img src="" alt="x"/>after"#);
        // The same with the quote kinds swapped.
        let html = r#"<img src='data:image/svg+xml,<svg xmlns="http://www.w3.org/2000/svg"></svg>' alt="x"/>after"#;
        assert_eq!(strip_image_data(html), r#"<img src='' alt="x"/>after"#);
        // An unquoted value still ends at the first whitespace even when an earlier attribute
        // was quoted.
        assert_eq!(
            strip_image_data(r#"<img alt="q" src=data:image/svg+xml,%3Csvg%3E tail"#),
            r#"<img alt="q" src= tail"#
        );
    }

    /// The value is quoted only when the byte right before the `data:image/` marker is a quote
    /// with an `=` (optional whitespace) before it: an earlier quoted attribute does not make
    /// the marker's own value quoted, so an unquoted value here stops at the first markup
    /// character and the text after it survives (before the fix the quote was taken from the
    /// last `=` before the marker, so everything after the marker was stripped).
    #[test]
    fn a_marker_after_an_earlier_quoted_attribute_keeps_the_following_markup() {
        let html = r#"<p>x="1" data:image/svg+xml,abc</p><p>keep</p>"#;
        assert_eq!(strip_image_data(html), r#"<p>x="1" </p><p>keep</p>"#);
        // Whitespace between the `=` and the quote still makes the value quoted.
        let html = r#"<img src = "data:image/svg+xml,%3Csvg%3E" alt="a"/>after"#;
        assert_eq!(strip_image_data(html), r#"<img src = "" alt="a"/>after"#);
    }

    /// On the unquoted path the value stops at a quote character too (besides whitespace, `<`
    /// and `>`): a URL query carrying the marker keeps its attribute's closing quote (before
    /// the fix the closing quote was stripped with the value).
    #[test]
    fn an_unquoted_value_stops_at_a_quote_and_keeps_the_closing_quote() {
        let html = r#"<a href="https://x/?q=data:image/png">t</a>"#;
        assert_eq!(strip_image_data(html), r#"<a href="https://x/?q=">t</a>"#);
        // The same with a single-quoted attribute.
        let html = r"<a href='https://x/?q=data:image/png'>t</a>";
        assert_eq!(strip_image_data(html), r"<a href='https://x/?q='>t</a>");
    }

    /// Every node's `images` object is dropped and every node's `html` has its `data:image/`
    /// URLs stripped, not only `Picture` nodes'.
    #[test]
    fn images_keys_are_dropped_and_data_urls_stripped_from_every_nodes_html() {
        let node = json!({
            "id": "/page/0/Figure/1",
            "block_type": "Figure",
            "polygon": [[0, 0], [10, 0], [10, 10], [0, 10]],
            "html": r#"<figure><img src="data:image/png;base64,iVBORw0KGgo="/><figcaption>cap</figcaption></figure>"#,
            "images": {"img-1": "iVBORw0KGgo="},
            "children": [
                {
                    "id": "/page/0/Text/2",
                    "block_type": "Text",
                    "polygon": [[0, 0], [1, 0], [1, 1], [0, 1]],
                    "html": r#"<p>see <img src="data:image/svg+xml,%3Csvg%3E%3C/svg%3E"/>below</p>"#,
                    "images": {"x": "y"},
                    "children": null
                }
            ]
        });
        let cleaned = clean_node(&node, &[], 100.0, 100.0, true).unwrap().unwrap();
        assert!(cleaned.get("images").is_none(), "{cleaned}");
        let html = cleaned["html"].as_str().unwrap();
        assert!(!html.contains("data:image/"), "{html}");
        assert!(!html.contains("iVBORw0KGgo"), "{html}");
        assert!(html.contains("cap"), "{html}");
        let child = &cleaned["children"][0];
        assert_eq!(child["block_type"], "Text");
        assert!(child.get("images").is_none(), "{child}");
        let child_html = child["html"].as_str().unwrap();
        assert!(!child_html.contains("data:image/"), "{child_html}");
        assert!(child_html.contains("below"), "{child_html}");
    }

    /// Dropping every node's `images` object from the parsed document (done after parsing, so a
    /// job that keeps the document for its run does not hold the embedded base64 images) leaves
    /// the payload the page builds identical — `clean_node` drops them anyway.
    #[test]
    fn dropping_images_from_the_parsed_document_keeps_the_payload_identical() {
        fn assert_no_images(node: &Value) {
            assert!(
                node.get("images").is_none(),
                "an images object survived: {node}"
            );
            if let Some(children) = node["children"].as_array() {
                for child in children {
                    assert_no_images(child);
                }
            }
        }
        let raw = json!({"children":[
            {"id":"/page/0/Page/0","block_type":"Page","polygon":[[0,0],[100,0],[100,100],[0,100]],
             "html":"","images":{"page-img":"QUJD"},"children":[
                {"id":"/page/0/Text/1","block_type":"Text","polygon":[[10,10],[100,10],[100,40],[10,40]],
                 "html":"<p>see <img src=\"data:image/png;base64,iVBORw0KGgo=\"/>below</p>",
                 "images":{"img-1":"iVBORw0KGgo="},"children":null},
                {"id":"/page/0/Figure/2","block_type":"Figure","polygon":[[10,50],[100,50],[100,90],[10,90]],
                 "html":"<figure>x</figure>","images":{"f":"Rg=="},"children":null}
             ]}
        ]});
        let bytes = serde_json::to_vec(&raw).unwrap();
        let kept = RawDocument::parse(&bytes).unwrap();
        let mut stripped = RawDocument::parse(&bytes).unwrap();
        stripped.drop_images();
        assert_no_images(stripped.value());
        // The payloads built from both documents are identical.
        let with_images = clean_node(kept.page_node(1).unwrap(), &[], 100.0, 100.0, true)
            .unwrap()
            .unwrap();
        let without_images = clean_node(stripped.page_node(1).unwrap(), &[], 100.0, 100.0, true)
            .unwrap()
            .unwrap();
        assert_eq!(with_images, without_images);
        assert!(
            with_images["children"][0]["html"]
                .as_str()
                .unwrap()
                .contains("below")
        );
    }
}
