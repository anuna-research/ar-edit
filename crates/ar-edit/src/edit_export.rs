use std::num::NonZeroUsize;
use std::path::Path;

use ar_edit_core::{display, project, shotlist, subtitles};
use clap::ValueEnum;

use crate::{cli::EditFormat, load_edit, Cli, CliError, ResultExt};

pub fn run(
    cli: &Cli,
    edit: &str,
    format: Option<EditFormat>,
    output: Option<&Path>,
    force: bool,
    max_words: Option<NonZeroUsize>,
) -> anyhow::Result<()> {
    let format = match (format, output) {
        (Some(f), _) => f,
        (None, None) => EditFormat::Json,
        (None, Some(path)) => {
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            EditFormat::from_str(ext, true).map_err(|_| {
                CliError::user("choose --format json, csv or srt or use a matching file extension")
            })?
        }
    };
    if max_words.is_some() && format != EditFormat::Srt {
        return Err(CliError::user("--max-words applies only to SRT exports").into());
    }

    let dir = Path::new(".");
    let doc = load_edit(edit)?;
    let shots = display::resolve_edit(&doc, dir).user_err()?;
    let manifest = project::read_manifest(dir).user_err()?;
    let cuts = shotlist::build(&shots, &manifest).user_err()?;
    let duration = cuts.last().map_or(0, |cut| cut.timeline_out_ms);
    let data = match format {
        EditFormat::Json => serde_json::to_string_pretty(&cuts)? + "\n",
        EditFormat::Csv => shotlist::to_csv(&cuts),
        EditFormat::Srt => {
            let srt = subtitles::generate_srt_with_limit(&shots, dir, max_words).user_err()?;
            if srt.is_empty() {
                return Err(CliError::user("no timed words found in the edit").into());
            }
            srt
        }
    };

    if !cli.dry_run {
        if let Some(path) = output {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .create_new(!force)
                .truncate(force)
                .open(path)
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        CliError::user(format!(
                            "{} exists (use --force to replace)",
                            path.display()
                        ))
                    } else {
                        CliError::system(format!("{}: {e}", path.display()))
                    }
                })?;
            file.write_all(data.as_bytes()).system_err()?;
        } else if !cli.json || format == EditFormat::Json {
            print!("{data}");
            return Ok(());
        }
    }
    if cli.json {
        let mut status = serde_json::json!({
            "edit": edit, "shot_count": cuts.len(), "total_duration_ms": duration,
            "output": output, "dry_run": cli.dry_run, "bytes": data.len(),
        });
        if output.is_none() && !cli.dry_run {
            status["content"] = data.into();
        }
        println!("{status}");
    } else {
        let action = if cli.dry_run {
            "Would export"
        } else {
            "Exported"
        };
        eprintln!(
            "{action} {} shots ({} ms) to {}",
            cuts.len(),
            duration,
            output.map_or_else(|| "stdout".into(), |p| p.display().to_string())
        );
    }
    Ok(())
}
