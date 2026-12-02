use clap::{Parser, Subcommand};
use mimik::{Store, app};
mod account_cli;

#[derive(Parser)]
#[command(version, about = "Local sheet-first RPG companion")]
struct Args {
    /// Browser checks only: synthetic upload worker, delay in milliseconds per page.
    #[cfg(all(target_os = "linux", feature = "dev-endpoint"))]
    #[arg(long, conflicts_with = "no_auth", value_parser = clap::value_parser!(u64).range(0..=60000))]
    upload_dev_worker_ms: Option<u64>,
    /// Start-up order checks only: the search-index check fails, as a storage error would.
    #[cfg(feature = "dev-endpoint")]
    #[arg(long, hide = true)]
    dev_fail_search_check: bool,
    /// Development only: disable authentication and use the isolated loopback prototype.
    #[arg(long)]
    no_auth: bool,
    /// Development only: restrict authenticated serving to this machine.
    #[arg(long, conflicts_with = "lan_address")]
    loopback: bool,
    /// Select a local private IPv4 LAN interface instead of automatic selection.
    #[arg(long, conflicts_with = "no_auth")]
    lan_address: Option<std::net::Ipv4Addr>,
    /// Canonical HTTP(S) origin for links/QR, including behind a reverse proxy.
    #[arg(long, conflicts_with = "no_auth")]
    external_url: Option<String>,
    /// `SQLite` database (default: data/mimik.sqlite3, overridden by `MIMIK_DATABASE`).
    #[arg(long, global = true)]
    database: Option<std::path::PathBuf>,
    #[command(flatten)]
    assistant: AssistantArgs,
    /// The API reviewer's development-only flags (browser check against a loopback fake
    /// provider); never present in a release build.
    #[cfg(feature = "dev-endpoint")]
    #[command(flatten)]
    reviewer_development: DevelopmentReviewer,
    #[command(subcommand)]
    command: Option<Command>,
}

/// The interpretation assistant's options.
#[derive(clap::Args)]
struct AssistantArgs {
    /// Turn on the interpretation assistant (off by default): Mimik starts the pinned
    /// llama-server as its child, confined where it can (see /admin/assistant).
    #[arg(long = "assistant", conflicts_with = "no_auth")]
    on: bool,
    /// The model spec (`local:<name>.gguf`, a file in the models folder). Without it the
    /// default depends on the device: Qwen3.5-9B on the GPU path (Granite 4.2 3B if its file
    /// is missing), Granite 4.2 3B on the CPU path. Once the owner has switched models on
    /// /admin/assistant, that stored setting replaces this flag.
    #[arg(long = "assistant-model")]
    model: Option<String>,
    /// The model file's SHA-256 (required for any file but the two defaults).
    #[arg(long = "assistant-model-sha256", requires = "model")]
    model_sha256: Option<String>,
    /// The request's model name, given to the server as `--alias` (default: derived from
    /// the spec's file name).
    #[arg(long = "assistant-model-alias", requires = "model")]
    model_alias: Option<String>,
    /// The models folder (default: `models/` in the data directory; mode 0700).
    #[arg(long = "models-dir")]
    models_dir: Option<std::path::PathBuf>,
    /// The llama.cpp runtime folder (default: `llama/` beside this binary); it must hold
    /// exactly the pinned files.
    #[arg(long = "assistant-runtime")]
    runtime: Option<std::path::PathBuf>,
    /// CPU threads of the model server (default: the physical cores minus one).
    #[arg(long = "assistant-threads")]
    threads: Option<u32>,
    /// The model server's device: `auto` (default: the best hardware GPU, else the CPU),
    /// `cpu`, or a GPU's PCI address such as `0000:0c:00.0`.
    #[arg(long = "assistant-device")]
    device: Option<String>,
    #[cfg(feature = "dev-endpoint")]
    #[command(flatten)]
    development: DevelopmentAssistant,
}

/// The 2c-1 development endpoint (development builds only, never a release; tests).
#[cfg(feature = "dev-endpoint")]
#[derive(clap::Args)]
struct DevelopmentAssistant {
    /// Development only: a hand-started llama-server at `http://127.0.0.1:<port>`,
    /// `http://[::1]:<port>` or an absolute Unix socket path; no endpoint check. It is
    /// primed and calibrated like the runtime's own child.
    #[arg(long = "assistant-dev-endpoint", requires = "on")]
    endpoint: Option<String>,
    /// Development only: the file holding that server's API key.
    #[arg(long = "assistant-dev-token-file", requires = "endpoint")]
    token_file: Option<std::path::PathBuf>,
}

/// The API reviewer's development flags (development builds only, never a release; the browser
/// check's fake provider on loopback). The stored base URL stays an ordinary `https://<host>`
/// URL and passes the normal settings validation; only the reviewer's transport differs.
#[cfg(feature = "dev-endpoint")]
#[derive(clap::Args)]
struct DevelopmentReviewer {
    /// Development only: the reviewer's HTTPS client resolves this host to a fixed loopback
    /// address, `host=127.0.0.1:port` (repeatable). Only the address is replaced: the port
    /// still comes from the stored base URL (an explicit port there wins, else 443), so the
    /// fake's port belongs in the base URL. Every other host stays public-only.
    #[arg(
        long = "reviewer-dev-resolve",
        value_name = "HOST=ADDR",
        value_parser = parse_reviewer_dev_resolve
    )]
    resolve: Vec<(String, std::net::SocketAddr)>,
    /// Development only: the PEM file holding the only root CA the reviewer's HTTPS client
    /// trusts (the browser check's throwaway CA).
    #[arg(long = "reviewer-dev-ca", value_name = "PEM")]
    ca: Option<std::path::PathBuf>,
}

/// The value parser of `--reviewer-dev-resolve`, in the library so the rule is tested there.
#[cfg(feature = "dev-endpoint")]
fn parse_reviewer_dev_resolve(raw: &str) -> Result<(String, std::net::SocketAddr), String> {
    mimik::sources::reviewer::development::parse_resolve(raw)
}

/// The data directory: the database's folder, absolute.
fn data_dir(database: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let folder = database
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(
            || std::path::PathBuf::from("."),
            std::path::Path::to_path_buf,
        );
    std::path::absolute(folder)
}

/// Makes the data folder and its missing parents with an explicit mode of 0700, so the folders
/// Mimik makes do not depend on the umask (Ubuntu's default 002 would make them group-writable).
/// A folder that already exists keeps its mode.
fn create_data_dir(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// The assistant `--assistant` asks for: the runtime manager over the data directory.
async fn assistant(
    args: &Args,
    data_dir: &std::path::Path,
    store: &Store,
) -> Result<mimik::assistant::AssistantHandle, Box<dyn std::error::Error>> {
    #[cfg(feature = "dev-endpoint")]
    if let Some(endpoint) = args.assistant.development.endpoint.clone() {
        let token_file = args
            .assistant
            .development
            .token_file
            .clone()
            .ok_or("--assistant-dev-endpoint needs --assistant-dev-token-file.")?;
        let handle = mimik::assistant::AssistantHandle::development(
            mimik::assistant::development::Config {
                endpoint,
                token_file,
                model: args
                    .assistant
                    .model
                    .clone()
                    .unwrap_or_else(|| mimik::assistant::DEFAULT_MODEL.to_owned()),
                model_sha256: args.assistant.model_sha256.clone(),
                model_alias: args.assistant.model_alias.clone(),
            },
        )?
        .with_stored_reminders(store.clone())
        .await?;
        println!("DEVELOPMENT ONLY: assistant on, development endpoint (no endpoint check).");
        return Ok(handle);
    }
    let handle = mimik::assistant::AssistantHandle::runtime(
        mimik::assistant::RuntimeConfig {
            data_dir: data_dir.to_path_buf(),
            models_dir: args.assistant.models_dir.clone(),
            runtime_dir: args.assistant.runtime.clone(),
            model: args.assistant.model.clone(),
            model_sha256: args.assistant.model_sha256.clone(),
            model_alias: args.assistant.model_alias.clone(),
            threads: args.assistant.threads,
            device: args.assistant.device.clone(),
        },
        store.clone(),
    )
    .await?;
    println!("Assistant on: the model server is starting (see /admin/assistant).");
    Ok(handle)
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Account(account_cli::AccountCommand),
    /// Capture a redacted wiring comparison ticket; no automatic approval.
    CompareDefinition {
        #[arg(long)]
        id: i64,
        #[arg(long)]
        published: bool,
    },
    /// Explicitly approve originals compared with the exact current ticket.
    ApproveDefinition {
        #[arg(long)]
        id: i64,
        #[arg(long)]
        published: bool,
        #[arg(long)]
        comparison_hash: String,
        #[arg(long)]
        actor: String,
        #[arg(long)]
        rationale: String,
        #[arg(long)]
        originals_compared: bool,
    },
    /// Show an immutable published definition and current wiring status.
    ShowDefinitionVersion {
        #[arg(long)]
        id: i64,
    },
    /// Withdraw only the current approval, retaining all history.
    WithdrawDefinition {
        #[arg(long)]
        id: i64,
        #[arg(long)]
        expected_approval: i64,
        #[arg(long)]
        actor: String,
        #[arg(long)]
        rationale: String,
    },
    /// Import a strict proposal as a draft; zero expected revision means create only.
    ImportDefinitionDraft {
        #[arg(long)]
        file: std::path::PathBuf,
        #[arg(long)]
        expected_revision: i64,
    },
    /// Show a stored proposal by its positive database row ID; never approves it.
    ShowDefinitionDraft {
        #[arg(long)]
        id: i64,
    },
    /// List up to 100 drafts after an exclusive row-ID cursor.
    ListDefinitionDrafts {
        #[arg(long)]
        game_id: String,
        #[arg(long)]
        edition_id: String,
        #[arg(long, default_value_t = 0)]
        after_id: i64,
    },
    /// Import a strict catalogue as a draft; zero expected revision means create only.
    /// Prints metadata only (ids, revision, hash, counts), never names, keys or text.
    ImportCatalogueDraft {
        #[arg(long)]
        file: std::path::PathBuf,
        #[arg(long)]
        expected_revision: i64,
    },
    /// Show a stored catalogue draft's metadata by its positive database row ID.
    ShowCatalogueDraft {
        #[arg(long)]
        id: i64,
    },
    /// Compare a catalogue draft with its latest sealed version: counts and a ticket only.
    CompareCatalogue {
        #[arg(long)]
        id: i64,
    },
    /// Publish a catalogue draft as the next sealed version with the exact current ticket.
    PublishCatalogue {
        #[arg(long)]
        id: i64,
        #[arg(long)]
        comparison_hash: String,
        #[arg(long)]
        actor: String,
        #[arg(long)]
        rationale: String,
    },
    /// Show a sealed catalogue version's metadata (latest by default) after re-verifying it.
    ShowCatalogueVersion {
        #[arg(long)]
        game: String,
        #[arg(long)]
        edition: String,
        #[arg(long)]
        catalogue: String,
        #[arg(long)]
        version: Option<i64>,
    },
    /// Owner integrity check of every catalogue version and the name index.
    VerifyCatalogues,
    /// Rebuild the derived catalogue name index from the latest sealed versions.
    RebuildCatalogueIndex,
    /// Register a stable game/edition pair; this does not enable a generic sheet.
    RegisterRuleset {
        #[arg(long)]
        game_id: String,
        #[arg(long)]
        game_label: String,
        #[arg(long)]
        edition_id: String,
        #[arg(long)]
        edition_label: String,
    },
    /// Associate an exact legacy edition label with a registered same-game edition.
    RegisterRulesetAlias {
        #[arg(long)]
        game_id: String,
        #[arg(long)]
        edition_id: String,
        #[arg(long)]
        legacy_edition: String,
    },
    /// List stable identities and sheet availability as JSON.
    ListRulesets,
    /// Import a prepared source bundle, always unreviewed.
    ImportSource {
        #[arg(long)]
        bundle: std::path::PathBuf,
        #[arg(long)]
        pdf: std::path::PathBuf,
    },
    /// Import extraction advice; never changes evidence or review state.
    ImportSuggestions {
        #[arg(long)]
        source: i64,
        #[arg(long)]
        report: std::path::PathBuf,
    },
    /// Choose the primary reading for PDF pages (recovers pages left unresolved by overlapping
    /// readings). Recorded as actor `operator:cli`.
    SetPrimarySource {
        /// SHA-256 of the original PDF (lowercase hex), as shown on the source.
        #[arg(long)]
        document_pdf_sha256: String,
        /// PDF pages, for example `3,5-7`.
        #[arg(long)]
        pages: String,
        /// The source (reading) to select; it must cover every page.
        #[arg(long)]
        source: i64,
        #[arg(long)]
        rationale: String,
    },
}

fn main() {
    if let Err(error) = start() {
        // Display, not Debug: real line breaks, no quotes.
        eprintln!("Error: {}", describe(error.as_ref()));
        std::process::exit(1);
    }
}

/// The error's message; for an I/O cause, the operating system's reason too (it names no
/// path or content). Other causes (JSON, sheet data) can quote user text and stay out.
fn describe(error: &(dyn std::error::Error + 'static)) -> String {
    let message = error.to_string();
    let mut cause = error.source();
    while let Some(source) = cause {
        if let Some(io) = source.downcast_ref::<std::io::Error>() {
            return format!("{message}: {io}");
        }
        cause = source.source();
    }
    message
}

fn start() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("pdf-worker")) {
        let args: Vec<_> = std::env::args_os().skip(2).collect();
        if args.len() != 2 || args[0] != "--spec" {
            std::process::exit(mimik::sources::worker::Error::Unsupported.exit_code());
        }
        std::process::exit(
            match mimik::sources::worker::run_entry(std::path::Path::new(&args[1])) {
                Ok(()) => 0,
                Err(reason) => reason.exit_code(),
            },
        );
    }
    // The hidden runner runs before any thread or runtime starts (it sets the parent-death
    // signal and executes in place).
    let raw: Vec<String> = std::env::args().collect();
    if raw.get(1).map(String::as_str) == Some("assistant-runner") {
        std::process::exit(mimik::assistant::runner_main(&raw[2..]));
    }
    if raw.get(1).map(String::as_str) == Some("assistant-apparmor-profile") {
        std::process::exit(mimik::assistant::apparmor_profile_main(&raw[2..]));
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    validate_serving_args(&args)?;
    let auth = !args.no_auth;
    let mut options = server_options(&args, std::env::var("MIMIK_EXTERNAL_URL").ok())?;
    // Absolute once, so every message names the same file.
    let path = database_path(args.database.clone(), std::env::var_os("MIMIK_DATABASE"))?;
    let path = std::path::absolute(&path).unwrap_or(path);
    // A database that does not exist yet has no Owner binding: a launch that owner setup
    // refuses leaves neither a new database nor its folder behind. When the check itself fails
    // (an inaccessible parent), opening the database below reports the reason.
    let owner_required = auth && args.command.is_none();
    if owner_required && !path.try_exists().unwrap_or(true) {
        return Err(owner_setup_required(&path));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_data_dir(parent)?;
    }
    let store = Store::open(&path)?;
    // A launch that owner setup refuses starts nothing, the model server included.
    if owner_required {
        require_owner(&store, &path).await?;
    }
    // Every check that can end the launch comes before the model server starts.
    // A start-up order check (`dev-endpoint` builds) fails this very call, so the check and its
    // test cannot drift apart.
    #[cfg(feature = "dev-endpoint")]
    let unindexed = if args.dev_fail_search_check {
        Err(mimik::AppError::Invalid(
            "the search index check failed (forced by --dev-fail-search-check)",
        ))
    } else {
        store.search_index_failures().await
    }?;
    #[cfg(not(feature = "dev-endpoint"))]
    let unindexed = store.search_index_failures().await?;
    if unindexed > 0 {
        eprintln!(
            "warning: {unindexed} source unit(s) could not be normalised for search and are excluded from lookup; review them as corrected or rejected (see docs/sources-and-retrieval.md)."
        );
    }
    if let Some(command) = args.command {
        return local_command(&store, command, &data_dir(&path)?).await;
    }
    // Orphan files of a failed import; recent files and a busy lock are skipped. It runs first
    // and whatever else fails; it is also run with the uploads sweep.
    if store.sweep_pdf_store().await.is_err() {
        eprintln!("warning: the stored-PDF orphan sweep failed; it runs again at the next start.");
    }
    if store.pdf_store_shared().unwrap_or(false) {
        eprintln!(
            "warning: another database shares this sources/ folder; the stored-PDF sweep deletes nothing. Give each database its own folder (see docs/sources-and-retrieval.md)."
        );
    }
    let missing = store.missing_pdf_count().await?;
    if missing > 0 {
        eprintln!(
            "warning: {missing} source(s) have no stored PDF file (imported before the PDF store, or the sources/ folder was not restored with the database); a use that needs the PDF fails with a pdf_corrupt error until the source is imported again (see docs/sources-and-retrieval.md)."
        );
    }
    if args.assistant.on {
        options.assistant = Some(assistant(&args, &data_dir(&path)?, &store).await?);
    }
    // The API reviewer's job manager: one job at a time, opened once; a job that was running
    // is marked interrupted here, its succeeded pages stay and can still be saved as a report.
    // In a dev-endpoint build with the reviewer's development flags, over the development
    // transport (loopback fake provider) instead of the shipped one.
    options.reviewer = Some(reviewer_manager(&args, &store).await?);
    #[cfg(target_os = "linux")]
    if auth {
        let upload_store = store.clone();
        let data = data_dir(&path)?;
        options.uploads = Some(
            tokio::task::spawn_blocking(move || {
                #[cfg(feature = "dev-endpoint")]
                if let Some(delay) = args.upload_dev_worker_ms {
                    return mimik::sources::uploads::Uploads::open_development(
                        upload_store,
                        &data,
                        std::time::Duration::from_millis(delay),
                    );
                }
                mimik::sources::uploads::Uploads::open(upload_store, &data)
            })
            .await??,
        );
    }
    let assistant = options.assistant.clone();
    let served = serve(store, auth, options, &path).await;
    if let Some(assistant) = assistant {
        assistant.shutdown().await;
    }
    served
}

/// The local operator commands that print their results.
async fn local_command(
    store: &Store,
    command: Command,
    data: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(command) = publication_command(store, command).await? else {
        return Ok(());
    };
    match command {
        Command::ImportDefinitionDraft {
            file,
            expected_revision,
        } => println!(
            "{}",
            serde_json::to_string_pretty(
                &store
                    .import_definition_draft(&file, expected_revision)
                    .await?
            )?
        ),
        Command::ShowDefinitionDraft { id } => println!(
            "{}",
            serde_json::to_string_pretty(&store.definition_draft(id).await?)?
        ),
        Command::ListDefinitionDrafts {
            game_id,
            edition_id,
            after_id,
        } => println!(
            "{}",
            serde_json::to_string_pretty(
                &store
                    .definition_drafts(game_id, edition_id, after_id)
                    .await?
            )?
        ),
        Command::ImportSource { bundle, pdf } => {
            import_source_command(store, &bundle, &pdf, data).await?;
        }
        Command::ImportSuggestions { source, report } => {
            let summary = store.import_suggestion_report(source, &report).await?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        Command::SetPrimarySource {
            document_pdf_sha256,
            pages,
            source,
            rationale,
        } => {
            let events = store
                .operator_set_primary_source(
                    document_pdf_sha256,
                    mimik::sources::parse_page_list(&pages)?,
                    source,
                    rationale,
                )
                .await?;
            println!("Source {source} selected for {} page(s).", events.len());
        }
        Command::RegisterRuleset {
            game_id,
            game_label,
            edition_id,
            edition_label,
        } => {
            store
                .register_ruleset(mimik::registry::RegisterRuleset {
                    game_id,
                    game_label,
                    edition_id,
                    edition_label,
                })
                .await?;
            println!(
                "Ruleset registered. Registration does not approve sources or provide a generic sheet."
            );
        }
        Command::RegisterRulesetAlias {
            game_id,
            edition_id,
            legacy_edition,
        } => {
            store
                .register_ruleset_alias(mimik::registry::RegisterAlias {
                    game_id,
                    edition_id,
                    legacy_edition,
                })
                .await?;
            println!(
                "Exact legacy alias registered; matching unresolved records associated without changing their data or review state."
            );
        }
        Command::ListRulesets => println!(
            "{}",
            serde_json::to_string_pretty(&store.rulesets().await?)?
        ),
        _ => return Err("Unexpected command dispatcher state".into()),
    }
    Ok(())
}

/// The API reviewer's job manager, opened once at startup: the shipped transport, or in a
/// `dev-endpoint` build that was started with `--reviewer-dev-resolve`/`--reviewer-dev-ca`,
/// the development transport built from them (the browser check's loopback fake provider).
async fn reviewer_manager(
    args: &Args,
    store: &Store,
) -> Result<mimik::sources::reviewer::job::Manager, Box<dyn std::error::Error>> {
    #[cfg(feature = "dev-endpoint")]
    if !args.reviewer_development.resolve.is_empty() || args.reviewer_development.ca.is_some() {
        let ca_pem = match &args.reviewer_development.ca {
            Some(path) => Some(std::fs::read(path)?),
            None => None,
        };
        println!(
            "DEVELOPMENT ONLY: the API reviewer uses the development transport (--reviewer-dev-*)."
        );
        return Ok(mimik::sources::reviewer::development::open_manager(
            store.clone(),
            args.reviewer_development.resolve.clone(),
            ca_pem,
        )
        .await?);
    }
    #[cfg(not(feature = "dev-endpoint"))]
    let _ = args;
    Ok(mimik::sources::reviewer::job::Manager::open(store.clone()).await?)
}

fn validate_serving_args(args: &Args) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(all(target_os = "linux", feature = "dev-endpoint"))]
    if args.command.is_some() && args.upload_dev_worker_ms.is_some() {
        return Err("Serving options cannot be combined with operator subcommands.".into());
    }
    #[cfg(feature = "dev-endpoint")]
    if args.command.is_some()
        && (!args.reviewer_development.resolve.is_empty() || args.reviewer_development.ca.is_some())
    {
        return Err("Serving options cannot be combined with operator subcommands.".into());
    }
    if args.command.is_some()
        && (args.no_auth
            || args.loopback
            || args.assistant.on
            || args.lan_address.is_some()
            || args.external_url.is_some())
    {
        return Err("Serving options cannot be combined with operator subcommands.".into());
    }
    Ok(())
}
/// The database file: `--database`, else `MIMIK_DATABASE`, else `data/mimik.sqlite3`. An empty
/// path is refused (`SQLite` would open an anonymous temporary database instead of a file).
fn database_path(
    explicit: Option<std::path::PathBuf>,
    environment: Option<std::ffi::OsString>,
) -> Result<std::path::PathBuf, &'static str> {
    let path = explicit
        .or_else(|| environment.map(Into::into))
        .unwrap_or_else(|| "data/mimik.sqlite3".into());
    if path.as_os_str().is_empty() {
        return Err(EMPTY_DATABASE_PATH);
    }
    Ok(path)
}

const EMPTY_DATABASE_PATH: &str = "The database path is empty. Set --database or MIMIK_DATABASE to a file, or unset them for data/mimik.sqlite3 in the working directory.";

fn server_options(
    args: &Args,
    external_env: Option<String>,
) -> Result<mimik::auth::AuthOptions, Box<dyn std::error::Error>> {
    if args.command.is_some() {
        return Ok(mimik::auth::AuthOptions::default());
    }
    let external_value = args
        .external_url
        .clone()
        .or(external_env.filter(|value| !value.is_empty()));
    if args.no_auth && external_value.is_some() {
        return Err(
            "external_url requires authentication; remove it before using --no-auth.".into(),
        );
    }
    let network = if !args.no_auth && !args.loopback {
        mimik::network::Network::discover(args.lan_address)?
    } else {
        mimik::network::Network::Loopback
    };
    let external_url = if args.no_auth {
        None
    } else {
        external_value
            .map(|value| mimik::network::external_url(&value, network))
            .transpose()?
    };
    Ok(mimik::auth::AuthOptions {
        assistant: None,
        network,
        external_url,
        ..mimik::auth::AuthOptions::default()
    })
}

/// Refuses an authenticated launch whose database has no Owner binding, naming the database
/// by its absolute path.
async fn require_owner(
    store: &Store,
    path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    match mimik::accounts::Accounts::new(store.clone())
        .require_owner_binding()
        .await
    {
        Ok(()) => Ok(()),
        Err(mimik::AppError::Invalid(mimik::accounts::OWNER_BINDING_REQUIRED)) => {
            Err(owner_setup_required(path))
        }
        Err(error) => Err(error.into()),
    }
}

/// The refusal of an authenticated launch without an Owner, naming the database by its
/// absolute path.
fn owner_setup_required(path: &std::path::Path) -> Box<dyn std::error::Error> {
    format!(
        "Owner setup is required for database {}.\nRun: mimik bootstrap-owner --login owner --display-name Owner --password-file private/owner.password\nUse the same --database or MIMIK_DATABASE setting as this launch. See docs/auth-and-sessions.md for preparing the private password file.",
        path.display()
    )
    .into()
}

async fn serve(
    store: Store,
    auth: bool,
    options: mimik::auth::AuthOptions,
    path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind(options.network.bind_address()).await?;
    if auth {
        return mimik::auth::serve_with_options(listener, store, options).await;
    }
    println!(
        "Mimik unauthenticated prototype — not secured by account setup: http://127.0.0.1:3000 (database: {})",
        path.display()
    );
    axum::serve(listener, app(store))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

async fn publication_command(
    store: &Store,
    command: Command,
) -> Result<Option<Command>, Box<dyn std::error::Error>> {
    match command {
        Command::Account(command) => account_cli::run(store.clone(), command).await?,
        Command::CompareDefinition { id, published } => println!(
            "{}",
            serde_json::to_string_pretty(&store.compare_definition(id, published).await?)?
        ),
        Command::ApproveDefinition {
            id,
            published,
            comparison_hash,
            actor,
            rationale,
            originals_compared,
        } => println!(
            "{}",
            serde_json::to_string_pretty(
                &store
                    .approve_definition(
                        id,
                        published,
                        mimik::definitions::ApprovalRequest {
                            comparison_hash,
                            actor,
                            rationale,
                            originals_compared
                        }
                    )
                    .await?
            )?
        ),
        Command::ShowDefinitionVersion { id } => println!(
            "{}",
            serde_json::to_string_pretty(&store.definition_version(id).await?)?
        ),
        Command::WithdrawDefinition {
            id,
            expected_approval,
            actor,
            rationale,
        } => {
            store
                .withdraw_definition(id, expected_approval, actor, rationale)
                .await?;
            println!("Current wiring approval withdrawn; immutable history retained.");
        }
        other => return catalogue_command(store, other).await,
    }
    Ok(None)
}

/// Catalogue drafts print metadata only (plan D6); errors carry static codes.
async fn catalogue_command(
    store: &Store,
    command: Command,
) -> Result<Option<Command>, Box<dyn std::error::Error>> {
    match command {
        Command::ImportCatalogueDraft {
            file,
            expected_revision,
        } => println!(
            "{}",
            serde_json::to_string_pretty(
                &store
                    .import_catalogue_draft(&file, expected_revision)
                    .await?
            )?
        ),
        Command::ShowCatalogueDraft { id } => println!(
            "{}",
            serde_json::to_string_pretty(&store.catalogue_draft(id).await?)?
        ),
        Command::CompareCatalogue { id } => println!(
            "{}",
            serde_json::to_string_pretty(&store.compare_catalogue(id).await?)?
        ),
        Command::PublishCatalogue {
            id,
            comparison_hash,
            actor,
            rationale,
        } => println!(
            "{}",
            serde_json::to_string_pretty(
                &store
                    .publish_catalogue(
                        id,
                        mimik::catalogues::PublishRequest {
                            comparison_hash,
                            actor,
                            rationale,
                        },
                    )
                    .await?
            )?
        ),
        Command::ShowCatalogueVersion {
            game,
            edition,
            catalogue,
            version,
        } => println!(
            "{}",
            serde_json::to_string_pretty(
                &store
                    .catalogue_version(game, edition, catalogue, version)
                    .await?
            )?
        ),
        Command::VerifyCatalogues => {
            let report = store.verify_catalogues().await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.problems.is_empty() {
                return Err("Catalogue integrity check failed.".into());
            }
        }
        Command::RebuildCatalogueIndex => println!(
            "{}",
            serde_json::to_string_pretty(&store.rebuild_catalogue_index().await?)?
        ),
        other => return Ok(Some(other)),
    }
    Ok(None)
}

/// `import-source`: register the bundle and read the word boxes the table shapes use.
async fn import_source_command(
    store: &Store,
    bundle: &std::path::Path,
    pdf: &std::path::Path,
    data: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "linux")]
    let (id, words) = store.import_source_with_words(bundle, pdf, data).await?;
    #[cfg(not(target_os = "linux"))]
    let (id, words) = {
        let _ = data;
        (
            store.import_source(bundle, pdf).await?,
            mimik::sources::WordsReport {
                unavailable: Some("not supported on this platform".into()),
                ..Default::default()
            },
        )
    };
    println!("{}", import_source_message(id));
    println!("{}", import_words_message(&words));
    Ok(())
}

/// What `import-source` prints; the review screen is the Owner materials page.
fn import_source_message(id: impl std::fmt::Display) -> String {
    format!(
        "Registered source {id}. New imports are unreviewed; existing imports retain their review state. Review it at /admin/materials."
    )
}

/// What `import-source` says about the word boxes the table shapes read.
fn import_words_message(words: &mimik::sources::WordsReport) -> String {
    let mut message = match (&words.unavailable, words.stored) {
        (Some(reason), 0) => format!(
            "Word boxes were not read ({reason}); {} page(s) have none. Tables still draft from each line's text; run import-source again where the worker is available to add them.",
            words.missing
        ),
        (Some(reason), stored) => format!(
            "Word boxes stored for {stored} page(s), then the worker became unavailable ({reason}); {} page(s) have none. Run import-source again to add them.",
            words.missing
        ),
        (None, 0) if words.missing == 0 && words.size_mismatch == 0 => {
            "Word boxes: every page already has them.".to_owned()
        }
        (None, stored) if words.missing == 0 => format!("Word boxes stored for {stored} page(s)."),
        (None, stored) => format!(
            "Word boxes stored for {stored} page(s); {} page(s) have none (the worker could not read them). Run import-source again to retry.",
            words.missing
        ),
    };
    if words.size_mismatch > 0 {
        use std::fmt::Write as _;
        let _ = write!(
            message,
            " {} page(s) differ in size from the bundle, so they stay without words (running again will not help).",
            words.size_mismatch
        );
    }
    message
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
