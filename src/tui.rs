//! `triskaidekaphile top`: every machine's load and every build on it, live,
//! in the manner of btop. `triskaidekaphile ps` prints the same once.
//!
//! The screen, top to bottom: a box per machine (a filled braille graph of
//! its busy cores over the last minutes with the Nix daemon's share drawn
//! brighter, a bar per core, memory and pressure), the builds across the
//! fleet, and the process tree of the selected build.

use std::time::{Duration, Instant, SystemTime};

use ratatui::DefaultTerminal;
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, Paragraph, Row, Table, TableState};

use crate::fleet::{Build, Builds, Fleet, Host, Stats};

const FRAME: Duration = Duration::from_millis(250);

// a palette near btop's default
const BORDER: Color = Color::Rgb(0x5c, 0x63, 0x70);
const TITLE: Color = Color::Rgb(0xee, 0xee, 0xee);
const DIM: Color = Color::Rgb(0x80, 0x80, 0x80);
const NIX: Color = Color::Rgb(0x7e, 0xba, 0xe4);
const BAD: Color = Color::Rgb(0xff, 0x55, 0x55);
const SELECT: Color = Color::Rgb(0x2a, 0x3b, 0x55);

/// Green to yellow to red as `x` goes 0 to 1.
fn heat(x: f32) -> Color {
    let x = x.clamp(0.0, 1.0);
    let (g, y, r) = ((0x50, 0xd0, 0x70), (0xe0, 0xc0, 0x40), (0xf0, 0x50, 0x50));
    let lerp = |a: (u8, u8, u8), b: (u8, u8, u8), t: f32| {
        let m = |p: u8, q: u8| (p as f32 + (q as f32 - p as f32) * t).round() as u8;
        Color::Rgb(m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
    };
    if x < 0.5 {
        lerp(g, y, x * 2.0)
    } else {
        lerp(y, r, (x - 0.5) * 2.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Cpu,
    Age,
    Host,
}

impl Sort {
    fn next(self) -> Sort {
        match self {
            Sort::Cpu => Sort::Age,
            Sort::Age => Sort::Host,
            Sort::Host => Sort::Cpu,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Sort::Cpu => "cpu",
            Sort::Age => "age",
            Sort::Host => "host",
        }
    }
}

struct App {
    sort: Sort,
    table: TableState,
    /// The selected build, kept across redraws as the list reorders.
    selected: Option<(String, u32)>,
}

/// One row of the builds table: the host's name with the build.
struct Item<'a> {
    host: &'a str,
    build: &'a Build,
}

fn items<'a>(hosts: &'a [Host], sort: Sort, now: SystemTime) -> Vec<Item<'a>> {
    let mut v: Vec<Item> = hosts
        .iter()
        .flat_map(|h| match &h.builds {
            Builds::Known(bs) => bs
                .iter()
                .map(|b| Item {
                    host: h.name(),
                    build: b,
                })
                .collect(),
            _ => Vec::new(),
        })
        .collect();
    match sort {
        Sort::Cpu => v.sort_by(|a, b| b.build.cpu_rate.total_cmp(&a.build.cpu_rate)),
        Sort::Age => v.sort_by_key(|i| std::cmp::Reverse(i.build.age(now))),
        Sort::Host => v.sort_by(|a, b| {
            a.host
                .cmp(b.host)
                .then(b.build.age(now).cmp(&a.build.age(now)))
        }),
    }
    v
}

fn key_of(i: &Item) -> (String, u32) {
    (i.host.to_string(), i.build.info.main_pid)
}

pub fn top(fleet: Fleet) -> std::io::Result<()> {
    let mut terminal = ratatui::init();
    let r = run(&mut terminal, &fleet);
    ratatui::restore();
    r
}

fn run(terminal: &mut DefaultTerminal, fleet: &Fleet) -> std::io::Result<()> {
    let mut app = App {
        sort: Sort::Cpu,
        table: TableState::default(),
        selected: None,
    };
    loop {
        let hosts = fleet.snapshot();
        let now = SystemTime::now();
        let list = items(&hosts, app.sort, now);
        // keep the selection on the same build
        let at = app
            .selected
            .as_ref()
            .and_then(|k| list.iter().position(|i| &key_of(i) == k))
            .or(if list.is_empty() { None } else { Some(0) });
        app.table.select(at);
        app.selected = at.map(|i| key_of(&list[i]));
        terminal.draw(|f| draw(f, &hosts, &list, &mut app, now))?;

        let deadline = Instant::now() + FRAME;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            if !event::poll(left)? {
                break;
            }
            let Event::Key(k) = event::read()? else {
                continue;
            };
            if k.kind != KeyEventKind::Press {
                continue;
            }
            let pos = app.table.selected();
            let step = |d: isize| {
                pos.map(|p| {
                    (p as isize + d).clamp(0, list.len().saturating_sub(1) as isize) as usize
                })
            };
            match k.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
                KeyCode::Char('s') => app.sort = app.sort.next(),
                KeyCode::Down | KeyCode::Char('j') => {
                    app.selected = step(1).map(|i| key_of(&list[i]))
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    app.selected = step(-1).map(|i| key_of(&list[i]))
                }
                KeyCode::Home | KeyCode::Char('g') => app.selected = list.first().map(key_of),
                KeyCode::End | KeyCode::Char('G') => app.selected = list.last().map(key_of),
                _ => continue,
            }
            break;
        }
    }
}

fn boxed(title: impl std::fmt::Display) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(BORDER))
        .title(Span::styled(
            format!(" {title} "),
            Style::new().fg(TITLE).bold(),
        ))
}

fn draw(f: &mut Frame, hosts: &[Host], list: &[Item], app: &mut App, now: SystemTime) {
    let area = f.area();
    let per_row = hosts.len().clamp(1, 3);
    let host_rows = hosts.len().div_ceil(per_row) as u16;
    let box_h: u16 = 10;
    // the builds table as tall as its rows, up to half the screen; the
    // selected build's processes get the rest
    let rows_h = (list.len() as u16 + 3).clamp(5, (area.height / 2).max(5));
    let [top, builds, procs, foot] = Layout::vertical([
        Constraint::Length((host_rows * box_h).min(area.height / 2)),
        Constraint::Length(rows_h),
        Constraint::Min(6),
        Constraint::Length(1),
    ])
    .areas(area);

    let rows = Layout::vertical(vec![
        Constraint::Ratio(1, host_rows.max(1) as u32);
        host_rows as usize
    ])
    .split(top);
    for (r, chunk) in hosts.chunks(per_row).enumerate() {
        let cols =
            Layout::horizontal(vec![Constraint::Ratio(1, per_row as u32); per_row]).split(rows[r]);
        for (c, h) in chunk.iter().enumerate() {
            draw_host(f, cols[c], h);
        }
    }
    draw_builds(f, builds, list, app, now);
    let sel = app.table.selected().and_then(|i| list.get(i));
    draw_processes(f, procs, sel);
    draw_footer(f, foot, hosts, list, app);
}

fn draw_host(f: &mut Frame, area: Rect, h: &Host) {
    let mut title = h.name().to_string();
    if h.target.spare {
        title.push_str(" (spare)");
    }
    if let Some(s) = &h.stats {
        title.push_str(&format!(" · {}c", s.cores()));
    }
    let block = boxed(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height < 3 || inner.width < 10 {
        return;
    }
    let Some(s) = &h.stats else {
        let msg = match (&h.builds, &h.error) {
            (Builds::Away { why }, _) => format!("away · {why}"),
            (_, Some(e)) => e.clone(),
            _ => "connecting…".into(),
        };
        f.render_widget(
            Paragraph::new(Span::styled(msg, Style::new().fg(DIM))),
            inner,
        );
        return;
    };
    let [graph, cores, mem] = Layout::vertical([
        Constraint::Min(2),
        Constraint::Length(1),
        Constraint::Length(2),
    ])
    .areas(inner);

    let n = s.cores() as f32;
    let busy: Vec<f32> = h.history.iter().map(|(b, _)| b / n).collect();
    let nix: Vec<f32> = h.history.iter().map(|(_, x)| x / n).collect();
    f.render_widget(
        Paragraph::new(area_graph(&busy, &nix, graph.width, graph.height)),
        graph,
    );
    let label = format!(" {:>3.0}% · nix {:.1}c ", s.busy / n * 100.0, s.nix);
    let lw = label.chars().count() as u16;
    if graph.width > lw + 2 {
        let at = Rect::new(graph.x + graph.width - lw, graph.y, lw, 1);
        f.render_widget(
            Paragraph::new(Span::styled(label, Style::new().fg(TITLE).bold())),
            at,
        );
    }

    f.render_widget(Paragraph::new(core_bars(s, cores.width)), cores);

    let used = s.mem_used_mb as f32 / s.mem_total_mb.max(1) as f32;
    let text = format!(
        " {:.1}/{:.0}G",
        s.mem_used_mb as f32 / 1024.0,
        s.mem_total_mb as f32 / 1024.0
    );
    let bar_w = mem.width.saturating_sub(text.chars().count() as u16 + 4);
    let mem_line = Line::from(vec![
        Span::styled("mem ", Style::new().fg(DIM)),
        meter(used, bar_w),
        Span::raw(text),
    ]);
    let psi = |name: &str, v: f32| {
        vec![
            Span::styled(format!("{name} "), Style::new().fg(DIM)),
            Span::styled(format!("{v:>4.1}% "), Style::new().fg(heat(v / 50.0))),
        ]
    };
    let mut pressure = vec![Span::styled("pressure ", Style::new().fg(DIM))];
    pressure.extend(psi("cpu", s.psi[0]));
    pressure.extend(psi("io", s.psi[1]));
    pressure.extend(psi("mem", s.psi[2]));
    f.render_widget(Paragraph::new(vec![mem_line, Line::from(pressure)]), mem);
}

/// A bar of `width` cells filled to `x` (0 to 1), in eighths.
fn meter(x: f32, width: u16) -> Span<'static> {
    const PARTS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let x = x.clamp(0.0, 1.0);
    let eighths = (x * width as f32 * 8.0).round() as usize;
    let mut s: String = "█".repeat(eighths / 8);
    if !eighths.is_multiple_of(8) {
        s.push(PARTS[eighths % 8]);
    }
    let pad = (width as usize).saturating_sub(s.chars().count());
    s.push_str(&"·".repeat(pad));
    Span::styled(s, Style::new().fg(heat(x)))
}

/// One cell per core, its height its load; past the width, cores share a
/// cell and the cell shows their mean.
fn core_bars(s: &Stats, width: u16) -> Line<'static> {
    const LEVELS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let w = (width as usize).saturating_sub(6).max(1);
    let per = s.per_cpu.len().div_ceil(w).max(1);
    let mut spans = vec![Span::styled("cores ", Style::new().fg(DIM))];
    for group in s.per_cpu.chunks(per) {
        let v = group.iter().sum::<f32>() / group.len() as f32;
        let level = (v * 8.0).round().clamp(0.0, 8.0) as usize;
        // an idle core still shows, as a dim floor
        let (ch, fg) = if level == 0 {
            ('▁', BORDER)
        } else {
            (LEVELS[level], heat(v))
        };
        spans.push(Span::styled(
            ch.to_string(),
            Style::new().fg(fg).bg(Color::Rgb(0x20, 0x20, 0x20)),
        ));
    }
    Line::from(spans)
}

/// A filled braille area graph, newest on the right, two samples per cell
/// and four dots of height per row. Rows are coloured by height; dots under
/// the Nix daemon's share are drawn in its colour.
fn area_graph(busy: &[f32], nix: &[f32], width: u16, height: u16) -> Vec<Line<'static>> {
    let (w, h) = (width as usize, height as usize);
    let samples = w * 2;
    let take = |v: &[f32]| -> Vec<f32> {
        let mut out = vec![0.0; samples.saturating_sub(v.len())];
        out.extend(v.iter().skip(v.len().saturating_sub(samples)).copied());
        out
    };
    let (busy, nix) = (take(busy), take(nix));
    let dots = |x: f32| (x.clamp(0.0, 1.0) * (h * 4) as f32).round() as usize;
    // left column dots top to bottom, then the right column's
    const LEFT: [u32; 4] = [0x01, 0x02, 0x04, 0x40];
    const RIGHT: [u32; 4] = [0x08, 0x10, 0x20, 0x80];
    (0..h)
        .map(|row| {
            // dots counted from the bottom: this row holds levels lo..lo+4
            let lo = (h - 1 - row) * 4;
            let spans = (0..w)
                .map(|col| {
                    let mut bits = 0u32;
                    let mut nix_here = false;
                    for (side, mask) in [(0, LEFT), (1, RIGHT)] {
                        let i = col * 2 + side;
                        let (b, n) = (dots(busy[i]), dots(nix[i]));
                        for (k, m) in mask.iter().enumerate() {
                            let level = lo + (3 - k); // k = 0 is the top dot
                            if level < b {
                                bits |= m;
                                if level < n {
                                    nix_here = true;
                                }
                            }
                        }
                    }
                    let ch = char::from_u32(0x2800 + bits).unwrap_or(' ');
                    let color = if nix_here {
                        NIX
                    } else {
                        heat((h - row) as f32 / h as f32)
                    };
                    Span::styled(ch.to_string(), Style::new().fg(color))
                })
                .collect::<Vec<_>>();
            Line::from(spans)
        })
        .collect()
}

fn hms(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn bytes(b: Option<u64>) -> String {
    match b {
        None => "-".into(),
        Some(b) if b >= 1 << 30 => format!("{:.1}G", b as f64 / (1u64 << 30) as f64),
        Some(b) if b >= 1 << 20 => format!("{:.0}M", b as f64 / (1u64 << 20) as f64),
        Some(b) => format!("{:.0}K", b as f64 / 1024.0),
    }
}

/// argv without store hashes: `/nix/store/<hash>-gcc-14/bin/g++` reads as
/// `gcc-14/bin/g++`.
pub fn short_argv(argv: &[String]) -> String {
    let mut out = String::new();
    for (i, a) in argv.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let mut rest = a.as_str();
        while let Some(at) = rest.find("/nix/store/") {
            out.push_str(&rest[..at]);
            let tail = &rest[at + "/nix/store/".len()..];
            match tail.get(..33) {
                Some(h)
                    if h.ends_with('-') && h[..32].bytes().all(|c| c.is_ascii_alphanumeric()) =>
                {
                    rest = &tail[33..];
                }
                _ => {
                    out.push_str("/nix/store/");
                    rest = tail;
                }
            }
        }
        out.push_str(rest);
    }
    out
}

fn draw_builds(f: &mut Frame, area: Rect, list: &[Item], app: &mut App, now: SystemTime) {
    let block = boxed(format!(
        "builds · {} · sort {}",
        list.len(),
        app.sort.label()
    ));
    if list.is_empty() {
        let inner = block.inner(area);
        f.render_widget(block, area);
        f.render_widget(
            Paragraph::new(Span::styled("nothing building", Style::new().fg(DIM))),
            inner,
        );
        return;
    }
    let header = Row::new([
        "host",
        "derivation",
        "age",
        "cpu",
        "cpu time",
        "mem",
        "doing",
    ])
    .style(Style::new().fg(DIM).add_modifier(Modifier::BOLD));
    let rows = list.iter().map(|i| {
        let b = i.build;
        let wedged = b.wedged(now);
        let doing = if wedged {
            Span::styled(
                "wedged: no live process (see docs/explanation/executors.md)",
                Style::new().fg(BAD),
            )
        } else {
            Span::raw(b.doing().map(|p| short_argv(&p.argv)).unwrap_or_default())
        };
        let cores = b.cpu_rate;
        Row::new(vec![
            Cell::from(Span::styled(i.host.to_string(), Style::new().fg(NIX))),
            Cell::from(b.info.derivation.name().to_string()).style(Style::new().fg(TITLE)),
            Cell::from(hms(b.age(now))),
            Cell::from(Span::styled(
                format!("{:>5.0}%", cores * 100.0),
                Style::new().fg(heat(cores / 8.0)),
            )),
            Cell::from(b.info.cpu.map(hms).unwrap_or_else(|| "-".into())),
            Cell::from(bytes(b.rss())),
            Cell::from(doing),
        ])
    });
    let table = Table::new(
        rows,
        [
            Constraint::Length(10),
            Constraint::Percentage(30),
            Constraint::Length(8),
            Constraint::Length(7),
            Constraint::Length(9),
            Constraint::Length(6),
            Constraint::Fill(1),
        ],
    )
    .header(header)
    .block(block)
    .row_highlight_style(Style::new().bg(SELECT));
    f.render_stateful_widget(table, area, &mut app.table);
}

fn draw_processes(f: &mut Frame, area: Rect, sel: Option<&Item>) {
    let Some(i) = sel else {
        f.render_widget(boxed("processes"), area);
        return;
    };
    let b = i.build;
    let title = format!(
        "{} on {} · {} · worker {}",
        b.info.derivation.name(),
        i.host,
        b.info.user.label(),
        b.info.nix_pid
    );
    let rows = b.info.tree().into_iter().map(|(depth, p)| {
        let rate = b.process_rates.get(&p.pid).copied().unwrap_or(0.0);
        let indent = if depth == 0 {
            String::new()
        } else {
            format!("{}└─ ", "   ".repeat(depth - 1))
        };
        Row::new(vec![
            Cell::from(p.pid.to_string()).style(Style::new().fg(DIM)),
            Cell::from(Span::styled(
                format!("{:>5.0}%", rate * 100.0),
                Style::new().fg(heat(rate)),
            )),
            Cell::from(bytes(p.rss)),
            Cell::from(Line::from(vec![
                Span::styled(indent, Style::new().fg(BORDER)),
                Span::raw(short_argv(&p.argv)),
            ])),
        ])
    });
    let table = Table::new(
        rows,
        [
            Constraint::Length(8),
            Constraint::Length(7),
            Constraint::Length(6),
            Constraint::Fill(1),
        ],
    )
    .header(Row::new(["pid", "cpu", "mem", "command"]).style(Style::new().fg(DIM).bold()))
    .block(boxed(title));
    f.render_widget(table, area);
}

fn draw_footer(f: &mut Frame, area: Rect, hosts: &[Host], list: &[Item], app: &App) {
    let busy: f32 = hosts
        .iter()
        .filter_map(|h| h.stats.as_ref())
        .map(|s| s.busy)
        .sum();
    let cores: usize = hosts
        .iter()
        .filter_map(|h| h.stats.as_ref())
        .map(|s| s.cores())
        .sum();
    let nix: f32 = hosts
        .iter()
        .filter_map(|h| h.stats.as_ref())
        .map(|s| s.nix)
        .sum();
    let wedged = list
        .iter()
        .filter(|i| i.build.wedged(SystemTime::now()))
        .count();
    let mut spans = vec![
        Span::styled(
            format!(" {busy:.1}/{cores} cores busy "),
            Style::new().fg(TITLE),
        ),
        Span::styled(format!("· nix {nix:.1} "), Style::new().fg(NIX)),
    ];
    if wedged > 0 {
        spans.push(Span::styled(
            format!("· {wedged} wedged "),
            Style::new().fg(BAD).bold(),
        ));
    }
    for h in hosts {
        if let Builds::Unsupported { daemon } = &h.builds {
            spans.push(Span::styled(
                format!("· {}: Nix {daemon} can't list builds ", h.name()),
                Style::new().fg(DIM),
            ));
        } else if let Some(e) = &h.error {
            spans.push(Span::styled(
                format!("· {}: {e} ", h.name()),
                Style::new().fg(BAD),
            ));
        }
    }
    spans.push(Span::styled(
        format!("· ↑↓ select · s sort ({}) · q quit", app.sort.label()),
        Style::new().fg(DIM),
    ));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// How long `ps` waits for every machine to answer. Not ssh's 10 s connect
/// timeout: a machine that is off is normal in a pool, and every `ps` would
/// wait on it.
pub const PS_WAIT: Duration = Duration::from_secs(3);

/// The terminal's width when printing to one; piped output is left whole,
/// as with ps(1).
pub fn terminal_width() -> Option<usize> {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return None;
    }
    ratatui::crossterm::terminal::size()
        .ok()
        .map(|(w, _)| w as usize)
}

/// `line` cut to `width` characters, the cut marked.
fn fit(line: String, width: Option<usize>) -> String {
    match width {
        Some(w) if line.chars().count() > w => {
            let mut s: String = line.chars().take(w.saturating_sub(1)).collect();
            s.push('…');
            s
        }
        _ => line,
    }
}

/// `triskaidekaphile ps`: the builds on every machine, once, as a tree.
pub fn ps(hosts: &[Host], now: SystemTime, width: Option<usize>) -> String {
    let mut out = String::new();
    for h in hosts {
        let load = h
            .stats
            .as_ref()
            .map(|s| format!("{:.1}/{} cores busy, nix {:.1}", s.busy, s.cores(), s.nix))
            .unwrap_or_default();
        out.push_str(format!("{} {load}", h.name()).trim_end());
        out.push('\n');
        match &h.builds {
            Builds::Pending => {
                let why = h
                    .error
                    .clone()
                    .map(|e| format!("({e})"))
                    .unwrap_or_else(|| format!("away (no answer in {} s)", PS_WAIT.as_secs()));
                out.push_str(&format!("  {why}\n"));
            }
            Builds::Away { why } => {
                out.push_str(&fit(format!("  away ({why})"), width));
                out.push('\n');
            }
            Builds::Unsupported { daemon } => {
                out.push_str(&format!(
                    "  (Nix {daemon} can't list its builds: that takes Determinate Nix)\n"
                ));
            }
            Builds::Known(bs) if bs.is_empty() => out.push_str("  nothing building\n"),
            Builds::Known(bs) => {
                out.push_str(&format!(
                    "  {:<8} {:>6} {:>9} {:>6}  {}\n",
                    "PID", "CPU", "CPU TIME", "MEM", "DERIVATION / COMMAND"
                ));
                for b in bs {
                    let wedged = if b.wedged(now) { "  WEDGED" } else { "" };
                    out.push_str(&format!(
                        "  {:<8} {:>5.0}% {:>9} {:>6}  {} ({}){wedged}\n",
                        b.info.main_pid,
                        b.cpu_rate * 100.0,
                        b.info.cpu.map(hms).unwrap_or_else(|| "-".into()),
                        bytes(b.rss()),
                        b.info.derivation.name(),
                        hms(b.age(now)),
                    ));
                    for (depth, p) in b.info.tree() {
                        let rate = b.process_rates.get(&p.pid).copied().unwrap_or(0.0);
                        let line = format!(
                            "  {:<8} {:>5.0}% {:>9} {:>6}  {}└─ {}",
                            p.pid,
                            rate * 100.0,
                            "",
                            bytes(p.rss),
                            "   ".repeat(depth),
                            short_argv(&p.argv)
                        );
                        out.push_str(&fit(line, width));
                        out.push('\n');
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole screen on fake data, drawn to a test terminal: the
    /// layout holds together, and `cargo test screen -- --nocapture` shows
    /// it.
    #[test]
    fn screen() {
        use crate::fleet::{Host, Target};
        use ratatui::backend::TestBackend;

        let sample = include_str!("../tests/data/active-builds.json");
        let builds = crate::worker::active::parse(sample).unwrap();
        let now = builds[0].started + Duration::from_secs(95);
        let stats = |n: usize, busy: f32| Stats {
            per_cpu: (0..n).map(|i| (i as f32 * 0.37 + busy) % 1.0).collect(),
            busy: busy * n as f32,
            nix: busy * n as f32 * 0.8,
            mem_total_mb: 32000,
            mem_used_mb: 21000,
            psi: [3.2, 41.0, 0.0],
        };
        let mut luna = Host::new(Target::new("daemon", false));
        luna.hostname = Some("luna".into());
        luna.stats = Some(stats(8, 0.6));
        luna.history = (0..300)
            .map(|i| {
                (
                    4.0 + 3.5 * ((i as f32) / 20.0).sin(),
                    3.0 + 3.0 * ((i as f32) / 20.0).sin(),
                )
            })
            .collect();
        luna.builds = Builds::Known(
            builds
                .into_iter()
                .map(|info| Build {
                    cpu_rate: 1.97,
                    process_rates: info.processes.iter().map(|p| (p.pid, 0.98)).collect(),
                    info,
                })
                .collect(),
        );
        let mut callisto = Host::new(Target::new("ssh-ng://callisto.example", false));
        callisto.stats = Some(stats(8, 0.05));
        callisto.history = (0..100).map(|_| (0.3, 0.0)).collect();
        callisto.builds = Builds::Known(Vec::new());
        let mut saturn = Host::new(Target::new("ssh-ng://saturn.example", true));
        saturn.builds = Builds::Away {
            why: "ssh: connect to host saturn.example port 22: Connection timed out".into(),
        };
        let hosts = vec![luna, callisto, saturn];

        let mut terminal = ratatui::Terminal::new(TestBackend::new(140, 42)).unwrap();
        let mut app = App {
            sort: Sort::Cpu,
            table: TableState::default(),
            selected: None,
        };
        let list = items(&hosts, app.sort, now);
        app.table.select(Some(0));
        terminal
            .draw(|f| draw(f, &hosts, &list, &mut app, now))
            .unwrap();
        let buf = terminal.backend().buffer();
        let text: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        println!("{text}");
        assert!(text.contains("builds · 1 · sort cpu"));
        assert!(text.contains("tk-top-sample-1796985949"));
        assert!(text.contains("saturn (spare)"));
        assert!(text.contains("away · ssh: connect"));
        assert!(text.contains("sleep 40"));
        // away is how a pool is, not a fault: nothing about it in red
        let footer = buf.area.height - 1;
        let footer: String = (0..buf.area.width)
            .map(|x| buf[(x, footer)].symbol())
            .collect();
        assert!(!footer.contains("saturn"), "{footer}");

        let printed = ps(&hosts, now, Some(60));
        assert!(
            printed.contains("saturn (spare)\n  away (ssh: connect to host saturn.example port…\n")
                || printed.contains("saturn\n  away (ssh: connect"),
            "{printed}"
        );
    }

    #[test]
    fn store_hashes_go_from_argv() {
        let argv = vec![
            "/nix/store/0v2jfvx71l1zn14l97pznvbqnhiq3pyd-gcc-14.3.0/bin/g++".to_string(),
            "-I/nix/store/0v2jfvx71l1zn14l97pznvbqnhiq3pyd-zlib-1.3/include".to_string(),
            "/nix/store/short".to_string(),
        ];
        assert_eq!(
            short_argv(&argv),
            "gcc-14.3.0/bin/g++ -Izlib-1.3/include /nix/store/short"
        );
    }

    #[test]
    fn graph_fills_from_the_bottom() {
        // one cell wide, one row high: full on both samples is all 8 dots
        let full = area_graph(&[1.0, 1.0], &[0.0, 0.0], 1, 1);
        assert_eq!(full[0].spans[0].content, "\u{28ff}");
        // half on the left sample only: the bottom two left dots
        let half = area_graph(&[0.5, 0.0], &[0.0, 0.0], 1, 1);
        assert_eq!(
            half[0].spans[0].content,
            char::from_u32(0x2800 + 0x04 + 0x40).unwrap().to_string()
        );
    }

    #[test]
    fn meter_fills_in_eighths() {
        assert_eq!(meter(0.5, 4).content, "██··");
        assert_eq!(meter(1.0, 2).content, "██");
        assert_eq!(meter(0.0, 2).content, "··");
        assert_eq!(meter(0.3, 2).content, "▋·");
    }

    #[test]
    fn fit_cuts_to_the_terminal() {
        assert_eq!(fit("rustc --crate-name x".into(), Some(8)), "rustc -…");
        assert_eq!(fit("rustc".into(), Some(8)), "rustc");
        assert_eq!(
            fit("rustc --crate-name x".into(), None),
            "rustc --crate-name x"
        );
    }
}
