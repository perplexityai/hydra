//! One fixed position per peer for the duration of a turn. Only the renderer
//! writes to the terminal; model and tool tasks only update bounded previews.
use super::Counts;
use anyhow::Result;
use hydra_harness::{
    Activity, PeerStatus, RunConfig, RunResult, Session, model::Preview, protocol::UsageTotals,
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fmt::Write as _,
    io::{self, IsTerminal, Write},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

mod messages;

const COLORS: [&str; 6] = ["36", "33", "35", "32", "34", "37"];
const TAIL: usize = 4096;
const HISTORY: usize = 128;
const MIN: (usize, usize) = (72, 16);
// The smallest pane: its two header lines and three timeline entries.
const PANE: (usize, usize) = (34, 5);
const MAX_PEERS: usize = 16;

fn tint(id: usize) -> &'static str {
    COLORS[id % COLORS.len()]
}

// Prefer two wide columns for eight peers when all four rows fit.
fn layout(peers: usize, width: usize, height: usize) -> (usize, usize, usize) {
    let needed = |rows: usize| (rows * (PANE.1 + 1) + 3).max(MIN.1);
    if peers == 8 && height >= needed(4) {
        return (2, 4, needed(4));
    }
    let square = (1..).find(|n| n * n >= peers).unwrap_or(1);
    let columns = ((width.max(MIN.0) + 2) / (PANE.0 + 3)).min(square);
    let rows = peers.div_ceil(columns);
    (columns, rows, needed(rows))
}

// Split `space` into `parts`; the last ones take what does not divide evenly.
fn share(space: usize, parts: usize) -> impl Iterator<Item = usize> {
    (0..parts).map(move |i| space / parts + usize::from(i >= parts - space % parts))
}

// A horizontal border that joins the dividers of the rows above and below.
fn rule(width: usize, above: &[usize], below: &[usize]) -> String {
    (0..width)
        .map(|x| match (above.contains(&x), below.contains(&x)) {
            (true, true) => '┼',
            (true, false) => '┴',
            (false, true) => '┬',
            (false, false) => '─',
        })
        .collect()
}

fn size() -> (usize, usize) {
    // SAFETY: TIOCGWINSZ writes one winsize to the supplied storage.
    let mut ws = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut ws) } != 0 {
        return (0, 0);
    }
    (
        usize::from(ws.ws_col).min(500),
        usize::from(ws.ws_row).min(200),
    )
}

pub(super) fn enabled(config: &RunConfig, plain: bool) -> bool {
    let (w, h) = size();
    let peers = config.peer_models.len();
    !plain
        && (2..=MAX_PEERS).contains(&peers)
        && w >= MIN.0
        && h >= layout(peers, w, h).2
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && io::stderr().is_terminal()
        && std::env::var("TERM").as_deref() != Ok("dumb")
}

pub(super) async fn turn(
    session: Option<&mut Session>,
    counts: &Arc<Mutex<Counts>>,
    config: RunConfig,
    display: crate::DisplayOptions,
) -> Result<(RunResult, Board)> {
    let mut board = Board::new(&config.task, config.peer_models.len());
    if board.color != Theme::Plain {
        board.color = if display.light {
            Theme::Light
        } else {
            Theme::Dark
        };
    }
    let mut screen = Screen::open(board.color)?;
    counts.lock().unwrap().grid = Some(board);
    let result = {
        let task = async {
            match session {
                Some(session) => session.turn_live(config).await,
                None => hydra_harness::run_live(config, super::observer(counts)).await,
            }
        };
        tokio::pin!(task);
        let mut ticks = tokio::time::interval(Duration::from_millis(80));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                result = &mut task => break result,
                _ = ticks.tick() => {
                    let rows = counts.lock().unwrap().grid.as_ref().unwrap().rows(size());
                    // A disconnected terminal must not interrupt a running tool.
                    let _ = screen.draw(rows);
                }
            }
        }
    };
    let mut board = counts.lock().unwrap().grid.take().unwrap();
    // The timeline is printed after leaving the alternate screen.
    if board.color != Theme::Plain {
        board.color = Theme::Terminal;
    }
    result.map(|result| (result, board))
}

// Use indexed colors so the grid also works in terminals without true color.
impl Theme {
    fn base(self) -> &'static str {
        match self {
            Self::Dark => "\x1b[0;48;5;233;38;5;255m",
            Self::Light => "\x1b[0;48;5;255;38;5;233m",
            Self::Plain | Self::Terminal => "",
        }
    }
}

struct Screen {
    previous: Vec<String>,
}
impl Screen {
    fn open(theme: Theme) -> io::Result<Self> {
        let screen = Self { previous: vec![] };
        // Keep the normal signal handler and line discipline (in particular Ctrl-C).
        let base = theme.base();
        write!(io::stderr(), "\x1b[?1049h\x1b[?25l{base}\x1b[2J\x1b[H")?;
        Ok(screen)
    }

    fn draw(&mut self, rows: Vec<String>) -> io::Result<()> {
        let mut out = String::new();
        if rows.len() != self.previous.len() {
            self.previous.clear();
            out.push_str("\x1b[2J");
        }
        for (i, line) in rows.iter().enumerate() {
            if self.previous.get(i) != Some(line) {
                let _ = write!(out, "\x1b[{};1H{}\x1b[K", i + 1, line);
            }
        }
        io::stderr().write_all(out.as_bytes())?;
        self.previous = rows;
        Ok(())
    }
}
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = io::stderr().write_all(b"\x1b[0m\x1b[?25h\x1b[?1049l");
    }
}

struct Tool {
    id: u64,
    name: String,
    label: String,
    message: Option<messages::Message>,
}
impl Tool {
    fn new(id: u64, name: &str, args: &Value) -> Self {
        let s = |key: &str| args[key].as_str().unwrap_or("");
        let label = match name {
            "search_web" => format!("Search: {}", clean(s("query"))),
            "fetch_url" | "fetch_url_snippets" => format!(
                "Read: {}",
                clean(s("url").split(['?', '#']).next().unwrap_or(""))
            ),
            "send_message" => {
                let to = args["receivers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .take(4)
                    .map(clean)
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("→ {to}: {}", clean(s("text")))
            }
            "wait_messages" => "Waiting for messages".into(),
            "read" | "edit" | "write" => format!("{name} {}", clean(s("file_path"))),
            "bash" => format!("$ {}", clean(s("command"))),
            "exec" => format!("JS: {}", clean(s("code"))),
            "exec_wait" => "Waiting for JavaScript".into(),
            _ => clean(name),
        };
        Self {
            id,
            name: clean(name),
            label,
            message: (name == "send_message").then(|| messages::Message::new(args)),
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Phase {
    #[default]
    Starting,
    Request,
    Thinking,
    Writing,
    Arguments(u64),
    Tools,
    Compact,
    Retry,
    Stopped(PeerStatus),
}

// One entry per action, not per token. Keep a search's excerpt attached to
// its query even if several calls in the same JS cell finish out of order.
struct Entry {
    at: Duration,
    text: String,
    tool: Option<u64>,
    detail: Option<String>,
}

fn stamp(at: Duration) -> String {
    let s = at.as_secs();
    format!("{:02}:{:02}", s / 60, s % 60)
}

fn brief(text: &str) -> String {
    clean(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Default)]
struct Pane {
    phase: Phase,
    changed: Duration,
    call: usize,
    usage: UsageTotals,
    tools: u64,
    pending: Vec<Tool>,
    history: VecDeque<Entry>,
    body: String,
    function: String,
}

impl Pane {
    fn record(&mut self, at: Duration, text: String, tool: Option<u64>) {
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(Entry {
            at,
            text: brief(&text),
            tool,
            detail: None,
        });
    }

    fn switch(&mut self, phase: Phase, at: Duration) {
        if self.phase != phase {
            // Archive the previous stream once. Tool drafts are never history:
            // only a validated, dispatched call gets an entry.
            if matches!(self.phase, Phase::Thinking | Phase::Writing)
                && !self.body.trim().is_empty()
            {
                let label = if self.phase == Phase::Thinking {
                    "Think"
                } else {
                    "Write"
                };
                self.record(self.changed, format!("{label}: {}", self.body.trim()), None);
            }
            self.body.clear();
            self.changed = at;
            self.phase = phase;
        }
    }

    fn append(&mut self, phase: Phase, text: &str, at: Duration) {
        self.switch(phase, at);
        self.body
            .extend(text.chars().filter(|&c| c == '\n' || printable(c)));
        if self.body.len() > TAIL * 2 {
            self.body
                .drain(..self.body.ceil_char_boundary(self.body.len() - TAIL));
        }
    }

    fn observe(&mut self, event: Activity<'_>, at: Duration) {
        if matches!(self.phase, Phase::Stopped(_)) {
            return;
        }
        match event {
            Activity::ModelCall(n) => {
                self.call = n;
                self.switch(Phase::Request, at);
            }
            Activity::Response(usage) => self.usage.record(usage),
            Activity::Compacting => {
                self.switch(Phase::Compact, at);
                self.record(at, "Compact history".into(), None);
            }
            Activity::Retry(delay) => {
                self.switch(Phase::Retry, at);
                self.record(at, format!("Retry after {:.1}s", delay.as_secs_f64()), None);
            }
            Activity::Stopped(status) => {
                self.switch(Phase::Stopped(status), at);
                self.record(at, self.status().into(), None);
            }
            Activity::Tool(_) => self.tools += 1,
            Activity::Preview(delta) => match delta {
                Preview::Thinking(s) => self.append(Phase::Thinking, s, at),
                Preview::Text(s) => self.append(Phase::Writing, s, at),
                Preview::Arguments {
                    index,
                    name,
                    arguments,
                } => {
                    self.function = clean(name);
                    // The provider can interleave argument deltas for several calls.
                    // Take only the current call's bounded prefix, never mix fragments.
                    self.switch(Phase::Arguments(index), at);
                    self.body.clear();
                    let end = arguments.floor_char_boundary(arguments.len().min(TAIL));
                    self.body.push_str(&arguments[..end]);
                }
            },
            Activity::ToolStarted { id, name, args } => {
                self.switch(Phase::Tools, at);
                self.changed = at;
                // Replace the wrapping JS preview with its actual nested actions.
                if let Some(cell) = self.pending.last().filter(|t| t.name == "exec")
                    && self.history.back().is_some_and(|e| e.tool == Some(cell.id))
                {
                    self.history.pop_back();
                }
                let tool = Tool::new(id, name, args);
                if name != "exec_wait" {
                    self.record(at, tool.label.clone(), Some(id));
                }
                self.pending.push(tool);
            }
            Activity::ToolEnded {
                id,
                failed,
                hits,
                summary,
            } => {
                if let Some(i) = self.pending.iter().position(|t| t.id == id) {
                    let tool = self.pending.remove(i);
                    if let Some(entry) = self.history.iter_mut().rev().find(|e| e.tool == Some(id))
                    {
                        if failed {
                            entry.text.insert_str(0, "Failed · ");
                        } else if let Some(n) = hits {
                            let count = if n == 1 {
                                "1 hit".into()
                            } else {
                                format!("{n} hits")
                            };
                            let excerpt = brief(summary.unwrap_or(""));
                            entry.detail = Some(if excerpt.is_empty() {
                                count
                            } else {
                                format!("{count} · {}", pad(&excerpt, 160).trim_end())
                            });
                        } else if tool.name == "wait_messages" {
                            entry.text = format!(
                                "Waited {}s for messages",
                                at.saturating_sub(entry.at).as_secs()
                            );
                        }
                    } else if failed {
                        self.record(at, format!("Failed · {}", tool.name), Some(id));
                    }
                }
            }
        }
    }

    fn waiting(&self) -> bool {
        self.phase == Phase::Retry
            || (self.phase == Phase::Tools && self.pending.last().is_some_and(|t| t.name != "exec"))
    }

    fn status(&self) -> &str {
        match self.phase {
            Phase::Starting => "Starting",
            Phase::Request => "Model call",
            Phase::Thinking => "Thinking",
            Phase::Writing => "Writing",
            Phase::Arguments(_) => "Preparing tool",
            Phase::Tools => match self.pending.last().map(|t| t.name.as_str()) {
                Some("wait_messages") => "Waiting: messages",
                Some("exec") => "Running JS",
                Some(_) => "Waiting: tool",
                None => "Working",
            },
            Phase::Compact => "Compacting",
            Phase::Retry => "Retrying",
            Phase::Stopped(PeerStatus::Finished) => "Finished",
            Phase::Stopped(PeerStatus::Cancelled) => "Cancelled",
            Phase::Stopped(PeerStatus::Error) => "Error",
        }
    }

    fn lines(
        &self,
        id: usize,
        width: usize,
        height: usize,
        color: Theme,
        now: Duration,
    ) -> Vec<String> {
        let role = if id == 0 { "Coordinator" } else { "Worker" };
        let short = format!("peer_{id}");
        let mut title = format!("{short}  {role}");
        let status = self.status();
        let elapsed = now.saturating_sub(self.changed).as_secs();
        let state = if matches!(self.phase, Phase::Stopped(_)) {
            status.to_owned()
        } else {
            format!("{status} {elapsed}s")
        };
        if title.width() + state.width() + 1 > width {
            title = short;
        }
        let inactive = matches!(self.phase, Phase::Stopped(_)) || self.waiting();
        let mut rows = vec![paint(
            &pair(&title, &state, width),
            tint(id),
            !inactive,
            color,
        )];
        let usage = if self.usage.responses == 0 {
            "– in  – out".to_owned()
        } else {
            format!(
                "{} in  {} out{}",
                tokens(self.usage.prompt_tokens),
                tokens(self.usage.completion_tokens),
                if self.usage.responses_missing_usage > 0 {
                    "*"
                } else {
                    ""
                }
            )
        };
        let unit = if self.tools == 1 { "tool" } else { "tools" };
        let details = format!("Step {}  {usage}  {} {unit}", self.call, self.tools);
        let details = if details.width() > width {
            format!("#{}  {usage}  {} {unit}", self.call, self.tools)
        } else {
            details
        };
        rows.push(pad(&details, width));
        let capacity = height - rows.len();
        let mut live = Vec::new();
        if matches!(
            self.phase,
            Phase::Thinking | Phase::Writing | Phase::Arguments(_)
        ) {
            let time = stamp(self.changed);
            let space = width - time.width() - 2;
            let preview = match self.phase {
                Phase::Arguments(_) => {
                    // JavaScript cells and tool JSON can be many kilobytes. Give a
                    // draft one line; the actual calls will be recorded separately.
                    vec![arguments_preview(&self.function, &self.body)]
                }
                _ => {
                    let verb = if self.phase == Phase::Thinking {
                        "Think"
                    } else {
                        "Write"
                    };
                    let limit = capacity.saturating_sub(2).clamp(1, 3);
                    let lines = wrap_tail(self.body.trim(), space - verb.len() - 2, limit);
                    lines
                        .into_iter()
                        .enumerate()
                        .map(|(i, line)| {
                            if i == 0 {
                                format!("{verb}: {line}")
                            } else {
                                format!("       {line}")
                            }
                        })
                        .collect()
                }
            };
            for (i, text) in preview.iter().enumerate() {
                let prefix = if i == 0 {
                    time.clone()
                } else {
                    " ".repeat(time.width())
                };
                live.push(format!(
                    "{}  {}",
                    paint(&prefix, tint(id), true, color),
                    pad(text, space)
                ));
            }
        }
        // Fill the pane with the most recent whole events. Never leave a
        // detached excerpt at the top when its query scrolls out of view.
        let mut remaining = capacity - live.len();
        let mut past = VecDeque::new();
        for entry in self.history.iter().rev() {
            if remaining == 0 {
                break;
            }
            let time = stamp(entry.at);
            let space = width - time.width() - 2;
            if let Some(detail) = &entry.detail
                && remaining >= 2
            {
                let row = format!("{}  ↳ {}", " ".repeat(time.width()), pad(detail, space - 2));
                past.push_front(paint(&row, "39", false, color));
                remaining -= 1;
            }
            let pending = self.pending.iter().any(|tool| Some(tool.id) == entry.tool);
            let label = paint(&time, tint(id), pending, color);
            let text = pad(&entry.text, space);
            let text = if inactive && !pending {
                paint(&text, "39", false, color)
            } else {
                text
            };
            past.push_front(format!("{label}  {text}"));
            remaining -= 1;
        }
        rows.extend(past);
        rows.extend(live);
        rows.resize(height, " ".repeat(width));
        rows
    }
}

pub(super) struct Board {
    messages: messages::Feed,
    task: String,
    started: Instant,
    peers: Vec<Pane>,
    color: Theme,
}
impl Board {
    fn new(task: &str, peers: usize) -> Self {
        Self {
            messages: messages::Feed::default(),
            task: clean(task),
            started: Instant::now(),
            peers: (0..peers).map(|_| Pane::default()).collect(),
            color: if std::env::var_os("NO_COLOR").is_none() {
                Theme::Terminal
            } else {
                Theme::Plain
            },
        }
    }
    pub(super) fn observe(&mut self, peer: &str, event: Activity<'_>) {
        if let Some(sender) = peer
            .strip_prefix("peer_")
            .and_then(|n| n.parse::<usize>().ok())
            && let Some(pane) = self.peers.get_mut(sender)
        {
            let at = self.started.elapsed();
            if let Activity::ToolEnded {
                id, failed: false, ..
            } = event
                && let Some(tool) = pane.pending.iter_mut().find(|t| t.id == id)
                && let Some(message) = tool.message.take()
            {
                self.messages.push(at, sender, message);
            }
            pane.observe(event, at);
        }
    }

    // Explicit review includes the model excerpts. A one-shot task leaves
    // only a short action trail on stderr, never the streamed thinking.
    pub(super) fn timeline(&self, peer: Option<usize>, actions_only: bool) -> String {
        let mut entries = Vec::new();
        for (id, pane) in self.peers.iter().enumerate() {
            if peer.is_some_and(|n| id != n) {
                continue;
            }
            for event in &pane.history {
                if !actions_only || event.tool.is_some() {
                    entries.push((id, event));
                }
            }
        }
        entries.sort_by_key(|(_, e)| e.at);
        let mut out = String::new();
        let width = size().0.clamp(32, 160);
        let start = if actions_only {
            entries.len().saturating_sub(6)
        } else {
            0
        };
        for &(id, entry) in &entries[start..] {
            let prefix = format!("{}  peer_{id}  ", stamp(entry.at));
            let space = width - prefix.width() - 1;
            let _ = writeln!(
                out,
                "{}{}",
                paint(&prefix, tint(id), true, self.color),
                pad(&entry.text, space).trim_end()
            );
            if let Some(detail) = &entry.detail {
                let _ = writeln!(
                    out,
                    "{}↳ {}",
                    " ".repeat(prefix.width()),
                    pad(detail, space - 2).trim_end()
                );
            }
        }
        out
    }
    fn rows(&self, (w, h): (usize, usize)) -> Vec<String> {
        let (columns, lines, needed) = layout(self.peers.len(), w, h);
        if w < MIN.0 || h < needed {
            return vec![pad(
                &format!("Hydra · resize to {}×{needed} · Ctrl-C cancels", MIN.0),
                w.saturating_sub(1),
            )];
        }
        // Leave the final column unused so terminals never auto-wrap a frame.
        let width = w - 1;
        let now = self.started.elapsed();
        let heading = pair(&format!("HYDRA   {}", self.task), &stamp(now), width);
        let mut rows = vec![paint(&heading, "39", true, self.color)];
        // Keep at least 40 columns per peer and never change the grid shape.
        let sidebar = width.saturating_sub(columns * 43).min(width / 3).min(54);
        let grid_width = if sidebar >= 32 {
            width - sidebar - 3
        } else {
            width
        };
        let heights = share(h - 3 - lines, lines).zip(self.peers.chunks(columns));
        let mut above = vec![];
        for (row, (height, peers)) in heights.enumerate() {
            // A short last row spreads its panes over the full width.
            let mut dividers = vec![];
            let mut panes = vec![];
            let mut x = 0;
            let widths = share(grid_width - 3 * (peers.len() - 1), peers.len());
            for (pane, width) in peers.iter().zip(widths) {
                if x > 0 {
                    dividers.push(x - 2);
                }
                let id = row * columns + panes.len();
                panes.push(pane.lines(id, width, height, self.color, now));
                x += width + 3;
            }
            rows.push(rule(grid_width, &above, &dividers));
            for line in 0..height {
                let cells: Vec<_> = panes.iter().map(|pane| pane[line].as_str()).collect();
                rows.push(cells.join(" │ "));
            }
            above = dividers;
        }
        rows.push(rule(grid_width, &above, &[]));
        if grid_width < width {
            let side = self.messages.lines(sidebar, h - 4, self.color);
            for (row, line) in rows[2..h - 2].iter_mut().zip(side) {
                let divider = if row.starts_with('─') {
                    "─┤ "
                } else {
                    " │ "
                };
                row.push_str(divider);
                row.push_str(&line);
            }
            rows[1].push_str(&format!("─┬─{}", "─".repeat(sidebar)));
            rows[h - 2].push_str(&format!("─┴─{}", "─".repeat(sidebar)));
        }
        let done = self
            .peers
            .iter()
            .filter(|p| matches!(p.phase, Phase::Stopped(_)))
            .count();
        let waiting = self.peers.iter().filter(|p| p.waiting()).count();
        let missing = self
            .peers
            .iter()
            .any(|p| p.usage.responses_missing_usage > 0);
        rows.push(pair(
            &format!(
                "{} active   {waiting} waiting   {done} stopped{}",
                self.peers.len() - waiting - done,
                if missing { "   * incomplete usage" } else { "" }
            ),
            "Ctrl-C cancel",
            width,
        ));
        rows
    }
}

// Best effort only: display code as code while its JSON string is still arriving.
// The model transport independently validates the complete original arguments.
fn arguments_preview(name: &str, raw: &str) -> String {
    let parsed =
        serde_json::from_str::<Value>(raw).or_else(|_| serde_json::from_str(&format!("{raw}\"}}")));
    match parsed {
        Ok(args) if args.is_object() => brief(&Tool::new(0, name, &args).label),
        _ => format!("Preparing {}", clean(name)),
    }
}

fn tokens(n: u64) -> String {
    if n < 10000 {
        n.to_string()
    } else {
        format!("{:.1}k", n as f64 / 1000.)
    }
}
pub(super) fn printable(c: char) -> bool {
    !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}
fn clean(s: &str) -> String {
    s.chars()
        .take(512)
        .map(|c| if printable(c) { c } else { ' ' })
        .collect()
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Theme {
    Plain,
    Terminal,
    Dark,
    Light,
}

fn paint(s: &str, color: &str, bold: bool, theme: Theme) -> String {
    match theme {
        Theme::Plain => s.to_owned(),
        Theme::Terminal => format!("\x1b[{};{color}m{s}\x1b[0m", if bold { 1 } else { 2 }),
        Theme::Dark | Theme::Light => {
            let (dark, light) = match color {
                "36" => (81, 30),   // cyan
                "33" => (222, 130), // gold
                "35" => (183, 90),  // violet
                "32" => (120, 22),  // green
                "34" => (75, 25),   // blue
                "37" => (252, 239), // silver
                _ if bold => (255, 233),
                _ => (249, 240),
            };
            let ink = if theme == Theme::Dark { dark } else { light };
            format!(
                "\x1b[{};38;5;{ink}m{s}{}",
                if bold { 1 } else { 22 },
                theme.base()
            )
        }
    }
}
fn pair(left: &str, right: &str, width: usize) -> String {
    format!("{}{right}", pad(left, width.saturating_sub(right.width())),)
}
fn pad(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let truncated = s.width() > width;
    let mut remain = width - usize::from(truncated);
    for g in s.graphemes(true) {
        if g.width() > remain {
            break;
        }
        remain -= g.width();
        out.push_str(g);
    }
    if truncated {
        out.push('…');
    }
    out.push_str(&" ".repeat(remain));
    out
}
fn wrap_tail(text: &str, width: usize, height: usize) -> Vec<String> {
    let mut rows = wrap(text, width);
    rows.split_off(rows.len().saturating_sub(height))
}
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut used = 0;
    for word in text.split_word_bounds() {
        let len = word.width();
        if len <= width && used + len > width {
            rows.push(String::new());
            used = 0;
            if word == " " {
                continue;
            }
        }
        for g in word.graphemes(true) {
            if g == "\n" || used + g.width() > width {
                rows.push(String::new());
                used = 0;
            }
            if g == "\n" {
                continue;
            }
            used += g.width();
            rows.last_mut().unwrap().push_str(g);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn idle_and_stopped_panes_retain_their_timeline_but_not_a_live_preview() {
        let mut board = Board::new("Test", 4);
        board.color = Theme::Plain;
        board.observe("peer_0", Activity::Preview(Preview::Thinking("Split ")));
        board.observe("peer_0", Activity::Preview(Preview::Thinking("the work")));
        board.observe(
            "peer_0",
            Activity::ToolStarted {
                id: 1,
                name: "wait_messages",
                args: &json!({}),
            },
        );
        board.observe("peer_1", Activity::Preview(Preview::Text("active")));
        board.observe("peer_2", Activity::Preview(Preview::Text("Checked NASA")));
        board.observe("peer_2", Activity::Stopped(PeerStatus::Finished));
        board.observe("peer_2", Activity::Preview(Preview::Text("late callback")));
        board.observe(
            "peer_3",
            Activity::ToolStarted {
                id: 2,
                name: "exec",
                args: &json!({"code":"text(42)"}),
            },
        );
        let rows = board.rows((120, 27));
        assert!(rows[2].contains("Waiting: messages"));
        assert!(rows[4].contains("active"));
        assert!(rows[14].contains("Finished"));
        assert!(rows[14].contains("Running JS"));
        assert!(rows[4].contains("Think: Split the work"));
        assert!(rows[5].contains("Waiting for messages"));
        assert!(rows[16].contains("Write: Checked NASA"));
        assert!(rows[17].contains("Finished"));
        assert!(!rows.join("\n").contains("late callback"));
        assert_eq!(board.peers[0].history.len(), 2);
        assert!(board.peers[0].body.is_empty());
        assert!(rows[26].contains("2 active   1 waiting   1 stopped"));
    }

    #[test]
    fn parallel_queries_do_not_get_hidden_by_the_outer_cell() {
        let mut pane = Pane::default();
        for (id, name, args) in [
            (1, "exec", json!({"code":"internal code"})),
            (2, "search_web", json!({"query":"Voyager"})),
            (3, "search_web", json!({"query":"New Horizons"})),
        ] {
            pane.observe(
                Activity::ToolStarted {
                    id,
                    name,
                    args: &args,
                },
                Duration::from_secs(id),
            );
        }
        let view = || {
            pane.lines(1, 40, 8, Theme::Plain, Duration::from_secs(4))
                .join("\n")
        };
        assert!(view().contains("Search: Voyager"));
        assert!(view().contains("Search: New Horizons"));
        assert!(!view().contains("internal code"));
        for (id, summary) in [(3, "Pluto flyby"), (2, "Jupiter flyby"), (1, "")] {
            pane.observe(
                Activity::ToolEnded {
                    id,
                    failed: false,
                    hits: Some(5),
                    summary: Some(summary),
                },
                Duration::from_secs(6),
            );
        }
        pane.observe(Activity::ModelCall(2), Duration::from_secs(7));
        let rows = pane.lines(1, 40, 8, Theme::Plain, Duration::from_secs(7));
        assert!(rows[2].starts_with("00:02  Search: Voyager"));
        assert!(rows[3].contains("5 hits · Jupiter flyby"));
        assert!(rows[4].starts_with("00:03  Search: New Horizons"));
        assert!(rows[5].contains("5 hits · Pluto flyby"));
        assert!(!pane.waiting());
    }

    #[test]
    fn long_search_snippets_and_streamed_code_cannot_replace_the_history() {
        let mut pane = Pane::default();
        let at = Duration::from_secs(68);
        pane.observe(
            Activity::ToolStarted {
                id: 42,
                name: "search_web",
                args: &json!({"query":"Voyager 2"}),
            },
            at,
        );
        let summary = format!("Launch\nin 1977\u{1b}[H {}hidden", "月".repeat(600));
        pane.observe(
            Activity::ToolEnded {
                id: 42,
                failed: false,
                hits: Some(12),
                summary: Some(&summary),
            },
            at,
        );
        pane.observe(
            Activity::Preview(Preview::Arguments {
                name: "exec",
                index: 0,
                arguments: &json!({"code": "JS ".repeat(2000)}).to_string(),
            }),
            at,
        );
        let rows = pane.lines(1, 45, 7, Theme::Plain, at);
        assert!(rows[2].starts_with("01:08  Search: Voyager 2"));
        assert!(rows[3].contains("12 hits · Launch in 1977"));
        assert!(rows[3].ends_with('…') || rows[3].ends_with("… "));
        assert!(!rows.join("").contains("hidden"));
        assert!(rows[5].trim().is_empty());
        assert!(
            rows.iter()
                .all(|s| s.width() == 45 && s.chars().all(printable))
        );
    }

    #[test]
    fn timeline_is_bounded_and_scrolls_forward() {
        let mut pane = Pane::default();
        for i in 0..HISTORY + 20 {
            pane.record(Duration::from_secs(i as u64), format!("step {i}"), None);
        }
        assert_eq!(pane.history.len(), HISTORY);
        assert_eq!(pane.history.front().unwrap().text, "step 20");
        let rows = pane.lines(0, 40, 5, Theme::Plain, Duration::from_secs(200));
        for (offset, row) in rows.iter().skip(2).enumerate() {
            assert!(row.contains(&format!("step {}", HISTORY + 17 + offset)));
        }
    }

    #[test]
    fn every_team_size_fills_the_terminal_with_one_pane_per_peer() {
        for peers in 2..=MAX_PEERS {
            let mut board = Board::new("Test", peers);
            board.color = Theme::Plain;
            for (w, h) in [(72, 16), (100, 30), (146, 27), (200, 60)] {
                let rows = board.rows((w, h));
                if h < layout(peers, w, h).2 {
                    assert!(rows[0].contains("resize to"));
                    continue;
                }
                assert_eq!(rows.len(), h);
                assert!(rows.iter().all(|row| row.width() == w - 1));
                let view = rows.join("\n");
                assert!((0..peers).all(|id| view.contains(&format!("peer_{id} "))));
                assert!(rows[h - 1].starts_with(&format!("{peers} active")));
            }
        }
        assert_eq!(layout(4, 72, 16), (2, 2, 16));
        assert_eq!(layout(8, 200, 27), (2, 4, 27));
        assert_eq!(layout(8, 200, 26), (3, 3, 21));
        assert_eq!(layout(16, 146, 27), (4, 4, 27));
        assert_eq!(layout(16, 120, 39), (3, 6, 39));
        // Five peers: three panes above two wider ones.
        let rows = Board::new("Test", 5).rows((120, 30));
        assert_eq!(rows[1].matches('┬').count(), 2);
        assert_eq!(rows[14].matches('┴').count(), 2);
        assert_eq!(rows[14].matches('┬').count(), 1);
    }

    #[test]
    fn unicode_control_sequences_and_resizes_stay_inside_panes() {
        let mut board = Board::new("长标题\u{1b}[2J", 4);
        board.color = Theme::Plain;
        let s = "任务 e\u{301}\t你好\u{1b}[H\u{202e}\n".repeat(700);
        board.observe("peer_0", Activity::Preview(Preview::Text(&s)));
        board.observe(
            "peer_1",
            Activity::Preview(Preview::Arguments {
                index: 0,
                name: "exec",
                arguments: r#"{"code":"text(1)\n\u001b[Htext(2)"#,
            }),
        );
        assert!(board.peers[0].body.len() <= TAIL);
        for (w, h) in [(72, 16), (73, 17), (122, 35)] {
            let rows = board.rows((w, h));
            assert_eq!(rows.len(), h);
            assert!(
                rows.iter()
                    .all(|row| row.width() == w - 1 && row.chars().all(printable))
            );
            let view = rows.join("\n");
            assert!(view.contains("text(2)"));
            assert!(!view.contains(r#"{"code""#));
        }
        assert_eq!(board.rows((12, 5)).len(), 1);
        assert_eq!(pad("你好!", 4).width(), 4);
        assert_eq!(wrap_tail("test words", 7, 2), ["test ", "words"]);
    }
}
