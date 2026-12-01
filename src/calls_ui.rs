//! The call manager screen (spec 3b): the recordings in the calls directory,
//! who took part, whether a call has a transcript, and a button to make one.
//!
//! [`CallsScreen`] only turns input into an [`Outcome`] and state into frames;
//! the transcription itself runs in `transcribe::Worker`, started by `main.rs`.

use std::path::PathBuf;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph};

use crate::app::{Severity, format_duration};
use crate::calls::{self, Call};
use crate::transcribe::{Event, Finished};

/// Messages kept under the list.
const MESSAGES_KEPT: usize = 4;
/// The running job, the kept messages and the borders.
const PROGRESS_HEIGHT: u16 = 7;
const HEADER_HEIGHT: u16 = 3;
const BUTTONS_HEIGHT: u16 = 3;
/// Width of the progress bar in cells.
const BAR_WIDTH: usize = 20;
/// Rows moved by Page Up and Page Down.
const PAGE: usize = 10;

/// What the screen wants from the rest of the app.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Nothing for the caller to do.
    Idle,
    /// Back to the recorder screen.
    Back,
    Transcribe(Call),
    Cancel,
}

/// An entry of the list: a call, or a JSON that could not be read.
#[derive(Debug, Clone, PartialEq)]
enum Row {
    Call(Box<Call>),
    Broken(String),
}

#[derive(Debug, Clone, PartialEq)]
struct Running {
    stem: String,
    text: String,
    fraction: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Transcribe,
    Cancel,
    Refresh,
    Back,
}

#[derive(Debug)]
pub struct CallsScreen {
    dir: PathBuf,
    rows: Vec<Row>,
    selected: usize,
    /// First visible row, kept in step with the selection while drawing.
    offset: usize,
    /// Why transcription is unavailable, if it is.
    unavailable: Option<String>,
    running: Option<Running>,
    messages: Vec<(Severity, String)>,
    /// Clickable areas of the last frame.
    list_area: Rect,
    buttons: Vec<(Rect, Button)>,
}

impl CallsScreen {
    #[must_use]
    pub fn new(dir: PathBuf, unavailable: Option<String>) -> Self {
        let mut screen = Self {
            dir,
            rows: Vec::new(),
            selected: 0,
            offset: 0,
            unavailable,
            running: None,
            messages: Vec::new(),
            list_area: Rect::default(),
            buttons: Vec::new(),
        };
        screen.refresh();
        screen
    }

    /// Reads the directory again, keeping the selection on the same call.
    pub fn refresh(&mut self) {
        let keep = self.selected_call().map(|call| call.stem.clone());
        match calls::scan(&self.dir) {
            Ok(found) => {
                self.rows = found
                    .into_iter()
                    .map(|entry| match entry {
                        Ok(call) => Row::Call(Box::new(call)),
                        Err(e) => Row::Broken(e.to_string()),
                    })
                    .collect();
            }
            Err(e) => {
                self.rows.clear();
                self.say(Severity::Error, e.to_string());
            }
        }
        self.selected = keep
            .and_then(|stem| {
                self.rows
                    .iter()
                    .position(|row| matches!(row, Row::Call(call) if call.stem == stem))
            })
            .unwrap_or(0)
            .min(self.rows.len().saturating_sub(1));
    }

    fn selected_call(&self) -> Option<&Call> {
        match self.rows.get(self.selected) {
            Some(Row::Call(call)) => Some(call),
            _ => None,
        }
    }

    fn say(&mut self, severity: Severity, text: String) {
        self.messages.push((severity, text));
        let excess = self.messages.len().saturating_sub(MESSAGES_KEPT);
        self.messages.drain(..excess);
    }

    /// A job was started by the caller.
    pub fn started(&mut self, stem: &str) {
        self.running = Some(Running {
            stem: stem.to_owned(),
            text: "Запуск".into(),
            fraction: None,
        });
        self.say(Severity::Info, format!("Распознавание: {stem}"));
    }

    /// Progress or the end of a job from the worker. Returns the text for
    /// the final log, once, when the job ends.
    pub fn event(&mut self, event: Event) -> Option<(Severity, String)> {
        match event {
            Event::Progress { stem, progress } => {
                self.running = Some(Running {
                    stem,
                    text: progress.text,
                    fraction: progress.fraction,
                });
                None
            }
            Event::Done { stem, result } => {
                self.running = None;
                let outcome = match result {
                    Ok(done) => (Severity::Info, finished_text(&stem, &done)),
                    Err(e) => (Severity::Error, format!("Не распознано {stem}: {e}")),
                };
                self.say(outcome.0, outcome.1.clone());
                self.refresh();
                Some(outcome)
            }
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        let last = self.rows.len().saturating_sub(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k' | 'л') => {
                self.selected = self.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j' | 'о') => {
                self.selected = (self.selected + 1).min(last);
            }
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(PAGE),
            KeyCode::PageDown => self.selected = (self.selected + PAGE).min(last),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = last,
            KeyCode::Enter | KeyCode::Char('t' | 'е') => return self.press(Button::Transcribe),
            KeyCode::Char('x' | 'ч') => return self.press(Button::Cancel),
            KeyCode::F(5) | KeyCode::Char('u' | 'г') => return self.press(Button::Refresh),
            KeyCode::Esc | KeyCode::F(1) | KeyCode::Backspace | KeyCode::Char('q' | 'й') => {
                return Outcome::Back;
            }
            _ => {}
        }
        Outcome::Idle
    }

    pub fn mouse(&mut self, mouse: MouseEvent) -> Outcome {
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return Outcome::Idle;
        }
        let position = Position::new(mouse.column, mouse.row);
        if let Some(&(_, button)) = self
            .buttons
            .iter()
            .find(|(area, _)| area.contains(position))
        {
            return self.press(button);
        }
        if self.list_area.contains(position) {
            let row = self.offset + usize::from(mouse.row - self.list_area.y);
            if row < self.rows.len() {
                self.selected = row;
            }
        }
        Outcome::Idle
    }

    fn press(&mut self, button: Button) -> Outcome {
        match button {
            Button::Back => Outcome::Back,
            Button::Refresh => {
                self.refresh();
                Outcome::Idle
            }
            Button::Cancel => {
                if self.running.is_some() {
                    Outcome::Cancel
                } else {
                    Outcome::Idle
                }
            }
            Button::Transcribe => self.transcribe_selected(),
        }
    }

    fn transcribe_selected(&mut self) -> Outcome {
        if let Some(why) = &self.unavailable {
            let text = format!("Распознавание недоступно: {why}");
            self.say(Severity::Error, text);
            return Outcome::Idle;
        }
        let Some(call) = self.selected_call().cloned() else {
            return Outcome::Idle;
        };
        let problem = if self.running.is_some() {
            Some("уже идёт распознавание")
        } else if call.transcribed {
            Some("звонок уже распознан")
        } else if !call.audio_ready() {
            Some("нет готового аудиофайла")
        } else {
            None
        };
        match problem {
            Some(problem) => {
                self.say(Severity::Warning, format!("{}: {problem}", call.stem));
                Outcome::Idle
            }
            None => Outcome::Transcribe(call),
        }
    }

    /// `header` is the recording status, so a call in progress stays in view.
    pub fn draw(&mut self, frame: &mut Frame<'_>, header: Line<'static>) {
        let [status, list, progress, buttons] = Layout::vertical([
            Constraint::Length(HEADER_HEIGHT),
            Constraint::Fill(1),
            Constraint::Length(PROGRESS_HEIGHT),
            Constraint::Length(BUTTONS_HEIGHT),
        ])
        .areas(frame.area());
        frame.render_widget(
            Paragraph::new(header).block(Block::bordered().title(" callrec ")),
            status,
        );
        self.draw_list(frame, list);
        self.draw_progress(frame, progress);
        self.draw_buttons(frame, buttons);
    }

    fn draw_list(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let block = Block::bordered().title(format!(" Звонки ({}) ", self.rows.len()));
        let inner = block.inner(area);
        let height = usize::from(inner.height);
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if height > 0 && self.selected >= self.offset + height {
            self.offset = self.selected + 1 - height;
        }
        self.list_area = inner;
        let width = usize::from(inner.width);
        let lines: Vec<Line<'static>> = self
            .rows
            .iter()
            .enumerate()
            .skip(self.offset)
            .take(height)
            .map(|(index, row)| {
                let mut line = self.row_line(row, width);
                if index == self.selected {
                    line = line.style(Style::default().add_modifier(Modifier::REVERSED));
                }
                line
            })
            .collect();
        let lines = if lines.is_empty() {
            vec![Line::styled(
                " Записей нет",
                Style::default().fg(Color::DarkGray),
            )]
        } else {
            lines
        };
        frame.render_widget(Paragraph::new(lines).block(block), area);
    }

    fn row_line(&self, row: &Row, width: usize) -> Line<'static> {
        match row {
            Row::Broken(text) => Line::styled(
                truncate(&format!(" ✖ {text}"), width),
                Style::default().fg(Color::Red),
            ),
            Row::Call(call) => {
                let running = self.running.as_ref().is_some_and(|r| r.stem == call.stem);
                let (mark, color) = if running {
                    ("◌", Color::Cyan)
                } else if call.transcribed {
                    ("✔", Color::Green)
                } else {
                    ("·", Color::DarkGray)
                };
                let date = call.started_at.map_or_else(
                    || "—".repeat(16),
                    |at| at.format("%d.%m.%Y %H:%M").to_string(),
                );
                let title = if call.title.is_empty() {
                    "без названия"
                } else {
                    &call.title
                };
                let people = call.people().join(", ");
                let tail = if call.interrupted {
                    " (прервано)"
                } else {
                    ""
                };
                let text = format!(
                    " {date}  {:>8}  {title}{tail}  {people}",
                    format_duration(Duration::from_secs_f64(call.duration_sec.max(0.0))),
                );
                // One cell for the mark; the rest is cut to the width.
                Line::from(vec![
                    Span::styled(mark, Style::default().fg(color)),
                    Span::raw(truncate(&text, width.saturating_sub(1))),
                ])
            }
        }
    }

    fn draw_progress(&self, frame: &mut Frame<'_>, area: Rect) {
        let block = Block::bordered().title(" Распознавание ");
        let mut lines = Vec::new();
        if let Some(running) = &self.running {
            let bar = running.fraction.map_or_else(String::new, bar_text);
            lines.push(Line::from(vec![
                Span::styled(" ◌ ", Style::default().fg(Color::Cyan)),
                Span::raw(format!("{}  {}  {bar}", running.stem, running.text)),
            ]));
        }
        for (severity, text) in &self.messages {
            let style = match severity {
                Severity::Info => Style::default().fg(Color::DarkGray),
                Severity::Warning => Style::default().fg(Color::Yellow),
                Severity::Error => Style::default().fg(Color::Red),
            };
            lines.push(Line::styled(format!(" {text}"), style));
        }
        let visible = usize::from(block.inner(area).height);
        let skip = lines.len().saturating_sub(visible);
        let lines: Vec<_> = lines.into_iter().skip(skip).collect();
        frame.render_widget(Paragraph::new(lines).block(block), area);
    }

    fn draw_buttons(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let can_start = self.unavailable.is_none() && self.running.is_none();
        let specs = [
            (Button::Transcribe, "Enter", "▶ Распознать", 20, can_start),
            (Button::Cancel, "x", "■ Отмена", 14, self.running.is_some()),
            (Button::Refresh, "F5", "⟳ Обновить", 16, true),
            (Button::Back, "Esc", "← К записи", 16, true),
        ];
        let areas = Layout::horizontal(
            specs
                .iter()
                .map(|&(_, _, _, width, _)| Constraint::Length(width))
                .chain([Constraint::Fill(1)]),
        )
        .spacing(1)
        .split(area);
        self.buttons.clear();
        for (&(button, key, label, _, enabled), &button_area) in specs.iter().zip(areas.iter()) {
            let style = if enabled {
                Style::default()
            } else {
                Style::default().fg(Color::DarkGray)
            };
            frame.render_widget(
                Paragraph::new(Line::from(label)).style(style).block(
                    Block::bordered()
                        .border_type(BorderType::Rounded)
                        .title(format!(" {key} "))
                        .border_style(style),
                ),
                button_area,
            );
            if enabled {
                self.buttons.push((button_area, button));
            }
        }
    }
}

fn finished_text(stem: &str, done: &Finished) -> String {
    let skipped = if done.skipped > 0 {
        format!(", пропущено кусков: {}", done.skipped)
    } else {
        String::new()
    };
    format!(
        "Распознано: {stem} — реплик {} ({}){skipped}",
        done.lines, done.model
    )
}

/// `████░░░░ 42%`.
fn bar_text(fraction: f32) -> String {
    let fraction = fraction.clamp(0.0, 1.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let percent = (fraction * 100.0).round() as usize;
    let filled = percent * BAR_WIDTH / 100;
    format!(
        "{}{} {percent}%",
        "█".repeat(filled),
        "░".repeat(BAR_WIDTH - filled)
    )
}

/// At most `width` characters, with `…` where the text was cut.
fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let kept: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{kept}…")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crossterm::event::KeyModifiers;

    use super::*;
    use crate::transcribe::Progress;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Two calls, newest first: `new` is not recognized, `old` is.
    fn screen(unavailable: Option<&str>) -> (tempfile::TempDir, CallsScreen) {
        let dir = tempfile::tempdir().unwrap();
        for (stem, at, extra) in [
            ("new", "2026-11-30T15:13:07+01:00", ""),
            (
                "old",
                "2026-10-22T17:25:59+02:00",
                r#","transcript": {"file": "x"}"#,
            ),
        ] {
            fs::write(
                dir.path().join(format!("{stem}.json")),
                format!(
                    r#"{{"started_at": "{at}", "channels": {{"0": "me", "1": "them"}}, "files": ["{stem}.flac"]{extra}}}"#
                ),
            )
            .unwrap();
            fs::write(dir.path().join(format!("{stem}.flac")), "x").unwrap();
        }
        let screen = CallsScreen::new(dir.path().to_owned(), unavailable.map(str::to_owned));
        (dir, screen)
    }

    #[test]
    fn lists_newest_first_and_selects_the_first() {
        let (_dir, screen) = screen(None);

        assert_eq!(screen.selected_call().map(|c| c.stem.as_str()), Some("new"));
        assert_eq!(screen.rows.len(), 2);
    }

    #[test]
    fn enter_asks_to_transcribe_an_unrecognized_call() {
        let (_dir, mut screen) = screen(None);

        let outcome = screen.key(press(KeyCode::Enter));

        assert!(matches!(outcome, Outcome::Transcribe(call) if call.stem == "new"));
    }

    #[test]
    fn a_recognized_call_is_not_transcribed_again() {
        let (_dir, mut screen) = screen(None);
        screen.key(press(KeyCode::Down));

        let outcome = screen.key(press(KeyCode::Enter));

        assert_eq!(outcome, Outcome::Idle);
        assert!(screen.messages.last().unwrap().1.contains("уже распознан"));
    }

    #[test]
    fn nothing_starts_while_busy_or_unavailable() {
        let (_dir, mut unavailable) = screen(Some("нет моделей"));
        assert_eq!(unavailable.key(press(KeyCode::Enter)), Outcome::Idle);
        assert!(
            unavailable
                .messages
                .last()
                .unwrap()
                .1
                .contains("нет моделей")
        );

        let (_dir, mut busy) = screen(None);
        busy.started("old");
        assert!(busy.running.is_some());
        assert_eq!(busy.key(press(KeyCode::Enter)), Outcome::Idle);
    }

    #[test]
    fn done_event_clears_the_job_and_rereads_the_marks() {
        let (dir, mut screen) = screen(None);
        screen.started("new");
        screen.event(Event::Progress {
            stem: "new".into(),
            progress: Progress {
                text: "Распознавание: me".into(),
                fraction: Some(0.5),
            },
        });
        calls::mark_transcribed(
            &dir.path().join("new.json"),
            &calls::TranscriptInfo {
                file: "x".into(),
                model: "m".into(),
                at: chrono::Local::now(),
            },
        )
        .unwrap();

        let logged = screen.event(Event::Done {
            stem: "new".into(),
            result: Ok(Finished {
                lines: 7,
                skipped: 0,
                model: "m".into(),
            }),
        });

        assert!(screen.running.is_none());
        assert_eq!(logged.map(|(s, _)| s), Some(Severity::Info));
        assert!(screen.selected_call().unwrap().transcribed);
    }

    #[test]
    fn failed_job_is_reported_as_an_error() {
        let (_dir, mut screen) = screen(None);
        screen.started("new");

        let logged = screen.event(Event::Done {
            stem: "new".into(),
            result: Err("boom".into()),
        });

        assert_eq!(logged.map(|(s, _)| s), Some(Severity::Error));
        assert!(screen.running.is_none());
    }

    #[test]
    fn escape_goes_back_and_x_cancels_only_a_running_job() {
        let (_dir, mut screen) = screen(None);

        assert_eq!(screen.key(press(KeyCode::Esc)), Outcome::Back);
        assert_eq!(screen.key(press(KeyCode::Char('x'))), Outcome::Idle);
        screen.started("new");
        assert_eq!(screen.key(press(KeyCode::Char('x'))), Outcome::Cancel);
    }

    #[test]
    fn selection_stays_inside_the_list() {
        let (_dir, mut screen) = screen(None);

        for _ in 0..5 {
            screen.key(press(KeyCode::Down));
        }
        assert_eq!(screen.selected, 1);
        screen.key(press(KeyCode::Home));
        assert_eq!(screen.selected, 0);
    }

    #[test]
    fn text_helpers() {
        assert_eq!(truncate("привет мир", 20), "привет мир");
        assert_eq!(truncate("привет мир", 6), "приве…");
        assert_eq!(bar_text(0.5), "██████████░░░░░░░░░░ 50%");
        assert_eq!(bar_text(2.0), "████████████████████ 100%");
    }
}
