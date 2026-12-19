//! Export a mixed time/word timeline without media, an encoder or a network.
use ar_edit_core::models::{EditDocument, ShotRange};
use assert_cmd::Command;
use serde_json::{json, Value};
use std::fs;
use tempfile::TempDir;

fn fixture() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    for name in ["edits", "transcripts"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    let timestamp = "2026-01-01T00:00:00Z";
    let manifest = json!({
        "version":"1","name":"test","created":timestamp,"next_source_id":2,
        "defaults":{"whisper_model":"base","thumbnail_interval_sec":10,
            "render_codec":"h264","render_container":"mp4"},
        "sources":[{"id":"src-001","path":"sources/1.mp4","original_filename":"Cam, \"B\".mp4",
            "duration_ms":9000,"video_codec":"h264","audio_codec":"aac","resolution":[1920,1080],
            "frame_rate":25.0,"audio_channels":2,"audio_sample_rate":48000,"added":timestamp,
            "transcribed":true,"indexed":false}]
    });
    fs::write(root.join("manifest.json"), manifest.to_string()).unwrap();
    let words:Vec<_>=["We","'re","locked","out","!"].iter().enumerate().map(|(i,t)|
        json!({"index":i,"start_ms":500+i*100,"end_ms":600+i*100,"text":t,"confidence":0.9})
    ).collect();
    let tx = json!({"source_id":"src-001","model":"base","language":"en","duration_ms":9000,
        "word_count":5,"segments":[{"index":0,"start_ms":500,"end_ms":1000,"text":"We're locked out!","words":words}]});
    fs::write(
        root.join("transcripts/src-001.transcript.json"),
        tx.to_string(),
    )
    .unwrap();
    let mut doc = EditDocument::create("cut");
    doc.add_shot(
        "src-001",
        ShotRange::Time {
            from_ms: 5000,
            to_ms: 6500,
        },
    )
    .unwrap();
    doc.add_shot("src-001", ShotRange::Words { from: 0, to: 4 })
        .unwrap();
    doc.add_note("shot-002", "a, b\n\"yes\"").unwrap();
    doc.save(&root.join("edits/cut.edit.json")).unwrap();
    tmp
}

fn export(tmp: &TempDir) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ar-edit"));
    c.current_dir(tmp.path()).args(["edit", "export", "cut"]);
    c
}

#[test]
fn offline_timeline_in_edit_order() {
    let tmp = fixture();
    let result = export(&tmp).assert().success();
    let cuts: Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(cuts[0]["timeline_in_ms"], 0);
    assert_eq!(cuts[0]["source_in_ms"], 5000);
    assert_eq!(cuts[0]["timeline_out_ms"], 1500);
    assert_eq!(cuts[1]["timeline_in_ms"], 1500);
    assert_eq!(cuts[1]["timeline_out_ms"], 2000);
    assert_eq!(cuts[1]["source_out_ms"], 1000);
    assert_eq!(cuts[1]["original_filename"], "Cam, \"B\".mp4");
    assert_eq!(cuts[1]["notes"][0], "a, b\n\"yes\"");
}

#[test]
fn csv_escaping_dry_run_and_overwrite() {
    let tmp = fixture();
    let path = tmp.path().join("test.csv");
    export(&tmp)
        .args(["-o", "test.csv", "--dry-run"])
        .assert()
        .success();
    assert!(!path.exists());
    fs::write(&path, "existing").unwrap();
    export(&tmp).args(["-o", "test.csv"]).assert().failure();
    assert_eq!(fs::read_to_string(&path).unwrap(), "existing");
    let result = export(&tmp)
        .args(["-o", "test.csv", "--force", "--json"])
        .assert()
        .success();
    let summary: Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(summary["total_duration_ms"], 2000);
    let csv = fs::read_to_string(&path).unwrap();
    assert!(csv.ends_with("\"Cam, \"\"B\"\".mp4\",500,1000,1500,2000,\"a, b\n\"\"yes\"\"\"\r\n"));
}

#[test]
fn subtitle_limits_respect_punctuation_and_timeline() {
    let tmp = fixture();
    export(&tmp).args(["--format","srt","--max-words","2"]).assert().success()
        .stdout("1\n00:00:01,500 --> 00:00:01,800\nWe're locked\n\n2\n00:00:01,800 --> 00:00:02,000\nout!\n");
    export(&tmp)
        .args(["--format", "srt", "--max-words", "0"])
        .assert()
        .failure();
    export(&tmp)
        .args(["--format", "csv", "--max-words", "2"])
        .assert()
        .failure();
    export(&tmp).args(["-o", "out.unknown"]).assert().failure();
}

#[test]
fn unreadable_transcript_does_not_replace_output() {
    let tmp = fixture();
    let root = tmp.path();
    let mut doc = EditDocument::create("cut");
    doc.add_shot(
        "src-001",
        ShotRange::Time {
            from_ms: 0,
            to_ms: 1000,
        },
    )
    .unwrap();
    doc.save(&root.join("edits/cut.edit.json")).unwrap();
    fs::write(root.join("transcripts/src-001.transcript.json"), "bad").unwrap();
    fs::write(root.join("out.srt"), "previous").unwrap();
    export(&tmp)
        .args(["-o", "out.srt", "--force"])
        .assert()
        .failure();
    assert_eq!(
        fs::read_to_string(root.join("out.srt")).unwrap(),
        "previous"
    );
}

#[test]
fn subtitle_trim_starts_with_a_word() {
    let tmp = fixture();
    let path = tmp.path().join("transcripts/src-001.transcript.json");
    let mut transcript: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for (idx, token) in [",", "Don", "'t", "go", "!"].iter().enumerate() {
        transcript["segments"][0]["words"][idx]["text"] = json!(token);
    }
    fs::write(path, transcript.to_string()).unwrap();
    export(&tmp)
        .args(["--format", "srt", "--max-words", "2"])
        .assert()
        .success()
        .stdout("1\n00:00:01,600 --> 00:00:02,000\nDon't go!\n");
}
