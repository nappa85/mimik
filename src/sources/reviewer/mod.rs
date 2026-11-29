//! The in-app API reviewer (docs/api-reviewer-plan.md): one page is sent to the owner-chosen
//! provider through rig-core's own provider wires, over Mimik's bounded HTTPS transport
//! (`crate::assistant::download::https`), and the reply text is parsed as the typed findings
//! value. The page content is untrusted data, never instructions: only the fixed
//! [`prompt::INSTRUCTION`] is. Provider clients are built only from an explicit key and base
//! URL, never `from_env*`, and the key never reaches an error, a log line or a body this module
//! writes.
//!
//! Slice (a) covered steps 1-3 (the protocol check, the transport, the settings and key page).
//! This slice's backend covers steps 4-6: [`payload`] builds one page's payload and its hash,
//! [`binding`] the preview/confirmation hash over settings, bundle and pages, and [`job`] the
//! one-at-a-time send job that validates each reply and saves the succeeded pages as one v2
//! report. The routes and the page that call them live in `src/auth/source_reviewer.rs`.
pub(crate) mod binding;
/// The `dev-endpoint` build's development flags (`--reviewer-dev-resolve`/`--reviewer-dev-ca`),
/// never compiled into a release.
#[cfg(feature = "dev-endpoint")]
pub mod development;
mod findings;
pub mod job;
pub(crate) mod key;
#[cfg(test)]
#[path = "key_tests.rs"]
mod key_tests;
#[cfg(test)]
#[path = "log_tests.rs"]
mod log_tests;
pub(crate) mod payload;
pub(crate) mod prompt;
mod providers;
#[cfg(test)]
#[path = "sandbox_tests.rs"]
mod sandbox_tests;
#[cfg(test)]
#[path = "send_tests.rs"]
mod send_tests;
pub(crate) mod settings;
#[cfg(test)]
#[path = "settings_tests.rs"]
mod settings_tests;
#[cfg(test)]
#[path = "tests.rs"]
mod tests;
#[cfg(test)]
#[path = "transport_tests.rs"]
mod transport_tests;

/// A 1x1 RGBA PNG, the page image the tests send. It lives in code, not in
/// `tests/fixtures`: the source package carries no image file but the logo
/// (`tools/verify_source_package.py`).
#[cfg(test)]
const TEST_PAGE_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

use crate::assistant::download::https::{self, Https};
pub(crate) use findings::Findings;
use rig_core::error::ProviderError;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};
use tokio::sync::Semaphore;
use url::Url;

/// The reviewer's own preparation semaphore: one reviewer preparation at a time — one page's
/// payload or summary build, one raw parse — taken per page, not per selection, so a preview
/// and a running job interleave instead of one starving the other. It is deliberately not the
/// region job slot (`sources::region::admit`): owner region previews keep answering while the
/// reviewer prepares a page.
static PREPARATIONS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));

/// Acquires the reviewer's preparation permit: one reviewer preparation runs at a time, and
/// each page's preparation takes and releases it on its own.
pub(crate) async fn preparation_permit() -> tokio::sync::OwnedSemaphorePermit {
    // The semaphore is never closed, so acquiring cannot fail.
    match PREPARATIONS.clone().acquire_owned().await {
        Ok(permit) => permit,
        Err(_) => unreachable!("the reviewer preparation semaphore is never closed"),
    }
}

/// The providers this slice enables (the plan's list; each costs its protocol check).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Provider {
    /// Mistral, on the chat wire.
    Mistral,
    /// `OpenAI`, on its default Responses route.
    OpenAi,
    /// Anthropic, on its Messages API.
    Anthropic,
}

/// One reviewer: the provider, base URL, key and model, over the shared transport. The base URL
/// is validated at build time and again before every send (in the transport).
pub(crate) struct Reviewer {
    provider: Provider,
    base_url: Url,
    key: String,
    model: String,
    transport: Https,
}

impl Reviewer {
    /// Builds the reviewer from an explicit base URL, key and model.
    ///
    /// # Errors
    ///
    /// The base URL is refused (not HTTPS, not a domain name, or carrying credentials).
    pub(crate) fn new(
        provider: Provider,
        base_url: &str,
        key: &str,
        model: &str,
        transport: Https,
    ) -> Result<Self, ReviewError> {
        let base_url = https::validate_base_url(base_url).map_err(ReviewError::Base)?;
        Ok(Self {
            provider,
            base_url,
            key: key.to_owned(),
            model: model.to_owned(),
            transport,
        })
    }

    /// Reviews one page: `image_png` is the page's review PNG, `units_json` its units as JSON
    /// text. The whole call, any retry included, runs under the per-page budget
    /// [`https::PAGE_BUDGET`]. Test-only: the routes send through the job, not one page at a time.
    ///
    /// # Errors
    ///
    /// A refused base URL, a fixed status message, a transport failure, an expired budget, or
    /// a reply that is not the findings JSON (a refusal included).
    #[cfg(test)]
    pub(crate) async fn review_page(
        &self,
        image_png: &[u8],
        units_json: &str,
    ) -> Result<Findings, ReviewError> {
        self.review_page_within(https::PAGE_BUDGET, image_png, units_json)
            .await
    }

    /// [`Self::review_page`] under an explicit total budget; the job applies
    /// [`https::PAGE_BUDGET`], tests a shorter one. Test-only like [`Self::review_page`].
    ///
    /// # Errors
    ///
    /// As [`Self::review_page`], or the budget expiring.
    #[cfg(test)]
    pub(crate) async fn review_page_within(
        &self,
        budget: std::time::Duration,
        image_png: &[u8],
        units_json: &str,
    ) -> Result<Findings, ReviewError> {
        self.attempt(budget, image_png, units_json)
            .await
            .reply
            .map(|reply| reply.findings)
    }

    /// The configured model name (the report's `requested_model`).
    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    /// The configured base URL (the report's `endpoint`).
    pub(crate) fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// One send attempt under an explicit budget, with the wait the provider asked for when it
    /// rate-limited the call: the job retries 429/503 once within the page budget, honouring
    /// this, and cancels through its own select around this future.
    pub(crate) async fn attempt(
        &self,
        budget: Duration,
        image_png: &[u8],
        units_json: &str,
    ) -> Attempt {
        let request = providers::page_request(self, image_png, units_json);
        let call = providers::call(self, request);
        let response = match tokio::time::timeout(budget, call).await {
            Err(_) => {
                return Attempt {
                    reply: Err(ReviewError::Budget),
                    retry_after: None,
                };
            }
            Ok(Err(error)) => {
                return Attempt {
                    reply: Err(ReviewError::from_provider(&error)),
                    retry_after: retry_after_of(&error),
                };
            }
            Ok(Ok(response)) => response,
        };
        // The answer text: `text` chunks joined, `thinking` dropped; rig folds a `refusal`
        // into the text, so it fails the parse below like any non-JSON reply.
        let reply = findings::parse(&response.text()).map(|findings| PageReply {
            findings,
            model: response.model().map(str::to_owned),
            usage: usage_json(&response.usage),
        });
        Attempt {
            reply,
            retry_after: None,
        }
    }
}

/// One page's reply: the parsed findings, the model the reply names and the reported usage (a
/// few integers).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PageReply {
    pub(crate) findings: Findings,
    pub(crate) model: Option<String>,
    pub(crate) usage: serde_json::Value,
}

/// One send attempt's outcome, with the wait the provider asked for on a rate-limited reply.
#[derive(Clone, Debug)]
pub(crate) struct Attempt {
    pub(crate) reply: Result<PageReply, ReviewError>,
    pub(crate) retry_after: Option<Duration>,
}

/// The wait a provider asked for, read from the preserved reply's headers only (the error body
/// is never read): `retry-after-ms`, else `retry-after` in seconds or as an HTTP date.
fn retry_after_of(error: &ProviderError) -> Option<Duration> {
    error.report().retry_after(SystemTime::now())
}

/// The reported usage as a JSON object of the integer token counters only (no cost, nothing
/// derived from it).
fn usage_json(usage: &rig_core::completion::Usage) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    for (name, value) in [
        ("input_tokens", usage.input_tokens),
        ("output_tokens", usage.output_tokens),
        ("total_tokens", usage.total_tokens),
        ("cached_input_tokens", usage.cached_input_tokens),
        (
            "cache_creation_input_tokens",
            usage.cache_creation_input_tokens,
        ),
        ("tool_use_prompt_tokens", usage.tool_use_prompt_tokens),
        ("reasoning_tokens", usage.reasoning_tokens),
    ] {
        if let Some(value) = value {
            object.insert(name.to_owned(), serde_json::Value::from(value));
        }
    }
    serde_json::Value::Object(object)
}

/// Builds the reviewer from the stored settings and the key file over the shipped transport
/// ([`https::Transport::reviewer`]: the platform trust store, public addresses only, no proxy,
/// no redirects): a provider client from the explicit key and the stored base URL, which is
/// validated again here. The preview's send builds it this way.
///
/// `Ok(None)` when no key is set or no model name is stored yet: there is no reviewer then.
///
/// # Errors
/// The stored base URL is refused (a fixed reason), the stored key file does not itself
/// satisfy the save rule (a fixed message, never the key), or the transport cannot be set up.
/// The key is read into memory for the build and dropped with the reviewer; it is never
/// stored, shown or logged.
pub(crate) async fn build(store: &crate::Store) -> Result<Option<Reviewer>, crate::AppError> {
    build_on(store, https::Transport::reviewer()).await
}

/// [`build`] over an explicit transport: a test build's job manager passes the one it was
/// opened with (a route test's fake provider), and a `dev-endpoint` build's manager the one
/// built from `--reviewer-dev-resolve`/`--reviewer-dev-ca` (`development::open_manager`), so a
/// send reaches its fake provider through the manager — no process-wide static, so a
/// concurrently running `build` is not affected.
///
/// # Errors
/// As [`build`].
pub(crate) async fn build_on(
    store: &crate::Store,
    transport: https::Transport,
) -> Result<Option<Reviewer>, crate::AppError> {
    use crate::AppError;
    let settings = store.reviewer_settings().await?;
    let Some(key) = store.secrets().read()? else {
        return Ok(None);
    };
    // One key rule for readiness and sending: the stored bytes themselves must satisfy the
    // save rule, with no trimming at read time. The refusal is a fixed message; the key is
    // never in it.
    if !key::valid_stored_key(&key) {
        return Err(AppError::Invalid(key::INVALID_STORED_KEY));
    }
    if settings.model.is_empty() {
        return Ok(None);
    }
    let key_text = std::str::from_utf8(&key)
        .map_err(|_| AppError::Invalid("The reviewer key file is not valid UTF-8."))?;
    let client = https::Https::new(&transport).map_err(|error| match error {
        https::Error::NoTrustStore => AppError::Invalid(
            "No trusted root certificates were found on this system: install the system CA \
             certificates (for example the ca-certificates package).",
        ),
        _ => AppError::Invalid("The reviewer's HTTPS transport cannot be set up."),
    })?;
    match Reviewer::new(
        settings.provider,
        &settings.base_url,
        key_text,
        &settings.model,
        client,
    ) {
        Ok(reviewer) => Ok(Some(reviewer)),
        Err(ReviewError::Base(reason)) => Err(AppError::Invalid(reason)),
        Err(_) => Err(AppError::Invalid(
            "The stored reviewer settings are refused.",
        )),
    }
}

/// Why one page's review failed. The messages are fixed: no key, no `Authorization` header, no
/// URL, no provider body ever reaches them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReviewError {
    Base(&'static str),
    Status(u16),
    NoTrustStore,
    Redirect,
    Address,
    Tls,
    Timeout,
    Connect,
    TooLarge,
    Transfer,
    Budget,
    InvalidReply,
    Build,
}

impl std::fmt::Display for ReviewError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Base(reason) => write!(formatter, "the provider base URL is refused: {reason}"),
            Self::Status(status) => formatter.write_str(&https::status_message(*status)),
            Self::NoTrustStore => formatter.write_str(
                "no trusted root certificates were found on this system: install the system CA \
                 certificates (for example the ca-certificates package)",
            ),
            Self::Redirect => {
                formatter.write_str("the provider answered with a redirect, which is refused")
            }
            Self::Address => formatter
                .write_str("the provider's address is not allowed (local, private or reserved)"),
            Self::Tls => formatter.write_str("the provider's certificate is not trusted"),
            Self::Timeout => formatter.write_str("the connection timed out"),
            Self::Connect => formatter.write_str("the connection failed"),
            Self::TooLarge => formatter.write_str("the reply is longer than the 4 MiB bound"),
            Self::Transfer => formatter.write_str("the transfer failed"),
            Self::Budget => formatter.write_str("the page exceeded its 300 s budget"),
            Self::InvalidReply => formatter.write_str(
                "the model's reply was not valid findings JSON (a refusal lands here too)",
            ),
            Self::Build => formatter.write_str("the review request could not be built"),
        }
    }
}

impl std::error::Error for ReviewError {}

impl ReviewError {
    /// Maps a rig error to the fixed message: the preserved reply's status decides; the
    /// transport's own error is found in the chain; anything else is a fixed failure.
    fn from_provider(error: &ProviderError) -> Self {
        if let Some(status) = status_of(error) {
            return Self::Status(status);
        }
        match &error {
            ProviderError::Http(inner) => {
                let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&**inner);
                while let Some(link) = source {
                    if let Some(ours) = link.downcast_ref::<https::Error>() {
                        return Self::from_transport(ours);
                    }
                    source = link.source();
                }
                Self::Transfer
            }
            ProviderError::Json(_) | ProviderError::Response(_) => Self::InvalidReply,
            ProviderError::Request(_) | ProviderError::UnsupportedOption(_) => Self::Build,
            _ => Self::Transfer,
        }
    }

    fn from_transport(error: &https::Error) -> Self {
        match error {
            https::Error::Base(reason) => Self::Base(reason),
            #[cfg(test)]
            https::Error::Status(status) => Self::Status(*status),
            https::Error::NoTrustStore => Self::NoTrustStore,
            https::Error::Redirect => Self::Redirect,
            https::Error::Address => Self::Address,
            https::Error::Tls => Self::Tls,
            https::Error::Timeout => Self::Timeout,
            https::Error::Connect => Self::Connect,
            https::Error::TooLarge => Self::TooLarge,
            https::Error::Transfer | https::Error::Setup(_) => Self::Transfer,
        }
    }
}

/// The HTTP status a rig error carries, when it has one.
fn status_of(error: &ProviderError) -> Option<u16> {
    match error {
        ProviderError::ProviderResponse(reply) | ProviderError::InvalidAuthentication(reply) => {
            reply.status.map(|status| status.as_u16())
        }
        ProviderError::Http(inner) => inner.non_success_status().map(|status| status.as_u16()),
        _ => None,
    }
}
