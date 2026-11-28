//! Closed tool reports are untrusted advice, bound to the stored extraction.
use super::{SourceSuggestion, SuggestionTarget, SuggestionUnit};
use crate::{AppError, Store};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Report {
    pub(super) schema_version: u32,
    pub(super) state: String,
    pub(super) source_sha256: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(super) bundle_sha256: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(super) artifact_sha256: Option<BTreeMap<String, String>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(super) tool: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(super) endpoint: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(super) requested_model: Option<String>,
    pub(super) created_at: String,
    pub(super) pages: Vec<ReportPage>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReportPage {
    pub(super) pdf_page: i64,
    pub(super) state: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(super) findings: Option<Findings>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(super) error: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(super) render_sha256: Option<String>,
    #[serde(rename = "returned_model", skip_serializing_if = "Option::is_none")]
    _returned_model: Option<String>,
    #[serde(rename = "usage", skip_serializing_if = "Option::is_none")]
    _usage: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Findings {
    pub(super) summary: String,
    pub(super) needs_visual_review: bool,
    pub(super) issues: Vec<Issue>,
}

// Value keeps required nullable fields required (Option alone also accepts missing fields).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Issue {
    pub(super) block_id: serde_json::Value,
    #[serde(rename = "kind")]
    pub(super) kind: String,
    pub(super) description: String,
    pub(super) suggested_correction: serde_json::Value,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(super) action: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(super) merge_block_ids: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(super) region: Option<[[f64; 2]; 4]>,
}

// Omission is supported for optional keys; an explicit null is not a typed value.
fn present<'de, D, T>(decoder: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(decoder).map(Some)
}

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct SuggestionReportSummary {
    pub report_id: i64,
    pub counts: BTreeMap<String, usize>,
    pub failed_pages: usize,
    pub binding: String,
    pub repeat: bool,
}

fn invalid() -> AppError {
    AppError::Invalid("Invalid or inconsistent suggestion report.")
}
fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn valid_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
}
fn nullable_text(value: &serde_json::Value) -> Result<Option<String>, AppError> {
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(text) => Ok(Some(text.clone())),
        _ => Err(invalid()),
    }
}

impl Report {
    fn binding(&self, bundle: &str, raw: &[u8]) -> Result<&'static str, AppError> {
        if self.bundle_sha256.as_deref() == Some(bundle) {
            Ok("bundle")
        } else if self.bundle_sha256.is_none()
            && self.schema_version == 1
            && self
                .artifact_sha256
                .as_ref()
                .and_then(|h| h.get("source.json"))
                == Some(&hash(raw))
        {
            Ok("extraction")
        } else {
            Err(AppError::Invalid(
                "Suggestion report binding is missing or does not match source.",
            ))
        }
    }

    fn origin(&self) -> Result<String, AppError> {
        let origin = match (
            self.state.as_str(),
            &self.tool,
            &self.requested_model,
            &self.endpoint,
        ) {
            ("tool_suggestions_not_verified", Some(tool), None, None)
                if !tool.trim().is_empty() =>
            {
                format!("tool:{tool}")
            }
            ("model_suggestions_not_verified", None, Some(model), Some(endpoint))
                if !model.trim().is_empty() && !endpoint.is_empty() =>
            {
                format!("reviewer:{model}")
            }
            _ => return Err(invalid()),
        };
        if !matches!(self.schema_version, 1 | 2)
            || origin.len() > 100
            || origin.chars().any(char::is_control)
            || self.created_at.is_empty()
            || self.created_at.len() > 64
            || self.created_at.chars().any(char::is_control)
            || !valid_hash(&self.source_sha256)
            || self.bundle_sha256.as_ref().is_some_and(|h| !valid_hash(h))
            || self.artifact_sha256.as_ref().is_some_and(|hashes| {
                hashes.iter().any(|(name, h)| {
                    name.is_empty() || name.contains(['/', '\\']) || !valid_hash(h)
                })
            })
        {
            return Err(invalid());
        }
        Ok(origin)
    }
}

// The raw tree was bounded and validated by source import. Keep its page ownership when
// resolving citations; a matching id elsewhere in the document is insufficient.
fn visit_ids(node: &serde_json::Value, ids: &mut BTreeSet<String>) {
    if let Some(id) = node["id"].as_str() {
        ids.insert(id.into());
    }
    if let Some(children) = node["children"].as_array() {
        for child in children {
            visit_ids(child, ids);
        }
    }
}

/// Every page's block ids from the parsed raw extraction document, by one-based PDF page.
fn raw_page_ids(document: &serde_json::Value) -> Result<BTreeMap<i64, BTreeSet<String>>, AppError> {
    let mut pages = BTreeMap::new();
    for page in document["children"].as_array().ok_or_else(invalid)? {
        let index = page["id"]
            .as_str()
            .and_then(|id| id.strip_prefix("/page/"))
            .and_then(|id| id.split_once("/Page/"))
            .and_then(|(index, _)| index.parse::<i64>().ok())
            .ok_or_else(invalid)?;
        let pdf_page = index.checked_add(1).ok_or_else(invalid)?;
        let mut ids = BTreeSet::new();
        visit_ids(page, &mut ids);
        if pages.insert(pdf_page, ids).is_some() {
            return Err(invalid());
        }
    }
    Ok(pages)
}

/// What is shared across one import's (or one reviewer job's) per-page checks: the source, the
/// bundle hash, the report's origin, the schema version and every page's block ids from one
/// parse of the raw extraction (`raw_ids`). Built once per import or job instead of re-reading
/// and re-parsing the whole `raw_json` (up to 32 MiB) per page.
pub(super) struct PageContext {
    pub(super) source: i64,
    pub(super) bundle_hash: String,
    pub(super) origin: String,
    pub(super) version: u32,
    /// Every page's block ids of the raw extraction, by one-based PDF page, from one parse.
    pub(super) raw_ids: BTreeMap<i64, BTreeSet<String>>,
}

impl PageContext {
    /// Builds the context from an already-read raw extraction and the source's bundle hash.
    ///
    /// # Errors
    /// The raw extraction does not parse into one page tree.
    pub(super) fn from_raw(
        source: i64,
        bundle_hash: &str,
        raw: &[u8],
        origin: &str,
        version: u32,
    ) -> Result<Self, AppError> {
        let document: serde_json::Value = serde_json::from_slice(raw)?;
        Self::from_document(source, bundle_hash, &document, origin, version)
    }

    /// Builds the context from an already-parsed raw extraction document and the source's
    /// bundle hash: the parse happens once per import or job, shared with the payload builder.
    ///
    /// # Errors
    /// The parsed raw extraction does not hold one page tree.
    pub(super) fn from_document(
        source: i64,
        bundle_hash: &str,
        document: &serde_json::Value,
        origin: &str,
        version: u32,
    ) -> Result<Self, AppError> {
        Ok(Self {
            source,
            bundle_hash: bundle_hash.to_owned(),
            origin: origin.to_owned(),
            version,
            raw_ids: raw_page_ids(document)?,
        })
    }

    /// One page's block ids of the raw extraction.
    fn page_ids(&self, pdf_page: i64) -> Result<&BTreeSet<String>, AppError> {
        self.raw_ids.get(&pdf_page).ok_or_else(invalid)
    }
}

/// What [`validate_page`] checked and built for one page.
pub(super) struct PageValidation {
    /// The page's validated suggestions (report id unset), in issue order.
    pub(super) suggestions: Vec<SourceSuggestion>,
    /// The page's issue count.
    pub(super) issues: usize,
}

/// The importer's per-page checks, run on one page's findings (step 6) with the shared
/// [`PageContext`] built once per import or job: the page belongs to the source, the
/// cumulative issue cap holds (`already_issued` is the count so far; past 5,000 the whole
/// report is refused — the reviewer's job fails the later page with "report full" instead),
/// every cited block id is on the page of the stored raw extraction, every target resolves to a
/// revision-1 extracted unit (or a page/region target) and passes the suggestion validation.
///
/// # Errors
/// As the importer's per-page checks always were: out-of-source page, over the cap, unknown
/// citation, invalid action/target/text (page and one-based issue number), or storage failure.
pub(super) fn validate_page(
    tx: &Connection,
    context: &PageContext,
    page: i64,
    findings: &Findings,
    already_issued: usize,
) -> Result<PageValidation, AppError> {
    let page_id: i64 = tx
        .query_row(
            "SELECT id FROM source_pages WHERE source_id=?1 AND pdf_page=?2",
            params![context.source, page],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(AppError::Invalid(
            "Suggestion report page is outside source.",
        ))?;
    let issues = findings.issues.len();
    if already_issued.saturating_add(issues) > 5000 {
        return Err(AppError::Invalid("Suggestion report exceeds 5,000 issues."));
    }
    let ids = context.page_ids(page)?;
    let bounds = if findings
        .issues
        .iter()
        .any(|issue| issue.action.as_deref() == Some("missing_text"))
    {
        Some(super::documents::polygon_bounds(tx, page_id)?)
    } else {
        None
    };
    let mut suggestions = Vec::with_capacity(issues);
    for (index, issue) in findings.issues.iter().enumerate() {
        let issue_error = || AppError::SuggestionReportIssue {
            page,
            index: index + 1,
            reason: "invalid action, target, text or rationale",
        };
        let (kind, target, suggested_text) = target(tx, page_id, ids, issue, context.version)
            .map_err(|error| match error {
                AppError::Invalid(_) => issue_error(),
                other => other,
            })?;
        let suggestion = SourceSuggestion {
            source: context.source,
            bundle_hash: context.bundle_hash.clone(),
            origin: context.origin.clone(),
            kind: kind.clone(),
            target,
            suggested_text,
            rationale: issue.description.clone(),
            report_id: None,
        };
        super::suggestions::validate_with_bounds(tx, &suggestion, bounds).map_err(|error| {
            match error {
                AppError::Invalid(_) => issue_error(),
                other => other,
            }
        })?;
        suggestions.push(suggestion);
    }
    Ok(PageValidation {
        suggestions,
        issues,
    })
}

fn unit(db: &Connection, page: i64, block: &str) -> Result<Option<SuggestionUnit>, AppError> {
    Ok(db
        .query_row(
            "SELECT id FROM source_units WHERE page_id=?1 AND block_id=?2 AND origin='extracted'",
            params![page, block],
            |r| {
                Ok(SuggestionUnit {
                    unit: r.get(0)?,
                    revision: 1,
                })
            },
        )
        .optional()?)
}

fn target(
    db: &Connection,
    page: i64,
    ids: &BTreeSet<String>,
    issue: &Issue,
    version: u32,
) -> Result<(String, SuggestionTarget, Option<String>), AppError> {
    let block = nullable_text(&issue.block_id)?;
    let text = nullable_text(&issue.suggested_correction)?;
    if block.as_ref().is_some_and(|id| !ids.contains(id)) {
        return Err(invalid());
    }
    let extracted = block
        .as_deref()
        .map(|id| unit(db, page, id))
        .transpose()?
        .flatten();
    let simple = extracted.map_or_else(
        || SuggestionTarget::Page {
            page,
            block_id: block.clone(),
        },
        |target| SuggestionTarget::Unit { target },
    );
    if version == 1 {
        if issue.action.is_some() || issue.merge_block_ids.is_some() || issue.region.is_some() {
            return Err(invalid());
        }
        let action = if matches!(simple, SuggestionTarget::Unit { .. })
            && text.as_ref().is_some_and(|text| !text.trim().is_empty())
        {
            "correction"
        } else {
            "note"
        };
        return Ok((action.into(), simple, text));
    }
    let action = issue.action.as_deref().ok_or_else(invalid)?;
    if (action != "merge" && issue.merge_block_ids.is_some())
        || (action != "missing_text" && issue.region.is_some())
    {
        return Err(invalid());
    }
    let target = match action {
        "correction" | "reject" | "note" => simple,
        "missing_text" if block.is_none() => SuggestionTarget::Region {
            page,
            polygon: issue.region.ok_or_else(invalid)?,
        },
        "merge" if block.is_none() => {
            let blocks = issue.merge_block_ids.as_ref().ok_or_else(invalid)?;
            if !(2..=1024).contains(&blocks.len()) {
                return Err(invalid());
            }
            let targets = blocks
                .iter()
                .map(|id| unit(db, page, id)?.ok_or_else(invalid))
                .collect::<Result<Vec<_>, _>>()?;
            // Nonzero bounding rectangle; polygons need not be individually convex in raw bundles.
            let mut xs = Vec::new();
            let mut ys = Vec::new();
            for target in &targets {
                let polygon: String = db.query_row(
                    "SELECT polygon FROM source_units WHERE id=?1",
                    [target.unit],
                    |r| r.get(0),
                )?;
                let points: [[f64; 2]; 4] = serde_json::from_str(&polygon)?;
                for [x, y] in points {
                    xs.push(x);
                    ys.push(y);
                }
            }
            if xs.iter().copied().reduce(f64::min) >= xs.iter().copied().reduce(f64::max)
                || ys.iter().copied().reduce(f64::min) >= ys.iter().copied().reduce(f64::max)
            {
                return Err(invalid());
            }
            SuggestionTarget::Units { targets }
        }
        _ => return Err(invalid()),
    };
    Ok((action.into(), target, text))
}

fn report_page<'a>(
    db: &Connection,
    source: i64,
    state: &str,
    page: &'a ReportPage,
    pages: &mut BTreeSet<i64>,
) -> Result<Option<(i64, &'a Findings)>, AppError> {
    if !pages.insert(page.pdf_page) {
        return Err(AppError::Invalid(
            "Suggestion report contains a duplicate page.",
        ));
    }
    let page_id = db
        .query_row(
            "SELECT id FROM source_pages WHERE source_id=?1 AND pdf_page=?2",
            params![source, page.pdf_page],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(AppError::Invalid(
            "Suggestion report page is outside source.",
        ))?;
    if page.render_sha256.as_ref().is_some_and(|h| !valid_hash(h)) {
        return Err(invalid());
    }
    // Provider metadata is retained by the report file, never treated as authority.
    if page.state == "failed" {
        if page.error.is_none() || page.findings.is_some() {
            return Err(invalid());
        }
        return Ok(None);
    }
    if page.state != state || page.error.is_some() {
        return Err(invalid());
    }
    Ok(Some((page_id, page.findings.as_ref().ok_or_else(invalid)?)))
}

/// One succeeded page of a reviewer job, for [`job_report`].
pub(super) struct JobPage {
    pub(super) pdf_page: i64,
    pub(super) payload_hash: String,
    pub(super) findings: Findings,
}

/// The reviewer job's v2 report of its succeeded pages (docs/api-reviewer-plan.md step 6):
/// `state` `model_suggestions_not_verified` with `endpoint` and `requested_model` and no `tool`
/// (the schema and `Report::origin` allow only that), and each page's payload hash in
/// `artifact_sha256` as `page-N.payload` (N the one-based PDF page). Fed through [`import`],
/// which rechecks the bundle binding.
///
/// # Errors
/// An empty endpoint or model name, or an invalid `origin`/`created_at` shape.
pub(super) fn job_report(
    pdf_hash: &str,
    bundle_hash: &str,
    endpoint: &str,
    requested_model: &str,
    created_at: &str,
    pages: Vec<JobPage>,
) -> Result<Report, AppError> {
    if endpoint.is_empty() || requested_model.trim().is_empty() {
        return Err(invalid());
    }
    let mut artifact_sha256 = BTreeMap::new();
    let mut report_pages = Vec::with_capacity(pages.len());
    for page in pages {
        artifact_sha256.insert(format!("page-{}.payload", page.pdf_page), page.payload_hash);
        report_pages.push(ReportPage {
            pdf_page: page.pdf_page,
            state: "model_suggestions_not_verified".to_owned(),
            findings: Some(page.findings),
            error: None,
            render_sha256: None,
            _returned_model: None,
            _usage: None,
        });
    }
    let report = Report {
        schema_version: 2,
        state: "model_suggestions_not_verified".to_owned(),
        source_sha256: pdf_hash.to_owned(),
        bundle_sha256: Some(bundle_hash.to_owned()),
        artifact_sha256: Some(artifact_sha256),
        tool: None,
        endpoint: Some(endpoint.to_owned()),
        requested_model: Some(requested_model.to_owned()),
        created_at: created_at.to_owned(),
        pages: report_pages,
    };
    // The same shape rules `import` enforces, checked here so a malformed job never reaches it.
    report.origin()?;
    Ok(report)
}

/// The reviewer's findings of one page as the closed v2 findings subset, choosing each issue's
/// `action` by its target shape the way `tools/review_extraction.py` (`v2_findings`) does: a
/// cited block id that resolves to an extracted revision-1 unit of the page (the same rule
/// [`target`] uses for units) with nonblank correction text is a correction, anything else —
/// including a raw id that is not a unit, like the page or a group node — a note. The importer
/// chooses the action, never the model.
///
/// # Errors
/// The page is outside the source's raw extraction, or an issue is not text.
pub(super) fn reviewer_findings(
    db: &Connection,
    context: &PageContext,
    pdf_page: i64,
    findings: &super::reviewer::Findings,
) -> Result<Findings, AppError> {
    // The page must be one of the raw extraction's pages.
    context.page_ids(pdf_page)?;
    let page_id: i64 = db
        .query_row(
            "SELECT id FROM source_pages WHERE source_id=?1 AND pdf_page=?2",
            params![context.source, pdf_page],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(invalid)?;
    let mut issues = Vec::with_capacity(findings.issues.len());
    for issue in &findings.issues {
        let block_id = match &issue.block_id {
            Some(id) => serde_json::Value::String(id.clone()),
            None => serde_json::Value::Null,
        };
        let correction = match &issue.suggested_correction {
            Some(text) => serde_json::Value::String(text.clone()),
            None => serde_json::Value::Null,
        };
        // A correction only on an id that resolves to an extracted revision-1 unit of this
        // page, by the same rule `target` uses; any other raw id (the page node, a group) is a
        // note, so it cannot fail the page's validation.
        let is_correction = block_id
            .as_str()
            .is_some_and(|id| unit(db, page_id, id).is_ok_and(|unit| unit.is_some()))
            && correction
                .as_str()
                .is_some_and(|text| !text.trim().is_empty());
        issues.push(Issue {
            block_id,
            kind: issue.kind.clone(),
            description: issue.description.clone(),
            suggested_correction: correction,
            action: Some(if is_correction { "correction" } else { "note" }.to_owned()),
            merge_block_ids: None,
            region: None,
        });
    }
    Ok(Findings {
        summary: findings.summary.clone(),
        needs_visual_review: findings.needs_visual_review,
        issues,
    })
}

/// The optional write recheck of [`import_with`]: the reviewer routes pass their session
/// recheck, which runs inside the transaction.
pub(super) type Recheck<'a> = Option<&'a dyn Fn(&Connection) -> Result<(), AppError>>;

pub(super) fn import(
    db: &mut Connection,
    source: i64,
    report: &Report,
    digest: &str,
) -> Result<SuggestionReportSummary, AppError> {
    import_with(db, source, report, digest, None, None)
}

/// [`import`], with the reviewer job's rows to delete in the same transaction as the report's
/// insert when the report comes from a job (`delete_job`): saving is atomic — the report and
/// the row delete commit together, also on the repeat path — so a save that ran cannot leave
/// the rows behind to be saved again. The optional `recheck` (the reviewer routes pass their
/// session recheck) runs inside the transaction, before the work and again before the commit:
/// a failed recheck refuses the import with nothing written.
pub(super) fn import_with(
    db: &mut Connection,
    source: i64,
    report: &Report,
    digest: &str,
    delete_job: Option<i64>,
    recheck: Recheck<'_>,
) -> Result<SuggestionReportSummary, AppError> {
    let origin = report.origin()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(recheck) = recheck {
        recheck(&tx)?;
    }
    let (pdf,bundle,raw): (String,String,Option<Vec<u8>>)=tx.query_row("SELECT pdf_hash,bundle_hash,CASE WHEN length(raw_json)<=33554432 THEN raw_json END FROM sources WHERE id=?1",[source],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?.ok_or(AppError::SourceNotFound)?;
    let raw = raw.ok_or(AppError::Invalid(
        "Source extraction exceeds its byte limit.",
    ))?;
    if pdf != report.source_sha256 {
        return Err(AppError::Invalid(
            "Suggestion report PDF hash does not match source.",
        ));
    }
    let binding = report.binding(&bundle, &raw)?;
    // One read and one parse of the raw extraction for every page's checks.
    let context = PageContext::from_raw(source, &bundle, &raw, &origin, report.schema_version)?;
    let mut summary = SuggestionReportSummary {
        binding: binding.into(),
        ..Default::default()
    };
    for action in ["correction", "reject", "merge", "missing_text", "note"] {
        summary.counts.insert(action.into(), 0);
    }
    let existing: Option<i64> = tx
        .query_row(
            "SELECT id FROM source_suggestion_reports WHERE source_id=?1 AND report_sha256=?2",
            params![source, digest],
            |r| r.get(0),
        )
        .optional()?;
    let mut suggestions = Vec::new();
    let mut pages = BTreeSet::new();
    let mut issue_count = 0;
    for page in &report.pages {
        let Some((_page_id, findings)) = report_page(&tx, source, &report.state, page, &mut pages)?
        else {
            summary.failed_pages += 1;
            continue;
        };
        let validation = validate_page(&tx, &context, page.pdf_page, findings, issue_count)?;
        issue_count += validation.issues;
        for suggestion in validation.suggestions {
            // `target` only returns one of the five counted kinds, so this never misses.
            *summary
                .counts
                .get_mut(&suggestion.kind)
                .ok_or(AppError::Invalid("Invalid suggestion kind."))? += 1;
            suggestions.push(suggestion);
        }
    }
    if let Some(id) = existing {
        summary.report_id = id;
        summary.repeat = true;
        // The job's rows still go on the repeat path: the save is one transaction.
        if let Some(job_id) = delete_job {
            tx.execute("DELETE FROM source_review_jobs WHERE id=?1", [job_id])?;
        }
        if let Some(recheck) = recheck {
            recheck(&tx)?;
        }
        tx.commit()?;
        return Ok(summary);
    }
    tx.execute("INSERT INTO source_suggestion_reports(source_id,report_sha256,origin,schema_version,binding,created_at,correction,reject,merge,missing_text,note,failed_pages) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",params![source,digest,origin,report.schema_version,binding,report.created_at,summary.counts["correction"],summary.counts["reject"],summary.counts["merge"],summary.counts["missing_text"],summary.counts["note"],summary.failed_pages])?;
    summary.report_id = tx.last_insert_rowid();
    for mut suggestion in suggestions {
        suggestion.report_id = Some(summary.report_id);
        super::suggestions::insert_validated(&tx, &suggestion)?;
    }
    // The job's rows go in the same transaction as the report's insert.
    if let Some(job_id) = delete_job {
        tx.execute("DELETE FROM source_review_jobs WHERE id=?1", [job_id])?;
    }
    if let Some(recheck) = recheck {
        recheck(&tx)?;
    }
    tx.commit()?;
    Ok(summary)
}

impl Store {
    /// Import a closed v1/v2 report as immutable, revision-1 advice in one transaction.
    ///
    /// # Errors
    /// Refuses nonregular/symlink/oversized files, invalid reports, bindings, targets or storage failures.
    pub async fn import_suggestion_report(
        &self,
        source: i64,
        path: &Path,
    ) -> Result<SuggestionReportSummary, AppError> {
        let path = path.to_owned();
        let (report, digest) = tokio::task::spawn_blocking(move || {
            let bytes = crate::local_file::read_path(&path, 4 * 1024 * 1024)?;
            let report: Report = serde_json::from_slice(&bytes).map_err(|error| {
                AppError::SuggestionReportParse {
                    line: error.line(),
                    column: error.column(),
                }
            })?;
            Ok::<_, AppError>((report, hash(&bytes)))
        })
        .await
        .map_err(|_| AppError::Worker)??;
        self.run(move |db| import(db, source, &report, &digest))
            .await
    }
}
