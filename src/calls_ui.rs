//! The call manager screen (spec 3b): the recordings in the calls directory,
//! who took part, whether a call has a transcript, a button to make one and
//! a viewer to read it.
//!
//! [`CallsScreen`] only turns input into an [`Outcome`] and state into frames;
//! the transcription itself runs in `transcribe::Worker`, started by `main.rs`.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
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
/// Rows moved by Page Up and Page Down in the list.
const PAGE: usize = 10;
/// Lines moved by one mouse wheel step in the transcript.
const WHEEL_LINES: usize = 3;
/// The title column of the list takes at most this share of the width
/// (`1 / TITLE_SHARE`), and at least [`TITLE_MIN_WIDTH`] cells.
const TITLE_SHARE: usize = 3;
const TITLE_MIN_WIDTH: usize = 12;
/// `dd.mm.yyyy hh:mm`.
const DATE_WIDTH: usize = 16;
/// Speakers in the transcript get these colors by first appearance.
const SPEAKER_COLORS: [Color; 6] = [
    Color::Cyan,
    Color::Green,
    Color::Magenta,
    Color::Yellow,
    Color::Blue,
    Color::LightRed,
];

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
    since: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Transcribe,
    View,
    Cancel,
    Refresh,
    Back,
    /// Closes the transcript viewer.
    Close,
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
    /// The open transcript, over the list.
    viewer: Option<Viewer>,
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
            viewer: None,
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
            since: Instant::now(),
        });
        self.say(Severity::Info, format!("Распознавание: {stem}"));
    }

    /// A short note on the running job for the recorder screen, so a job
    /// left running behind it stays in view.
    #[must_use]
    pub fn running_summary(&self) -> Option<String> {
        let running = self.running.as_ref()?;
        Some(match running.fraction {
            Some(fraction) => format!("◌ распознавание {}%", percent(fraction)),
            None => "◌ распознавание".to_owned(),
        })
    }

    /// Progress or the end of a job from the worker. Returns the text for
    /// the event log: warnings, and the result once, when the job ends.
    pub fn event(&mut self, event: Event) -> Option<(Severity, String)> {
        match event {
            Event::Progress { stem, progress } => {
                let since = self
                    .running
                    .as_ref()
                    .filter(|running| running.stem == stem)
                    .map_or_else(Instant::now, |running| running.since);
                self.running = Some(Running {
                    stem,
                    text: progress.text,
                    fraction: progress.fraction,
                    since,
                });
                None
            }
            Event::Warning { stem, text } => {
                let text = format!("{stem}: {text}");
                self.say(Severity::Warning, text.clone());
                Some((Severity::Warning, text))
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
        if let Some(viewer) = &mut self.viewer {
            return match viewer.key(key) {
                ViewerOutcome::Stay => Outcome::Idle,
                ViewerOutcome::Close => {
                    self.viewer = None;
                    Outcome::Idle
                }
                ViewerOutcome::Recorder => {
                    self.viewer = None;
                    Outcome::Back
                }
            };
        }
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
            // Enter does what the selected call needs: read or make its transcript.
            KeyCode::Enter => {
                let transcribed = self.selected_call().is_some_and(|call| call.transcribed);
                return self.press(if transcribed {
                    Button::View
                } else {
                    Button::Transcribe
                });
            }
            KeyCode::Char('t' | 'е') => return self.press(Button::Transcribe),
            KeyCode::Char('v' | 'м') => return self.press(Button::View),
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
        let position = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let down = mouse.kind == MouseEventKind::ScrollDown;
                if let Some(viewer) = &mut self.viewer {
                    viewer.scroll(down, WHEEL_LINES);
                } else if down {
                    self.selected = (self.selected + 1).min(self.rows.len().saturating_sub(1));
                } else {
                    self.selected = self.selected.saturating_sub(1);
                }
                return Outcome::Idle;
            }
            MouseEventKind::Down(MouseButton::Left) => {}
            _ => return Outcome::Idle,
        }
        if let Some(&(_, button)) = self
            .buttons
            .iter()
            .find(|(area, _)| area.contains(position))
        {
            return self.press(button);
        }
        if self.viewer.is_none() && self.list_area.contains(position) {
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
            Button::View => {
                self.view_selected();
                Outcome::Idle
            }
            Button::Close => {
                self.viewer = None;
                Outcome::Idle
            }
        }
    }

    /// Why the selected call cannot be transcribed now, if it cannot.
    fn transcribe_problem(&self) -> Option<String> {
        if let Some(why) = &self.unavailable {
            return Some(format!("Распознавание недоступно: {why}"));
        }
        let call = self.selected_call()?;
        let problem = if self.running.is_some() {
            "уже идёт распознавание"
        } else if call.transcribed {
            "звонок уже распознан"
        } else if !call.audio_ready() {
            "нет готового аудиофайла"
        } else {
            return None;
        };
        Some(format!("{}: {problem}", call.stem))
    }

    fn transcribe_selected(&mut self) -> Outcome {
        let Some(call) = self.selected_call().cloned() else {
            return Outcome::Idle;
        };
        match self.transcribe_problem() {
            Some(problem) => {
                let severity = if self.unavailable.is_some() {
                    Severity::Error
                } else {
                    Severity::Warning
                };
                self.say(severity, problem);
                Outcome::Idle
            }
            None => Outcome::Transcribe(call),
        }
    }

    /// Opens the transcript of the selected call.
    fn view_selected(&mut self) {
        let Some(call) = self.selected_call() else {
            return;
        };
        let Some(path) = call.transcript.clone() else {
            let text = format!("{}: звонок ещё не распознан", call.stem);
            self.say(Severity::Warning, text);
            return;
        };
        let title = call_title(call);
        match fs::read_to_string(&path) {
            Ok(text) => self.viewer = Some(Viewer::new(title, &text)),
            Err(e) => {
                let text = format!("Расшифровка {}: {e}", crate::app::display_path(&path));
                self.say(Severity::Error, text);
            }
        }
    }

    /// `header` is the recording status, so a call in progress stays in view.
    pub fn draw(&mut self, frame: &mut Frame<'_>, header: Line<'static>, now: Instant) {
        if self.viewer.is_some() {
            self.draw_viewer(frame, header);
            return;
        }
        let [status, list, progress, buttons] = Layout::vertical([
            Constraint::Length(HEADER_HEIGHT),
            Constraint::Fill(1),
            Constraint::Length(PROGRESS_HEIGHT),
            Constraint::Length(BUTTONS_HEIGHT),
        ])
        .areas(frame.area());
        draw_header(frame, status, header);
        self.draw_list(frame, list);
        self.draw_progress(frame, progress, now);
        self.draw_buttons(frame, buttons);
    }

    fn draw_list(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let legend = Line::from(vec![
            Span::raw(" "),
            Span::styled("✔", Style::default().fg(Color::Green)),
            Span::raw(" распознан  "),
            Span::styled("◌", Style::default().fg(Color::Cyan)),
            Span::raw(" идёт  "),
            Span::styled("·", Style::default().fg(Color::DarkGray)),
            Span::raw(" нет "),
        ]);
        let block = Block::bordered()
            .title(format!(" Звонки ({}) ", self.rows.len()))
            .title_bottom(legend.right_aligned());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [head, rows] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(inner);
        let height = usize::from(rows.height);
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if height > 0 && self.selected >= self.offset + height {
            self.offset = self.selected + 1 - height;
        }
        self.list_area = rows;
        let width = usize::from(inner.width);
        let title_width = self.title_width(width);
        let heading = format!(
            "  {:<DATE_WIDTH$}  {:>8}  {:<title_width$}  Участники",
            "Дата", "Длит.", "Название"
        );
        frame.render_widget(
            Paragraph::new(Line::styled(
                truncate(&heading, width),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )),
            head,
        );
        let lines: Vec<Line<'static>> = self
            .rows
            .iter()
            .enumerate()
            .skip(self.offset)
            .take(height)
            .map(|(index, row)| self.row_line(row, width, title_width, index == self.selected))
            .collect();
        let lines = if lines.is_empty() {
            vec![Line::styled(
                " Записей нет",
                Style::default().fg(Color::DarkGray),
            )]
        } else {
            lines
        };
        frame.render_widget(Paragraph::new(lines), rows);
    }

    /// Width of the title column: the longest title, within limits.
    fn title_width(&self, width: usize) -> usize {
        let longest = self
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Call(call) => Some(title_with_mark(call).chars().count()),
                Row::Broken(_) => None,
            })
            .max()
            .unwrap_or(0);
        longest.min((width / TITLE_SHARE).max(TITLE_MIN_WIDTH))
    }

    fn row_line(
        &self,
        row: &Row,
        width: usize,
        title_width: usize,
        selected: bool,
    ) -> Line<'static> {
        let highlight = if selected {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        let line = match row {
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
                    || "—".repeat(DATE_WIDTH),
                    |at| at.format("%d.%m.%Y %H:%M").to_string(),
                );
                let title = truncate(&title_with_mark(call), title_width);
                let fixed = format!(
                    " {date}  {:>8}  {title:<title_width$}  ",
                    format_duration(Duration::from_secs_f64(call.duration_sec.max(0.0))),
                );
                // One cell for the mark; the people get what is left.
                let room = width.saturating_sub(1 + fixed.chars().count());
                let fixed = truncate(&fixed, width.saturating_sub(1));
                let people = truncate(&call.people().join(", "), room);
                // A selected row is reversed as a whole, so no gray in it.
                let people_style = if selected {
                    Style::default()
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                let mark_style = if selected {
                    Style::default()
                } else {
                    Style::default().fg(color)
                };
                Line::from(vec![
                    Span::styled(mark, mark_style),
                    Span::raw(fixed),
                    Span::styled(people, people_style),
                ])
            }
        };
        let used = line.width();
        let mut line = line;
        // Pad the selected row so the highlight spans the whole width.
        if selected && used < width {
            line.push_span(Span::raw(" ".repeat(width - used)));
        }
        line.style(highlight)
    }

    fn draw_progress(&self, frame: &mut Frame<'_>, area: Rect, now: Instant) {
        let block = Block::bordered().title(" Распознавание ");
        let mut lines = Vec::new();
        if let Some(running) = &self.running {
            let bar = running.fraction.map_or_else(String::new, bar_text);
            let elapsed = format_duration(now.saturating_duration_since(running.since));
            lines.push(Line::from(vec![
                Span::styled(" ◌ ", Style::default().fg(Color::Cyan)),
                Span::raw(format!("{}  {}  {bar}  ", running.stem, running.text)),
                Span::styled(elapsed, Style::default().fg(Color::DarkGray)),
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
        let can_view = self
            .selected_call()
            .is_some_and(|call| call.transcript.is_some());
        let specs = [
            (
                Button::Transcribe,
                "t",
                "▶ Распознать",
                16,
                self.selected_call().is_some() && self.transcribe_problem().is_none(),
            ),
            (Button::View, "v", "≡ Расшифровка", 17, can_view),
            (Button::Cancel, "x", "■ Отмена", 12, self.running.is_some()),
            (Button::Refresh, "F5", "⟳ Обновить", 14, true),
            (Button::Back, "Esc", "← К записи", 14, true),
        ];
        self.buttons.clear();
        draw_button_row(frame, area, &specs, &mut self.buttons);
    }

    fn draw_viewer(&mut self, frame: &mut Frame<'_>, header: Line<'static>) {
        let [status, body, buttons] = Layout::vertical([
            Constraint::Length(HEADER_HEIGHT),
            Constraint::Fill(1),
            Constraint::Length(BUTTONS_HEIGHT),
        ])
        .areas(frame.area());
        draw_header(frame, status, header);
        let running = self.running_summary();
        if let Some(viewer) = &mut self.viewer {
            viewer.draw(frame, body, running);
        }
        self.buttons.clear();
        draw_button_row(
            frame,
            buttons,
            &[(Button::Close, "Esc", "← К списку", 14, true)],
            &mut self.buttons,
        );
    }
}

/// The top panel: the recording status, with how to get back to it.
fn draw_header(frame: &mut Frame<'_>, area: Rect, header: Line<'static>) {
    frame.render_widget(
        Paragraph::new(header).block(Block::bordered().title(" callrec  [F1 запись] ")),
        area,
    );
}

/// A row of buttons as on the recorder screen: a box with the key in its
/// title, bold and clickable when available, dimmed otherwise.
fn draw_button_row(
    frame: &mut Frame<'_>,
    area: Rect,
    specs: &[(Button, &str, &str, u16, bool)],
    clickable: &mut Vec<(Rect, Button)>,
) {
    let areas = Layout::horizontal(
        specs
            .iter()
            .map(|&(_, _, _, width, _)| Constraint::Length(width))
            .chain([Constraint::Fill(1)]),
    )
    .spacing(1)
    .split(area);
    let dim = Style::default()
        .fg(Color::DarkGray)
        .add_modifier(Modifier::DIM);
    for (&(button, key, label, _, enabled), &button_area) in specs.iter().zip(areas.iter()) {
        let (text, border) = if enabled {
            (
                Style::default().add_modifier(Modifier::BOLD),
                Style::default(),
            )
        } else {
            (dim, dim)
        };
        frame.render_widget(
            Paragraph::new(Line::from(label.to_owned()))
                .style(text)
                .alignment(Alignment::Center)
                .block(
                    Block::bordered()
                        .border_type(BorderType::Rounded)
                        .title(format!(" {key} "))
                        .border_style(border),
                ),
            button_area,
        );
        if enabled {
            clickable.push((button_area, button));
        }
    }
}

/// The title as listed: "без названия" for none, "(прервано)" after an
/// interrupted recording.
fn title_with_mark(call: &Call) -> String {
    let title = if call.title.is_empty() {
        "без названия"
    } else {
        &call.title
    };
    if call.interrupted {
        format!("{title} (прервано)")
    } else {
        title.to_owned()
    }
}

/// The viewer's title: the call's title and when it started.
fn call_title(call: &Call) -> String {
    let title = title_with_mark(call);
    match call.started_at {
        Some(at) => format!("{title} · {}", at.format("%d.%m.%Y %H:%M")),
        None => title,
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

fn percent(fraction: f32) -> usize {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let percent = (fraction.clamp(0.0, 1.0) * 100.0).round() as usize;
    percent
}

/// `████░░░░ 42%`.
fn bar_text(fraction: f32) -> String {
    let percent = percent(fraction);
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

/// A piece of the Markdown transcript, as `transcribe` writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    /// `# <stem>`.
    Heading(String),
    /// `**[hh:mm:ss] Name:** text`.
    Turn {
        at: String,
        name: String,
        text: String,
    },
    /// Anything else, shown as it is.
    Text(String),
}

/// Paragraphs of the transcript; blank lines only separate them.
fn parse_transcript(markdown: &str) -> Vec<Piece> {
    markdown
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            if let Some(heading) = line.strip_prefix("# ") {
                return Piece::Heading(heading.trim().to_owned());
            }
            parse_turn(line).unwrap_or_else(|| Piece::Text(line.to_owned()))
        })
        .collect()
}

fn parse_turn(line: &str) -> Option<Piece> {
    let rest = line.strip_prefix("**[")?;
    let (at, rest) = rest.split_once("] ")?;
    let (name, text) = match rest.split_once(":** ") {
        Some((name, text)) => (name, text),
        None => (rest.strip_suffix(":**")?, ""),
    };
    Some(Piece::Turn {
        at: at.to_owned(),
        name: name.to_owned(),
        text: text.trim().to_owned(),
    })
}

/// Words of `text` in lines of at most `width` characters; the lines after
/// the first are indented by `indent` spaces. Longer words are cut.
fn wrap(text: &str, width: usize, indent: usize) -> Vec<String> {
    let width = width.max(1);
    // An indent that leaves no room is dropped.
    let indent = if indent + 1 >= width { 0 } else { indent };
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for word in text.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        loop {
            let room = if lines.is_empty() {
                width
            } else {
                width - indent
            };
            let gap = usize::from(used > 0);
            if used + gap + word.len() <= room {
                if gap == 1 {
                    line.push(' ');
                }
                line.extend(word.iter());
                used += gap + word.len();
                break;
            }
            if used > 0 {
                lines.push(std::mem::take(&mut line));
                used = 0;
                line.push_str(&" ".repeat(indent));
                continue;
            }
            // A word longer than a whole line.
            let rest = word.split_off(room.min(word.len()));
            line.extend(word.iter());
            lines.push(std::mem::take(&mut line));
            line.push_str(&" ".repeat(indent));
            word = rest;
            if word.is_empty() {
                break;
            }
        }
    }
    if used > 0 || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// `text` with the character ranges `[from, to)` styled; the rest plain.
fn styled(text: &str, ranges: &[(usize, usize, Style)]) -> Line<'static> {
    let chars: Vec<char> = text.chars().collect();
    let mut spans = Vec::new();
    let mut at = 0;
    for &(from, to, style) in ranges {
        let from = from.clamp(at, chars.len());
        let to = to.clamp(from, chars.len());
        if from > at {
            spans.push(Span::raw(
                chars
                    .get(at..from)
                    .unwrap_or(&[])
                    .iter()
                    .collect::<String>(),
            ));
        }
        if to > from {
            spans.push(Span::styled(
                chars
                    .get(from..to)
                    .unwrap_or(&[])
                    .iter()
                    .collect::<String>(),
                style,
            ));
        }
        at = to;
    }
    if at < chars.len() {
        spans.push(Span::raw(
            chars.get(at..).unwrap_or(&[]).iter().collect::<String>(),
        ));
    }
    Line::from(spans)
}

/// What a key does in the viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewerOutcome {
    Stay,
    /// Back to the list.
    Close,
    /// Straight to the recorder screen.
    Recorder,
}

/// A transcript, read once, wrapped to the width of the screen.
#[derive(Debug)]
struct Viewer {
    title: String,
    paragraphs: Vec<Piece>,
    /// Speaker names in order of first appearance, for their colors.
    speakers: Vec<String>,
    /// First visible line.
    offset: usize,
    /// Lines of the last frame: their width, the lines, how many fit.
    wrapped: Option<(usize, Vec<Line<'static>>)>,
    page: usize,
}

impl Viewer {
    fn new(title: String, markdown: &str) -> Self {
        let paragraphs = parse_transcript(markdown);
        let mut speakers: Vec<String> = Vec::new();
        for paragraph in &paragraphs {
            if let Piece::Turn { name, .. } = paragraph
                && !speakers.contains(name)
            {
                speakers.push(name.clone());
            }
        }
        Self {
            title,
            paragraphs,
            speakers,
            offset: 0,
            wrapped: None,
            page: 1,
        }
    }

    fn speaker_style(&self, name: &str) -> Style {
        let index = self
            .speakers
            .iter()
            .position(|known| known == name)
            .unwrap_or(0);
        let color = SPEAKER_COLORS
            .get(index % SPEAKER_COLORS.len())
            .copied()
            .unwrap_or(Color::Cyan);
        Style::default().fg(color).add_modifier(Modifier::BOLD)
    }

    /// Every paragraph wrapped to `width`, a blank line after each.
    fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let dim = Style::default().fg(Color::DarkGray);
        let mut out = Vec::new();
        for paragraph in &self.paragraphs {
            match paragraph {
                // The heading is the file name; the block title says it better.
                Piece::Heading(_) => continue,
                Piece::Turn { at, name, text } => {
                    let at_width = at.chars().count();
                    let head = format!("{at} {name}:");
                    let full = if text.is_empty() {
                        head.clone()
                    } else {
                        format!("{head} {text}")
                    };
                    let name_from = at_width + 1;
                    let name_to = name_from + name.chars().count() + 1;
                    for (index, line) in wrap(&full, width, at_width + 1).into_iter().enumerate() {
                        out.push(if index == 0 {
                            styled(
                                &line,
                                &[
                                    (0, at_width, dim),
                                    (name_from, name_to, self.speaker_style(name)),
                                ],
                            )
                        } else {
                            Line::from(line)
                        });
                    }
                }
                Piece::Text(text) => {
                    let style = Style::default().add_modifier(Modifier::ITALIC);
                    out.extend(
                        wrap(text, width, 0)
                            .into_iter()
                            .map(|line| Line::styled(line, style)),
                    );
                }
            }
            out.push(Line::default());
        }
        // No trailing blank line.
        out.pop();
        if out.is_empty() {
            out.push(Line::styled("Расшифровка пуста", dim));
        }
        out
    }

    fn total(&self) -> usize {
        self.wrapped.as_ref().map_or(0, |(_, lines)| lines.len())
    }

    /// Last useful offset: the end of the text at the bottom of the screen.
    fn max_offset(&self) -> usize {
        self.total().saturating_sub(self.page)
    }

    fn scroll(&mut self, down: bool, by: usize) {
        self.offset = if down {
            (self.offset + by).min(self.max_offset())
        } else {
            self.offset.saturating_sub(by)
        };
    }

    fn key(&mut self, key: KeyEvent) -> ViewerOutcome {
        let page = self.page.saturating_sub(1).max(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k' | 'л') => self.scroll(false, 1),
            KeyCode::Down | KeyCode::Char('j' | 'о') => self.scroll(true, 1),
            KeyCode::PageUp => self.scroll(false, page),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll(true, page),
            KeyCode::Home | KeyCode::Char('g' | 'п') => self.offset = 0,
            KeyCode::End | KeyCode::Char('G' | 'П') => self.offset = self.max_offset(),
            KeyCode::F(1) => return ViewerOutcome::Recorder,
            KeyCode::Esc
            | KeyCode::Backspace
            | KeyCode::Left
            | KeyCode::Char('q' | 'й' | 'v' | 'м') => return ViewerOutcome::Close,
            _ => {}
        }
        ViewerOutcome::Stay
    }

    fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, running: Option<String>) {
        let mut block = Block::bordered()
            .border_style(Style::default().fg(Color::Cyan))
            .title(format!(" Расшифровка: {} ", self.title));
        if let Some(running) = running {
            block = block.title(Line::from(format!(" {running} ")).right_aligned());
        }
        let inner = block.inner(area);
        // One cell of padding on each side.
        let width = usize::from(inner.width).saturating_sub(2).max(1);
        if self
            .wrapped
            .as_ref()
            .is_none_or(|(known, _)| *known != width)
        {
            // Keep the same place in the text when the width changes.
            let before = self.total();
            self.wrapped = Some((width, self.lines(width)));
            self.offset = (self.offset * self.total())
                .checked_div(before)
                .unwrap_or(0);
        }
        self.page = usize::from(inner.height).max(1);
        self.offset = self.offset.min(self.max_offset());
        let total = self.total();
        let last = (self.offset + self.page).min(total);
        let position = if total <= self.page {
            " всё ".to_owned()
        } else {
            format!(" {}–{last} из {total} ", self.offset + 1)
        };
        block = block.title_bottom(Line::from(position).right_aligned());
        let lines: Vec<Line<'static>> = self
            .wrapped
            .as_ref()
            .map(|(_, lines)| {
                lines
                    .iter()
                    .skip(self.offset)
                    .take(self.page)
                    .map(|line| {
                        let mut line = line.clone();
                        line.spans.insert(0, Span::raw(" "));
                        line
                    })
                    .collect()
            })
            .unwrap_or_default();
        frame.render_widget(Paragraph::new(lines).block(block), area);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crossterm::event::KeyModifiers;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::transcribe::Progress;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Two calls, newest first: `new` is not recognized, `old` is, with
    /// its transcript in `transcriptions/old.transcript.md`.
    fn screen(unavailable: Option<&str>) -> (tempfile::TempDir, CallsScreen) {
        let dir = tempfile::tempdir().unwrap();
        for (stem, at, extra) in [
            ("new", "2026-11-30T15:13:07+01:00", ""),
            (
                "old",
                "2026-10-22T17:25:59+02:00",
                r#","transcript": {"file": "transcriptions/old.transcript.md"}"#,
            ),
        ] {
            fs::write(
                dir.path().join(format!("{stem}.json")),
                format!(
                    r#"{{"title": "{stem}", "started_at": "{at}", "duration_sec": 65, "channels": {{"0": "me", "1": "them"}}, "files": ["{stem}.flac"]{extra}}}"#
                ),
            )
            .unwrap();
            fs::write(dir.path().join(format!("{stem}.flac")), "x").unwrap();
        }
        fs::create_dir(dir.path().join(calls::TRANSCRIPTIONS_DIR)).unwrap();
        fs::write(
            dir.path().join("transcriptions/old.transcript.md"),
            TRANSCRIPT,
        )
        .unwrap();
        let screen = CallsScreen::new(dir.path().to_owned(), unavailable.map(str::to_owned));
        (dir, screen)
    }

    const TRANSCRIPT: &str =
        "# old\n\n**[00:00:00] Александр М.:** привет\n\n**[00:00:02] Алексей Ф.:** здравствуй\n\n";

    fn render(screen: &mut CallsScreen, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| screen.draw(frame, Line::from(" ОЖИДАНИЕ"), Instant::now()))
            .unwrap();
        terminal
    }

    fn text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let width = usize::from(buffer.area.width);
        buffer
            .content
            .chunks(width)
            .map(|row| {
                row.iter()
                    .map(ratatui::buffer::Cell::symbol)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn click(screen: &mut CallsScreen, terminal: &Terminal<TestBackend>, label: &str) -> Outcome {
        let screen_text = text(terminal);
        let (row, line) = screen_text
            .lines()
            .enumerate()
            .find(|(_, line)| line.contains(label))
            .unwrap();
        let column = line[..line.find(label).unwrap()].chars().count();
        screen.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: u16::try_from(column).unwrap(),
            row: u16::try_from(row).unwrap(),
            modifiers: KeyModifiers::NONE,
        })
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
    fn enter_opens_the_transcript_of_a_recognized_call() {
        let (_dir, mut screen) = screen(None);
        screen.key(press(KeyCode::Down));

        let outcome = screen.key(press(KeyCode::Enter));

        assert_eq!(outcome, Outcome::Idle);
        assert!(screen.viewer.is_some());
        let terminal = render(&mut screen, 80, 20);
        let shown = text(&terminal);
        assert!(
            shown.contains("Расшифровка: old · 22.10.2026 17:25"),
            "{shown}"
        );
        assert!(shown.contains("00:00:00 Александр М.: привет"), "{shown}");
        assert!(shown.contains("00:00:02 Алексей Ф.: здравствуй"), "{shown}");
        // The heading is only the file name.
        assert!(!shown.contains("# old"), "{shown}");
    }

    #[test]
    fn the_viewer_closes_back_to_the_list_and_f1_goes_to_the_recorder() {
        let (_dir, mut screen) = screen(None);
        screen.key(press(KeyCode::Down));
        screen.key(press(KeyCode::Char('v')));
        assert!(screen.viewer.is_some());

        assert_eq!(screen.key(press(KeyCode::Esc)), Outcome::Idle);
        assert!(screen.viewer.is_none());

        screen.key(press(KeyCode::Char('v')));
        assert_eq!(screen.key(press(KeyCode::F(1))), Outcome::Back);
        assert!(screen.viewer.is_none());
    }

    #[test]
    fn the_viewer_close_button_is_clickable() {
        let (_dir, mut screen) = screen(None);
        screen.key(press(KeyCode::Down));
        screen.key(press(KeyCode::Char('v')));
        let terminal = render(&mut screen, 80, 20);

        click(&mut screen, &terminal, "← К списку");

        assert!(screen.viewer.is_none());
    }

    #[test]
    fn viewing_an_unrecognized_call_only_says_so() {
        let (_dir, mut screen) = screen(None);

        assert_eq!(screen.key(press(KeyCode::Char('v'))), Outcome::Idle);

        assert!(screen.viewer.is_none());
        assert!(screen.messages.last().unwrap().1.contains("не распознан"));
    }

    #[test]
    fn a_missing_transcript_file_is_an_error_message() {
        let (dir, mut screen) = screen(None);
        fs::remove_file(dir.path().join("transcriptions/old.transcript.md")).unwrap();
        screen.key(press(KeyCode::Down));

        screen.key(press(KeyCode::Char('v')));

        assert!(screen.viewer.is_none());
        let (severity, text) = screen.messages.last().unwrap();
        assert_eq!(*severity, Severity::Error);
        assert!(text.contains("old.transcript.md"), "{text}");
    }

    #[test]
    fn a_long_transcript_scrolls_by_line_page_and_to_the_end() {
        let markdown = (0..100)
            .map(|i| format!("**[00:00:{i:02}] Я:** реплика {i}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut viewer = Viewer::new("звонок".into(), &markdown);
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let mut draw = |viewer: &mut Viewer| {
            terminal
                .draw(|frame| viewer.draw(frame, frame.area(), None))
                .unwrap();
            text(&terminal)
        };
        let first = draw(&mut viewer);
        assert!(first.contains("реплика 0"), "{first}");
        // 100 lines and 99 blank lines between them; 10 fit.
        assert!(first.contains("1–10 из 199"), "{first}");

        viewer.key(press(KeyCode::Down));
        assert_eq!(viewer.offset, 1);
        viewer.key(press(KeyCode::PageDown));
        assert_eq!(viewer.offset, 10);
        viewer.key(press(KeyCode::End));
        let last = draw(&mut viewer);
        assert!(last.contains("реплика 99"), "{last}");
        assert_eq!(viewer.offset, 199 - 10);
        viewer.key(press(KeyCode::PageDown));
        assert_eq!(viewer.offset, 199 - 10);
        viewer.key(press(KeyCode::Home));
        assert_eq!(viewer.offset, 0);
    }

    #[test]
    fn transcript_paragraphs_are_parsed() {
        let parsed = parse_transcript(
            "# b2b\n\nСобеседники: А, Б\n\n**[00:01:02] Алексей Ф.:** да, да\n\n**[00:01:05] Я:**\n",
        );

        assert_eq!(
            parsed,
            [
                Piece::Heading("b2b".into()),
                Piece::Text("Собеседники: А, Б".into()),
                Piece::Turn {
                    at: "00:01:02".into(),
                    name: "Алексей Ф.".into(),
                    text: "да, да".into()
                },
                Piece::Turn {
                    at: "00:01:05".into(),
                    name: "Я".into(),
                    text: String::new()
                },
            ]
        );
    }

    #[test]
    fn wrapping_keeps_words_and_indents_the_rest() {
        assert_eq!(
            wrap("00:00:01 Я: раз два три четыре", 16, 9),
            ["00:00:01 Я: раз", "         два три", "         четыре"]
        );
        assert_eq!(wrap("абвгдежзик", 4, 0), ["абвг", "дежз", "ик"]);
        assert_eq!(wrap("", 10, 0), [""]);
        assert_eq!(wrap("коротко", 20, 4), ["коротко"]);
    }

    #[test]
    fn speakers_keep_their_colors() {
        let viewer = Viewer::new("x".into(), TRANSCRIPT);

        assert_ne!(
            viewer.speaker_style("Александр М."),
            viewer.speaker_style("Алексей Ф.")
        );
    }

    #[test]
    fn a_recognized_call_is_not_transcribed_again() {
        let (_dir, mut screen) = screen(None);
        screen.key(press(KeyCode::Down));

        let outcome = screen.key(press(KeyCode::Char('t')));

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
    fn transcribe_button_is_dimmed_where_it_cannot_start() {
        let (_dir, mut screen) = screen(None);
        render(&mut screen, 80, 20);
        assert!(screen.buttons.iter().any(|(_, b)| *b == Button::Transcribe));
        assert!(!screen.buttons.iter().any(|(_, b)| *b == Button::View));

        screen.key(press(KeyCode::Down));
        render(&mut screen, 80, 20);

        assert!(!screen.buttons.iter().any(|(_, b)| *b == Button::Transcribe));
        assert!(screen.buttons.iter().any(|(_, b)| *b == Button::View));
    }

    #[test]
    fn list_shows_columns_and_fits_80_columns() {
        let (_dir, mut screen) = screen(None);

        let terminal = render(&mut screen, 80, 20);

        let shown = text(&terminal);
        assert!(shown.contains("Дата"), "{shown}");
        assert!(shown.contains("30.11.2026 15:13  00:01:05  new"), "{shown}");
        for label in [
            "Распознать",
            "Расшифровка",
            "Отмена",
            "Обновить",
            "К записи",
        ] {
            assert!(shown.contains(label), "{label}: {shown}");
        }
    }

    #[test]
    fn wheel_moves_the_selection() {
        let (_dir, mut screen) = screen(None);
        let wheel = |kind| MouseEvent {
            kind,
            column: 1,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };

        screen.mouse(wheel(MouseEventKind::ScrollDown));
        assert_eq!(screen.selected, 1);
        screen.mouse(wheel(MouseEventKind::ScrollDown));
        assert_eq!(screen.selected, 1);
        screen.mouse(wheel(MouseEventKind::ScrollUp));
        assert_eq!(screen.selected, 0);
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
        assert_eq!(
            screen.running_summary().as_deref(),
            Some("◌ распознавание 50%")
        );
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
        assert_eq!(screen.running_summary(), None);
        assert_eq!(logged.map(|(s, _)| s), Some(Severity::Info));
        assert!(screen.selected_call().unwrap().transcribed);
    }

    #[test]
    fn warnings_are_shown_and_logged_without_ending_the_job() {
        let (_dir, mut screen) = screen(None);
        screen.started("new");

        let logged = screen.event(Event::Warning {
            stem: "new".into(),
            text: "Запрет сна не работает".into(),
        });

        assert_eq!(logged.map(|(s, _)| s), Some(Severity::Warning));
        assert!(screen.running.is_some());
        assert!(screen.messages.last().unwrap().1.contains("Запрет сна"));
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
