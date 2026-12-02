//! Transcription of a recorded call (spec 3b, 5.8): every channel is cut into
//! speech turns by speaker diarization, Whisper turns each turn into text and
//! the turns of all channels are merged into one dialogue.
//!
//! Same method and output as the `transcribe.py` script it replaces. No
//! PipeWire here. The pure parts (merging, naming, rendering) are unit-tested;
//! the models need the real files and are checked by hand.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::Local;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use sherpa_onnx::{
    FastClusteringConfig, OfflineSpeakerDiarization, OfflineSpeakerDiarizationConfig,
    OfflineSpeakerSegmentationModelConfig, OfflineSpeakerSegmentationPyannoteModelConfig,
    SpeakerEmbeddingExtractorConfig,
};
use thiserror::Error;

use crate::app::DEFAULT_MY_NAME;
use crate::calls::{
    self, Call, CallsError, Participant, TRANSCRIPT_EXT, TRANSCRIPTIONS_DIR, TranscriptInfo,
};

/// The recorder writes 16 kHz, which is also what the models expect.
pub const SAMPLE_RATE: u32 = 16_000;
/// Whisper takes at most this much audio at once; longer turns are cut.
pub const WHISPER_WINDOW_SEC: f32 = 30.0;
/// Shorter turns are noise.
pub const MIN_TURN_SEC: f32 = 0.3;
/// Same speaker lines closer than this are joined in the Markdown.
pub const MERGE_GAP_SEC: f64 = 3.0;
/// Automatic speaker count: higher means fewer speakers.
pub const CLUSTER_THRESHOLD: f32 = 0.7;
/// The user's channel only needs where the speech is; a coarse window
/// shift makes that five times cheaper than for the speakers.
pub const SPEECH_WINDOW_SHIFT: f32 = 0.5;
pub const SPEAKERS_WINDOW_SHIFT: f32 = 0.1;
/// Nice value of the transcription threads: a call being recorded wins.
pub const NICE_LEVEL: i32 = 19;
/// Cores left to the rest of the system.
pub const SPARE_CORES: usize = 2;
/// A text with fewer distinct words than this share is a Whisper loop.
const LOOP_UNIQUE_SHARE: f32 = 0.2;
const LOOP_MIN_WORDS: usize = 8;
const LANGUAGE: &str = "ru";
const ME: &str = "me";
const SEGMENTATION_MODEL: &str = "seg/sherpa-onnx-pyannote-segmentation-3-0/model.onnx";
const EMBEDDING_MODEL: &str = "wespeaker_en_voxceleb_resnet34_LM.onnx";
/// Where the models are searched: Whisper in the Hugging Face cache,
/// diarization models in `<calls dir>/tools/models`. First found wins.
const WHISPER_REPOS: [(&str, &str); 2] = [
    (
        "models--mobiuslabsgmbh--faster-whisper-large-v3-turbo",
        "large-v3-turbo",
    ),
    ("models--Systran--faster-whisper-large-v3", "large-v3"),
];
/// Overrides the Whisper model directory (a `CTranslate2` model).
pub const WHISPER_ENV: &str = "CALLREC_WHISPER_MODEL";

#[derive(Debug, Error)]
pub enum TranscribeError {
    #[error("не найдено: {what} ({path})")]
    Missing { what: &'static str, path: PathBuf },
    #[error("аудио {path}: {message}")]
    Audio { path: PathBuf, message: String },
    #[error("диаризация: {0}")]
    Diarization(String),
    #[error("Whisper: {0}")]
    Whisper(String),
    #[error("запись {path}: {source}")]
    Write { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Calls(#[from] CallsError),
    #[error("отменено")]
    Cancelled,
}

/// Where the models are and how many threads to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub whisper_dir: PathBuf,
    /// Short name of the Whisper model, written to the JSON of the call.
    pub model_name: String,
    pub models_dir: PathBuf,
    pub threads: usize,
}

impl Settings {
    /// Finds the models. `calls_dir` is `~/Calls`.
    pub fn discover(calls_dir: &Path) -> Result<Self, TranscribeError> {
        let (whisper_dir, model_name) = find_whisper()?;
        let models_dir = calls_dir.join("tools").join("models");
        let threads = thread::available_parallelism()
            .map_or(1, std::num::NonZero::get)
            .saturating_sub(SPARE_CORES)
            .max(1);
        let settings = Self {
            whisper_dir,
            model_name,
            models_dir,
            threads,
        };
        for (what, path) in [
            ("модель сегментации", settings.segmentation_model()),
            ("модель голосов", settings.embedding_model()),
        ] {
            if !path.is_file() {
                return Err(TranscribeError::Missing { what, path });
            }
        }
        Ok(settings)
    }

    fn segmentation_model(&self) -> PathBuf {
        self.models_dir.join(SEGMENTATION_MODEL)
    }

    fn embedding_model(&self) -> PathBuf {
        self.models_dir.join(EMBEDDING_MODEL)
    }
}

/// Whisper model from `CALLREC_WHISPER_MODEL`, else from the Hugging Face cache.
fn find_whisper() -> Result<(PathBuf, String), TranscribeError> {
    if let Some(dir) = std::env::var_os(WHISPER_ENV) {
        let dir = PathBuf::from(dir);
        let name = dir
            .file_name()
            .map_or_else(|| "custom".to_owned(), |n| n.to_string_lossy().into_owned());
        return Ok((dir, name));
    }
    let hub = std::env::var_os("HF_HOME")
        .map(|home| PathBuf::from(home).join("hub"))
        .or_else(|| std::env::home_dir().map(|home| home.join(".cache/huggingface/hub")))
        .unwrap_or_default();
    for (repo, name) in WHISPER_REPOS {
        let snapshots = hub.join(repo).join("snapshots");
        let found = fs::read_dir(&snapshots)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .find(|dir| dir.join("model.bin").is_file());
        if let Some(dir) = found {
            return Ok((dir, name.to_owned()));
        }
    }
    Err(TranscribeError::Missing {
        what: "модель Whisper (faster-whisper large-v3 в кэше Hugging Face)",
        path: hub,
    })
}

/// One line of the dialogue.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    /// `me`, `<channel>` or `<channel>#<k>`.
    pub speaker: String,
    pub text: String,
}

/// `HH:MM:SS`, or `HH:MM:SS,mmm` for SRT.
#[must_use]
pub fn format_timestamp(sec: f64, srt: bool) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ms = (sec.max(0.0) * 1000.0).round() as u64;
    let (h, rest) = (ms / 3_600_000, ms % 3_600_000);
    let (m, rest) = (rest / 60_000, rest % 60_000);
    let (s, ms) = (rest / 1000, rest % 1000);
    if srt {
        format!("{h:02}:{m:02}:{s:02},{ms:03}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

/// Speaker → name. Ids: `me`, `<channel>` or `<channel>#<k>`. A channel with
/// one speaker takes its known name; several speakers are "Собеседник k".
#[must_use]
pub fn default_names(
    segments: &[Segment],
    me_name: &str,
    single_names: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut names: Vec<(String, String)> = Vec::new();
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for segment in segments {
        let id = segment.speaker.as_str();
        if id == ME {
            if !names.iter().any(|(known, _)| known == ME) {
                names.push((ME.to_owned(), me_name.to_owned()));
            }
            continue;
        }
        let channel = id.split('#').next().unwrap_or(id);
        let index = groups
            .iter()
            .position(|(c, _)| c == channel)
            .unwrap_or_else(|| {
                groups.push((channel.to_owned(), Vec::new()));
                groups.len() - 1
            });
        if let Some((_, ids)) = groups.get_mut(index)
            && !ids.iter().any(|known| known == id)
        {
            ids.push(id.to_owned());
        }
    }
    for (channel, ids) in groups {
        let only = ids.len() == 1;
        for (k, id) in ids.into_iter().enumerate() {
            let name = if only {
                single_names
                    .get(&channel)
                    .cloned()
                    .unwrap_or_else(|| "Собеседник".to_owned())
            } else {
                format!("Собеседник {}", k + 1)
            };
            names.push((id, name));
        }
    }
    names
}

fn name_of<'a>(names: &'a [(String, String)], id: &'a str) -> &'a str {
    names
        .iter()
        .find(|(known, _)| known == id)
        .map_or(id, |(_, name)| name.as_str())
}

/// Renumbers `<channel>#<n>` by first appearance, so that "Собеседник 1"
/// speaks first. Segments must be sorted by time.
pub fn renumber_speakers(segments: &mut [Segment]) {
    let mut remap: BTreeMap<String, String> = BTreeMap::new();
    let mut counters: BTreeMap<String, usize> = BTreeMap::new();
    for segment in segments.iter_mut() {
        let Some((channel, _)) = segment.speaker.split_once('#') else {
            continue;
        };
        let channel = channel.to_owned();
        let renamed = remap.entry(segment.speaker.clone()).or_insert_with(|| {
            let counter = counters.entry(channel.clone()).or_insert(0);
            *counter += 1;
            format!("{channel}#{counter}")
        });
        segment.speaker.clone_from(renamed);
    }
}

/// Neighbour segments of one speaker closer than [`MERGE_GAP_SEC`] in one line.
#[must_use]
pub fn merge_lines(segments: &[Segment]) -> Vec<Segment> {
    let mut lines: Vec<Segment> = Vec::new();
    for segment in segments {
        match lines.last_mut() {
            Some(last)
                if last.speaker == segment.speaker && segment.start - last.end < MERGE_GAP_SEC =>
            {
                last.text.push(' ');
                last.text.push_str(&segment.text);
                last.end = segment.end;
            }
            _ => lines.push(segment.clone()),
        }
    }
    lines
}

/// The transcript. `candidates` are the names typed for channels with
/// several voices: who "Собеседник 1…N" may be, listed under the heading.
#[must_use]
pub fn render_markdown(
    stem: &str,
    segments: &[Segment],
    names: &[(String, String)],
    candidates: &BTreeMap<String, Vec<String>>,
) -> String {
    let mut out = format!("# {stem}\n\n");
    let candidates: Vec<&str> = candidates.values().flatten().map(String::as_str).collect();
    if !candidates.is_empty() {
        let _ = write!(out, "Собеседники: {}\n\n", candidates.join(", "));
    }
    for line in merge_lines(segments) {
        let _ = write!(
            out,
            "**[{}] {}:** {}\n\n",
            format_timestamp(line.start, false),
            name_of(names, &line.speaker),
            line.text
        );
    }
    out
}

/// Pieces of a turn that fit into one Whisper window, of equal length.
#[must_use]
pub fn split_turn(start: f32, end: f32) -> Vec<(f32, f32)> {
    let length = end - start;
    if length <= 0.0 {
        return Vec::new();
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pieces = ((length / WHISPER_WINDOW_SEC).ceil() as usize).max(1);
    #[allow(clippy::cast_precision_loss)]
    let step = length / pieces as f32;
    (0..pieces)
        .map(|k| {
            #[allow(clippy::cast_precision_loss)]
            let from = start + step * k as f32;
            (from, (from + step).min(end))
        })
        .collect()
}

/// Whisper sometimes loops on noise ("да да да да …"): few distinct words
/// in a long text.
#[must_use]
pub fn is_degenerate(text: &str) -> bool {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .collect();
    if words.len() < LOOP_MIN_WORDS {
        return false;
    }
    let mut distinct = words.clone();
    distinct.sort();
    distinct.dedup();
    #[allow(clippy::cast_precision_loss)]
    let share = distinct.len() as f32 / words.len() as f32;
    share < LOOP_UNIQUE_SHARE
}

/// Phrases Whisper invents on silence and noise in Russian: subtitles
/// credits and the end of a video. A window with only such a phrase is
/// dropped; the same words inside real speech are left alone.
const INVENTED_PHRASES: [&str; 6] = [
    "продолжение следует",
    "спасибо за просмотр",
    "спасибо за внимание",
    "субтитры сделал",
    "субтитры создавал",
    "редактор субтитров",
];

/// Whether the whole text is one of [`INVENTED_PHRASES`] (with a name or
/// punctuation after it).
#[must_use]
pub fn is_invented(text: &str) -> bool {
    let plain: String = text
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    INVENTED_PHRASES.iter().any(|phrase| {
        plain.starts_with(phrase) && plain.split(' ').count() <= phrase.split(' ').count() + 2
    })
}

/// A speech turn of one channel, in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Turn {
    start: f32,
    end: f32,
    speaker: i32,
}

/// Every channel of the audio files, one after another, as 16 kHz samples.
fn read_channels(files: &[PathBuf]) -> Result<Vec<Vec<f32>>, TranscribeError> {
    let mut channels: Vec<Vec<f32>> = Vec::new();
    for path in files {
        let audio_err = |message: String| TranscribeError::Audio {
            path: path.clone(),
            message,
        };
        let mut reader = claxon::FlacReader::open(path).map_err(|e| audio_err(e.to_string()))?;
        let info = reader.streaminfo();
        if info.sample_rate != SAMPLE_RATE {
            return Err(audio_err(format!(
                "частота {} Гц, нужна {SAMPLE_RATE}",
                info.sample_rate
            )));
        }
        let count = info.channels as usize;
        if channels.is_empty() {
            channels = vec![Vec::new(); count];
        } else if channels.len() != count {
            return Err(audio_err("число каналов отличается от первой части".into()));
        }
        #[allow(clippy::cast_precision_loss)]
        let scale = 1.0 / (1u64 << (info.bits_per_sample - 1)) as f32;
        let mut channel = 0;
        for sample in reader.samples() {
            let sample = sample.map_err(|e| audio_err(e.to_string()))?;
            #[allow(clippy::cast_precision_loss)]
            let value = sample as f32 * scale;
            if let Some(out) = channels.get_mut(channel) {
                out.push(value);
            }
            channel = (channel + 1) % count;
        }
    }
    Ok(channels)
}

/// Speech turns of one channel. `speakers` is the exact count when known.
fn diarize(
    settings: &Settings,
    samples: &[f32],
    speakers: Option<usize>,
    window_shift: f32,
) -> Result<Vec<Turn>, TranscribeError> {
    let path = |p: PathBuf| Some(p.to_string_lossy().into_owned());
    let config = OfflineSpeakerDiarizationConfig {
        segmentation: OfflineSpeakerSegmentationModelConfig {
            pyannote: OfflineSpeakerSegmentationPyannoteModelConfig {
                model: path(settings.segmentation_model()),
                window_shift_ratio: window_shift,
            },
            num_threads: i32::try_from(settings.threads).unwrap_or(1),
            ..Default::default()
        },
        embedding: SpeakerEmbeddingExtractorConfig {
            model: path(settings.embedding_model()),
            num_threads: i32::try_from(settings.threads).unwrap_or(1),
            ..Default::default()
        },
        clustering: FastClusteringConfig {
            num_clusters: speakers.and_then(|n| i32::try_from(n).ok()).unwrap_or(-1),
            threshold: CLUSTER_THRESHOLD,
            ..Default::default()
        },
        min_duration_on: MIN_TURN_SEC,
        min_duration_off: 0.5,
    };
    let diarization = OfflineSpeakerDiarization::create(&config)
        .ok_or_else(|| TranscribeError::Diarization("не удалось загрузить модели".into()))?;
    let result = diarization
        .process(samples)
        .ok_or_else(|| TranscribeError::Diarization("обработка не удалась".into()))?;
    Ok(result
        .sort_by_start_time()
        .into_iter()
        .map(|s| Turn {
            start: s.start,
            end: s.end,
            speaker: s.speaker,
        })
        .collect())
}

/// What the UI shows while the job runs.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub text: String,
    /// 0..=1 when known.
    pub fraction: Option<f32>,
}

/// The result of a finished job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    pub lines: usize,
    /// Turns Whisper failed on; their text is missing.
    pub skipped: usize,
    pub model: String,
}

/// Channel name → channels of the call as `(index, name)`, the default being
/// the recorder's `0 = me`, `1 = them`.
fn channel_list(call: &Call) -> Vec<(usize, String)> {
    if call.channels.is_empty() {
        vec![(0, ME.to_owned()), (1, "them".to_owned())]
    } else {
        call.channels.iter().map(|(i, n)| (*i, n.clone())).collect()
    }
}

/// Writes `text` next to its final name and renames it into place.
fn write_atomic(path: &Path, text: &str) -> Result<(), TranscribeError> {
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let write_err = |source| TranscribeError::Write {
        path: path.to_owned(),
        source,
    };
    // A partial file must not stay behind, whichever step failed.
    fs::write(&part, text)
        .and_then(|()| fs::rename(&part, path))
        .map_err(|source| {
            let _ = fs::remove_file(&part);
            write_err(source)
        })
}

/// Reports what is going on: text and how far, 0..=1, if known.
type Report<'a> = &'a mut dyn FnMut(String, Option<f32>);

/// A channel with its speech turns.
#[derive(Debug)]
struct ChannelTurns {
    name: String,
    /// Index of the channel in the audio.
    index: usize,
    turns: Vec<Turn>,
    /// Number of speakers found; 1 or less means the channel is one voice.
    speakers: usize,
}

/// What the call says about the people on the other channels.
#[derive(Debug, Default)]
struct Roster {
    /// Channel → its only speaker.
    single: BTreeMap<String, String>,
    /// Channel → names to pick from by context.
    candidates: BTreeMap<String, Vec<String>>,
}

/// Fails with [`TranscribeError::Cancelled`] once the user asked to stop.
fn check(cancel: &AtomicBool) -> Result<(), TranscribeError> {
    if cancel.load(Ordering::Relaxed) {
        Err(TranscribeError::Cancelled)
    } else {
        Ok(())
    }
}

/// Speech turns of every channel, and who is expected to speak there.
fn find_turns(
    call: &Call,
    audio: &[Vec<f32>],
    settings: &Settings,
    report: Report<'_>,
    cancel: &AtomicBool,
) -> Result<(Vec<ChannelTurns>, Roster), TranscribeError> {
    let mut found = Vec::new();
    let mut roster = Roster::default();
    let channels = channel_list(call);
    for (position, (index, name)) in channels.iter().enumerate() {
        check(cancel)?;
        let samples = audio.get(*index).ok_or_else(|| TranscribeError::Audio {
            path: call.audio.first().cloned().unwrap_or_default(),
            message: format!("нет канала {index}"),
        })?;
        let participant: Participant = call.participants.get(name).cloned().unwrap_or_default();
        // 0 speakers (no names typed) means "unknown", as no field at all.
        let count = participant.num_speakers.filter(|n| *n >= 1);
        let is_me = name == ME;
        if !is_me {
            match (count, participant.names.as_slice()) {
                (Some(1), [one]) => {
                    roster.single.insert(name.clone(), one.clone());
                }
                (_, []) => {}
                (_, names) => {
                    roster.candidates.insert(name.clone(), names.to_vec());
                }
            }
        }
        report(
            format!("Поиск реплик: {name} ({}/{})", position + 1, channels.len()),
            None,
        );
        let speakers = if is_me { Some(1) } else { count };
        let shift = if speakers == Some(1) {
            SPEECH_WINDOW_SHIFT
        } else {
            SPEAKERS_WINDOW_SHIFT
        };
        let turns = diarize(settings, samples, speakers, shift)?;
        let clusters = turns.iter().map(|t| t.speaker).max().map_or(0, |m| m + 1);
        found.push(ChannelTurns {
            name: name.clone(),
            index: *index,
            turns,
            speakers: usize::try_from(clusters).unwrap_or(0),
        });
    }
    Ok((found, roster))
}

/// Whether this build can run Whisper on the GPU (cargo feature `cuda`).
const GPU_BUILD: bool = cfg!(feature = "cuda");

/// Whisper on the GPU when the build and the machine allow it, else on the
/// CPU. A GPU that fails to load or to run does not fail the job.
struct Recognizer<'a> {
    whisper: ct2rs::Whisper,
    gpu: bool,
    settings: &'a Settings,
    options: ct2rs::WhisperOptions,
}

impl<'a> Recognizer<'a> {
    fn model(settings: &Settings, gpu: bool) -> Result<ct2rs::Whisper, TranscribeError> {
        let config = if gpu {
            ct2rs::Config {
                device: ct2rs::Device::CUDA,
                compute_type: ct2rs::ComputeType::FLOAT16,
                ..Default::default()
            }
        } else {
            ct2rs::Config {
                compute_type: ct2rs::ComputeType::INT8,
                num_threads_per_replica: settings.threads,
                ..Default::default()
            }
        };
        ct2rs::Whisper::new(&settings.whisper_dir, config)
            .map_err(|e| TranscribeError::Whisper(e.to_string()))
    }

    fn load(settings: &'a Settings, report: Report<'_>) -> Result<Self, TranscribeError> {
        let mut gpu = GPU_BUILD;
        report(
            format!(
                "Загрузка модели Whisper ({})",
                if gpu { "GPU" } else { "CPU" }
            ),
            None,
        );
        let whisper = Self::model(settings, gpu).or_else(|e| {
            if gpu {
                report(format!("GPU недоступен ({e}), распознаю на CPU"), None);
                gpu = false;
                Self::model(settings, false)
            } else {
                Err(e)
            }
        })?;
        Ok(Self {
            whisper,
            gpu,
            settings,
            options: ct2rs::WhisperOptions::default(),
        })
    }

    /// Text of one window; `None` if Whisper failed on it. A failure on the
    /// GPU is tried once more on the CPU, and the CPU stays from then on.
    fn recognize(&mut self, piece: &[f32], report: Report<'_>) -> Option<String> {
        let mut result = self
            .whisper
            .generate(piece, Some(LANGUAGE), false, &self.options);
        if result.is_err() && self.gpu {
            report("GPU не сработал, распознаю на CPU".into(), None);
            self.gpu = false;
            self.whisper = Self::model(self.settings, false).ok()?;
            result = self
                .whisper
                .generate(piece, Some(LANGUAGE), false, &self.options);
        }
        result.ok().map(|parts| parts.join(" ").trim().to_owned())
    }
}

/// Whisper over every turn. Returns the dialogue sorted by time and the
/// number of pieces Whisper failed on.
fn recognize(
    found: &[ChannelTurns],
    audio: &[Vec<f32>],
    settings: &Settings,
    report: Report<'_>,
    cancel: &AtomicBool,
) -> Result<(Vec<Segment>, usize), TranscribeError> {
    let mut recognizer = Recognizer::load(settings, report)?;

    // Progress counts the windows, pauses included: that is what is recognized.
    let windows: Vec<Vec<Turn>> = found.iter().map(|c| pack_turns(&c.turns)).collect();
    let total: f32 = windows.iter().flatten().map(|t| t.end - t.start).sum();
    let mut done = 0.0_f32;
    let mut skipped = 0;
    let mut segments: Vec<Segment> = Vec::new();
    for (channel, channel_windows) in found.iter().zip(&windows) {
        let samples = audio.get(channel.index).map_or(&[][..], Vec::as_slice);
        for turn in channel_windows {
            check(cancel)?;
            report(
                format!("Распознавание: {}", channel.name),
                (total > 0.0).then_some(done / total),
            );
            done += turn.end - turn.start;
            let speaker = if channel.name == ME || channel.speakers <= 1 {
                channel.name.clone()
            } else {
                format!("{}#{}", channel.name, turn.speaker + 1)
            };
            let Some(piece) =
                samples.get(sample_at(turn.start)..sample_at(turn.end).min(samples.len()))
            else {
                continue;
            };
            let Some(text) = recognizer.recognize(piece, &mut *report) else {
                skipped += 1;
                continue;
            };
            if !text.is_empty() && !is_degenerate(&text) && !is_invented(&text) {
                segments.push(Segment {
                    start: f64::from(turn.start),
                    end: f64::from(turn.end),
                    speaker,
                    text,
                });
            }
        }
    }
    // A model that cannot recognize anything is a failure, not an empty call.
    let pieces = windows.iter().map(Vec::len).sum::<usize>();
    if pieces > 0 && skipped == pieces {
        return Err(TranscribeError::Whisper(
            "ни один фрагмент не распознан".into(),
        ));
    }
    segments.sort_by(|a, b| a.start.total_cmp(&b.start).then(a.end.total_cmp(&b.end)));
    renumber_speakers(&mut segments);
    Ok((segments, skipped))
}

/// Windows for Whisper. The encoder always works on a whole 30 s window, so
/// recognizing every short turn alone would cost as much as recognizing 30 s
/// of speech. Neighbour turns of one speaker are joined into one window of at
/// most [`WHISPER_WINDOW_SEC`], gaps included; longer turns are cut.
fn pack_turns(turns: &[Turn]) -> Vec<Turn> {
    let mut windows: Vec<Turn> = Vec::new();
    for turn in turns {
        for (start, end) in split_turn(turn.start, turn.end) {
            match windows.last_mut() {
                Some(last)
                    if last.speaker == turn.speaker && end - last.start <= WHISPER_WINDOW_SEC =>
                {
                    last.end = end;
                }
                _ => windows.push(Turn {
                    start,
                    end,
                    speaker: turn.speaker,
                }),
            }
        }
    }
    windows
}

/// Position in the audio of `sec` seconds, in samples.
fn sample_at(sec: f32) -> usize {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let at = (f64::from(sec) * f64::from(SAMPLE_RATE)) as usize;
    at
}

/// Writes the Markdown transcript, then marks the call as recognized: only
/// with the mark is the transcript complete.
fn publish(
    call: &Call,
    dir: &Path,
    settings: &Settings,
    segments: &[Segment],
    me_name: &str,
    roster: &Roster,
) -> Result<(), TranscribeError> {
    let names = default_names(segments, me_name, &roster.single);
    let out_dir = dir.join(TRANSCRIPTIONS_DIR);
    fs::create_dir_all(&out_dir).map_err(|source| TranscribeError::Write {
        path: out_dir.clone(),
        source,
    })?;
    write_atomic(
        &calls::transcript_path(dir, &call.stem, TRANSCRIPT_EXT),
        &render_markdown(&call.stem, segments, &names, &roster.candidates),
    )?;
    calls::mark_transcribed(
        &call.json,
        &TranscriptInfo {
            file: format!(
                "{TRANSCRIPTIONS_DIR}/{}.transcript.{TRANSCRIPT_EXT}",
                call.stem
            ),
            model: settings.model_name.clone(),
            at: Local::now(),
        },
    )?;
    Ok(())
}

/// Transcribes `call` and writes the transcript files and the mark in the
/// call's JSON. `dir` is the calls directory.
pub fn execute(
    call: &Call,
    dir: &Path,
    settings: &Settings,
    progress: &mut dyn FnMut(Progress),
    cancel: &AtomicBool,
) -> Result<Finished, TranscribeError> {
    let mut report = |text: String, fraction: Option<f32>| progress(Progress { text, fraction });
    report("Чтение аудио".into(), None);
    let audio = read_channels(&call.audio)?;
    let me_name = call
        .participants
        .get(ME)
        .and_then(|p| p.name.clone())
        .unwrap_or_else(|| DEFAULT_MY_NAME.to_owned());

    let (found, roster) = find_turns(call, &audio, settings, &mut report, cancel)?;
    let (segments, skipped) = recognize(&found, &audio, settings, &mut report, cancel)?;
    publish(call, dir, settings, &segments, &me_name, &roster)?;
    Ok(Finished {
        lines: segments.len(),
        skipped,
        model: settings.model_name.clone(),
    })
}

/// Command-line flag that makes the binary transcribe one call and exit:
/// `callrec --transcribe <call.json>`. The models run in such a child
/// process, never in the recorder: a crash, an out-of-memory kill or noise on
/// stderr in native code must not touch a recording in progress.
pub const CHILD_FLAG: &str = "--transcribe";
/// How often the worker looks at the cancel flag while the child works.
const POLL: Duration = Duration::from_millis(100);
/// Last lines of the child's stderr kept for the error message.
const STDERR_KEPT: usize = 6;

/// A line the child prints on stdout.
#[derive(Debug, Clone, PartialEq)]
pub enum ChildLine {
    Progress(Progress),
    Done(Finished),
    Failed(String),
}

/// One line of text: tabs and line breaks would break the protocol.
fn flat(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], " ")
}

impl ChildLine {
    #[must_use]
    pub fn render(&self) -> String {
        match self {
            Self::Progress(p) => format!(
                "progress\t{}\t{}",
                p.fraction.map_or_else(String::new, |f| f.to_string()),
                flat(&p.text)
            ),
            Self::Done(f) => format!("done\t{}\t{}\t{}", f.lines, f.skipped, flat(&f.model)),
            Self::Failed(message) => format!("failed\t{}", flat(message)),
        }
    }

    /// `None` for anything the child did not print on purpose.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let mut parts = line.splitn(4, '\t');
        match parts.next()? {
            "progress" => Some(Self::Progress(Progress {
                fraction: parts.next()?.parse().ok(),
                text: parts.next()?.to_owned(),
            })),
            "done" => Some(Self::Done(Finished {
                lines: parts.next()?.parse().ok()?,
                skipped: parts.next()?.parse().ok()?,
                model: parts.next()?.to_owned(),
            })),
            "failed" => Some(Self::Failed(parts.next()?.to_owned())),
            _ => None,
        }
    }
}

fn run_child(json: &Path, progress: &mut dyn FnMut(Progress)) -> Result<Finished, TranscribeError> {
    let dir = json.parent().unwrap_or_else(|| Path::new("."));
    let call = calls::read_call(dir, json)?;
    let settings = Settings::discover(dir)?;
    execute(&call, dir, &settings, progress, &AtomicBool::new(false))
}

/// Body of `callrec --transcribe <json>`: transcribes the call, reporting on
/// `out`. Returns whether it succeeded, for the exit code.
pub fn child_main(json: &Path, out: &mut dyn Write) -> bool {
    // Best effort from here: nothing to do if the system refuses.
    // If the recorder dies, so does this process.
    let _ = rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL));
    // Threads started after this inherit the nice value: the recording wins.
    let _ = rustix::process::setpriority_process(None, NICE_LEVEL);
    let mut emit = |line: &ChildLine| {
        let _ = writeln!(out, "{}", line.render());
        let _ = out.flush();
    };
    let result = {
        let mut on_progress = |progress| emit(&ChildLine::Progress(progress));
        run_child(json, &mut on_progress)
    };
    match result {
        Ok(finished) => {
            emit(&ChildLine::Done(finished));
            true
        }
        Err(e) => {
            emit(&ChildLine::Failed(e.to_string()));
            false
        }
    }
}

/// A call to transcribe.
#[derive(Debug, Clone)]
pub struct Job {
    pub call: Call,
    pub dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Progress {
        stem: String,
        progress: Progress,
    },
    /// Something the user should know that does not stop the job.
    Warning {
        stem: String,
        text: String,
    },
    /// The job ended; the error is text for the event log.
    Done {
        stem: String,
        result: Result<Finished, String>,
    },
}

/// Runs the child for `job` and turns its output into events. The child is
/// killed on cancel and always waited for, so none is left behind. The
/// sleep lock, if any, is held until the child is gone.
fn run_job(
    exe: &Path,
    job: &Job,
    cancel: &AtomicBool,
    events: &Sender<Event>,
    mut inhibitor: Option<Inhibitor>,
) -> Result<Finished, String> {
    let mut child = Command::new(exe)
        .arg(CHILD_FLAG)
        .arg(&job.call.json)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("запуск {}: {e}", exe.display()))?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("нет каналов вывода процесса распознавания".into());
    };
    let (lines_tx, lines) = crossbeam_channel::unbounded::<String>();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = lines_tx.send(line);
        }
    });
    // Native libraries write to stderr; it is only read, to keep the pipe
    // from filling up and to explain a crash.
    let noise = thread::spawn(move || {
        let mut tail: VecDeque<String> = VecDeque::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tail.len() == STDERR_KEPT {
                tail.pop_front();
            }
            tail.push_back(line);
        }
        tail
    });

    let mut outcome = None;
    let mut cancelled = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            let _ = child.kill();
            break;
        }
        // An inhibitor that quit (no logind, refused) is reported once.
        if let Some(why) = inhibitor.as_mut().and_then(Inhibitor::exited) {
            inhibitor = None;
            let _ = events.send(Event::Warning {
                stem: job.call.stem.clone(),
                text: inhibit_warning(&why),
            });
        }
        match lines.recv_timeout(POLL) {
            Ok(line) => match ChildLine::parse(&line) {
                Some(ChildLine::Progress(progress)) => {
                    let _ = events.send(Event::Progress {
                        stem: job.call.stem.clone(),
                        progress,
                    });
                }
                Some(last) => outcome = Some(last),
                None => {}
            },
            Err(RecvTimeoutError::Timeout) => {}
            // The child closed stdout: it is done or dead.
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = child.wait();
    let _ = reader.join();
    let tail = noise.join().unwrap_or_default();

    if cancelled {
        return Err(TranscribeError::Cancelled.to_string());
    }
    match (outcome, status) {
        (Some(ChildLine::Done(finished)), Ok(status)) if status.success() => Ok(finished),
        (Some(ChildLine::Failed(message)), _) => Err(message),
        (_, Ok(status)) => Err(format!(
            "процесс распознавания завершился аварийно ({status}): {}",
            tail.into_iter().collect::<Vec<_>>().join(" | ")
        )),
        (_, Err(e)) => Err(format!("ожидание процесса распознавания: {e}")),
    }
}

/// Removes the half-written transcript of a job that did not finish.
fn remove_partial_files(dir: &Path, stem: &str) {
    let mut part = calls::transcript_path(dir, stem, TRANSCRIPT_EXT).into_os_string();
    part.push(".part");
    let _ = fs::remove_file(part);
}

/// Keeps the computer from sleeping while a job runs (spec 5.8): a logind
/// sleep lock held by `systemd-inhibit` for as long as `cat` reads a pipe
/// from this process. Should the recorder die, the pipe closes, `cat` ends
/// and the lock goes with it: a crash cannot keep the computer awake.
pub const INHIBIT_COMMAND: [&str; 6] = [
    "systemd-inhibit",
    "--what=sleep",
    "--who=callrec",
    "--why=Распознавание звонка",
    "--mode=block",
    "cat",
];
/// How long releasing the lock waits for the inhibitor to exit on its own.
const INHIBIT_STOP_WAIT: Duration = Duration::from_millis(500);

/// A running inhibitor process; released on drop, never left unreaped.
#[derive(Debug)]
struct Inhibitor {
    child: Child,
}

impl Inhibitor {
    fn start(command: &[String]) -> Result<Self, String> {
        let (program, args) = command
            .split_first()
            .ok_or_else(|| "пустая команда".to_owned())?;
        let child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{program}: {e}"))?;
        Ok(Self { child })
    }

    /// `None` while the lock holds; the exit status once it is gone.
    fn exited(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) => Some(status.to_string()),
            Err(e) => Some(e.to_string()),
        }
    }
}

impl Drop for Inhibitor {
    fn drop(&mut self) {
        // Closing the pipe ends `cat`, and `systemd-inhibit` with it.
        drop(self.child.stdin.take());
        let deadline = Instant::now() + INHIBIT_STOP_WAIT;
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The text shown when the computer may fall asleep during a job.
fn inhibit_warning(why: &str) -> String {
    format!("Запрет сна не работает ({why}): компьютер может уснуть во время распознавания")
}

/// The thread that runs jobs one at a time, so the UI and the recorder never wait for it.
#[derive(Debug)]
pub struct Worker {
    jobs: Sender<Job>,
    pub events: Receiver<Event>,
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Worker {
    /// `exe` is this program: the jobs run as `exe --transcribe <json>`,
    /// each under a sleep lock ([`INHIBIT_COMMAND`]).
    pub fn spawn(exe: PathBuf) -> io::Result<Self> {
        Self::spawn_with(exe, INHIBIT_COMMAND.map(str::to_owned).to_vec())
    }

    /// Like [`Worker::spawn`], with another command holding the sleep lock.
    pub fn spawn_with(exe: PathBuf, inhibit: Vec<String>) -> io::Result<Self> {
        let (jobs, job_rx) = crossbeam_channel::unbounded::<Job>();
        let (event_tx, events) = crossbeam_channel::unbounded();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let thread = thread::Builder::new()
            .name("transcribe".into())
            .spawn(move || {
                for job in job_rx {
                    flag.store(false, Ordering::Relaxed);
                    let inhibitor = match Inhibitor::start(&inhibit) {
                        Ok(inhibitor) => Some(inhibitor),
                        Err(e) => {
                            let _ = event_tx.send(Event::Warning {
                                stem: job.call.stem.clone(),
                                text: inhibit_warning(&e),
                            });
                            None
                        }
                    };
                    let result = run_job(&exe, &job, &flag, &event_tx, inhibitor);
                    if result.is_err() {
                        remove_partial_files(&job.dir, &job.call.stem);
                    }
                    let _ = event_tx.send(Event::Done {
                        stem: job.call.stem,
                        result,
                    });
                }
            })?;
        Ok(Self {
            jobs,
            events,
            cancel,
            thread,
        })
    }

    /// Queues a job; the caller keeps one at a time.
    pub fn start(&self, job: Job) {
        // The thread exits only when this struct is gone.
        let _ = self.jobs.send(job);
    }

    /// Kills the running job.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Cancels and waits for the thread, which kills and reaps the child.
    pub fn shutdown(self, wait: Duration) {
        self.cancel();
        drop(self.jobs);
        let deadline = Instant::now() + wait;
        while !self.thread.is_finished() && Instant::now() < deadline {
            thread::sleep(POLL);
        }
        if self.thread.is_finished() {
            let _ = self.thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(start: f64, end: f64, speaker: &str, text: &str) -> Segment {
        Segment {
            start,
            end,
            speaker: speaker.into(),
            text: text.into(),
        }
    }

    #[test]
    fn timestamps() {
        assert_eq!(format_timestamp(3725.5, false), "01:02:05");
        assert_eq!(format_timestamp(3725.5, true), "01:02:05,500");
        assert_eq!(format_timestamp(-1.0, true), "00:00:00,000");
    }

    #[test]
    fn long_turns_are_cut_evenly_into_windows() {
        assert_eq!(split_turn(1.0, 11.0), [(1.0, 11.0)]);
        let pieces = split_turn(0.0, 70.0);
        assert_eq!(pieces.len(), 3);
        assert!(pieces.iter().all(|(a, b)| b - a <= WHISPER_WINDOW_SEC));
        assert!((pieces.last().unwrap().1 - 70.0).abs() < 1e-3);
        assert_eq!(split_turn(5.0, 5.0), Vec::<(f32, f32)>::new());
    }

    #[test]
    fn neighbour_turns_of_one_speaker_share_a_window() {
        let turn = |start, end, speaker| Turn {
            start,
            end,
            speaker,
        };
        let turns = [
            turn(0.0, 4.0, 0),
            turn(6.0, 10.0, 0),
            // Another speaker starts a new window.
            turn(11.0, 12.0, 1),
            turn(13.0, 14.0, 0),
            // Would make the window longer than 30 s.
            turn(20.0, 30.0, 0),
            turn(35.0, 41.0, 0),
        ];

        let windows = pack_turns(&turns);

        assert_eq!(
            windows,
            [turn(0.0, 10.0, 0), turn(11.0, 12.0, 1), turn(13.0, 41.0, 0),]
        );
    }

    #[test]
    fn a_long_turn_is_cut_into_windows() {
        let turns = [Turn {
            start: 0.0,
            end: 70.0,
            speaker: 0,
        }];

        let windows = pack_turns(&turns);

        assert_eq!(windows.len(), 3);
        assert!(
            windows
                .iter()
                .all(|w| w.end - w.start <= WHISPER_WINDOW_SEC)
        );
    }

    #[test]
    fn loops_are_dropped_but_short_repeats_and_speech_are_kept() {
        assert!(is_degenerate(&"да ".repeat(30)));
        assert!(!is_degenerate("да да да"));
        assert!(!is_degenerate(
            "это обычная длинная фраза из разных слов которая не повторяется вообще"
        ));
    }

    #[test]
    fn speakers_are_numbered_by_first_appearance() {
        let mut segments = vec![
            seg(0.0, 1.0, "them#3", "a"),
            seg(1.0, 2.0, "me", "b"),
            seg(2.0, 3.0, "them#1", "c"),
            seg(3.0, 4.0, "them#3", "d"),
        ];

        renumber_speakers(&mut segments);

        let speakers: Vec<_> = segments.iter().map(|s| s.speaker.as_str()).collect();
        assert_eq!(speakers, ["them#1", "me", "them#2", "them#1"]);
    }

    #[test]
    fn names_for_one_and_several_speakers() {
        let segments = [
            seg(0.0, 1.0, "me", "a"),
            seg(1.0, 2.0, "them#1", "b"),
            seg(2.0, 3.0, "them#2", "c"),
            seg(3.0, 4.0, "room", "d"),
        ];
        let single = BTreeMap::from([("room".to_owned(), "Алексей Ф.".to_owned())]);

        let names = default_names(&segments, "Александр М.", &single);

        assert_eq!(
            names,
            [
                ("me".to_owned(), "Александр М.".to_owned()),
                ("them#1".to_owned(), "Собеседник 1".to_owned()),
                ("them#2".to_owned(), "Собеседник 2".to_owned()),
                ("room".to_owned(), "Алексей Ф.".to_owned()),
            ]
        );
    }

    #[test]
    fn a_lone_unnamed_speaker_is_just_a_speaker() {
        let names = default_names(&[seg(0.0, 1.0, "them", "a")], "Я", &BTreeMap::new());

        assert_eq!(names, [("them".to_owned(), "Собеседник".to_owned())]);
    }

    #[test]
    fn close_lines_of_one_speaker_are_joined() {
        let segments = [
            seg(0.0, 1.0, "me", "раз"),
            seg(2.0, 3.0, "me", "два"),
            seg(3.5, 4.0, "them", "три"),
            seg(9.0, 10.0, "me", "четыре"),
        ];

        let lines = merge_lines(&segments);

        let texts: Vec<_> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["раз два", "три", "четыре"]);
        assert!((lines.first().unwrap().end - 3.0).abs() < 1e-9);
    }

    #[test]
    fn markdown() {
        let segments = [
            seg(0.0, 1.5, "me", "привет"),
            seg(2.0, 3.25, "them", "здравствуй"),
        ];
        let names = [
            ("me".to_owned(), "Александр М.".to_owned()),
            ("them".to_owned(), "Алексей Ф.".to_owned()),
        ];

        let md = render_markdown("звонок", &segments, &names, &BTreeMap::new());

        assert_eq!(
            md,
            "# звонок\n\n**[00:00:00] Александр М.:** привет\n\n**[00:00:02] Алексей Ф.:** здравствуй\n\n"
        );
    }

    #[test]
    fn markdown_lists_who_the_numbered_speakers_may_be() {
        let segments = [seg(0.0, 1.0, "them#1", "да")];
        let names = [("them#1".to_owned(), "Собеседник 1".to_owned())];
        let candidates = BTreeMap::from([(
            "them".to_owned(),
            vec!["Алексей Ф.".to_owned(), "Дмитрий К.".to_owned()],
        )]);

        let md = render_markdown("звонок", &segments, &names, &candidates);

        assert_eq!(
            md,
            "# звонок\n\nСобеседники: Алексей Ф., Дмитрий К.\n\n**[00:00:00] Собеседник 1:** да\n\n"
        );
    }

    #[test]
    fn invented_phrases_are_dropped_only_when_alone() {
        assert!(is_invented("Продолжение следует..."));
        assert!(is_invented("Субтитры сделал DimaTorzok"));
        assert!(is_invented("  Спасибо за просмотр! "));
        assert!(!is_invented(
            "Продолжение следует в следующей серии нашего обсуждения модулей"
        ));
        assert!(!is_invented("Это не продолжение следует"));
    }

    #[test]
    fn child_lines_survive_the_round_trip() {
        let lines = [
            ChildLine::Progress(Progress {
                text: "Распознавание: me".into(),
                fraction: Some(0.25),
            }),
            ChildLine::Progress(Progress {
                text: "Чтение аудио".into(),
                fraction: None,
            }),
            ChildLine::Done(Finished {
                lines: 12,
                skipped: 1,
                model: "large-v3-turbo".into(),
            }),
            ChildLine::Failed("не найдено: модель".into()),
        ];

        for line in lines {
            assert_eq!(ChildLine::parse(&line.render()), Some(line));
        }
    }

    #[test]
    fn child_output_that_is_not_a_line_is_ignored() {
        assert_eq!(ChildLine::parse("[ctranslate2] [warning] something"), None);
        assert_eq!(ChildLine::parse("done\tmany\t0\tm"), None);
        assert_eq!(ChildLine::parse(""), None);
    }

    #[test]
    fn failure_text_cannot_break_the_protocol() {
        let line = ChildLine::Failed("a\tb\nc".into()).render();

        assert_eq!(line, "failed\ta b c");
        assert!(!line.contains('\n'));
    }

    /// A stand-in for the child process: a shell script that runs `body`.
    ///
    /// The script itself is written once for all tests and only reads the body
    /// from `<json>.body`. A script written right before it is run fails with
    /// "text file busy" when another test forks in that moment and its child
    /// still holds the write handle.
    fn fake_child(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        static SCRIPT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        fs::write(dir.join("c.json.body"), body).unwrap();
        SCRIPT
            .get_or_init(|| {
                let path = tempfile::tempdir()
                    .unwrap()
                    .keep()
                    .join("fake-transcribe-child.sh");
                fs::write(&path, "#!/bin/sh\n. \"$2.body\"\n").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                // Let a fork that started during the write finish its exec.
                thread::sleep(Duration::from_millis(200));
                path
            })
            .clone()
    }

    fn job(dir: &Path) -> Job {
        fs::write(dir.join("c.json"), r#"{"files": ["c.flac"]}"#).unwrap();
        Job {
            call: calls::read_call(dir, &dir.join("c.json")).unwrap(),
            dir: dir.to_owned(),
        }
    }

    /// A worker whose sleep lock is a plain `cat`: no real lock in tests.
    fn worker(exe: PathBuf) -> Worker {
        Worker::spawn_with(exe, vec!["cat".into()]).unwrap()
    }

    fn wait_done(worker: &Worker) -> Result<Finished, String> {
        wait_done_noting(worker, &mut Vec::new())
    }

    /// Waits for the end of the job, collecting the warnings on the way.
    fn wait_done_noting(worker: &Worker, warnings: &mut Vec<String>) -> Result<Finished, String> {
        loop {
            match worker.events.recv_timeout(Duration::from_secs(20)).unwrap() {
                Event::Done { result, .. } => return result,
                Event::Warning { text, .. } => warnings.push(text),
                Event::Progress { .. } => {}
            }
        }
    }

    fn alive(pid: &str) -> bool {
        Path::new("/proc").join(pid.trim()).exists()
    }

    #[test]
    fn the_sleep_lock_is_held_while_the_job_runs() {
        let dir = tempfile::tempdir().unwrap();
        let lock_pid = dir.path().join("lock.pid");
        let exe = fake_child(dir.path(), "printf 'progress\\t\\tstart\\n'; exec sleep 30");
        let worker = Worker::spawn_with(
            exe,
            vec![
                "sh".into(),
                "-c".into(),
                format!("echo $$ > {}; exec cat", lock_pid.display()),
            ],
        )
        .unwrap();
        worker.start(job(dir.path()));
        worker.events.recv_timeout(Duration::from_secs(20)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lock_pid.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let pid = fs::read_to_string(&lock_pid).unwrap();
        assert!(alive(&pid));

        worker.cancel();

        assert_eq!(wait_done(&worker), Err("отменено".into()));
        assert!(!alive(&pid));
    }

    #[test]
    fn a_failed_sleep_lock_is_a_warning_not_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_child(dir.path(), "sleep 0.5; printf 'done\\t1\\t0\\tm\\n'");
        for command in [
            vec!["false".to_owned()],
            vec!["/nonexistent/inhibit".to_owned()],
        ] {
            let worker = Worker::spawn_with(exe.clone(), command).unwrap();
            let mut warnings = Vec::new();

            worker.start(job(dir.path()));

            assert!(wait_done_noting(&worker, &mut warnings).is_ok());
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("Запрет сна"), "{warnings:?}");
        }
    }

    #[test]
    fn worker_relays_what_the_child_reports() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_child(
            dir.path(),
            "printf 'progress\\t0.5\\tполовина\\n[noise]\\ndone\\t3\\t0\\tm\\n'",
        );
        let worker = worker(exe);

        worker.start(job(dir.path()));

        let first = worker.events.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(
            first,
            Event::Progress {
                stem: "c".into(),
                progress: Progress {
                    text: "половина".into(),
                    fraction: Some(0.5)
                }
            }
        );
        assert_eq!(
            wait_done(&worker),
            Ok(Finished {
                lines: 3,
                skipped: 0,
                model: "m".into()
            })
        );
    }

    #[test]
    fn a_crashed_child_is_an_error_with_its_last_words() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_child(dir.path(), "echo 'segmentation fault' >&2; exit 139");
        let worker = worker(exe);

        worker.start(job(dir.path()));

        let error = wait_done(&worker).unwrap_err();
        assert!(error.contains("аварийно"), "{error}");
        assert!(error.contains("segmentation fault"), "{error}");
    }

    #[test]
    fn a_reported_failure_is_passed_on_and_partial_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(TRANSCRIPTIONS_DIR)).unwrap();
        let part = dir
            .path()
            .join(TRANSCRIPTIONS_DIR)
            .join("c.transcript.md.part");
        fs::write(&part, "half").unwrap();
        let exe = fake_child(dir.path(), "printf 'failed\\tнет модели\\n'; exit 1");
        let worker = worker(exe);

        worker.start(job(dir.path()));

        assert_eq!(wait_done(&worker), Err("нет модели".into()));
        assert!(!part.exists());
    }

    #[test]
    fn cancel_kills_and_reaps_the_child() {
        let dir = tempfile::tempdir().unwrap();
        // `exec` keeps the pid, so the test can look for the process.
        let pid_file = dir.path().join("pid");
        let exe = fake_child(
            dir.path(),
            &format!(
                "echo $$ > {}; printf 'progress\\t\\tstart\\n'; exec sleep 30",
                pid_file.display()
            ),
        );
        let worker = worker(exe);
        worker.start(job(dir.path()));
        worker.events.recv_timeout(Duration::from_secs(20)).unwrap();
        let started = Instant::now();

        worker.cancel();

        assert_eq!(wait_done(&worker), Err("отменено".into()));
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid = fs::read_to_string(&pid_file).unwrap();
        assert!(!Path::new("/proc").join(pid.trim()).exists());
        worker.shutdown(Duration::from_secs(5));
    }
    #[test]
    fn atomic_write_leaves_no_part_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.transcript.md");

        write_atomic(&path, "текст").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "текст");
        assert!(!dir.path().join("a.transcript.md.part").exists());
    }
}

#[cfg(test)]
mod smoke {
    use super::*;

    /// Needs the real models and a short stereo 16 kHz recording:
    /// `CALLREC_SMOKE_FLAC=/path/to.flac cargo test smoke -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs the real models and CALLREC_SMOKE_FLAC"]
    #[allow(clippy::print_stderr)]
    fn transcribes_a_real_recording() {
        let flac = PathBuf::from(std::env::var("CALLREC_SMOKE_FLAC").unwrap());
        let calls_dir = std::env::home_dir().unwrap().join("Calls");
        let settings = Settings::discover(&calls_dir).unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::copy(&flac, dir.path().join("smoke.flac")).unwrap();
        fs::write(
            dir.path().join("smoke.json"),
            r#"{"title": "smoke", "channels": {"0": "me", "1": "them"},
                "participants": {"me": {"name": "Я"},
                                 "them": {"num_speakers": 1, "names": ["Алексей Ф."]}},
                "files": ["smoke.flac"]}"#,
        )
        .unwrap();
        let call = calls::read_call(dir.path(), &dir.path().join("smoke.json")).unwrap();
        let started = std::time::Instant::now();

        let finished = execute(
            &call,
            dir.path(),
            &settings,
            &mut |p| eprintln!("{} {:?}", p.text, p.fraction),
            &AtomicBool::new(false),
        )
        .unwrap();

        eprintln!("{finished:?} in {:?}", started.elapsed());
        let md = fs::read_to_string(calls::transcript_path(dir.path(), "smoke", "md")).unwrap();
        eprintln!("{md}");
        assert!(finished.lines > 0);
        assert!(
            calls::read_call(dir.path(), &dir.path().join("smoke.json"))
                .unwrap()
                .transcribed
        );
    }
}
