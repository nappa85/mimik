//! The send path's binding (docs/sources-and-retrieval.md, API reviewer — the send path,
//! binding): the preview builds every selected
//! page's payload hash and one hash over the settings (provider, base URL, model, key identity —
//! never the key bytes), the source's bundle hash and every page's payload hash. "Send" carries
//! that hash and the server rebuilds everything through [`confirm`] and refuses a mismatch.
//! The default page selection is the first [`SELECTION_LIMIT`] incomplete pages in PDF order
//! (the preview and the send's confirmation rebuild every selected page inside one request's
//! deadline, so the batch is bounded; the page offers a next-batch link for the rest). A source
//! without exclusion regions cannot be sent unless the caller passes the no-exclusion
//! confirmation.
//!
//! The preview reads the settings, the bundle, the exclusions and the raw JSON once, under the
//! store lock ([`read_preview`]); then, per page, that page's row (its stored PNG) in its own
//! short `store.run` and its summary off the lock under the reviewer's per-page preparation
//! permit (`payload::build_page_summaries`, the raw extraction parsed once for every page), so a
//! large selection neither blocks other database users while its images are prepared nor holds
//! every source PNG at once. The preview keeps each page's hash and sizes, not its bytes; a
//! page's image is rebuilt when it is sent or shown (`payload::page_payload`).
use super::{
    Provider,
    key::KeyIdentity,
    payload::{self, source_hashes},
    settings::Settings,
};
use crate::{AppError, Store};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

// The one exclusion-box type of the application, region's `[x0, y0, x1, y1]` in PDF points.
pub use crate::sources::region::ExclusionBox;

/// Where a source's exclusion regions come from, by one-based PDF page.
pub(crate) trait SourceExclusions: Send + Sync {
    /// The source's exclusion boxes by PDF page.
    ///
    /// # Errors
    /// A database failure.
    fn of(
        &self,
        db: &Connection,
        source: i64,
    ) -> Result<BTreeMap<i64, Vec<ExclusionBox>>, AppError>;
}

/// The shipped lookup: imported (bundle) sources carry no exclusion regions today (SRC-13 —
/// exclusions exist only on staged uploads, `source_upload_exclusions`; source-level ones arrive
/// with route A step 4c), so this is empty until that step lands.
pub(crate) struct NoSourceExclusions;

impl SourceExclusions for NoSourceExclusions {
    fn of(
        &self,
        _db: &Connection,
        _source: i64,
    ) -> Result<BTreeMap<i64, Vec<ExclusionBox>>, AppError> {
        Ok(BTreeMap::new())
    }
}

/// One selected page in a [`Preview`]: its identity, its payload hash and its sizes — not its
/// bytes. The image and unit JSON are rebuilt when the page is sent (the job rebuilds each page
/// just before its send) or on demand through [`payload::page_payload`].
#[derive(Clone, Debug)]
pub(crate) struct PreviewPage {
    pub page_id: i64,
    pub pdf_page: i64,
    /// The page's payload hash: SHA-256 over exactly the bytes that go out.
    pub hash: String,
    /// The bytes of the page's unit JSON.
    pub text_bytes: usize,
    /// The bytes of the page's (downscaled) image.
    pub image_bytes: usize,
}

/// The preview: each selected page's hash and sizes, the source's hashes and the binding hash.
/// It holds no page's image.
#[derive(Clone, Debug)]
pub(crate) struct Preview {
    pub source: i64,
    pub provider: Provider,
    /// The base URL the job will send to (stored on the job's rows at start, so the report
    /// names the endpoint the job ran with, not a later setting).
    pub endpoint: String,
    /// The model name the job will request (stored on the job's rows at start).
    pub requested_model: String,
    /// The source's bundle hash as read at preview time (stored on the job's rows at start, so
    /// the saved report's binding is checked against the source's current bundle).
    pub bundle_hash: String,
    /// The source's PDF hash as read at preview time (stored on the job's rows at start).
    pub pdf_hash: String,
    pub pages: Vec<PreviewPage>,
    /// The selected page count.
    pub page_count: usize,
    /// The total bytes of unit JSON across the selected pages.
    pub text_bytes: usize,
    /// The total bytes of page images across the selected pages.
    pub image_bytes: usize,
    /// The binding hash "Send" carries.
    pub hash: String,
}

/// One hash over the settings (provider, base URL, model, key identity: never the key bytes),
/// the source's bundle hash and every selected page's payload hash, in order. Each field is
/// length-prefixed, so no two different inputs hash the same.
pub(crate) fn binding_hash(
    settings: &Settings,
    key: &KeyIdentity,
    bundle_hash: &str,
    payload_hashes: &[String],
) -> String {
    fn field(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    let mut hasher = Sha256::new();
    field(&mut hasher, settings.provider.as_str().as_bytes());
    field(&mut hasher, settings.base_url.as_bytes());
    field(&mut hasher, settings.model.as_bytes());
    field(&mut hasher, b"key-identity");
    field(&mut hasher, &key.changed_at.to_le_bytes());
    field(&mut hasher, &key.changed_at_nsec.to_le_bytes());
    field(&mut hasher, &key.digest);
    field(&mut hasher, bundle_hash.as_bytes());
    field(&mut hasher, &(payload_hashes.len() as u64).to_le_bytes());
    for payload_hash in payload_hashes {
        field(&mut hasher, payload_hash.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// The selection limit: the most pages one preview or send may select. The default
/// selection's batch is the same size, so the default never trips the explicit bound (the
/// preview and the send's confirmation rebuild every selected page inside one request's
/// deadline, which is why the count is bounded at all).
pub(crate) const SELECTION_LIMIT: usize = 200;

/// The default page selection's batch: the incomplete pages after PDF page `after`, at most
/// [`SELECTION_LIMIT`] of them in PDF order.
#[derive(Debug)]
pub(crate) struct DefaultBatch {
    /// The batch's page row ids, in PDF order.
    pub pages: Vec<i64>,
    /// The last selected page's PDF page, when the batch is not empty.
    pub last_pdf_page: Option<i64>,
    /// The source's total count of incomplete pages.
    pub incomplete_total: i64,
    /// Whether further incomplete pages follow the last selected one (a next batch exists).
    pub has_more: bool,
}

/// The default page selection: the first [`SELECTION_LIMIT`] incomplete pages after PDF page
/// `after` (0 for the first batch), in PDF order, with the source's total incomplete-page count
/// and whether a next batch follows. The batch is bounded because the preview and the send's
/// confirmation rebuild every selected page inside one request's deadline.
///
/// # Errors
/// A database failure.
pub(crate) fn default_pages(
    db: &Connection,
    source: i64,
    after: i64,
) -> Result<DefaultBatch, AppError> {
    let incomplete_total: i64 = db.query_row(
        "SELECT count(*) FROM source_pages WHERE source_id=?1 AND complete=0",
        [source],
        |row| row.get(0),
    )?;
    let limit = i64::try_from(SELECTION_LIMIT).unwrap_or(i64::MAX);
    let mut query = db.prepare(
        "SELECT id,pdf_page FROM source_pages
         WHERE source_id=?1 AND complete=0 AND pdf_page>?2 ORDER BY pdf_page LIMIT ?3",
    )?;
    let rows = query.query_map(params![source, after, limit], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut pages = Vec::new();
    let mut last_pdf_page = None;
    for row in rows {
        let (id, pdf_page) = row?;
        pages.push(id);
        last_pdf_page = Some(pdf_page);
    }
    drop(query);
    let has_more = match last_pdf_page {
        Some(last) => db.query_row(
            "SELECT EXISTS(SELECT 1 FROM source_pages WHERE source_id=?1 AND complete=0 AND pdf_page>?2)",
            params![source, last],
            |row| row.get::<_, bool>(0),
        )?,
        None => false,
    };
    Ok(DefaultBatch {
        pages,
        last_pdf_page,
        incomplete_total,
        has_more,
    })
}

/// Everything the preview reads under the store lock, once: the settings, the source's hashes,
/// the exclusion boxes, the selected pages in canonical order (id, PDF page, exclusion boxes —
/// not their stored PNGs, which are read per page later), and one bounded read of the raw
/// extraction (parsed once, off the lock, for every page).
pub(crate) struct PreviewRead {
    pub settings: Settings,
    pub bundle_hash: String,
    pub pdf_hash: String,
    pub pages: Vec<payload::SelectedPage>,
    pub raw: Vec<u8>,
}

/// Reads the preview's shared inputs, validating the selection exactly as [`preview`] always
/// did. Runs under the store lock; the per-page rows are read later, one page at a time, and
/// the payloads are built off the lock from what this read.
///
/// # Errors
/// No pages selected, a duplicate page, a page outside the source, a source without
/// exclusions without the caller's confirmation, or a storage failure.
pub(crate) fn read_preview(
    db: &Connection,
    source: i64,
    pages: &[i64],
    exclusions: &dyn SourceExclusions,
    no_exclusion_confirmed: bool,
) -> Result<PreviewRead, AppError> {
    if pages.is_empty() {
        return Err(AppError::Invalid("Select at least one page."));
    }
    if pages.iter().collect::<BTreeSet<_>>().len() != pages.len() {
        return Err(AppError::Invalid("Select each page once."));
    }
    let settings = Settings::load(db)?;
    let boxes = exclusions.of(db, source)?;
    if boxes.is_empty() && !no_exclusion_confirmed {
        return Err(AppError::Invalid(
            "No exclusion is recorded for this source: confirm that every page image is sent as it is.",
        ));
    }
    let (bundle_hash, pdf_hash) = source_hashes(db, source)?;
    // The selected pages with their PDF page numbers, sorted into the canonical page order;
    // a page that is not a page of this source is refused here.
    let mut selected: Vec<(i64, i64)> = Vec::with_capacity(pages.len());
    for page_id in pages {
        let pdf_page: Option<i64> = db
            .query_row(
                "SELECT pdf_page FROM source_pages WHERE id=?1 AND source_id=?2",
                [*page_id, source],
                |row| row.get(0),
            )
            .optional()?;
        selected.push((
            *page_id,
            pdf_page.ok_or(AppError::Invalid("A selected page is outside the source."))?,
        ));
    }
    selected.sort_by_key(|(_, pdf_page)| *pdf_page);
    let pages = selected
        .into_iter()
        .map(|(page_id, pdf_page)| payload::SelectedPage {
            page_id,
            exclusions: boxes.get(&pdf_page).cloned().unwrap_or_default(),
        })
        .collect();
    // One bounded read of the raw extraction for every selected page, parsed once off the lock.
    let raw = payload::raw_json(db, source)?;
    Ok(PreviewRead {
        settings,
        bundle_hash,
        pdf_hash,
        pages,
        raw,
    })
}

/// Builds the preview of `pages` (page row ids, in any order). The settings come from the
/// stored row and the key identity from the caller (the key file, in memory only). The
/// selected pages are put in one canonical order — by PDF page, the order the job stores,
/// rechecks and saves them in — so the caller's order cannot break the binding.
///
/// The shared inputs are read under the store lock; then each page's row (its stored PNG) is
/// read in its own short `store.run` and its summary built off the lock under the per-page
/// preparation permit, with the raw extraction parsed once for every page — so a large
/// selection does not hold the database mutex while its images are prepared, and at most one
/// source PNG plus one prepared image is in memory at a time. The preview keeps each page's
/// hash and sizes, not its bytes; a page's image is rebuilt when it is sent or shown
/// (`payload::page_payload`).
///
/// # Errors
/// No key identity, no pages selected, a duplicate page, a page outside the source, a source
/// without exclusions without the caller's confirmation, or a payload that cannot be built.
pub(crate) async fn preview(
    store: &Store,
    key: &KeyIdentity,
    source: i64,
    pages: &[i64],
    exclusions: &Arc<dyn SourceExclusions>,
    no_exclusion_confirmed: bool,
) -> Result<Preview, AppError> {
    let read = {
        let pages = pages.to_vec();
        let exclusions = exclusions.clone();
        store
            .run(move |db| {
                read_preview(
                    db,
                    source,
                    &pages,
                    exclusions.as_ref(),
                    no_exclusion_confirmed,
                )
            })
            .await?
    };
    let summaries =
        payload::build_page_summaries(store, source, read.pages, read.raw, read.settings.provider)
            .await?;
    let payload_hashes = summaries
        .iter()
        .map(|page| page.hash.clone())
        .collect::<Vec<_>>();
    let hash = binding_hash(&read.settings, key, &read.bundle_hash, &payload_hashes);
    let pages = summaries
        .into_iter()
        .map(|page| PreviewPage {
            page_id: page.page_id,
            pdf_page: page.pdf_page,
            hash: page.hash,
            text_bytes: page.text_bytes,
            image_bytes: page.image_bytes,
        })
        .collect::<Vec<_>>();
    let text_bytes = pages.iter().map(|page| page.text_bytes).sum();
    let image_bytes = pages.iter().map(|page| page.image_bytes).sum();
    Ok(Preview {
        source,
        provider: read.settings.provider,
        endpoint: read.settings.base_url,
        requested_model: read.settings.model,
        bundle_hash: read.bundle_hash,
        pdf_hash: read.pdf_hash,
        page_count: pages.len(),
        text_bytes,
        image_bytes,
        pages,
        hash,
    })
}

/// Rebuilds everything and refuses a hash mismatch: the settings, the key, the source's bundle
/// or any selected page's payload changed since the preview. The no-exclusion confirmation is
/// required the same way as in [`preview`].
///
/// # Errors
/// As [`preview`], or a hash mismatch.
pub(crate) async fn confirm(
    store: &Store,
    key: &KeyIdentity,
    source: i64,
    pages: &[i64],
    hash: &str,
    exclusions: &Arc<dyn SourceExclusions>,
    no_exclusion_confirmed: bool,
) -> Result<Preview, AppError> {
    let rebuilt = preview(
        store,
        key,
        source,
        pages,
        exclusions,
        no_exclusion_confirmed,
    )
    .await?;
    if rebuilt.hash != hash {
        return Err(AppError::Invalid(
            "The source, the reviewer settings or the selected pages changed since the preview; preview again.",
        ));
    }
    Ok(rebuilt)
}
