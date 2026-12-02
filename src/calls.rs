//! The recordings in the calls directory, for the call manager screen
//! (spec 3b): what was recorded, who took part and whether the call has a
//! transcript. No audio and no PipeWire here, so it is tested on plain files.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Local};
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;

/// Subdirectory of the calls directory that holds the transcripts.
pub const TRANSCRIPTIONS_DIR: &str = "transcriptions";
/// Extension of the transcript, the only file a transcription writes.
pub const TRANSCRIPT_EXT: &str = "md";
/// Key in the call's JSON that marks a recognized call (spec 3b).
pub const TRANSCRIPT_KEY: &str = "transcript";

#[derive(Debug, Error)]
pub enum CallsError {
    #[error("чтение {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("разбор {path}: {source}")]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{path}: JSON звонка не объект")]
    NotAnObject { path: PathBuf },
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> CallsError + '_ {
    move |source| CallsError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Who speaks on one channel (the `participants` block of the JSON).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Participant {
    /// The one speaker of a channel (`me`).
    pub name: Option<String>,
    /// Number of speakers on the channel, if known.
    pub num_speakers: Option<usize>,
    pub names: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Raw {
    title: Option<String>,
    started_at: Option<String>,
    duration_sec: Option<f64>,
    interrupted: bool,
    channels: BTreeMap<String, String>,
    participants: BTreeMap<String, Participant>,
    files: Vec<String>,
    transcript: Option<Value>,
}

/// One recording as listed in the call manager.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub json: PathBuf,
    /// File name of the JSON without the extension; names the transcript.
    pub stem: String,
    pub title: String,
    pub started_at: Option<DateTime<FixedOffset>>,
    pub duration_sec: f64,
    pub interrupted: bool,
    /// Channel index in the audio → channel name (`me`, `them`).
    pub channels: BTreeMap<usize, String>,
    /// Channel name → who speaks on it.
    pub participants: BTreeMap<String, Participant>,
    /// Audio files in playing order.
    pub audio: Vec<PathBuf>,
    /// The call has a transcript: marked in the JSON, or made earlier by the
    /// scripts and found in the transcripts directory.
    pub transcribed: bool,
    /// The Markdown transcript to show, if the call has one: the file named
    /// in the JSON, else `transcriptions/<stem>.transcript.md`.
    pub transcript: Option<PathBuf>,
}

impl Call {
    /// Names of everybody, the user first.
    #[must_use]
    pub fn people(&self) -> Vec<&str> {
        let me = self.participants.get("me").and_then(|p| p.name.as_deref());
        let others = self
            .participants
            .iter()
            .filter(|(channel, _)| channel.as_str() != "me")
            .flat_map(|(_, p)| p.names.iter().map(String::as_str));
        me.into_iter().chain(others).collect()
    }

    /// Whether the audio can be transcribed: every file exists and none is an
    /// unfinished `.part`.
    #[must_use]
    pub fn audio_ready(&self) -> bool {
        !self.audio.is_empty()
            && self
                .audio
                .iter()
                .all(|file| file.extension().is_some_and(|e| e == "flac") && file.is_file())
    }
}

/// `<dir>/transcriptions/<stem>.transcript.<ext>`.
#[must_use]
pub fn transcript_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    dir.join(TRANSCRIPTIONS_DIR)
        .join(format!("{stem}.transcript.{ext}"))
}

/// Parses the JSON of a call. `dir` is where the audio and the transcripts are.
pub fn read_call(dir: &Path, json: &Path) -> Result<Call, CallsError> {
    let bytes = fs::read(json).map_err(io_err(json))?;
    let raw: Raw = serde_json::from_slice(&bytes).map_err(|source| CallsError::Json {
        path: json.to_owned(),
        source,
    })?;
    let stem = json
        .file_stem()
        .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
    let channels = raw
        .channels
        .iter()
        .filter_map(|(index, name)| Some((index.parse().ok()?, name.clone())))
        .collect();
    let legacy_md = transcript_path(dir, &stem, TRANSCRIPT_EXT);
    let transcribed = raw.transcript.is_some()
        || legacy_md.is_file()
        || transcript_path(dir, &stem, "json").is_file();
    let transcript = raw
        .transcript
        .as_ref()
        .and_then(|t| t.get("file"))
        .and_then(Value::as_str)
        .map(|file| dir.join(file))
        .or_else(|| transcribed.then_some(legacy_md));
    Ok(Call {
        json: json.to_owned(),
        title: raw.title.unwrap_or_default().trim().to_owned(),
        started_at: raw
            .started_at
            .and_then(|at| DateTime::parse_from_rfc3339(&at).ok()),
        duration_sec: raw.duration_sec.unwrap_or(0.0),
        interrupted: raw.interrupted,
        channels,
        participants: raw.participants,
        audio: raw.files.iter().map(|file| dir.join(file)).collect(),
        transcribed,
        transcript,
        stem,
    })
}

/// All calls in `dir`, newest first. A JSON that cannot be read is returned
/// as an error next to the others, so one broken file hides nothing.
pub fn scan(dir: &Path) -> Result<Vec<Result<Call, CallsError>>, CallsError> {
    let mut calls = Vec::new();
    for entry in fs::read_dir(dir).map_err(io_err(dir))? {
        let path = entry.map_err(io_err(dir))?.path();
        // `.json.part` and the lock file are not calls; only plain files.
        if path.extension().is_some_and(|e| e == "json") && path.is_file() {
            calls.push(read_call(dir, &path));
        }
    }
    calls.sort_by(|a, b| match (a, b) {
        (Ok(a), Ok(b)) => b
            .started_at
            .cmp(&a.started_at)
            .then_with(|| a.stem.cmp(&b.stem)),
        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
        (Err(_), Err(_)) => std::cmp::Ordering::Equal,
    });
    Ok(calls)
}

/// What the JSON of a recognized call says about its transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptInfo {
    /// Path of the Markdown transcript relative to the calls directory.
    pub file: String,
    pub model: String,
    pub at: DateTime<Local>,
}

/// Marks the call as recognized: adds the `transcript` block to its JSON and
/// keeps every other field and its order. The file is replaced atomically.
pub fn mark_transcribed(json: &Path, info: &TranscriptInfo) -> Result<(), CallsError> {
    let bytes = fs::read(json).map_err(io_err(json))?;
    let mut value: Value = serde_json::from_slice(&bytes).map_err(|source| CallsError::Json {
        path: json.to_owned(),
        source,
    })?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| CallsError::NotAnObject {
            path: json.to_owned(),
        })?;
    object.insert(
        TRANSCRIPT_KEY.to_owned(),
        json!({
            "file": info.file,
            "model": info.model,
            "at": info.at.to_rfc3339(),
        }),
    );
    let text = serde_json::to_vec_pretty(&value).map_err(|source| CallsError::Json {
        path: json.to_owned(),
        source,
    })?;
    let mut part = json.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    fs::write(&part, text).map_err(io_err(&part))?;
    fs::rename(&part, json).map_err(io_err(json))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"{
        "title": "b2bmodule",
        "interrupted": false,
        "started_at": "2026-11-30T15:13:07+01:00",
        "duration_sec": 3229.2,
        "channels": {"0": "me", "1": "them"},
        "participants": {
            "me": {"name": "Александр М."},
            "them": {"num_speakers": 1, "names": ["Алексей Ф."]}
        },
        "files": ["b2bmodule_2026-11-30_15-13.flac"],
        "pauses": []
    }"#;

    /// The first recordings: no participants, an empty or null title.
    const LEGACY: &str = r#"{
        "title": null,
        "started_at": "2026-10-22T17:25:59+02:00",
        "channels": {"0": "me", "1": "them"},
        "files": ["2026-10-22_17-25.flac"]
    }"#;

    fn write(dir: &Path, name: &str, text: &str) {
        fs::write(dir.join(name), text).unwrap();
    }

    #[test]
    fn reads_full_metadata() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "b2bmodule_2026-11-30_15-13.json", FULL);
        write(dir.path(), "b2bmodule_2026-11-30_15-13.flac", "x");

        let call = read_call(
            dir.path(),
            &dir.path().join("b2bmodule_2026-11-30_15-13.json"),
        )
        .unwrap();

        assert_eq!(call.stem, "b2bmodule_2026-11-30_15-13");
        assert_eq!(call.title, "b2bmodule");
        assert_eq!(call.people(), ["Александр М.", "Алексей Ф."]);
        assert_eq!(call.channels.get(&1).map(String::as_str), Some("them"));
        assert!(call.audio_ready());
        assert!(!call.transcribed);
        assert_eq!(call.transcript, None);
    }

    #[test]
    fn tolerates_legacy_metadata() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "2026-10-22_17-25.json", LEGACY);

        let call = read_call(dir.path(), &dir.path().join("2026-10-22_17-25.json")).unwrap();

        assert_eq!(call.title, "");
        assert_eq!(call.people(), Vec::<&str>::new());
        assert!(call.started_at.is_some());
        // The audio file is missing.
        assert!(!call.audio_ready());
    }

    #[test]
    fn unfinished_audio_is_not_ready() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "a.json",
            r#"{"files": ["a.flac.part"], "channels": {"0": "me"}}"#,
        );
        write(dir.path(), "a.flac.part", "x");

        let call = read_call(dir.path(), &dir.path().join("a.json")).unwrap();

        assert!(!call.audio_ready());
    }

    #[test]
    fn transcript_made_by_the_scripts_counts_as_recognized() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.json", LEGACY);
        fs::create_dir(dir.path().join(TRANSCRIPTIONS_DIR)).unwrap();
        write(dir.path(), "transcriptions/a.transcript.json", "{}");

        let call = read_call(dir.path(), &dir.path().join("a.json")).unwrap();

        assert!(call.transcribed);
        assert_eq!(
            call.transcript,
            Some(dir.path().join("transcriptions/a.transcript.md"))
        );
    }

    #[test]
    fn a_markdown_transcript_alone_counts_as_recognized() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.json", LEGACY);
        fs::create_dir(dir.path().join(TRANSCRIPTIONS_DIR)).unwrap();
        write(dir.path(), "transcriptions/a.transcript.md", "# a");

        let call = read_call(dir.path(), &dir.path().join("a.json")).unwrap();

        assert!(call.transcribed);
    }

    #[test]
    fn scan_lists_newest_first_and_skips_other_files() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "old.json", LEGACY);
        write(dir.path(), "new.json", FULL);
        write(dir.path(), "broken.json", "{");
        write(dir.path(), "new.json.part", "{");
        write(dir.path(), ".callrec.lock", "");
        fs::create_dir(dir.path().join("tools")).unwrap();

        let calls = scan(dir.path()).unwrap();

        let stems: Vec<_> = calls
            .iter()
            .map(|c| c.as_ref().map(|c| c.stem.as_str()).ok())
            .collect();
        assert_eq!(stems, [Some("new"), Some("old"), None]);
    }

    #[test]
    fn marking_keeps_other_fields_and_their_order() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.json", FULL);
        let json = dir.path().join("a.json");
        let info = TranscriptInfo {
            file: "transcriptions/a.transcript.md".into(),
            model: "large-v3".into(),
            at: Local::now(),
        };

        mark_transcribed(&json, &info).unwrap();

        let text = fs::read_to_string(&json).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["title"], "b2bmodule");
        assert_eq!(
            value["transcript"]["file"],
            "transcriptions/a.transcript.md"
        );
        assert_eq!(value["transcript"]["model"], "large-v3");
        let keys: Vec<_> = value.as_object().unwrap().keys().collect();
        assert_eq!(keys.first().map(|k| k.as_str()), Some("title"));
        assert_eq!(keys.last().map(|k| k.as_str()), Some("transcript"));
        assert!(!dir.path().join("a.json.part").exists());
        let call = read_call(dir.path(), &json).unwrap();
        assert!(call.transcribed);
        assert_eq!(
            call.transcript,
            Some(dir.path().join("transcriptions/a.transcript.md"))
        );
    }

    #[test]
    fn marking_a_broken_json_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.json", "{");
        let info = TranscriptInfo {
            file: "x".into(),
            model: "m".into(),
            at: Local::now(),
        };

        assert!(mark_transcribed(&dir.path().join("a.json"), &info).is_err());

        assert_eq!(fs::read_to_string(dir.path().join("a.json")).unwrap(), "{");
    }
}
