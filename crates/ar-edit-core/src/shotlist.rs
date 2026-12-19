//! Portable cut lists in playback order, independent of render settings.
use std::collections::HashMap;
use std::fmt::Write;
use std::path::Path;

use crate::display::ResolvedShot;
use crate::models::Manifest;
use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ShotListError {
    #[error("source {0} is missing from the manifest")]
    UnknownSource(String),
    #[error("empty or reversed time range for {0}")]
    EmptyRange(String),
    #[error("timeline duration exceeds u64 milliseconds")]
    Overflow,
}

/// Both source and timeline out points are exclusive.
#[derive(Debug, Serialize)]
pub struct Cut<'a> {
    pub shot: &'a str,
    pub source: &'a str,
    pub path: &'a Path,
    pub original_filename: &'a str,
    pub source_in_ms: u64,
    pub source_out_ms: u64,
    pub timeline_in_ms: u64,
    pub timeline_out_ms: u64,
    pub notes: Vec<&'a str>,
}

/// Use the manifest's project-relative paths, even when media is offline.
pub fn build<'a>(
    shots: &'a [ResolvedShot],
    manifest: &'a Manifest,
) -> Result<Vec<Cut<'a>>, ShotListError> {
    let sources: HashMap<_, _> = manifest.sources.iter().map(|s| (&s.id, s)).collect();
    let mut cuts = Vec::with_capacity(shots.len());
    let mut offset = 0_u64;
    for shot in shots {
        let source = sources
            .get(&shot.source)
            .ok_or_else(|| ShotListError::UnknownSource(shot.source.clone()))?;
        if shot.end_ms <= shot.start_ms {
            return Err(ShotListError::EmptyRange(shot.id.clone()));
        }
        let end = offset
            .checked_add(shot.end_ms - shot.start_ms)
            .ok_or(ShotListError::Overflow)?;
        cuts.push(Cut {
            shot: &shot.id,
            source: &source.id,
            path: &source.path,
            original_filename: &source.original_filename,
            source_in_ms: shot.start_ms,
            source_out_ms: shot.end_ms,
            timeline_in_ms: offset,
            timeline_out_ms: end,
            notes: shot.notes.iter().map(|n| n.text.as_str()).collect(),
        });
        offset = end;
    }
    Ok(cuts)
}

/// RFC 4180 fields. Multiple notes share a quoted, multiline cell.
pub fn to_csv(cuts: &[Cut<'_>]) -> String {
    fn quote(s: &str) -> String {
        format!("\"{}\"", s.replace('"', "\"\""))
    }
    let mut out = String::from("shot,source,path,original_filename,source_in_ms,source_out_ms,timeline_in_ms,timeline_out_ms,notes\r\n");
    for c in cuts {
        write!(
            out,
            "{},{},{},{},{},{},{},{},{}\r\n",
            quote(c.shot),
            quote(c.source),
            quote(&c.path.to_string_lossy()),
            quote(c.original_filename),
            c.source_in_ms,
            c.source_out_ms,
            c.timeline_in_ms,
            c.timeline_out_ms,
            quote(&c.notes.join("\n"))
        )
        .expect("writing to String");
    }
    out
}
