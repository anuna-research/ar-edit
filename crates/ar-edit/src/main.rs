mod cli;
mod edit_export;
#[cfg(feature = "tui")]
mod tui;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process;

use ar_edit_core::models::{EditDocument, Shot, ShotRange, Source};
use ar_edit_core::playback;
use clap::Parser;
use cli::{
    exit_code, Cli, Commands, EditCommand, IndexCommand, PlayArgs, RangeArgs, SchemaCommand,
    SearchType, SessionCommand, TranscriptsCommand,
};

use std::thread;

// ---------------------------------------------------------------------------
// CLI error with exit code classification (CON-009)
// ---------------------------------------------------------------------------

/// An error that carries an exit code for the process.
///
/// Wrap core-library errors with one of the constructors (`user`, `system`,
/// `validation`) so that `main()` can extract the correct exit code.
#[derive(Debug)]
struct CliError {
    message: String,
    code: i32,
}

impl CliError {
    fn user(msg: impl std::fmt::Display) -> Self {
        Self {
            message: msg.to_string(),
            code: exit_code::USER_ERROR,
        }
    }

    fn system(msg: impl std::fmt::Display) -> Self {
        Self {
            message: msg.to_string(),
            code: exit_code::SYSTEM_ERROR,
        }
    }

    fn validation(msg: impl std::fmt::Display) -> Self {
        Self {
            message: msg.to_string(),
            code: exit_code::VALIDATION_ERROR,
        }
    }

    fn with_hint(mut self, hint: &str) -> Self {
        self.message = format!("{}\n\n  Hint: {hint}", self.message);
        self
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

/// Extension trait for classifying Result errors with exit codes.
trait ResultExt<T> {
    fn user_err(self) -> anyhow::Result<T>;
    fn system_err(self) -> anyhow::Result<T>;
}

impl<T, E: std::fmt::Display> ResultExt<T> for Result<T, E> {
    fn user_err(self) -> anyhow::Result<T> {
        self.map_err(|e| anyhow::Error::new(CliError::user(&e)))
    }
    fn system_err(self) -> anyhow::Result<T> {
        self.map_err(|e| anyhow::Error::new(CliError::system(&e)))
    }
}

fn main() {
    // Respect NO_COLOR (https://no-color.org/) and TERM=dumb per clig.dev guidelines.
    if std::env::var_os("NO_COLOR").is_some() || std::env::var("TERM").as_deref() == Ok("dumb") {
        std::env::set_var("NO_COLOR", "1");
    }

    let cli = Cli::parse();

    let code = match run(&cli) {
        Ok(()) => exit_code::SUCCESS,
        Err(e) => {
            let code = e
                .downcast_ref::<CliError>()
                .map(|ce| ce.code)
                .unwrap_or(exit_code::USER_ERROR);

            if cli.json {
                let msg = serde_json::json!({ "error": format!("{e:#}") });
                eprintln!("{msg}");
            } else {
                eprintln!("Error: {e:#}");
            }
            code
        }
    };

    process::exit(code);
}

fn run(cli: &Cli) -> anyhow::Result<()> {
    match &cli.command {
        // ---- Realtime collaboration (SPEC-003) ----
        Commands::Daemon { edit } => {
            #[cfg(unix)]
            {
                // The daemon now OWNS the canonical edit store (ADR-011): it
                // loads `edits/<name>.edit.json`, applies IPC mutations to it,
                // and persists it back — a single store, so a live session and a
                // one-shot command never diverge (OQ-8).
                let edit_name = edit.clone().ok_or_else(|| {
                    anyhow::Error::new(CliError::user(
                        "specify which edit to host: `ar-edit daemon --edit <name>`",
                    ))
                })?;
                let sock = session_socket();
                let path = edit_path(&edit_name);
                let store = if path.exists() {
                    load_store(&edit_name)?
                } else {
                    ar_edit_collab::store::PersistentEdit::create(&edit_name, local_actor())
                };
                let json = cli.json;
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(async move {
                    let daemon = ar_edit_collab::shell::daemon::Daemon::bind(&sock, path, store)
                        .map_err(|e| anyhow::anyhow!("daemon bind failed: {e}"))?;
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "socket": sock.display().to_string(),
                                "edit": edit_name,
                                "status": "listening",
                            })
                        );
                    } else {
                        println!(
                            "Session daemon for '{edit_name}' listening on {}",
                            sock.display()
                        );
                        println!(
                            "(Ctrl-C to stop; clients attach via `ar-edit edit …` — REQ-090.)"
                        );
                    }
                    daemon.run().await;
                    Ok::<(), anyhow::Error>(())
                })?;
                Ok(())
            }
            #[cfg(not(unix))]
            {
                // The session daemon uses a Unix-domain socket; the Windows
                // named-pipe equivalent is SPEC-003 OQ-8.
                anyhow::bail!(
                    "the session daemon is only supported on Unix (Windows named-pipe IPC is OQ-8)"
                )
            }
        }
        Commands::Share => {
            let phrase = ar_edit_collab::recognise::phrase::generate_secure();
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "phrase": phrase.render(),
                        "channel": phrase.channel,
                        "note": "establishing the live session needs --features collab-transport and the ADR-009-reviewed SPAKE2 pairing",
                    })
                );
            } else {
                println!(
                    "Share this pairing phrase with your collaborator:\n\n    {}\n\nThey join with:  ar-edit pair {}",
                    phrase.render(),
                    phrase.render()
                );
            }
            Ok(())
        }
        Commands::Pair { phrase } => {
            // LangSec (CON-013): fully recognise the phrase BEFORE any network
            // action; a malformed phrase fails closed with exit code 1 and
            // opens no socket (SPEC-003 TEST-078).
            match ar_edit_collab::recognise::phrase::parse(phrase) {
                Ok(p) => {
                    if cli.json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "phrase": p.render(),
                                "channel": p.channel,
                                "status": "phrase-valid",
                                "note": "live session join requires the collab-transport build + reviewed SPAKE2 (ADR-009)",
                            })
                        );
                    } else {
                        println!(
                            "Pairing phrase accepted (channel {}). Live session join requires a \
                             collab-transport build and the reviewed SPAKE2 pairing (ADR-009).",
                            p.channel
                        );
                    }
                    Ok(())
                }
                Err(e) => anyhow::bail!("invalid pairing phrase '{phrase}': {e}"),
            }
        }
        Commands::Session { command } => {
            #[cfg(unix)]
            {
                use ar_edit_collab::shell::daemon::{DaemonClient, Request, Response};
                let sock = session_socket();
                let json = cli.json;
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(async move {
                    // Query the live daemon; a missing one is *not* success —
                    // peers/leave must report the real state (CON-012) and the
                    // documented exit code 1 when there is no session.
                    let mut client = match DaemonClient::connect(&sock).await {
                        Ok(c) => c,
                        Err(_) => {
                            return Err(anyhow::Error::new(CliError::user(
                                "no active collaborative session (start one with `ar-edit daemon`)",
                            )))
                        }
                    };
                    let shot_count = match client.request(&Request::Status).await {
                        Ok(Response::Status { shot_count, .. }) => shot_count,
                        Ok(other) => {
                            return Err(anyhow::anyhow!("unexpected daemon response: {other:?}"))
                        }
                        Err(e) => {
                            return Err(anyhow::Error::new(CliError::system(format!(
                                "session daemon query failed: {e}"
                            ))))
                        }
                    };
                    let socket = sock.display().to_string();
                    match command {
                        SessionCommand::Status => {
                            if json {
                                println!(
                                    "{}",
                                    serde_json::json!({
                                        "session": { "socket": socket, "shot_count": shot_count },
                                        "status": "active"
                                    })
                                );
                            } else {
                                println!(
                                    "Active collaborative session on {socket} ({shot_count} shots)."
                                );
                            }
                        }
                        SessionCommand::Peers => {
                            // The in-memory daemon does not yet maintain a peer
                            // registry (presence is OQ); report the session truthfully.
                            if json {
                                println!(
                                    "{}",
                                    serde_json::json!({
                                        "session": { "socket": socket },
                                        "peers": [],
                                        "status": "active",
                                        "note": "peer presence tracking is not yet wired into the daemon"
                                    })
                                );
                            } else {
                                println!(
                                    "Active session on {socket} — peer presence tracking is not yet available."
                                );
                            }
                        }
                        SessionCommand::Leave => {
                            // A single CLI invocation cannot tear down the shared
                            // daemon; surface how to actually leave.
                            if json {
                                println!(
                                    "{}",
                                    serde_json::json!({
                                        "session": { "socket": socket },
                                        "status": "active",
                                        "note": "stop the session daemon to leave; per-client leave is OQ"
                                    })
                                );
                            } else {
                                println!(
                                    "Active session on {socket}. Stop the session daemon to leave."
                                );
                            }
                        }
                    }
                    Ok::<(), anyhow::Error>(())
                })?;
                Ok(())
            }
            #[cfg(not(unix))]
            {
                let _ = command;
                Err(anyhow::Error::new(CliError::user(
                    "no active collaborative session (the session daemon is Unix-only — OQ-8)",
                )))
            }
        }
        Commands::Init { name } => {
            let path = PathBuf::from(name);
            let manifest = ar_edit_core::project::init(&path)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&manifest)?);
            } else {
                println!(
                    "Initialized project '{}' at {}",
                    manifest.name,
                    path.display()
                );
            }
            Ok(())
        }
        Commands::Add { files } => {
            let added = ar_edit_core::project::add(Path::new("."), files)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&added)?);
            } else {
                for s in &added {
                    println!("Added source {}: {}", s.id, s.original_filename);
                }
            }
            Ok(())
        }
        Commands::Doctor => {
            let result = ar_edit_core::project::doctor();
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                let check = |name: &str, dep: &ar_edit_core::project::DepStatus| {
                    if dep.found {
                        println!("  {} {}", name, dep.version.as_deref().unwrap_or("found"));
                    } else if let Some(fb) = &dep.fallback {
                        let hint = dep
                            .install_hint
                            .as_deref()
                            .map(|h| format!("  Install: {h}"))
                            .unwrap_or_default();
                        println!("  {name} missing (fallback: {fb}){hint}");
                    } else {
                        let hint = dep
                            .install_hint
                            .as_deref()
                            .map(|h| format!("  Install: {h}"))
                            .unwrap_or_default();
                        println!("  {name} MISSING{hint}");
                    }
                };
                println!("Dependencies:");
                check("ffmpeg", &result.ffmpeg);
                check("ffprobe", &result.ffprobe);
                check("whisper-cli", &result.whisper);
                check("vlc", &result.vlc);
                // Overlay capability: drawtext requires a libfreetype-enabled ffmpeg.
                if result.overlay_drawtext.found {
                    println!("  overlay (drawtext) available");
                } else {
                    let hint = result
                        .overlay_drawtext
                        .install_hint
                        .as_deref()
                        .map(|h| format!("  {h}"))
                        .unwrap_or_default();
                    println!("  overlay (drawtext) MISSING — --burn-overlay/--overlay unavailable.{hint}");
                }
            }
            Ok(())
        }
        Commands::Transcribe(args) => cmd_transcribe(cli, args),
        Commands::Transcripts { command } => match command {
            TranscriptsCommand::List => cmd_transcripts_list(cli),
            TranscriptsCommand::Read {
                source_id,
                with_markers,
            } => cmd_transcripts_read(cli, source_id, *with_markers),
            TranscriptsCommand::Search { query, source } => {
                cmd_transcripts_search(cli, query, source.as_deref())
            }
            TranscriptsCommand::Export { format, output } => {
                cmd_transcripts_export(cli, format, output.as_deref())
            }
        },
        Commands::Edit { command } => match command {
            EditCommand::Create { name } => {
                if name.trim().is_empty() {
                    anyhow::bail!("edit name must not be empty");
                }
                let path = edit_path(name);
                if path.exists() {
                    anyhow::bail!("edit '{name}' already exists");
                }
                let store = ar_edit_collab::store::PersistentEdit::create(name, local_actor());
                save_store(&store, name)?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&store.to_edit_document())?
                    );
                } else {
                    println!("Created edit '{name}'");
                }
                Ok(())
            }
            EditCommand::AddSegment(args) => {
                let range = parse_range(&args.range)?;

                // Eager validation: check source exists and range is in bounds
                let project_dir = PathBuf::from(".");
                let manifest = ar_edit_core::project::read_manifest(&project_dir)?;
                let errors = ar_edit_core::validate::validate_shot_source(
                    &args.source,
                    &range,
                    &manifest,
                    &project_dir,
                );
                if !errors.is_empty() {
                    let details: Vec<String> = errors.iter().map(|e| format!("  {e}")).collect();
                    anyhow::bail!("invalid segment:\n{}", details.join("\n"));
                }

                let mut session = EditSession::open(&args.edit)?;
                let author = local_author();
                let shot_id = session.add_shot(&args.source, range, &author)?;
                session.commit()?;
                if cli.json {
                    print_shots_json(&mut session)?;
                } else {
                    println!("Added {} to '{}' by {}", shot_id, args.edit, author);
                }
                Ok(())
            }
            EditCommand::MoveSegment {
                edit,
                shot,
                position,
            } => {
                let mut session = EditSession::open(edit)?;
                session.move_shot(shot, *position as usize)?;
                session.commit()?;
                if cli.json {
                    print_shots_json(&mut session)?;
                } else {
                    println!("Moved {shot} to position {position} in '{edit}'");
                }
                Ok(())
            }
            EditCommand::RemoveSegment { edit, shot } => {
                let mut session = EditSession::open(edit)?;
                session.remove_shot(shot)?;
                session.commit()?;
                if cli.json {
                    print_shots_json(&mut session)?;
                } else {
                    println!("Removed {shot} from '{edit}'");
                }
                Ok(())
            }
            EditCommand::TrimSegment(args) => {
                let range = parse_range(&args.range)?;
                let mut session = EditSession::open(&args.edit)?;

                // Find the shot's source for validation
                let shot_source = session
                    .shots()?
                    .into_iter()
                    .find(|s| s.id == args.shot)
                    .map(|s| s.source)
                    .ok_or_else(|| anyhow::anyhow!("shot '{}' not found", args.shot))?;

                // Eager validation: check range is in bounds for the source
                let project_dir = PathBuf::from(".");
                let manifest = ar_edit_core::project::read_manifest(&project_dir)?;
                let errors = ar_edit_core::validate::validate_shot_source(
                    &shot_source,
                    &range,
                    &manifest,
                    &project_dir,
                );
                if !errors.is_empty() {
                    let details: Vec<String> = errors.iter().map(|e| format!("  {e}")).collect();
                    anyhow::bail!("invalid segment:\n{}", details.join("\n"));
                }

                session.trim_shot(&args.shot, range)?;
                session.commit()?;
                if cli.json {
                    print_shots_json(&mut session)?;
                } else {
                    println!("Trimmed {} in '{}'", args.shot, args.edit);
                }
                Ok(())
            }
            EditCommand::Show { edit } => cmd_show(cli, edit),
            EditCommand::Export {
                edit,
                format,
                output,
                force,
                max_words,
            } => edit_export::run(cli, edit, *format, output.as_deref(), *force, *max_words),
            EditCommand::History { edit } => cmd_history(cli, edit),
            EditCommand::FromTranscript { file, output } => {
                cmd_from_transcript(cli, file, output.as_deref())
            }
            EditCommand::Note { edit, shot, text } => cmd_note(cli, edit, shot, text),
        },
        Commands::Undo { edit } => cmd_undo(cli, edit),
        Commands::Redo { edit } => cmd_redo(cli, edit),
        Commands::Validate { edit } => cmd_validate(cli, edit),
        Commands::Play(args) => cmd_play(cli, args),
        Commands::Render(args) => cmd_render(cli, args),
        Commands::Index(args) => match &args.command {
            Some(IndexCommand::Show { source_id }) => cmd_index_show(cli, source_id),
            Some(IndexCommand::SetDescription {
                source_id,
                scene,
                text,
            }) => cmd_index_set_description(cli, source_id, *scene, text),
            None => cmd_index_run(cli, &args.run),
        },
        Commands::Search(args) => cmd_search(cli, args),
        Commands::Mark(args) => cmd_mark(cli, args),
        Commands::Markers { source_id, label } => {
            cmd_markers(cli, source_id.as_deref(), label.as_deref())
        }
        Commands::Poi { command } => match command {
            cli::PoiCommand::Add(args) => cmd_poi_add(cli, args),
            cli::PoiCommand::List(args) => cmd_poi_list(cli, args),
            cli::PoiCommand::Remove(args) => cmd_poi_remove(cli, args),
        },
        Commands::Demo { command } => match command {
            cli::DemoCommand::Import(args) => cmd_demo_import(cli, args),
        },
        Commands::Schema { command } => match command {
            SchemaCommand::Edit => {
                println!("{}", ar_edit_core::schema::edit_document_schema());
                Ok(())
            }
        },
        Commands::Tui => {
            #[cfg(feature = "tui")]
            {
                tui::run(PathBuf::from("."))
            }
            #[cfg(not(feature = "tui"))]
            {
                anyhow::bail!(
                    "TUI support is not enabled. Rebuild with: cargo build --features tui"
                )
            }
        }
        Commands::Completions { shell } => {
            Cli::print_completions(*shell);
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Build the on-disk path for an edit document: `edits/<name>.edit.json`.
fn edit_path(name: &str) -> PathBuf {
    PathBuf::from("edits").join(format!("{name}.edit.json"))
}

/// The project-local CRDT actor id for file-store edits (ADR-011). Persisted at
/// `.ar-edit/actor` and shared with the session daemon, so an edit and its live
/// session carry the same site identity. New edits / migrations are owned by it.
fn local_actor() -> ar_edit_collab::ids::ActorId {
    use ar_edit_collab::ids::ActorId;
    let dir = PathBuf::from(".ar-edit");
    let path = dir.join("actor");
    if let Ok(s) = std::fs::read_to_string(&path) {
        if let Ok(n) = u64::from_str_radix(s.trim(), 16) {
            return ActorId(n);
        }
    }
    let actor = ActorId::generate();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(&path, format!("{:016x}\n", actor.0));
    actor
}

/// A human-readable author name for collaborative attribution (REQ-091),
/// autopopulated and cached. Priority: `AR_EDIT_AUTHOR` env → cached
/// `.ar-edit/author` → git `user.name` → OS username → `"unknown"`. The resolved
/// value is cached to `.ar-edit/author` (stable, and editable to override).
fn local_author() -> String {
    // Explicit override (wins, never cached).
    if let Ok(a) = std::env::var("AR_EDIT_AUTHOR") {
        let a = a.trim();
        if !a.is_empty() {
            return a.to_string();
        }
    }
    let path = PathBuf::from(".ar-edit").join("author");
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim();
        if !s.is_empty() {
            return s.to_string();
        }
    }
    // Autopopulate from the environment: git identity, then OS username.
    let resolved = git_user_name()
        .or_else(|| std::env::var("USER").ok())
        .or_else(|| std::env::var("USERNAME").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let _ = std::fs::create_dir_all(".ar-edit");
    let _ = std::fs::write(&path, format!("{resolved}\n"));
    resolved
}

/// `git config user.name`, if git is installed and configured.
fn git_user_name() -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["config", "user.name"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Load the canonical CRDT-backed edit store (ADR-011), transparently migrating
/// a legacy event-sourced document on first open (REQ-088).
fn load_store(edit: &str) -> anyhow::Result<ar_edit_collab::store::PersistentEdit> {
    let path = edit_path(edit);
    let bytes = std::fs::read(&path).map_err(|e| {
        anyhow::Error::new(CliError::user(e).with_hint(&format!(
            "check that edit '{edit}' exists in the edits/ directory"
        )))
    })?;
    ar_edit_collab::store::PersistentEdit::from_bytes(&bytes, local_actor())
        .map_err(|e| anyhow::Error::new(CliError::user(e)))
}

/// Result of probing whether a live host owns `edit`. Distinguishes an absent
/// daemon from a failed round-trip so a *mutation* can fail closed on the latter
/// (a transient IPC failure must NOT be mistaken for "no host" and modify the
/// file behind a possibly-live host's back).
#[cfg(unix)]
enum HostStatus {
    /// No daemon socket — operate the file directly.
    Absent,
    /// Socket present but connect/Status failed (or returned garbage) — a host
    /// may own this edit; mutations must abort rather than touch the file.
    Failed,
    /// A daemon is live but hosts a DIFFERENT edit — file-direct is safe.
    OtherEdit,
    /// A live host owns this edit; drive it over `client`.
    Hosting(
        tokio::runtime::Runtime,
        ar_edit_collab::shell::daemon::DaemonClient,
    ),
}

#[cfg(unix)]
fn host_status(edit: &str) -> HostStatus {
    use ar_edit_collab::shell::daemon::{DaemonClient, Request, Response};
    let sock = session_socket();
    if !sock.exists() {
        return HostStatus::Absent;
    }
    let Ok(rt) = tokio::runtime::Runtime::new() else {
        return HostStatus::Failed;
    };
    // Bound the WHOLE probe (connect + status) so a stalled accepter can never
    // hang the command — `request` is already deadlined, this also bounds the
    // connect for defense-in-depth.
    let answered = rt.block_on(async {
        let probe = async {
            let mut c = DaemonClient::connect(&sock).await.ok()?;
            let resp = c.request(&Request::Status).await.ok()?;
            Some((c, resp))
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), probe)
            .await
            .ok()
            .flatten()
    });
    match answered {
        // Socket exists but no clean Status — fail closed (a host may own it).
        None => HostStatus::Failed,
        Some((client, Response::Status { edit: hosted, .. })) => {
            if hosted == edit {
                HostStatus::Hosting(rt, client)
            } else {
                HostStatus::OtherEdit
            }
        }
        Some((_, _)) => HostStatus::Failed,
    }
}

/// A mutation handle to an edit (REQ-090). Routed to a live host when one *owns*
/// the edit — so the host and the canonical file remain ONE store and never
/// diverge — or to the file store directly otherwise.
enum EditSession {
    File {
        store: ar_edit_collab::store::PersistentEdit,
        edit: String,
        dirty: bool,
    },
    #[cfg(unix)]
    Attached {
        rt: tokio::runtime::Runtime,
        client: ar_edit_collab::shell::daemon::DaemonClient,
    },
}

impl EditSession {
    /// Open `edit` for mutation, attaching to a live host if one owns it. Fails
    /// closed if a daemon socket is present but unresponsive (REQ-090): the host
    /// might own this edit, so a file-direct write could diverge from it.
    fn open(edit: &str) -> anyhow::Result<Self> {
        #[cfg(unix)]
        match host_status(edit) {
            HostStatus::Hosting(rt, client) => return Ok(EditSession::Attached { rt, client }),
            HostStatus::Failed => {
                return Err(anyhow::Error::new(CliError::system(
                    "a session daemon socket is present but did not respond; aborting to avoid \
                     diverging from a possibly-live host — retry, or remove a stale \
                     .ar-edit/session.sock if no daemon is running",
                )))
            }
            HostStatus::Absent | HostStatus::OtherEdit => {}
        }
        Ok(EditSession::File {
            store: load_store(edit)?,
            edit: edit.to_string(),
            dirty: false,
        })
    }

    /// Round-trip a request to the attached host.
    #[cfg(unix)]
    fn call(
        rt: &tokio::runtime::Runtime,
        client: &mut ar_edit_collab::shell::daemon::DaemonClient,
        req: ar_edit_collab::shell::daemon::Request,
    ) -> anyhow::Result<ar_edit_collab::shell::daemon::Response> {
        rt.block_on(client.request(&req))
            .map_err(|e| anyhow::Error::new(CliError::system(format!("session daemon: {e}"))))
    }

    /// Expect `Response::Ok` (or surface an `Error`) from the host.
    #[cfg(unix)]
    fn expect_ok(
        rt: &tokio::runtime::Runtime,
        client: &mut ar_edit_collab::shell::daemon::DaemonClient,
        req: ar_edit_collab::shell::daemon::Request,
    ) -> anyhow::Result<()> {
        use ar_edit_collab::shell::daemon::Response;
        match Self::call(rt, client, req)? {
            Response::Ok => Ok(()),
            Response::Error { message } => Err(anyhow::Error::new(CliError::user(message))),
            other => anyhow::bail!("unexpected daemon response: {other:?}"),
        }
    }

    /// The current ordered shots.
    fn shots(&mut self) -> anyhow::Result<Vec<Shot>> {
        match self {
            EditSession::File { store, .. } => Ok(store.snapshot().shots),
            #[cfg(unix)]
            EditSession::Attached { rt, client } => {
                use ar_edit_collab::shell::daemon::{Request, Response};
                match Self::call(rt, client, Request::Snapshot)? {
                    Response::Snapshot { shots } => Ok(shots),
                    other => anyhow::bail!("unexpected daemon response: {other:?}"),
                }
            }
        }
    }

    fn add_shot(&mut self, source: &str, range: ShotRange, author: &str) -> anyhow::Result<String> {
        match self {
            EditSession::File { store, dirty, .. } => {
                let id = store
                    .add_shot(source, range, None, author)
                    .map_err(|e| anyhow::Error::new(CliError::user(e)))?;
                *dirty = true;
                Ok(id)
            }
            #[cfg(unix)]
            EditSession::Attached { rt, client } => {
                use ar_edit_collab::shell::daemon::{Request, Response};
                let shot = Shot {
                    author: author.to_string(),
                    id: String::new(),
                    source: source.to_string(),
                    range,
                    notes: vec![],
                };
                match Self::call(rt, client, Request::AddShot { shot })? {
                    Response::Added { shot_id } => Ok(shot_id),
                    Response::Error { message } => Err(anyhow::Error::new(CliError::user(message))),
                    other => anyhow::bail!("unexpected daemon response: {other:?}"),
                }
            }
        }
    }

    fn move_shot(&mut self, shot_id: &str, to: usize) -> anyhow::Result<()> {
        match self {
            EditSession::File { store, dirty, .. } => {
                store.move_shot(shot_id, to, None);
                *dirty = true;
                Ok(())
            }
            #[cfg(unix)]
            EditSession::Attached { rt, client } => Self::expect_ok(
                rt,
                client,
                ar_edit_collab::shell::daemon::Request::MoveShot {
                    shot_id: shot_id.to_string(),
                    to,
                },
            ),
        }
    }

    fn trim_shot(&mut self, shot_id: &str, range: ShotRange) -> anyhow::Result<()> {
        match self {
            EditSession::File { store, dirty, .. } => {
                store
                    .trim_shot(shot_id, range, None)
                    .map_err(|e| anyhow::Error::new(CliError::user(e)))?;
                *dirty = true;
                Ok(())
            }
            #[cfg(unix)]
            EditSession::Attached { rt, client } => Self::expect_ok(
                rt,
                client,
                ar_edit_collab::shell::daemon::Request::TrimShot {
                    shot_id: shot_id.to_string(),
                    range,
                },
            ),
        }
    }

    fn remove_shot(&mut self, shot_id: &str) -> anyhow::Result<()> {
        match self {
            EditSession::File { store, dirty, .. } => {
                store.remove_shot(shot_id, None);
                *dirty = true;
                Ok(())
            }
            #[cfg(unix)]
            EditSession::Attached { rt, client } => Self::expect_ok(
                rt,
                client,
                ar_edit_collab::shell::daemon::Request::RemoveShot {
                    shot_id: shot_id.to_string(),
                },
            ),
        }
    }

    fn add_note(&mut self, shot_id: &str, text: &str, author: &str) -> anyhow::Result<()> {
        match self {
            EditSession::File { store, dirty, .. } => {
                store.add_note_text(shot_id, text, None, author);
                *dirty = true;
                Ok(())
            }
            #[cfg(unix)]
            EditSession::Attached { rt, client } => Self::expect_ok(
                rt,
                client,
                ar_edit_collab::shell::daemon::Request::AddNote {
                    shot_id: shot_id.to_string(),
                    text: text.to_string(),
                    author: author.to_string(),
                },
            ),
        }
    }

    /// Undo the most recent change; returns whether anything was reverted.
    fn undo(&mut self) -> anyhow::Result<bool> {
        match self {
            EditSession::File { store, dirty, .. } => {
                let did = store.undo();
                if did {
                    *dirty = true;
                }
                Ok(did)
            }
            #[cfg(unix)]
            EditSession::Attached { rt, client } => {
                use ar_edit_collab::shell::daemon::{Request, Response};
                match Self::call(rt, client, Request::Undo)? {
                    Response::Reverted { reverted } => Ok(reverted),
                    other => anyhow::bail!("unexpected daemon response: {other:?}"),
                }
            }
        }
    }

    fn redo(&mut self) -> anyhow::Result<bool> {
        match self {
            EditSession::File { store, dirty, .. } => {
                let did = store.redo();
                if did {
                    *dirty = true;
                }
                Ok(did)
            }
            #[cfg(unix)]
            EditSession::Attached { rt, client } => {
                use ar_edit_collab::shell::daemon::{Request, Response};
                match Self::call(rt, client, Request::Redo)? {
                    Response::Reverted { reverted } => Ok(reverted),
                    other => anyhow::bail!("unexpected daemon response: {other:?}"),
                }
            }
        }
    }

    /// Persist a file session (a host persists itself per mutation).
    fn commit(&mut self) -> anyhow::Result<()> {
        match self {
            EditSession::File { store, edit, dirty } => {
                if *dirty {
                    save_store(store, edit)?;
                }
                Ok(())
            }
            #[cfg(unix)]
            EditSession::Attached { .. } => Ok(()),
        }
    }
}

/// Persist the canonical store back to `edits/<name>.edit.json`.
fn save_store(store: &ar_edit_collab::store::PersistentEdit, edit: &str) -> anyhow::Result<()> {
    let path = edit_path(edit);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).system_err()?;
    }
    // Atomic write (temp + rename), so a crash mid-write can't truncate the
    // canonical edit — matching the daemon's persist (REQ-088 durability).
    let tmp = path.with_extension("edit.tmp");
    std::fs::write(&tmp, store.to_bytes()).system_err()?;
    std::fs::rename(&tmp, &path).system_err()?;
    Ok(())
}

/// This project's session-daemon IPC socket (REQ-089/090).
#[cfg(unix)]
fn session_socket() -> PathBuf {
    PathBuf::from(".ar-edit").join("session.sock")
}

fn fmt_range(range: &ShotRange) -> String {
    match range {
        ShotRange::Words { from, to } => format!("words[{from}..{to}]"),
        ShotRange::Scenes { from, to } => format!("scenes[{from}..{to}]"),
        ShotRange::Time { from_ms, to_ms } => format!("time[{from_ms}ms..{to_ms}ms]"),
    }
}

/// Load the materialised read view of an edit (REQ-079) for the read-side
/// commands (`show`/`validate`/`render`/`--json`). If a live host owns the edit,
/// read its in-memory snapshot so reads reflect the live session (no stale-file
/// window); otherwise read the canonical file store.
fn load_edit(edit: &str) -> anyhow::Result<EditDocument> {
    // Reads never write, so they don't fail closed: only attach when a host
    // definitely owns this edit; otherwise (absent / failed / other edit) read
    // the canonical file, which a host keeps current by persisting per mutation.
    #[cfg(unix)]
    if let HostStatus::Hosting(rt, mut client) = host_status(edit) {
        use ar_edit_collab::shell::daemon::{Request, Response};
        if let Ok(Response::Snapshot { shots }) = rt.block_on(client.request(&Request::Snapshot)) {
            let mut ed = EditDocument::create(edit);
            ed.snapshot = ar_edit_core::models::EditSnapshot { shots };
            return Ok(ed);
        }
    }
    Ok(load_store(edit)?.to_edit_document())
}

// ---------------------------------------------------------------------------
// Command handlers: undo / redo / history
// ---------------------------------------------------------------------------

/// Describe the difference an undo/redo made, for human output: shots removed
/// vs. added between `before` and `after` (a move/trim shows neither).
fn describe_change(before: &[Shot], after: &[Shot]) -> String {
    let removed: Vec<&str> = before
        .iter()
        .filter(|b| !after.iter().any(|a| a.id == b.id))
        .map(|s| s.id.as_str())
        .collect();
    let added: Vec<&str> = after
        .iter()
        .filter(|a| !before.iter().any(|b| b.id == a.id))
        .map(|s| s.id.as_str())
        .collect();
    match (removed.as_slice(), added.as_slice()) {
        ([], []) => "reordered/retrimmed".to_string(),
        (r, []) => format!("removed {}", r.join(", ")),
        ([], a) => format!("restored {}", a.join(", ")),
        (r, a) => format!("removed {}, restored {}", r.join(", "), a.join(", ")),
    }
}

/// Print `{ "shots": [...] }` for the current edit state (JSON mode).
fn print_shots_json(session: &mut EditSession) -> anyhow::Result<()> {
    let shots = session.shots()?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({ "shots": shots }))?
    );
    Ok(())
}

fn cmd_undo(cli: &Cli, edit: &str) -> anyhow::Result<()> {
    // Durable undo over the canonical CRDT store's oplog cursor (ADR-011 /
    // REQ-086), routed to a live host if one owns the edit (single store).
    let mut session = EditSession::open(edit)?;
    let before = session.shots()?;
    if !session.undo()? {
        return Err(anyhow::Error::new(CliError::user("nothing to undo")));
    }
    session.commit()?;
    let after = session.shots()?;

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "undone": true,
                "shots": after.len(),
            }))?
        );
    } else {
        println!(
            "Undone in '{}': {} ({} shots)",
            edit,
            describe_change(&before, &after),
            after.len()
        );
    }
    Ok(())
}

fn cmd_redo(cli: &Cli, edit: &str) -> anyhow::Result<()> {
    let mut session = EditSession::open(edit)?;
    let before = session.shots()?;
    if !session.redo()? {
        return Err(anyhow::Error::new(CliError::user("nothing to redo")));
    }
    session.commit()?;
    let after = session.shots()?;

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "redone": true,
                "shots": after.len(),
            }))?
        );
    } else {
        println!(
            "Redone in '{}': {} ({} shots)",
            edit,
            describe_change(&before, &after),
            after.len()
        );
    }
    Ok(())
}

fn cmd_history(cli: &Cli, edit: &str) -> anyhow::Result<()> {
    // The CRDT is the canonical store (ADR-011): the timeline is the current
    // ordered shot list, plus whether durable undo/redo is available. (The
    // event-sourced per-op log is retired with the single-store model.)
    let store = load_store(edit)?;
    let shots = store.snapshot().shots;

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "shots": shots,
                "can_undo": store.can_undo(),
                "can_redo": store.can_redo(),
            }))?
        );
    } else if shots.is_empty() {
        println!(
            "No shots in '{edit}'. (undo: {}, redo: {})",
            store.can_undo(),
            store.can_redo()
        );
    } else {
        println!("Timeline for '{edit}':");
        for (i, s) in shots.iter().enumerate() {
            println!(
                "  {i:>3}  {id:<14} {src:<10} {range}",
                id = s.id,
                src = s.source,
                range = fmt_range(&s.range)
            );
        }
        println!(
            "(undo available: {}, redo available: {})",
            store.can_undo(),
            store.can_redo()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Command handler: transcribe (CON-002)
// ---------------------------------------------------------------------------

fn cmd_transcribe(cli: &Cli, args: &cli::TranscribeArgs) -> anyhow::Result<()> {
    use ar_edit_core::{project, transcript};

    let project_dir = PathBuf::from(".");
    let manifest = project::read_manifest(&project_dir)?;

    // Handle --import: import an existing SRT/VTT/JSON file
    if let Some(ref import_path) = args.import {
        let source_id = args
            .source_id
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--import requires a source ID argument"))?;
        let t = transcript::import_transcript(import_path, source_id)?;
        let out_path = project_dir
            .join("transcripts")
            .join(format!("{source_id}.transcript.json"));
        let json = serde_json::to_string_pretty(&t)?;
        std::fs::write(&out_path, json)?;

        // Mark source as transcribed in manifest
        let mut manifest = manifest;
        if let Some(src) = manifest.sources.iter_mut().find(|s| s.id == source_id) {
            src.transcribed = true;
            project::write_manifest(&project_dir, &manifest)?;
        }

        if cli.json {
            println!("{}", serde_json::to_string_pretty(&t)?);
        } else {
            println!(
                "Imported transcript for {} ({} words)",
                source_id, t.word_count
            );
        }
        return Ok(());
    }

    let mut manifest = manifest;

    // Collect source IDs to transcribe
    let source_ids: Vec<String> = if args.all {
        manifest
            .sources
            .iter()
            .filter(|s| args.force || !s.transcribed)
            .map(|s| s.id.clone())
            .collect()
    } else if let Some(ref id) = args.source_id {
        if !manifest.sources.iter().any(|s| s.id == *id) {
            anyhow::bail!("source '{id}' not found in manifest");
        }
        vec![id.clone()]
    } else {
        anyhow::bail!("provide a source ID or use --all");
    };

    if source_ids.is_empty() {
        if cli.json {
            println!("{{\"transcribed\":[]}}");
        } else {
            println!("All sources already transcribed.");
        }
        return Ok(());
    }

    let model_name = args
        .model
        .as_deref()
        .unwrap_or(&manifest.defaults.whisper_model);

    if cli.dry_run {
        if cli.json {
            let output = serde_json::json!({
                "dry_run": true,
                "model": model_name,
                "sources": source_ids,
            });
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            println!(
                "Would transcribe {} source{} using model '{}':",
                source_ids.len(),
                if source_ids.len() == 1 { "" } else { "s" },
                model_name,
            );
            for id in &source_ids {
                println!("  {id}");
            }
        }
        return Ok(());
    }

    let model_path = match transcript::find_model(model_name) {
        Ok(path) => path,
        Err(transcript::TranscriptError::ModelNotFound { .. }) => {
            if !cli.json {
                eprintln!("Whisper model '{model_name}' not found locally, downloading...");
            }
            transcript::download_model(model_name)?
        }
        Err(e) => return Err(e.into()),
    };

    if cli.verbose {
        eprintln!("Model: {} ({})", model_name, model_path.display());
    }

    let mut results = Vec::new();

    for source_id in &source_ids {
        let source = manifest
            .sources
            .iter()
            .find(|s| &s.id == source_id)
            .unwrap();

        if !cli.json {
            eprintln!("Transcribing {source_id}...");
        }

        // Extract audio
        let audio_path = project_dir.join("sources").join(format!("{source_id}.wav"));
        let source_path = project_dir.join(&source.path);

        if cli.verbose {
            eprintln!(
                "  Extracting audio: {} -> {}",
                source_path.display(),
                audio_path.display()
            );
        }

        transcript::extract_audio(&source_path, &audio_path)?;

        if cli.verbose {
            eprintln!("  Running whisper-cli...");
        }

        // Run whisper
        let (t, _progress) = transcript::invoke_whisper(&audio_path, &model_path, source_id)?;

        // Save transcript
        let out_path = project_dir
            .join("transcripts")
            .join(format!("{source_id}.transcript.json"));
        let json = serde_json::to_string_pretty(&t)?;
        std::fs::write(&out_path, &json)?;

        if cli.verbose {
            eprintln!("  Wrote {}", out_path.display());
        }

        // Clean up audio
        let _ = std::fs::remove_file(&audio_path);

        // Mark transcribed
        if let Some(src) = manifest.sources.iter_mut().find(|s| &s.id == source_id) {
            src.transcribed = true;
        }

        if !cli.json {
            eprintln!(
                "  {} words, {} ({} segments)",
                t.word_count,
                ar_edit_core::display::format_time(t.duration_ms),
                t.segments.len(),
            );
        }
        results.push(t);
    }

    project::write_manifest(&project_dir, &manifest)?;

    if cli.json {
        let output = serde_json::json!({ "transcribed": results });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!(
            "Transcribed {} source{}.",
            results.len(),
            if results.len() == 1 { "" } else { "s" }
        );
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Command handlers: transcripts (CON-003, REQ-008, REQ-009, REQ-010)
// ---------------------------------------------------------------------------

fn cmd_transcripts_list(cli: &Cli) -> anyhow::Result<()> {
    let project_dir = PathBuf::from(".");
    let transcripts = ar_edit_core::transcript_ops::list(&project_dir).map_err(|e| {
        anyhow::Error::new(
            CliError::user(e).with_hint(
                "ensure you are inside an ar-edit project directory, or run `ar-edit init <name>` to create one",
            ),
        )
    })?;

    if cli.json {
        let output = serde_json::json!({ "transcripts": transcripts });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else if transcripts.is_empty() {
        println!("No transcripts.");
    } else {
        println!("  {:<12} {:<12} {:<12} PATH", "SOURCE", "DURATION", "WORDS");
        println!("  {}", "-".repeat(60));
        for t in &transcripts {
            println!(
                "  {:<12} {:<12} {:<12} {}",
                t.source_id,
                ar_edit_core::display::format_time(t.duration_ms),
                t.word_count,
                t.path,
            );
        }
    }

    Ok(())
}

fn cmd_transcripts_read(cli: &Cli, source_id: &str, with_markers: bool) -> anyhow::Result<()> {
    let project_dir = PathBuf::from(".");
    let transcript = ar_edit_core::transcript_ops::read(&project_dir, source_id).map_err(|e| {
        anyhow::Error::new(
            CliError::user(e).with_hint(
                &format!("run `ar-edit transcribe {source_id}` to generate a transcript, or check source ID with `ar-edit transcripts list`"),
            ),
        )
    })?;

    if with_markers {
        // Load and resolve markers for this source
        let source_markers =
            ar_edit_core::marker::list_markers(&project_dir, source_id).user_err()?;
        let resolved = ar_edit_core::display::resolve_markers(
            &source_markers.markers,
            source_id,
            &project_dir,
        )
        .user_err()?;

        let interleaved =
            ar_edit_core::display::interleave_transcript_with_markers(&transcript, &resolved);

        if cli.json {
            println!("{}", serde_json::to_string_pretty(&interleaved)?);
        } else {
            for item in &interleaved.items {
                match item {
                    ar_edit_core::display::TranscriptItem::Segment(seg) => {
                        println!("{}", seg.text);
                        println!();
                    }
                    ar_edit_core::display::TranscriptItem::Marker(m) => {
                        let time_range = format!(
                            "{}-{}",
                            ar_edit_core::display::format_time(m.start_ms),
                            ar_edit_core::display::format_time(m.end_ms),
                        );
                        let note_part = m
                            .note
                            .as_deref()
                            .map(|n| format!(" \"{n}\""))
                            .unwrap_or_default();
                        println!("  [{} {}] [{}]{}", m.id, m.label, time_range, note_part);
                        println!();
                    }
                }
            }
        }
    } else if cli.json {
        println!("{}", serde_json::to_string_pretty(&transcript)?);
    } else {
        for seg in &transcript.segments {
            println!("{}", seg.text);
            println!();
        }
    }

    Ok(())
}

fn cmd_transcripts_search(cli: &Cli, query: &str, source: Option<&str>) -> anyhow::Result<()> {
    let project_dir = PathBuf::from(".");
    let results = ar_edit_core::transcript_ops::search(&project_dir, query, source).user_err()?;

    if cli.json {
        let output = serde_json::json!({ "results": results });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else if results.is_empty() {
        println!("No matches.");
    } else {
        for r in &results {
            println!(
                "  {} [words {}..{}] {}-{}",
                r.source_id,
                r.from_word,
                r.to_word,
                ar_edit_core::display::format_time(r.start_ms),
                ar_edit_core::display::format_time(r.end_ms),
            );
            let mut line = String::new();
            if !r.context_before.is_empty() {
                line.push_str(&format!("...{} ", r.context_before));
            }
            line.push_str(&format!("[{}]", r.text));
            if !r.context_after.is_empty() {
                line.push_str(&format!(" {}...", r.context_after));
            }
            println!("    {line}");
            println!();
        }
    }

    Ok(())
}

fn cmd_transcripts_export(_cli: &Cli, format: &str, output: Option<&Path>) -> anyhow::Result<()> {
    if format != "editable" {
        anyhow::bail!(
            "unsupported export format '{format}': only 'editable' is currently supported"
        );
    }

    let project_dir = PathBuf::from(".");
    let markdown = ar_edit_core::export::export_editable(&project_dir).user_err()?;

    if let Some(path) = output {
        std::fs::write(path, &markdown)?;
        eprintln!("Exported to {}", path.display());
    } else {
        print!("{markdown}");
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Command handlers: show (REQ-016)
// ---------------------------------------------------------------------------

fn cmd_show(cli: &Cli, edit: &str) -> anyhow::Result<()> {
    let doc = load_edit(edit)?;
    let project_dir = PathBuf::from(".");

    let resolved = ar_edit_core::display::resolve_edit(&doc, &project_dir).user_err()?;

    if cli.json {
        let total_duration_ms: u64 = resolved.iter().map(|s| s.duration_ms).sum();
        let output = serde_json::json!({
            "name": doc.name,
            "shot_count": resolved.len(),
            "total_duration_ms": total_duration_ms,
            "shots": resolved,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("Edit: {}  ({} shots)", doc.name, resolved.len());
        println!();

        if resolved.is_empty() {
            println!("  (no shots)");
        } else {
            // Header
            println!(
                "  {:<12} {:<10} {:<12} {:<12} {:<10} PREVIEW",
                "SHOT", "SOURCE", "START", "END", "DURATION"
            );
            println!("  {}", "-".repeat(78));

            for shot in &resolved {
                let fallback = range_summary(&shot.range);
                let preview = shot
                    .text_preview
                    .as_deref()
                    .or(shot.scene_preview.as_deref())
                    .unwrap_or(&fallback);

                println!(
                    "  {:<12} {:<10} {:<12} {:<12} {:<10} {}",
                    shot.id,
                    shot.source,
                    ar_edit_core::display::format_time(shot.start_ms),
                    ar_edit_core::display::format_time(shot.end_ms),
                    ar_edit_core::display::format_time(shot.duration_ms),
                    preview,
                );

                for note in &shot.notes {
                    println!("  {:>12} note: {}", "", note.text);
                }
            }

            let total_ms: u64 = resolved.iter().map(|s| s.duration_ms).sum();
            println!("  {}", "-".repeat(78));
            println!(
                "  Total: {} shots, {}",
                resolved.len(),
                ar_edit_core::display::format_time_hms(total_ms),
            );
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Command handlers: note (REQ-051, REQ-053)
// ---------------------------------------------------------------------------

fn cmd_note(cli: &Cli, edit: &str, shot: &str, text: &str) -> anyhow::Result<()> {
    if text.trim().is_empty() {
        anyhow::bail!("note text must not be empty");
    }
    let mut session = EditSession::open(edit)?;
    if !session.shots()?.iter().any(|s| s.id == shot) {
        return Err(anyhow::Error::new(
            CliError::user(format!("shot '{shot}' not found")).with_hint(&format!(
                "run `ar-edit edit show {edit}` to list available shots"
            )),
        ));
    }
    session.add_note(shot, text, &local_author())?;
    session.commit()?;

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "shot": shot, "text": text }))?
        );
    } else {
        println!("Added note to {shot}: {text}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Command handlers: validate (CON-005, REQ-017)
// ---------------------------------------------------------------------------

fn cmd_validate(cli: &Cli, edit: &str) -> anyhow::Result<()> {
    let doc = load_edit(edit)?;
    let project_dir = PathBuf::from(".");
    let manifest = ar_edit_core::project::read_manifest(&project_dir).map_err(|e| {
        anyhow::Error::new(
            CliError::user(e).with_hint("ensure you are inside an ar-edit project directory"),
        )
    })?;

    let result = ar_edit_core::validate::validate(&doc, &manifest, &project_dir);

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if result.valid {
        println!("Edit '{edit}' is valid.");
    }

    if !result.valid {
        let plural = if result.errors.len() == 1 { "" } else { "s" };
        let mut msg = format!(
            "edit '{edit}' failed validation with {} error{plural}:",
            result.errors.len(),
        );
        for err in &result.errors {
            msg.push_str(&format!("\n  {}: {}", err.shot_id, err.error));
        }
        return Err(anyhow::Error::new(CliError::validation(msg)));
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Command handlers: play (REQ-021, REQ-024)
// ---------------------------------------------------------------------------

fn cmd_play(cli: &Cli, args: &PlayArgs) -> anyhow::Result<()> {
    let project_dir = PathBuf::from(".");

    let player = playback::detect_player().map_err(|e| {
        anyhow::Error::new(
            CliError::system(e).with_hint("run `ar-edit doctor` to check dependencies"),
        )
    })?;

    let is_source = args.target.starts_with("src-");
    let overlay_mode = ar_edit_core::overlay::OverlayMode::from_flag(args.overlay.as_deref());

    if !is_source && args.shot.is_none() {
        // Warn if seek flags are provided for full edit playback
        if args.at.is_some() || args.at_word.is_some() || args.at_scene.is_some() {
            eprintln!(
                "Warning: --at, --at-word, and --at-scene flags are ignored for full edit playback"
            );
        }
        // Full edit playback (REQ-022): render all shots concatenated, then play
        return cmd_play_full(
            cli,
            &project_dir,
            &args.target,
            &player,
            overlay_mode,
            args.resolution.as_deref(),
        );
    }

    // Capture shot/source context for feedback before building the request
    let (shot_id, source_id) = if is_source {
        (None, args.target.clone())
    } else {
        // Safe: clap guarantees --shot is required for edit playback when this
        // branch is reached, and the `if !is_source && args.shot.is_none()`
        // guard above redirects to full-edit playback.
        let shot_id_str = args.shot.as_deref().ok_or_else(|| {
            anyhow::Error::new(CliError::user("--shot is required for edit playback"))
        })?;
        let doc = load_edit(&args.target)?;
        let shot = doc
            .snapshot
            .shots
            .iter()
            .find(|s| s.id == shot_id_str)
            .ok_or_else(|| {
                anyhow::Error::new(
                    CliError::user(format!("shot not found: {shot_id_str}")).with_hint(&format!(
                        "run `ar-edit edit show {}` to list available shots",
                        args.target
                    )),
                )
            })?;
        (Some(shot_id_str.to_string()), shot.source.clone())
    };

    let req = if is_source {
        build_source_play_request(&project_dir, &args.target, args)?
    } else {
        // Safe: same reasoning as above — shot is guaranteed to be Some here.
        let shot_ref = args.shot.as_deref().ok_or_else(|| {
            anyhow::Error::new(CliError::user("--shot is required for edit playback"))
        })?;
        build_edit_play_request(&project_dir, &args.target, shot_ref)?
    };

    if !cli.json {
        let end_info = match req.end_ms {
            Some(end) => format!(" to {}", ar_edit_core::display::format_time(end)),
            None => String::new(),
        };
        println!(
            "Playing {} from {}{}  [{}]",
            req.file.display(),
            ar_edit_core::display::format_time(req.start_ms),
            end_info,
            player.name,
        );
    }

    let mut child = playback::launch_player(&player, &req).system_err()?;
    child.wait()?;

    // REQ-037: Output structured feedback after playback exits
    if cli.json {
        let feedback = ar_edit_core::feedback::build_feedback(
            req.start_ms,
            shot_id.as_deref(),
            &source_id,
            &project_dir,
        );
        println!("{}", serde_json::to_string_pretty(&feedback)?);
    }

    Ok(())
}

/// Full edit playback: render a preview of all shots concatenated, then launch player.
fn cmd_play_full(
    cli: &Cli,
    project_dir: &Path,
    edit_name: &str,
    player: &playback::Player,
    overlay_mode: ar_edit_core::overlay::OverlayMode,
    resolution_flag: Option<&str>,
) -> anyhow::Result<()> {
    let doc = load_edit(edit_name)?;

    // Default preview to 720p; override with --resolution if provided.
    let resolution = match resolution_flag {
        Some(s) => Some(ar_edit_core::render::parse_resolution(s).map_err(|e| {
            anyhow::Error::new(
                CliError::user(e).with_hint("expected format: WIDTHxHEIGHT, e.g. 1920x1080"),
            )
        })?),
        None => Some((1280, 720)),
    };
    let render_options = ar_edit_core::render::RenderOptions {
        resolution,
        ..Default::default()
    };

    let shot_count = doc.snapshot.shots.len();

    // Resolve shots for feedback timings before rendering
    let resolved = ar_edit_core::display::resolve_edit(&doc, project_dir).user_err()?;

    // Check if a cached render exists and is newer than the edit document
    let preview_path = ar_edit_core::render::preview_output_path(&doc.name);
    let edit_mtime = std::fs::metadata(edit_path(edit_name)).and_then(|m| m.modified());
    let preview_mtime = std::fs::metadata(&preview_path).and_then(|m| m.modified());
    let cache_valid = match (edit_mtime, preview_mtime) {
        (Ok(e), Ok(p)) => p >= e,
        _ => false,
    };

    if cache_valid {
        if !cli.json {
            println!("Using cached render for \"{edit_name}\" ({shot_count} shots)");
        }
    } else {
        if !cli.json {
            let overlay_label = match overlay_mode {
                ar_edit_core::overlay::OverlayMode::Clean => "",
                ar_edit_core::overlay::OverlayMode::Full => " [overlay: full]",
                ar_edit_core::overlay::OverlayMode::Minimal => " [overlay: minimal]",
            };
            let res = resolution.unwrap();
            println!("Rendering full preview of \"{edit_name}\" ({shot_count} shots) [{}x{}]{overlay_label}...", res.0, res.1);
        }

        ar_edit_core::render::render_preview(&doc, project_dir, overlay_mode, &render_options)
            .map_err(|e| {
                anyhow::Error::new(
                    CliError::system(e).with_hint("run `ar-edit doctor` to check dependencies"),
                )
            })?;
    }

    let req = playback::PlayRequest {
        file: preview_path.clone(),
        start_ms: 0,
        end_ms: None,
    };

    if !cli.json {
        println!("Playing full edit preview  [{}]", player.name,);
    }

    let mut child = playback::launch_player(player, &req).system_err()?;
    child.wait()?;

    // REQ-037: Output structured feedback after playback exits
    if cli.json {
        // Build cumulative timeline offsets for each shot
        let mut shot_timings = Vec::with_capacity(resolved.len());
        let mut offset = 0u64;
        for shot in &resolved {
            shot_timings.push((
                shot.id.clone(),
                shot.source.clone(),
                offset,
                offset + shot.duration_ms,
            ));
            offset += shot.duration_ms;
        }

        let feedback = ar_edit_core::feedback::build_edit_feedback(
            0, // start of preview
            &shot_timings,
            project_dir,
        );
        println!("{}", serde_json::to_string_pretty(&feedback)?);
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Command handlers: render (CON-007, REQ-022)
// ---------------------------------------------------------------------------

fn cmd_render(cli: &Cli, args: &cli::RenderArgs) -> anyhow::Result<()> {
    let project_dir = PathBuf::from(".");
    let doc = load_edit(&args.edit)?;

    let shot_count = doc.snapshot.shots.len();
    if shot_count == 0 {
        return Err(anyhow::Error::new(
            CliError::user(format!("edit '{}' has no shots", args.edit))
                .with_hint("add shots with `ar-edit edit add-segment`"),
        ));
    }

    // Auto-validate before rendering
    let manifest = ar_edit_core::project::read_manifest(&project_dir).map_err(|e| {
        anyhow::Error::new(
            CliError::user(e).with_hint("ensure you are inside an ar-edit project directory"),
        )
    })?;
    let validation = ar_edit_core::validate::validate(&doc, &manifest, &project_dir);
    if !validation.valid {
        let plural = if validation.errors.len() == 1 {
            ""
        } else {
            "s"
        };
        let mut msg = format!(
            "edit '{}' failed validation with {} error{plural}:",
            args.edit,
            validation.errors.len(),
        );
        for err in &validation.errors {
            msg.push_str(&format!("\n  {}: {}", err.shot_id, err.error));
        }
        return Err(anyhow::Error::new(
            CliError::validation(msg).with_hint("run `ar-edit validate` to see details"),
        ));
    }

    let overlay_mode = if args.burn_overlay {
        ar_edit_core::overlay::OverlayMode::Full
    } else {
        ar_edit_core::overlay::OverlayMode::Clean
    };

    // Parse render format options (REQ-026)
    let resolution = args
        .resolution
        .as_deref()
        .map(ar_edit_core::render::parse_resolution)
        .transpose()
        .user_err()?;

    if let Some(ref codec) = args.codec {
        let known = ["h264", "h265", "vp9", "av1", "prores"];
        let normalized = ar_edit_core::render::normalize_codec(codec);
        if !known.contains(&normalized) {
            anyhow::bail!(
                "unknown video codec '{codec}' — expected one of: h264, h265, vp9, av1, prores"
            );
        }
    }

    let render_options = ar_edit_core::render::RenderOptions {
        video_codec: args.codec.clone(),
        resolution,
        subtitles: args.subtitles,
    };

    if cli.verbose {
        eprintln!("Edit: {}", args.edit);
        eprintln!("Shots: {shot_count}");
        eprintln!("Output: {}", args.output.display());
        eprintln!(
            "Overlay: {}",
            if args.burn_overlay { "full" } else { "clean" }
        );
        if let Some(ref c) = args.codec {
            eprintln!("Codec: {c}");
        }
        if let Some(ref r) = args.resolution {
            eprintln!("Resolution: {r}");
        }
        if args.subtitles {
            eprintln!("Subtitles: enabled");
        }
    }

    if cli.dry_run {
        if cli.json {
            let output = serde_json::json!({
                "dry_run": true,
                "edit": args.edit,
                "output": args.output.display().to_string(),
                "shot_count": shot_count,
                "overlay": if args.burn_overlay { "full" } else { "clean" },
                "codec": args.codec,
                "resolution": args.resolution,
                "subtitles": args.subtitles,
            });
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            let overlay_label = if args.burn_overlay {
                " [overlay: full]"
            } else {
                ""
            };
            let codec_label = args
                .codec
                .as_deref()
                .map(|c| format!(" [codec: {c}]"))
                .unwrap_or_default();
            let res_label = args
                .resolution
                .as_deref()
                .map(|r| format!(" [resolution: {r}]"))
                .unwrap_or_default();
            let subs_label = if args.subtitles { " [subtitles]" } else { "" };
            println!(
                "Would render '{}' ({} shots) to {}{}{}{}{}",
                args.edit,
                shot_count,
                args.output.display(),
                overlay_label,
                codec_label,
                res_label,
                subs_label
            );
        }
        return Ok(());
    }

    if !cli.json {
        let overlay_label = if args.burn_overlay {
            " [overlay: full]"
        } else {
            ""
        };
        let codec_label = args
            .codec
            .as_deref()
            .map(|c| format!(" [codec: {c}]"))
            .unwrap_or_default();
        let res_label = args
            .resolution
            .as_deref()
            .map(|r| format!(" [resolution: {r}]"))
            .unwrap_or_default();
        let subs_label = if args.subtitles { " [subtitles]" } else { "" };
        eprintln!(
            "Rendering '{}' ({} shots) to {}{}{}{}{}...",
            args.edit,
            shot_count,
            args.output.display(),
            overlay_label,
            codec_label,
            res_label,
            subs_label
        );
    }

    // Ensure parent directory exists for the output file
    if let Some(parent) = args.output.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            anyhow::bail!("output directory '{}' does not exist", parent.display());
        }
    }

    let render_err = |e: ar_edit_core::render::RenderError| -> anyhow::Error {
        anyhow::Error::new(
            CliError::system(e).with_hint("run `ar-edit doctor` to check dependencies"),
        )
    };

    if cli.json {
        // --json mode: streaming JSON lines for progress (CON-007, REQ-027)
        ar_edit_core::render::render_to_file_with_progress(
            &doc,
            &project_dir,
            &args.output,
            overlay_mode,
            &render_options,
            move |rp| {
                let line = serde_json::json!({
                    "progress": (rp.progress * 100.0).round() / 100.0,
                    "current_shot": rp.current_shot,
                    "eta_seconds": rp.eta_seconds.unwrap_or(0),
                });
                let _ = writeln!(std::io::stderr(), "{line}");
            },
        )
        .map_err(render_err)?;

        // Final success line on stdout
        let output = serde_json::json!({
            "success": true,
            "edit": args.edit,
            "output": args.output.display().to_string(),
            "shot_count": shot_count,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        // Human mode: indicatif progress bar (REQ-027)
        use indicatif::{ProgressBar, ProgressStyle};

        let pb = ProgressBar::new(100);
        pb.set_style(
            ProgressStyle::default_bar()
                .template("{msg} [{bar:26}] {pos}%  {prefix}")
                .unwrap_or_else(|_| ProgressStyle::default_bar())
                .progress_chars("##-"),
        );
        pb.set_message("Rendering");

        ar_edit_core::render::render_to_file_with_progress(
            &doc,
            &project_dir,
            &args.output,
            overlay_mode,
            &render_options,
            move |rp| {
                let pct = (rp.progress * 100.0).round() as u64;
                pb.set_position(pct);
                let shot_label = format!("shot {}/{}", rp.shot_index, rp.shot_count);
                let eta_label = match rp.eta_seconds {
                    Some(secs) => {
                        let mins = secs / 60;
                        let s = secs % 60;
                        format!("  ETA {mins:02}:{s:02}")
                    }
                    None => String::new(),
                };
                pb.set_prefix(format!("{shot_label}{eta_label}"));
                if rp.progress >= 1.0 {
                    pb.finish_with_message("Done");
                }
            },
        )
        .map_err(render_err)?;

        eprintln!("Done. Output: {}", args.output.display());
    }

    Ok(())
}

fn build_source_play_request(
    project_dir: &Path,
    source_id: &str,
    args: &PlayArgs,
) -> anyhow::Result<playback::PlayRequest> {
    let (file, _source) = playback::resolve_source_path(source_id, project_dir).user_err()?;

    let start_ms = if let Some(ref tc) = args.at {
        playback::parse_timecode(tc).user_err()?
    } else if let Some(word_idx) = args.at_word {
        let range = ShotRange::Words {
            from: word_idx,
            to: word_idx,
        };
        let transcripts_dir = project_dir.join("transcripts");
        let (start, _end) =
            ar_edit_core::resolve::resolve_range_from_dir(&range, source_id, &transcripts_dir)
                .user_err()?;
        start
    } else if let Some(scene_idx) = args.at_scene {
        let range = ShotRange::Scenes {
            from: scene_idx,
            to: scene_idx,
        };
        let index_dir = project_dir.join("index");
        let (start, _end) =
            ar_edit_core::resolve::resolve_range_from_dir(&range, source_id, &index_dir)
                .user_err()?;
        start
    } else {
        0
    };

    Ok(playback::PlayRequest {
        file,
        start_ms,
        end_ms: None,
    })
}

fn build_edit_play_request(
    project_dir: &Path,
    edit_name: &str,
    shot_id: &str,
) -> anyhow::Result<playback::PlayRequest> {
    let doc = load_edit(edit_name)?;

    let shot = doc
        .snapshot
        .shots
        .iter()
        .find(|s| s.id == shot_id)
        .ok_or_else(|| {
            anyhow::Error::new(
                CliError::user(format!("shot not found: {shot_id}")).with_hint(&format!(
                    "run `ar-edit edit show {edit_name}` to list available shots",
                )),
            )
        })?;

    let source_id = &shot.source;
    let (file, _source) = playback::resolve_source_path(source_id, project_dir).user_err()?;

    // Resolve shot range to timestamps
    let range = &shot.range;
    let dir = match range {
        ShotRange::Words { .. } => project_dir.join("transcripts"),
        ShotRange::Scenes { .. } => project_dir.join("index"),
        ShotRange::Time { .. } => project_dir.to_path_buf(),
    };
    let (start_ms, end_ms) =
        ar_edit_core::resolve::resolve_range_from_dir(range, source_id, &dir).user_err()?;

    Ok(playback::PlayRequest {
        file,
        start_ms,
        end_ms: Some(end_ms),
    })
}

// ---------------------------------------------------------------------------
// Command handlers: mark / markers (REQ-049, REQ-050)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Annotation CRDT store (markers + POIs, ADR-015) — the `mark`/`markers`
// commands route through a per-source CRDT store so markers converge between
// peers like edits. Legacy `annotations/<source>.markers.json` is migrated to
// `annotations/<source>.annot.json` on first write.
// ---------------------------------------------------------------------------

fn annot_path(source_id: &str) -> PathBuf {
    PathBuf::from("annotations").join(format!("{source_id}.annot.json"))
}

/// Load a source's annotation store: the CRDT file if present, else migrate the
/// legacy plain-JSON markers in memory (saved on the first mutation, not on read).
fn load_annotations(
    source_id: &str,
) -> anyhow::Result<ar_edit_collab::annotations::AnnotationStore> {
    use ar_edit_collab::annotations::AnnotationStore;
    let path = annot_path(source_id);
    if path.exists() {
        let bytes = std::fs::read(&path).system_err()?;
        return AnnotationStore::from_bytes(&bytes, local_actor()).system_err();
    }
    // Legacy migration: read any plain-JSON markers + POIs for this source.
    let markers = ar_edit_core::marker::list_markers(&PathBuf::from("."), source_id)
        .map(|d| d.markers)
        .unwrap_or_default();
    let pois = ar_edit_core::poi::list_pois(&PathBuf::from("."), source_id)
        .map(|d| d.pois)
        .unwrap_or_default();
    Ok(AnnotationStore::migrate(
        source_id,
        &markers,
        &pois,
        local_actor(),
    ))
}

/// Persist a source's annotation store atomically (temp + rename).
fn save_annotations(store: &ar_edit_collab::annotations::AnnotationStore) -> anyhow::Result<()> {
    let path = annot_path(store.source_id());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).system_err()?;
    }
    let tmp = path.with_extension("annot.tmp");
    std::fs::write(&tmp, store.to_bytes()).system_err()?;
    std::fs::rename(&tmp, &path).system_err()?;
    Ok(())
}

/// Next sequential `mark-NNN` id given the existing markers.
fn next_marker_num(markers: &[ar_edit_core::models::Marker]) -> u32 {
    markers
        .iter()
        .filter_map(|m| m.id.strip_prefix("mark-"))
        .filter_map(|n| n.parse::<u32>().ok())
        .max()
        .map(|n| n + 1)
        .unwrap_or(1)
}

/// Source ids that have annotations on disk (new CRDT or legacy markers).
fn annotated_source_ids() -> Vec<String> {
    let mut ids = std::collections::BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir("annotations") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            for suffix in [".annot.json", ".markers.json"] {
                if let Some(stem) = name.strip_suffix(suffix) {
                    ids.insert(stem.to_string());
                }
            }
        }
    }
    ids.into_iter().collect()
}

fn cmd_mark(cli: &Cli, args: &cli::MarkArgs) -> anyhow::Result<()> {
    let range = parse_range(&args.range)?;
    let project_dir = PathBuf::from(".");

    // Eager validation: check range ordering (from <= to) and non-zero duration
    ar_edit_core::edit::validate_range(&range).user_err()?;

    // Eager validation: check source exists and range is in bounds
    let manifest = ar_edit_core::project::read_manifest(&project_dir)?;
    let errors = ar_edit_core::validate::validate_shot_source(
        &args.source_id,
        &range,
        &manifest,
        &project_dir,
    );
    if !errors.is_empty() {
        let details: Vec<String> = errors.iter().map(|e| format!("  {e}")).collect();
        anyhow::bail!("invalid marker:\n{}", details.join("\n"));
    }

    // Validate label is not empty
    if args.label.trim().is_empty() {
        anyhow::bail!("label must not be empty");
    }

    // Route through the per-source annotation CRDT store (ADR-015) so markers
    // converge between peers; legacy markers are migrated on this first write.
    let store = load_annotations(&args.source_id)?;
    let id = format!("mark-{:03}", next_marker_num(&store.markers()));
    let marker =
        store.add_marker_fields(&id, range, &args.label, args.note.clone(), &local_author());
    save_annotations(&store)?;

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&marker)?);
    } else {
        let note_part = marker
            .note
            .as_deref()
            .map(|n| format!("  note: {n}"))
            .unwrap_or_default();
        println!(
            "Created {} on {} [{}] label={} by {}{}",
            marker.id,
            args.source_id,
            range_summary(&marker.range),
            marker.label,
            marker.author,
            note_part,
        );
    }
    Ok(())
}

fn cmd_markers(cli: &Cli, source_id: Option<&str>, label: Option<&str>) -> anyhow::Result<()> {
    let project_dir = PathBuf::from(".");

    // Collect source markers from the annotation CRDT store(s) (ADR-015):
    // either one source or every source that has annotations on disk.
    let sources: Vec<(String, Vec<ar_edit_core::models::Marker>)> = match source_id {
        Some(sid) => vec![(sid.to_string(), load_annotations(sid)?.markers())],
        None => {
            let mut v = Vec::new();
            for sid in annotated_source_ids() {
                let markers = load_annotations(&sid)?.markers();
                v.push((sid, markers));
            }
            v
        }
    };

    // Resolve all markers and apply label filter
    let mut all_resolved = Vec::new();
    for (sid, source_markers) in &sources {
        let markers: Vec<_> = if let Some(lbl) = label {
            source_markers
                .iter()
                .filter(|m| m.label == lbl)
                .cloned()
                .collect()
        } else {
            source_markers.clone()
        };

        if markers.is_empty() {
            continue;
        }

        let resolved =
            ar_edit_core::display::resolve_markers(&markers, sid, &project_dir).user_err()?;
        all_resolved.extend(resolved);
    }

    if cli.json {
        let output = serde_json::json!({ "markers": all_resolved });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else if all_resolved.is_empty() {
        if let Some(sid) = source_id {
            println!("No markers for {sid}.");
        } else {
            println!("No markers.");
        }
    } else {
        for m in &all_resolved {
            let time_range = format!(
                "{}-{}",
                ar_edit_core::display::format_time(m.start_ms),
                ar_edit_core::display::format_time(m.end_ms),
            );

            let note_part = m
                .note
                .as_deref()
                .map(|n| format!("  \"{n}\""))
                .unwrap_or_default();

            let preview = m
                .text_preview
                .as_deref()
                .or(m.scene_preview.as_deref())
                .unwrap_or("");

            let author = if m.author.is_empty() {
                String::new()
            } else {
                format!(" by {}", m.author)
            };
            println!(
                "  {}  {}  {:<8}{}  [{}] {}{}",
                m.id, m.source_id, m.label, author, time_range, preview, note_part,
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Command handlers: POI (SPEC-002) — storage via the annotation CRDT (ADR-015)
// ---------------------------------------------------------------------------

fn fmt_poi_point(point: &ar_edit_core::models::PoiPoint) -> String {
    use ar_edit_core::models::PoiPoint;
    match point {
        PoiPoint::Word(w) => format!("word {w}"),
        PoiPoint::Scene(s) => format!("scene {s}"),
        PoiPoint::TimeMs(ms) => format!("{ms}ms"),
    }
}

/// Next sequential `poi-NNN` id given the existing POIs.
fn next_poi_num(pois: &[ar_edit_core::models::Poi]) -> u32 {
    pois.iter()
        .filter_map(|p| p.id.strip_prefix("poi-"))
        .filter_map(|n| n.parse::<u32>().ok())
        .max()
        .map(|n| n + 1)
        .unwrap_or(1)
}

/// `ar-edit demo import <dir>` (CON-019): turn an ar-crawl demo bundle into a
/// fully-populated source — silent screencast + narration transcript + step
/// scenes + markers/POIs — with the cursor log kept verbatim for compositing.
fn cmd_demo_import(cli: &Cli, args: &cli::DemoImportArgs) -> anyhow::Result<()> {
    use ar_edit_core::models::PoiPoint;
    use ar_edit_core::{demo, index, project};

    let project_dir = PathBuf::from(".");
    // Validate the bundle before touching the project (REQ-092).
    let bundle = demo::load_bundle(&args.dir)?;
    let transcript_preview = demo::build_transcript(&bundle.manifest, "pending");
    let scenes = demo::scene_boundaries(&bundle.manifest);
    let marker_specs = demo::marker_specs(&bundle.manifest);
    let poi_specs = demo::poi_specs(&bundle.manifest);
    let cursor_events = bundle.cursor.as_ref().map(|c| c.events.len()).unwrap_or(0);

    if cli.dry_run {
        println!(
            "Would import {} as a source: {} narration segments ({} words), {} scenes, {} markers, {} POIs, {} cursor events",
            bundle.video_path.display(),
            transcript_preview.segments.len(),
            transcript_preview.word_count,
            scenes.len(),
            marker_specs.len(),
            poi_specs.len(),
            cursor_events
        );
        return Ok(());
    }

    // 1. The screencast becomes a (silent) source (REQ-093).
    let added = project::add(&project_dir, std::slice::from_ref(&bundle.video_path))?;
    let source = added
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("no source registered from bundle"))?;

    // 2. Narration → transcript (REQ-094).
    let transcript = demo::build_transcript(&bundle.manifest, &source.id);
    let transcripts_dir = project_dir.join("transcripts");
    std::fs::create_dir_all(&transcripts_dir)?;
    std::fs::write(
        transcripts_dir.join(format!("{}.transcript.json", source.id)),
        serde_json::to_string_pretty(&transcript)?,
    )?;

    // 3. Steps → scene index with a thumbnail per scene (REQ-095).
    let source_index = index::build_index_from_scenes(&project_dir, &source, &scenes)?;

    // 4. Markers + POIs through the per-source annotation store (REQ-096, ADR-015).
    let store = load_annotations(&source.id)?;
    let author = local_author();
    let first_mark = next_marker_num(&store.markers());
    for (i, m) in marker_specs.iter().enumerate() {
        store.add_marker_fields(
            &format!("mark-{:03}", first_mark + i as u32),
            ShotRange::Time {
                from_ms: m.start_ms,
                to_ms: m.end_ms,
            },
            &m.label,
            m.note.clone(),
            &author,
        );
    }
    let first_poi = next_poi_num(&store.pois());
    for (i, p) in poi_specs.iter().enumerate() {
        store.add_poi_fields(
            &format!("poi-{:03}", first_poi + i as u32),
            PoiPoint::TimeMs(p.at_ms),
            p.category,
            p.note.clone(),
            &author,
        );
    }
    save_annotations(&store)?;

    // 5. Cursor log, verbatim, for the compositor (REQ-097).
    if let Some(cursor) = &bundle.cursor {
        let path = demo::cursor_log_path(&project_dir, &source.id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, serde_json::to_string_pretty(cursor)?)?;
    }

    // 6. Flag the source so `transcribe --all` / `index --all` leave it alone.
    let mut manifest = project::read_manifest(&project_dir)?;
    if let Some(s) = manifest.sources.iter_mut().find(|s| s.id == source.id) {
        s.transcribed = true;
        s.indexed = true;
    }
    project::write_manifest(&project_dir, &manifest)?;

    let summary = serde_json::json!({
        "source_id": source.id,
        "video": source.path,
        "duration_ms": source.duration_ms,
        "silent": !source.has_audio(),
        "segments": transcript.segments.len(),
        "words": transcript.word_count,
        "scenes": source_index.scene_count,
        "markers": marker_specs.len(),
        "pois": poi_specs.len(),
        "cursor_events": cursor_events,
    });
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "Imported {} as {} ({:.1}s): {} narration segments ({} words), {} scenes, {} markers, {} POIs, {} cursor events",
            bundle.video_path.display(),
            source.id,
            source.duration_ms as f64 / 1000.0,
            transcript.segments.len(),
            transcript.word_count,
            source_index.scene_count,
            marker_specs.len(),
            poi_specs.len(),
            cursor_events
        );
    }
    Ok(())
}

fn cmd_poi_add(cli: &Cli, args: &cli::PoiAddArgs) -> anyhow::Result<()> {
    use ar_edit_core::models::{PoiCategory, PoiPoint};

    let point = if let Some(w) = args.at_word {
        PoiPoint::Word(w)
    } else if let Some(s) = args.at_scene {
        PoiPoint::Scene(s)
    } else if let Some(ms) = args.at_ms {
        PoiPoint::TimeMs(ms)
    } else {
        eprintln!("error: one of --at-word, --at-scene, or --at-ms is required");
        process::exit(exit_code::USER_ERROR);
    };

    let category: PoiCategory = match args.category.parse() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            process::exit(exit_code::VALIDATION_ERROR);
        }
    };

    let manifest = ar_edit_core::project::read_manifest(&PathBuf::from("."))?;
    if !manifest.sources.iter().any(|s| s.id == args.source_id) {
        eprintln!("error: source '{}' not found in manifest", args.source_id);
        process::exit(exit_code::USER_ERROR);
    }

    // Route through the per-source annotation CRDT store (ADR-015).
    let store = load_annotations(&args.source_id)?;
    let id = format!("poi-{:03}", next_poi_num(&store.pois()));
    let poi = store.add_poi_fields(&id, point, category, args.note.clone(), &local_author());
    save_annotations(&store)?;

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&poi)?);
    } else {
        let note_part = poi
            .note
            .as_deref()
            .map(|n| format!("  note: \"{n}\""))
            .unwrap_or_default();
        println!(
            "Created {} on {} at {} category={} by {}{}",
            poi.id,
            args.source_id,
            fmt_poi_point(&poi.point),
            poi.category,
            poi.author,
            note_part,
        );
    }
    Ok(())
}

fn cmd_poi_list(cli: &Cli, args: &cli::PoiListArgs) -> anyhow::Result<()> {
    use ar_edit_core::models::{Poi, PoiCategory};

    let sources: Vec<(String, Vec<Poi>)> = match &args.source_id {
        Some(sid) => vec![(sid.clone(), load_annotations(sid)?.pois())],
        None => {
            let mut v = Vec::new();
            for sid in annotated_source_ids() {
                let pois = load_annotations(&sid)?.pois();
                v.push((sid, pois));
            }
            v
        }
    };

    let cat_filter: Option<PoiCategory> = if let Some(c) = &args.category {
        match c.parse() {
            Ok(cat) => Some(cat),
            Err(e) => {
                eprintln!("error: {e}");
                process::exit(exit_code::VALIDATION_ERROR);
            }
        }
    } else {
        None
    };

    if cli.json {
        // Flat list of POIs, each tagged with its source_id — mirrors the
        // shape of `markers --json` so the two annotation commands stay
        // consistent for scripting.
        let mut pois_json: Vec<serde_json::Value> = Vec::new();
        for (sid, pois) in &sources {
            for poi in pois
                .iter()
                .filter(|p| cat_filter.is_none_or(|c| p.category == c))
            {
                let mut value = serde_json::to_value(poi)?;
                if let serde_json::Value::Object(map) = &mut value {
                    map.insert("source_id".to_string(), serde_json::json!(sid));
                }
                pois_json.push(value);
            }
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "pois": pois_json }))?
        );
        return Ok(());
    }

    let mut rows: Vec<(&str, &Poi)> = Vec::new();
    for (sid, pois) in &sources {
        for p in pois {
            if cat_filter.is_none_or(|c| p.category == c) {
                rows.push((sid.as_str(), p));
            }
        }
    }
    if rows.is_empty() {
        match &args.source_id {
            Some(sid) => println!("No POIs for {sid}."),
            None => println!("No POIs."),
        }
    } else {
        println!(
            "  {:<10} {:<12} {:<14} {:<12} {:<12} Note",
            "ID", "Source", "Point", "Category", "Author"
        );
        for (sid, poi) in &rows {
            let note = poi.note.as_deref().unwrap_or("");
            println!(
                "  {:<10} {:<12} {:<14} {:<12} {:<12} {}",
                poi.id,
                sid,
                fmt_poi_point(&poi.point),
                poi.category,
                poi.author,
                note,
            );
        }
    }
    Ok(())
}

fn cmd_poi_remove(cli: &Cli, args: &cli::PoiRemoveArgs) -> anyhow::Result<()> {
    use ar_edit_core::models::PoiCategory;

    if args.id.is_none() && args.category.is_none() {
        eprintln!("error: one of --id or --category is required");
        process::exit(exit_code::USER_ERROR);
    }

    let store = load_annotations(&args.source_id)?;

    if let Some(poi_id) = &args.id {
        if !store.pois().iter().any(|p| &p.id == poi_id) {
            eprintln!("error: POI not found: {poi_id}");
            process::exit(exit_code::USER_ERROR);
        }
        store.remove_poi(poi_id);
        save_annotations(&store)?;
        if cli.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "removed": poi_id }))?
            );
        } else {
            println!("Removed {poi_id} from {}", args.source_id);
        }
    } else if let Some(cat_str) = &args.category {
        let category: PoiCategory = match cat_str.parse() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("error: {e}");
                process::exit(exit_code::VALIDATION_ERROR);
            }
        };
        let removed: Vec<String> = store
            .pois()
            .iter()
            .filter(|p| p.category == category)
            .map(|p| p.id.clone())
            .collect();
        for id in &removed {
            store.remove_poi(id);
        }
        save_annotations(&store)?;
        if cli.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "removed": removed }))?
            );
        } else if removed.is_empty() {
            println!(
                "No POIs with category '{cat_str}' found for {}",
                args.source_id
            );
        } else {
            println!(
                "Removed {} POI(s) from {}: {}",
                removed.len(),
                args.source_id,
                removed.join(", ")
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Command handlers: search (CON-008, REQ-034)
// ---------------------------------------------------------------------------

fn cmd_search(cli: &Cli, args: &cli::SearchArgs) -> anyhow::Result<()> {
    let project_dir = PathBuf::from(".");

    let type_filter = args.r#type.as_ref().map(|t| match t {
        SearchType::Transcript => ar_edit_core::search::TypeFilter::Transcript,
        SearchType::Scene => ar_edit_core::search::TypeFilter::Scene,
        SearchType::Metadata => ar_edit_core::search::TypeFilter::Metadata,
    });

    let results = ar_edit_core::search::search(
        &project_dir,
        &args.query,
        args.source.as_deref(),
        type_filter.as_ref(),
    )
    .user_err()?;

    if cli.json {
        let output = serde_json::json!({ "results": results });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else if results.is_empty() {
        println!("No matches.");
    } else {
        for r in &results {
            let type_label = match r.result_type {
                ar_edit_core::search::ResultType::Transcript => "transcript",
                ar_edit_core::search::ResultType::Scene => "scene",
                ar_edit_core::search::ResultType::Metadata => "metadata",
            };
            println!(
                "  [{}] {} {}-{}",
                type_label,
                r.source_id,
                ar_edit_core::display::format_time(r.start_ms),
                ar_edit_core::display::format_time(r.end_ms),
            );
            println!("    {}", r.context);
            println!();
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Command handlers: index (CON-008, REQ-031)
// ---------------------------------------------------------------------------

fn cmd_index_run(cli: &Cli, args: &cli::IndexRunArgs) -> anyhow::Result<()> {
    let project_dir = PathBuf::from(".");
    let mut manifest = ar_edit_core::project::read_manifest(&project_dir).map_err(|e| {
        anyhow::Error::new(
            CliError::user(e).with_hint(
                "ensure you are inside an ar-edit project directory, or run `ar-edit init <name>` to create one",
            ),
        )
    })?;

    let threshold = 0.3;
    let interval_sec = args
        .interval
        .map(|i| i as u32)
        .unwrap_or(manifest.defaults.thumbnail_interval_sec);

    if let Some(interval) = args.interval {
        if interval <= 0.0 {
            anyhow::bail!("--interval must be greater than 0");
        }
    }

    if let Some(parallel) = args.parallel {
        if parallel == 0 {
            anyhow::bail!("--parallel must be greater than 0");
        }
    }

    let sources: Vec<Source> = if args.all {
        manifest
            .sources
            .iter()
            .filter(|s| !s.indexed)
            .cloned()
            .collect()
    } else if let Some(ref id) = args.source_id {
        let source = manifest
            .sources
            .iter()
            .find(|s| s.id == *id)
            .ok_or_else(|| {
                anyhow::Error::new(
                    CliError::user(format!("source not found: {id}"))
                        .with_hint("check available sources in manifest.json"),
                )
            })?;
        vec![source.clone()]
    } else {
        anyhow::bail!("specify a source ID or --all");
    };

    if sources.is_empty() {
        if cli.json {
            println!("[]");
        } else {
            println!("No sources to index.");
        }
        return Ok(());
    }

    let parallel = args.parallel.unwrap_or(1);
    let mut indexed = Vec::new();

    let index_err = |e: ar_edit_core::index::IndexError| -> anyhow::Error {
        anyhow::Error::new(
            CliError::system(e).with_hint("run `ar-edit doctor` to check dependencies"),
        )
    };

    if parallel > 1 && sources.len() > 1 {
        for chunk in sources.chunks(parallel) {
            let results: Vec<Result<_, _>> = thread::scope(|s| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|source| {
                        s.spawn(|| {
                            ar_edit_core::index::build_source_index(
                                &project_dir,
                                source,
                                threshold,
                                interval_sec,
                            )
                        })
                    })
                    .collect();

                handles
                    .into_iter()
                    .map(|h| match h.join() {
                        Ok(result) => result,
                        Err(_) => Err(ar_edit_core::index::IndexError::FfmpegFailed(
                            "indexing thread panicked unexpectedly".to_string(),
                        )),
                    })
                    .collect()
            });

            for result in results {
                let index = result.map_err(index_err)?;
                if let Some(s) = manifest
                    .sources
                    .iter_mut()
                    .find(|s| s.id == index.source_id)
                {
                    s.indexed = true;
                }
                if !cli.json {
                    println!(
                        "Indexed {} ({} scenes, {} thumbnails)",
                        index.source_id,
                        index.scene_count,
                        index.thumbnails.len()
                    );
                }
                indexed.push(index);
            }
        }
    } else {
        for source in &sources {
            let index = ar_edit_core::index::build_source_index(
                &project_dir,
                source,
                threshold,
                interval_sec,
            )
            .map_err(index_err)?;

            if let Some(s) = manifest.sources.iter_mut().find(|s| s.id == source.id) {
                s.indexed = true;
            }
            if !cli.json {
                println!(
                    "Indexed {} ({} scenes, {} thumbnails)",
                    source.id,
                    index.scene_count,
                    index.thumbnails.len()
                );
            }
            indexed.push(index);
        }
    }

    ar_edit_core::project::write_manifest(&project_dir, &manifest)?;

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&indexed)?);
    }

    Ok(())
}

fn cmd_index_show(cli: &Cli, source_id: &str) -> anyhow::Result<()> {
    let project_dir = PathBuf::from(".");
    let index = ar_edit_core::index::load_index(&project_dir, source_id).map_err(|e| {
        anyhow::Error::new(CliError::user(e).with_hint(&format!(
            "run `ar-edit index {source_id}` to index this source"
        )))
    })?;

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&index)?);
    } else {
        println!("Source: {}", index.source_id);
        println!(
            "  Duration: {:.1}s  Resolution: {}x{}  Codec: {}  Size: {} bytes",
            index.metadata.duration_ms as f64 / 1000.0,
            index.metadata.resolution.0,
            index.metadata.resolution.1,
            index.metadata.codec,
            index.metadata.file_size_bytes
        );
        println!(
            "  Scenes: {}  Thumbnails: {}",
            index.scene_count,
            index.thumbnails.len()
        );
        println!();

        for scene in &index.scenes {
            let desc = scene.description.as_deref().unwrap_or("(no description)");
            let duration = scene.end_ms - scene.start_ms;
            println!(
                "  Scene {}: {:.1}s - {:.1}s ({:.1}s)  {}",
                scene.index,
                scene.start_ms as f64 / 1000.0,
                scene.end_ms as f64 / 1000.0,
                duration as f64 / 1000.0,
                desc
            );
        }
    }

    Ok(())
}

fn cmd_index_set_description(
    cli: &Cli,
    source_id: &str,
    scene: u32,
    text: &str,
) -> anyhow::Result<()> {
    let project_dir = PathBuf::from(".");
    let (index, old_description) =
        ar_edit_core::index::set_scene_description(&project_dir, source_id, scene, text)
            .user_err()?;

    if cli.json {
        let mut output = serde_json::to_value(&index.scenes[scene as usize])?;
        output["old_description"] = serde_json::json!(old_description);
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        if let Some(ref old) = old_description {
            eprintln!("Replaced description for {source_id} scene {scene}: {old}");
        }
        println!("Set description for {source_id} scene {scene}: {text}");
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Command handlers: from-transcript (CON-004, REQ-018)
// ---------------------------------------------------------------------------

fn cmd_from_transcript(cli: &Cli, file: &Path, output: Option<&str>) -> anyhow::Result<()> {
    let doc = ar_edit_core::import::from_transcript(file, output).user_err()?;

    if doc.snapshot.shots.is_empty() {
        anyhow::bail!(
            "no segments found in '{}' — expected annotated transcript format (ar-edit annotation comments)",
            file.display()
        );
    }

    let edits_dir = PathBuf::from("edits");
    std::fs::create_dir_all(&edits_dir)?;

    let shot_count = doc.snapshot.shots.len();
    let name = doc.name.clone();

    // Persist as the canonical CRDT store (ADR-011): migrate the imported
    // event-sourced document into the store format and write it.
    let bytes = serde_json::to_vec(&doc).system_err()?;
    let store = ar_edit_collab::store::PersistentEdit::from_bytes(&bytes, local_actor())
        .map_err(|e| anyhow::Error::new(CliError::system(e)))?;
    save_store(&store, &name)?;

    if cli.json {
        let output = serde_json::json!({
            "name": name,
            "path": edit_path(&name).display().to_string(),
            "shot_count": shot_count,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!(
            "Created edit '{}' with {} shots from {}",
            name,
            shot_count,
            file.display()
        );
    }

    Ok(())
}

/// Convert CLI RangeArgs into a ShotRange.
fn parse_range(range: &RangeArgs) -> anyhow::Result<ShotRange> {
    if let (Some(from), Some(to)) = (range.from_word, range.to_word) {
        if from < 0 || to < 0 {
            anyhow::bail!("--from-word and --to-word must be non-negative");
        }
        Ok(ShotRange::Words {
            from: from as u32,
            to: to as u32,
        })
    } else if let (Some(from), Some(to)) = (range.from_scene, range.to_scene) {
        if from < 0 || to < 0 {
            anyhow::bail!("--from-scene and --to-scene must be non-negative");
        }
        Ok(ShotRange::Scenes {
            from: from as u32,
            to: to as u32,
        })
    } else if let (Some(from_ms), Some(to_ms)) = (range.from_ms, range.to_ms) {
        if from_ms < 0 || to_ms < 0 {
            anyhow::bail!("--from-ms and --to-ms must be non-negative");
        }
        Ok(ShotRange::Time {
            from_ms: from_ms as u64,
            to_ms: to_ms as u64,
        })
    } else {
        anyhow::bail!(
            "no range specified (use --from-word/--to-word, --from-scene/--to-scene, or --from-ms/--to-ms)"
        )
    }
}

/// Human-readable summary of a ShotRange.
fn range_summary(range: &ShotRange) -> String {
    match range {
        ShotRange::Words { from, to } => format!("words {from}..{to}"),
        ShotRange::Scenes { from, to } => format!("scenes {from}..{to}"),
        ShotRange::Time { from_ms, to_ms } => format!("{from_ms}ms..{to_ms}ms"),
    }
}
