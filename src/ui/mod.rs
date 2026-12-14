//! Live terminal UI. Burn runs in a worker thread and sends events over a channel.

use std::io::{self, IsTerminal};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use crossterm::event::{self, Event as CEvent, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Gauge, Paragraph, Row, Table};
use ratatui::{Frame, Terminal};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::cli::BurnArgs;
use crate::progress::{Event, PartState, Reporter, StageState};
use crate::{file_name, format_bytes};

enum UiMsg {
    Event(Event),
    Done(Result<(), String>),
}

enum LoopExit {
    Finished,
    Aborted,
}

struct ChannelReporter {
    tx: Sender<UiMsg>,
}

impl Reporter for ChannelReporter {
    fn report(&mut self, event: Event) {
        let _ = self.tx.send(UiMsg::Event(event));
    }
}

struct StageRow {
    name: String,
    state: StageState,
}

struct PartRow {
    name: String,
    size: u64,
    sparse: bool,
    state: PartState,
    written: u64,
}

struct Current {
    label: String,
    done: u64,
    total: u64,
}

struct App {
    package: String,
    options: String,
    device: Option<String>,
    stages: Vec<StageRow>,
    parts: Vec<PartRow>,
    overall_done: u64,
    overall_total: u64,
    precheck: Option<(u64, u64)>,
    current: Option<Current>,
    logs: Vec<String>,
    started: Instant,
    finished: Option<Instant>,
    result: Option<Result<(), String>>,
}

impl App {
    fn new(package: &Path, options: String) -> Self {
        Self {
            package: file_name(package),
            options,
            device: None,
            stages: Vec::new(),
            parts: Vec::new(),
            overall_done: 0,
            overall_total: 0,
            precheck: None,
            current: None,
            logs: Vec::new(),
            started: Instant::now(),
            finished: None,
            result: None,
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Session(_) => {}
            Event::Stage { name, state } => match state {
                StageState::Start => self.stages.push(StageRow { name, state }),
                StageState::Done => {
                    let short = stage_short(&name);
                    if let Some(s) = self
                        .stages
                        .iter_mut()
                        .rev()
                        .find(|s| stage_short(&s.name) == short)
                    {
                        s.state = state;
                    } else {
                        self.stages.push(StageRow { name, state });
                    }
                }
                StageState::Skip => self.stages.push(StageRow { name, state }),
            },
            Event::Device(d) => self.device = Some(d),
            Event::Precheck { done, total } => self.precheck = Some((done, total)),
            Event::Partition {
                name,
                size,
                sparse,
                index: _,
                total: _,
                state,
            } => {
                if let Some(p) = self.parts.iter_mut().find(|p| p.name == name) {
                    p.state = state;
                } else {
                    self.parts.push(PartRow {
                        name,
                        size,
                        sparse,
                        state,
                        written: 0,
                    });
                }
            }
            Event::PartitionProgress {
                name,
                written,
                size,
            } => {
                if let Some(p) = self.parts.iter_mut().find(|p| p.name == name) {
                    p.written = written;
                    p.size = size;
                }
                self.current = Some(Current {
                    label: name,
                    done: written,
                    total: size,
                });
            }
            Event::Progress { label, done, total } => {
                self.current = Some(Current { label, done, total });
            }
            Event::Overall { done, total } => {
                self.overall_done = done;
                self.overall_total = total;
            }
            Event::Log(msg) => self.push_log(msg),
            Event::Warn(msg) => self.push_log(format!("Warning: {msg}")),
            Event::Success { .. } => {}
            Event::Failure { message } => self.push_log(format!("Error: {message}")),
        }
    }

    fn push_log(&mut self, msg: String) {
        self.logs.push(msg);
        if self.logs.len() > 100 {
            self.logs.remove(0);
        }
    }

    fn finish(&mut self, result: Result<(), String>) {
        self.finished = Some(Instant::now());
        self.result = Some(result);
    }

    fn is_done(&self) -> bool {
        self.result.is_some()
    }

    fn speed_eta(&self) -> (f64, Option<u64>) {
        let elapsed = self
            .finished
            .unwrap_or_else(Instant::now)
            .duration_since(self.started);
        let secs = elapsed.as_secs_f64().max(0.001);
        let speed = self.overall_done as f64 / secs;
        let eta = if speed > 1.0 && self.overall_total >= self.overall_done {
            Some(((self.overall_total - self.overall_done) as f64 / speed) as u64)
        } else {
            None
        };
        (speed, eta)
    }
}

pub fn run_tui(args: BurnArgs, package: &Path) -> Result<()> {
    if !io::stdout().is_terminal() {
        let mut reporter = crate::progress::PlainReporter::new(args.verbose);
        return crate::protocol::dnl::run_with(args, package, &mut reporter);
    }

    let (tx, rx) = mpsc::channel();
    let pkg = package.to_path_buf();
    let options = options_text(&args);
    let mut app = App::new(package, options);

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let worker = std::thread::spawn(move || {
        let mut reporter = ChannelReporter { tx: tx.clone() };
        let result = crate::protocol::dnl::run_with(args, &pkg, &mut reporter);
        let _ = tx.send(UiMsg::Done(result.map_err(|e| format!("{e:#}"))));
    });

    let outcome = event_loop(&mut terminal, &mut app, &rx);
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
    match outcome {
        Ok(LoopExit::Aborted) => {
            println!("\nCancelled.");
            std::process::exit(130);
        }
        Ok(LoopExit::Finished) => {
            worker.join().map_err(|_| anyhow!("burn worker panicked"))?;
            Ok(())
        }
        Err(e) => {
            let _ = worker.join();
            Err(e)
        }
    }
}

fn options_text(args: &BurnArgs) -> String {
    let mut opts = Vec::new();
    opts.push(format!(
        "Erase flash: {}",
        if args.erase_flash == 1 { "full" } else { "off" }
    ));
    opts.push(format!(
        "Bootloader: {}",
        if args.erase_bootloader == 1 {
            "erase"
        } else {
            "keep"
        }
    ));
    opts.push(format!(
        "Reboot after burn: {}",
        if args.reboot == 1 { "yes" } else { "no" }
    ));
    if args.dry_run {
        opts.push("dry-run".into());
    }
    if !args.only.is_empty() {
        opts.push(format!("only={}", args.only.join(",")));
    }
    opts.join("  |  ")
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    rx: &Receiver<UiMsg>,
) -> Result<LoopExit> {
    let mut done_at: Option<Instant> = None;
    let mut last_ctrlc: Option<Instant> = None;
    loop {
        // Drain worker messages.
        loop {
            match rx.try_recv() {
                Ok(UiMsg::Event(e)) => {
                    if let Event::Success { .. } = &e {
                        app.finish(Ok(()));
                    }
                    app.handle(e);
                }
                Ok(UiMsg::Done(result)) => {
                    if !app.is_done() {
                        app.finish(result);
                    }
                    done_at = Some(Instant::now());
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if !app.is_done() {
                        app.finish(Err("burn worker ended unexpectedly".into()));
                    }
                    done_at = Some(Instant::now());
                    break;
                }
            }
        }

        terminal.draw(|f| draw(f, app))?;

        // Leave the final screen up briefly, or until a key is pressed.
        if app.is_done() {
            let elapsed = done_at.unwrap_or_else(Instant::now).elapsed();
            if elapsed > Duration::from_secs(4) {
                break;
            }
        }

        if event::poll(Duration::from_millis(100))?
            && let CEvent::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter => {
                    if app.is_done() {
                        break;
                    }
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if app.is_done() {
                        break;
                    }
                    let writing = !app.parts.is_empty() || app.overall_done > 0;
                    if !writing {
                        // Not flashing anything yet: quit immediately.
                        return Ok(LoopExit::Aborted);
                    }
                    let now = Instant::now();
                    if last_ctrlc
                        .map(|t| now.duration_since(t) <= Duration::from_secs(2))
                        .unwrap_or(false)
                    {
                        return Ok(LoopExit::Aborted);
                    }
                    last_ctrlc = Some(now);
                    app.push_log(
                        "Burn in progress: press Ctrl-C again to force exit (device may be left partially flashed)".into(),
                    );
                }
                _ => {}
            }
        }
    }
    match app.result.take() {
        Some(Err(e)) => Err(anyhow!(e)),
        _ => Ok(LoopExit::Finished),
    }
}

fn stage_short(name: &str) -> String {
    let s = if name.starts_with("Parse package") {
        "Parse package"
    } else if name.starts_with("Local SHA1") {
        "SHA1 check"
    } else if name.starts_with("Waiting for device") {
        "Wait device"
    } else if name.starts_with("Reboot to ROM USB") {
        "ROM USB"
    } else if name.starts_with("Download BL2E") {
        "BL2E (CBW)"
    } else if name.starts_with("Download BL2") {
        "BL2"
    } else if name.starts_with("Download SPL") {
        "SPL (CBW)"
    } else if name.starts_with("U-Boot fastboot") {
        "Fastboot"
    } else if name.starts_with("Download DTB") {
        "DTB"
    } else if name.starts_with("Initialize storage") {
        "Disk init"
    } else if name.starts_with("Write partitions") {
        "Partitions"
    } else if name.starts_with("Save settings") {
        "Save settings"
    } else {
        name
    };
    s.to_string()
}

fn fit_cell(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    let used = UnicodeWidthStr::width(out.as_str());
    out.push_str(&" ".repeat(width.saturating_sub(used)));
    out
}

fn draw(f: &mut Frame, app: &App) {
    let area = f.area();

    // Lay the stages out in a grid instead of one long wrapped line.
    let stage_cols = if area.width >= 110 {
        4
    } else if area.width >= 84 {
        3
    } else if area.width >= 52 {
        2
    } else {
        1
    };
    let stage_rows = app.stages.len().div_ceil(stage_cols);
    let expected_rows = 12usize.div_ceil(stage_cols);
    let stage_height = stage_rows.max(expected_rows).min(8) as u16;

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5),
            Constraint::Length(stage_height),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(6),
            Constraint::Length(4),
        ])
        .split(area);

    let header = Paragraph::new(vec![
        Line::from(vec![
            Span::styled("Package ", Style::default().fg(Color::DarkGray)),
            Span::styled(&app.package, Style::default().add_modifier(Modifier::BOLD)),
        ]),
        Line::from(vec![
            Span::styled("Device  ", Style::default().fg(Color::DarkGray)),
            Span::raw(app.device.clone().unwrap_or_else(|| "waiting...".into())),
        ]),
        Line::from(vec![
            Span::styled("Options ", Style::default().fg(Color::DarkGray)),
            Span::styled(&app.options, Style::default().fg(Color::Yellow)),
        ]),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title(Line::from(" amlburn - Amlogic DNL ")),
    );
    f.render_widget(header, chunks[0]);

    let inner_width = area.width as usize;
    let gap = 2usize;
    let cell_width = inner_width.saturating_sub(gap * (stage_cols - 1)) / stage_cols;
    let mut stage_lines = Vec::new();
    for row in 0..stage_rows {
        let mut spans = Vec::new();
        for col in 0..stage_cols {
            let idx = row * stage_cols + col;
            if idx >= app.stages.len() {
                break;
            }
            let s = &app.stages[idx];
            let (mark, color) = match s.state {
                StageState::Start => (">", Color::Yellow),
                StageState::Done => ("+", Color::Green),
                StageState::Skip => ("-", Color::DarkGray),
            };
            let text = format!("{mark} {}", stage_short(&s.name));
            spans.push(Span::styled(
                fit_cell(&text, cell_width),
                Style::default().fg(color),
            ));
            if col + 1 < stage_cols && idx + 1 < app.stages.len() {
                spans.push(Span::raw("  "));
            }
        }
        stage_lines.push(Line::from(spans));
    }
    let stages = Paragraph::new(stage_lines);
    f.render_widget(stages, chunks[1]);

    let ratio = if app.overall_total == 0 {
        0.0
    } else {
        (app.overall_done as f64 / app.overall_total as f64).min(1.0)
    };
    let gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title(" Overall "))
        .gauge_style(Style::default().fg(Color::Cyan).bg(Color::Black))
        .ratio(ratio)
        .label(format!(
            "{:.1}%  {} / {}",
            ratio * 100.0,
            format_bytes(app.overall_done),
            format_bytes(app.overall_total)
        ));
    f.render_widget(gauge, chunks[2]);

    let (speed, eta) = app.speed_eta();
    let current_text = if let Some(c) = &app.current {
        let pct = if c.total == 0 {
            0.0
        } else {
            (c.done as f64 / c.total as f64 * 100.0).min(100.0)
        };
        let eta_text = eta
            .map(|s| format!("{:02}:{:02}", s / 60, s % 60))
            .unwrap_or_else(|| "--:--".into());
        format!(
            "{}  {:.0}%  {} / {}   {:.1} MiB/s   ETA {}",
            c.label,
            pct,
            format_bytes(c.done),
            format_bytes(c.total),
            speed / 1024.0 / 1024.0,
            eta_text
        )
    } else if let Some((done, total)) = app.precheck {
        format!("SHA1 check  {}/{}", format_bytes(done), format_bytes(total))
    } else {
        "Waiting for device...".to_string()
    };
    let current = Paragraph::new(current_text)
        .block(Block::default().borders(Borders::ALL).title(" Current "));
    f.render_widget(current, chunks[3]);

    let rows: Vec<Row> = app
        .parts
        .iter()
        .map(|p| {
            let pct = p
                .written
                .checked_mul(100)
                .and_then(|v| v.checked_div(p.size))
                .unwrap_or(100) as u32;
            let state = match p.state {
                PartState::Start => format!("{pct}%"),
                PartState::Done => "OK".into(),
            };
            let color = match p.state {
                PartState::Start => Color::Yellow,
                PartState::Done => Color::Green,
            };
            Row::new(vec![
                p.name.clone(),
                format_bytes(p.size),
                if p.sparse { "sparse" } else { "normal" }.to_string(),
                state,
            ])
            .style(Style::default().fg(color))
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(18),
            Constraint::Length(12),
            Constraint::Length(8),
            Constraint::Length(8),
        ],
    )
    .header(
        Row::new(vec!["Partition", "Size", "Format", "Progress"])
            .style(Style::default().add_modifier(Modifier::BOLD)),
    )
    .block(Block::default().borders(Borders::ALL).title(" Partitions "));
    f.render_widget(table, chunks[4]);

    let log_lines: Vec<Line> = app
        .logs
        .iter()
        .rev()
        .take(4)
        .rev()
        .map(|l| Line::from(l.as_str()))
        .collect();
    let logs =
        Paragraph::new(log_lines).block(Block::default().borders(Borders::ALL).title(" Log "));
    f.render_widget(logs, chunks[5]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn draw_smoke() {
        let mut app = App::new(Path::new("/tmp/test.img"), "Erase flash: full".into());
        app.device = Some("00964011c7811e1b00000000".into());
        app.handle(Event::Stage {
            name: "Parse package".into(),
            state: StageState::Done,
        });
        app.handle(Event::Stage {
            name: "Write partitions".into(),
            state: StageState::Start,
        });
        app.handle(Event::Partition {
            name: "system_a".into(),
            size: 464_564_224,
            sparse: false,
            index: 1,
            total: 1,
            state: PartState::Start,
        });
        app.handle(Event::PartitionProgress {
            name: "system_a".into(),
            written: 123_456_789,
            size: 464_564_224,
        });
        app.handle(Event::Overall {
            done: 123_456_789,
            total: 464_564_224,
        });
        app.handle(Event::Log("Downloading_system_a".into()));

        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();
    }

    #[test]
    fn draw_stage_grid_preview() {
        let mut app = App::new(Path::new("/tmp/test.img"), "Erase flash: full".into());
        let stages = [
            "Parse package",
            "Local SHA1 check",
            "Waiting for device",
            "Reboot to ROM USB",
            "Download BL2",
            "Download SPL (CBW)",
            "Download BL2E (CBW)",
            "U-Boot fastboot",
            "Download DTB",
            "Initialize storage",
            "Write partitions",
            "Save settings",
        ];
        for (i, name) in stages.iter().enumerate() {
            app.handle(Event::Stage {
                name: (*name).to_string(),
                state: StageState::Start,
            });
            if i < 10 {
                app.handle(Event::Stage {
                    name: (*name).to_string(),
                    state: StageState::Done,
                });
            }
        }
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        if std::env::var_os("AML_TUI_PREVIEW").is_some() {
            let buf = terminal.backend().buffer();
            for y in 0..buf.area.height {
                let mut line = String::new();
                for x in 0..buf.area.width {
                    line.push_str(buf.cell((x, y)).map(|c| c.symbol()).unwrap_or(" "));
                }
                println!("{line}");
            }
        }
    }
}
