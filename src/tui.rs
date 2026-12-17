use crate::discover::{run_scan, ScanOptions};
use crate::model::{ProcessRole, SafetyVerdict, ScanReport, WorktreeInfo};
use crate::output::{format_age, format_bytes, truncate};
use crate::reap::{reap_worktrees, stop_worktree_processes};
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Terminal;
use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortMode {
    Status,
    Disk,
    Ram,
    Age,
}

impl SortMode {
    fn next(self) -> Self {
        match self {
            SortMode::Status => SortMode::Disk,
            SortMode::Disk => SortMode::Ram,
            SortMode::Ram => SortMode::Age,
            SortMode::Age => SortMode::Status,
        }
    }

    fn label(self) -> &'static str {
        match self {
            SortMode::Status => "status",
            SortMode::Disk => "disk",
            SortMode::Ram => "ram",
            SortMode::Age => "age",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfirmAction {
    KillDevProcesses,
    ReapWorktrees,
}

struct App {
    opts: ScanOptions,
    report: ScanReport,
    table_state: TableState,
    selected: HashSet<PathBuf>,
    sort: SortMode,
    show_main: bool,
    filter: String,
    filtering: bool,
    confirm: Option<ConfirmAction>,
    status_msg: String,
}

impl App {
    fn new(opts: ScanOptions, report: ScanReport) -> Self {
        let mut table_state = TableState::default();
        if !report.worktrees.is_empty() {
            table_state.select(Some(0));
        }
        Self {
            opts,
            report,
            table_state,
            selected: HashSet::new(),
            sort: SortMode::Status,
            show_main: false,
            filter: String::new(),
            filtering: false,
            confirm: None,
            status_msg: "Space: select · a: select safe · x: kill dev procs · d: reap · s: sort · /: filter · r: rescan · q: quit".to_string(),
        }
    }

    fn visible_indices(&self) -> Vec<usize> {
        let q = self.filter.trim().to_lowercase();
        let mut idxs: Vec<usize> = self
            .report
            .worktrees
            .iter()
            .enumerate()
            .filter(|(_, wt)| self.show_main || !wt.is_main)
            .filter(|(_, wt)| {
                if q.is_empty() {
                    return true;
                }
                wt.repo_name.to_lowercase().contains(&q)
                    || wt.branch_or_head().to_lowercase().contains(&q)
                    || wt.path.to_string_lossy().to_lowercase().contains(&q)
                    || wt.verdict.label().to_lowercase().contains(&q)
                    || wt.harness.label().contains(&q)
            })
            .map(|(i, _)| i)
            .collect();

        idxs.sort_by(|&ai, &bi| {
            let a = &self.report.worktrees[ai];
            let b = &self.report.worktrees[bi];
            match self.sort {
                SortMode::Status => a
                    .verdict
                    .sort_rank()
                    .cmp(&b.verdict.sort_rank())
                    .then_with(|| b.size_bytes.unwrap_or(0).cmp(&a.size_bytes.unwrap_or(0))),
                SortMode::Disk => b.size_bytes.unwrap_or(0).cmp(&a.size_bytes.unwrap_or(0)),
                SortMode::Ram => b.total_rss_bytes().cmp(&a.total_rss_bytes()),
                SortMode::Age => b
                    .last_modified_secs_ago
                    .unwrap_or(0)
                    .cmp(&a.last_modified_secs_ago.unwrap_or(0)),
            }
        });
        idxs
    }

    fn current_worktree<'a>(&'a self, visible: &[usize]) -> Option<&'a WorktreeInfo> {
        let sel = self.table_state.selected()?;
        let idx = *visible.get(sel)?;
        self.report.worktrees.get(idx)
    }

    fn action_targets<'a>(&'a self, visible: &[usize]) -> Vec<&'a WorktreeInfo> {
        if !self.selected.is_empty() {
            self.report
                .worktrees
                .iter()
                .filter(|w| self.selected.contains(&w.path))
                .collect()
        } else if let Some(cur) = self.current_worktree(visible) {
            vec![cur]
        } else {
            Vec::new()
        }
    }

    fn rescan(&mut self) {
        self.status_msg = "Rescanning...".to_string();
        self.report = run_scan(&self.opts);
        let valid: HashSet<PathBuf> = self
            .report
            .worktrees
            .iter()
            .map(|w| w.path.clone())
            .collect();
        self.selected.retain(|p| valid.contains(p));
        let vis_len = self.visible_indices().len();
        if vis_len == 0 {
            self.table_state.select(None);
        } else {
            let cur = self.table_state.selected().unwrap_or(0).min(vis_len - 1);
            self.table_state.select(Some(cur));
        }
        self.status_msg = format!(
            "Rescanned in {}ms ({} safe to reap, {})",
            self.report.duration_ms,
            self.report.reapable_count(),
            format_bytes(self.report.reclaimable_bytes())
        );
    }
}

pub fn run_tui(opts: ScanOptions, initial_report: ScanReport) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(opts, initial_report);
    let result = event_loop(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> Result<()> {
    loop {
        let visible = app.visible_indices();
        if visible.is_empty() {
            app.table_state.select(None);
        } else if app.table_state.selected().is_none() {
            app.table_state.select(Some(0));
        } else if let Some(s) = app.table_state.selected() {
            if s >= visible.len() {
                app.table_state.select(Some(visible.len() - 1));
            }
        }

        terminal.draw(|f| draw_ui(f, app, &visible))?;

        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        // Ctrl+C always exits cleanly
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Ok(());
        }

        // Handle confirmation modal first
        if let Some(action) = app.confirm {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    app.confirm = None;
                    let targets = app.action_targets(&visible);
                    match action {
                        ConfirmAction::KillDevProcesses => {
                            let mut killed = 0usize;
                            for wt in &targets {
                                let res = stop_worktree_processes(wt, false, false, 1500);
                                killed += res.into_iter().filter(|(_, _, ok)| *ok).count();
                            }
                            app.rescan();
                            app.status_msg = format!("Stopped {killed} dev-stack process(es).");
                        }
                        ConfirmAction::ReapWorktrees => {
                            let safe_targets: Vec<&WorktreeInfo> = targets
                                .into_iter()
                                .filter(|w| !w.is_main && w.verdict.is_safely_reapable())
                                .collect();
                            let outcomes =
                                reap_worktrees(&safe_targets, true, false, false, false);
                            let freed: u64 = outcomes.iter().map(|o| o.bytes_freed).sum();
                            let removed = outcomes.iter().filter(|o| o.removed).count();
                            let failed = outcomes.iter().filter(|o| o.error.is_some()).count();
                            app.selected.clear();
                            app.rescan();
                            app.status_msg = format!(
                                "Reaped {removed} worktree(s), freed {}{}",
                                format_bytes(freed),
                                if failed > 0 {
                                    format!(" ({failed} failed)")
                                } else {
                                    String::new()
                                }
                            );
                        }
                    }
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    app.confirm = None;
                    app.status_msg = "Cancelled.".to_string();
                }
                _ => {}
            }
            continue;
        }

        // Handle filter typing mode
        if app.filtering {
            match key.code {
                KeyCode::Esc => {
                    app.filtering = false;
                    app.filter.clear();
                }
                KeyCode::Enter => {
                    app.filtering = false;
                }
                KeyCode::Backspace => {
                    app.filter.pop();
                }
                KeyCode::Char(c) => {
                    app.filter.push(c);
                }
                _ => {}
            }
            continue;
        }

        match key.code {
            KeyCode::Char('q') => return Ok(()),
            KeyCode::Down | KeyCode::Char('j') => {
                if !visible.is_empty() {
                    let next = app
                        .table_state
                        .selected()
                        .map(|i| (i + 1).min(visible.len() - 1))
                        .unwrap_or(0);
                    app.table_state.select(Some(next));
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if !visible.is_empty() {
                    let prev = app
                        .table_state
                        .selected()
                        .map(|i| i.saturating_sub(1))
                        .unwrap_or(0);
                    app.table_state.select(Some(prev));
                }
            }
            KeyCode::Char(' ') => {
                if let Some(wt) = app.current_worktree(&visible) {
                    if !wt.is_main {
                        let p = wt.path.clone();
                        if !app.selected.remove(&p) {
                            app.selected.insert(p);
                        }
                    }
                }
            }
            KeyCode::Char('a') => {
                let safe_paths: Vec<PathBuf> = visible
                    .iter()
                    .map(|&i| &app.report.worktrees[i])
                    .filter(|w| w.verdict.is_safely_reapable())
                    .map(|w| w.path.clone())
                    .collect();
                let all_selected = !safe_paths.is_empty()
                    && safe_paths.iter().all(|p| app.selected.contains(p));
                if all_selected {
                    for p in safe_paths {
                        app.selected.remove(&p);
                    }
                } else {
                    for p in safe_paths {
                        app.selected.insert(p);
                    }
                }
                app.status_msg = format!("{} worktree(s) selected.", app.selected.len());
            }
            KeyCode::Char('s') => {
                app.sort = app.sort.next();
                app.status_msg = format!("Sorted by {}.", app.sort.label());
            }
            KeyCode::Char('m') => {
                app.show_main = !app.show_main;
                app.status_msg = if app.show_main {
                    "Showing main checkouts.".to_string()
                } else {
                    "Hiding main checkouts.".to_string()
                };
            }
            KeyCode::Char('/') => {
                app.filtering = true;
            }
            KeyCode::Char('r') => {
                app.rescan();
            }
            KeyCode::Char('x') => {
                let targets = app.action_targets(&visible);
                let proc_count: usize = targets.iter().map(|w| w.dev_processes().len()).sum();
                if proc_count == 0 {
                    app.status_msg = "No dev-stack processes running in selected worktree(s).".to_string();
                } else {
                    app.confirm = Some(ConfirmAction::KillDevProcesses);
                }
            }
            KeyCode::Char('d') => {
                let targets = app.action_targets(&visible);
                let safe_count = targets
                    .iter()
                    .filter(|w| !w.is_main && w.verdict.is_safely_reapable())
                    .count();
                if safe_count == 0 {
                    app.status_msg = "Selected worktree(s) are protected (ACTIVE / DIRTY / UNPUSHED / MAIN).".to_string();
                } else {
                    app.confirm = Some(ConfirmAction::ReapWorktrees);
                }
            }
            _ => {}
        }
    }
}

fn verdict_color(v: SafetyVerdict) -> Color {
    match v {
        SafetyVerdict::ReapableMerged => Color::Green,
        SafetyVerdict::ReapableClean => Color::Cyan,
        SafetyVerdict::Orphan => Color::Magenta,
        SafetyVerdict::Dirty | SafetyVerdict::Unpushed => Color::Yellow,
        SafetyVerdict::Active => Color::Blue,
        SafetyVerdict::Main => Color::DarkGray,
    }
}

fn draw_ui(f: &mut ratatui::Frame, app: &mut App, visible: &[usize]) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(10),
            Constraint::Length(2),
        ])
        .split(f.area());

    // 1. Header summary bar
    let disk_str = app
        .report
        .disk
        .as_ref()
        .map(|d| format!("{:.1}% used ({} free)", d.used_pct, format_bytes(d.available_bytes)))
        .unwrap_or_else(|| "n/a".into());
    let header_line = Line::from(vec![
        Span::styled(
            " wt-reap ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  Worktrees: "),
        Span::styled(
            format_bytes(app.report.total_worktree_bytes()),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw("  |  Safe to reap: "),
        Span::styled(
            format!(
                "{} ({})",
                app.report.reapable_count(),
                format_bytes(app.report.reclaimable_bytes())
            ),
            Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  |  Orphan procs: "),
        Span::styled(
            format!(
                "{} ({})",
                app.report.orphan_dev_process_count(),
                format_bytes(app.report.orphan_dev_rss_bytes())
            ),
            Style::default().fg(Color::Yellow),
        ),
        Span::raw(format!("  |  Disk: {disk_str}  |  Sort: {}", app.sort.label())),
    ]);
    let header = Paragraph::new(header_line).block(Block::default().borders(Borders::ALL));
    f.render_widget(header, chunks[0]);

    // 2. Main worktrees table
    let header_cells = ["", "STATUS", "HARNESS", "REPO", "BRANCH", "DISK", "AGE", "PROCS", "PR"]
        .into_iter()
        .map(|h| Cell::from(h).style(Style::default().add_modifier(Modifier::BOLD)));
    let table_header = Row::new(header_cells).height(1);

    let rows: Vec<Row> = visible
        .iter()
        .map(|&idx| {
            let wt = &app.report.worktrees[idx];
            let mark = if app.selected.contains(&wt.path) {
                "[x]"
            } else {
                "[ ]"
            };
            let pr_str = wt
                .pr
                .as_ref()
                .map(|p| format!("#{} {}", p.number, p.state.label()))
                .unwrap_or_else(|| "-".to_string());
            let proc_str = if wt.processes.is_empty() {
                "-".to_string()
            } else {
                format!("{} ({})", wt.processes.len(), format_bytes(wt.total_rss_bytes()))
            };
            Row::new(vec![
                Cell::from(mark),
                Cell::from(wt.verdict.label()).style(Style::default().fg(verdict_color(wt.verdict))),
                Cell::from(wt.harness.label()),
                Cell::from(truncate(&wt.repo_name, 16)),
                Cell::from(truncate(&wt.branch_or_head(), 34)),
                Cell::from(wt.size_bytes.map(format_bytes).unwrap_or_else(|| "-".into())),
                Cell::from(format_age(wt.last_modified_secs_ago)),
                Cell::from(proc_str),
                Cell::from(pr_str),
            ])
        })
        .collect();

    let table_title = if app.filtering || !app.filter.is_empty() {
        format!(" Worktrees (filter: {}{}) ", app.filter, if app.filtering { "_" } else { "" })
    } else {
        format!(" Worktrees ({}) ", visible.len())
    };

    let table = Table::new(
        rows,
        [
            Constraint::Length(4),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(17),
            Constraint::Min(22),
            Constraint::Length(10),
            Constraint::Length(6),
            Constraint::Length(14),
            Constraint::Length(13),
        ],
    )
    .header(table_header)
    .block(Block::default().borders(Borders::ALL).title(table_title))
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    f.render_stateful_widget(table, chunks[1], &mut app.table_state);

    // 3. Bottom inspector pane (split left: git/hogs, right: live processes)
    let inspector_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
        .split(chunks[2]);

    if let Some(wt) = app.current_worktree(visible) {
        let mut left_lines = vec![
            Line::from(vec![
                Span::styled("Path: ", Style::default().fg(Color::DarkGray)),
                Span::raw(wt.path.display().to_string()),
            ]),
            Line::from(vec![
                Span::styled("Git:  ", Style::default().fg(Color::DarkGray)),
                Span::raw(format!(
                    "{} modified · {} untracked · +{} ahead{}",
                    wt.git.dirty_files,
                    wt.git.untracked_files,
                    wt.git.ahead_commits,
                    if wt.git.merged_into_default {
                        " · in default branch"
                    } else {
                        ""
                    }
                )),
            ]),
        ];
        if let Some(ref pr) = wt.pr {
            left_lines.push(Line::from(vec![
                Span::styled("PR:   ", Style::default().fg(Color::DarkGray)),
                Span::raw(format!("#{} ({}) {}", pr.number, pr.state.label(), truncate(&pr.title, 44))),
            ]));
        }
        if !wt.space_hogs.is_empty() {
            let hogs_str = wt
                .space_hogs
                .iter()
                .take(4)
                .map(|h| format!("{} {}", h.rel_path, format_bytes(h.bytes)))
                .collect::<Vec<_>>()
                .join(" · ");
            left_lines.push(Line::from(vec![
                Span::styled("Hogs: ", Style::default().fg(Color::DarkGray)),
                Span::styled(hogs_str, Style::default().fg(Color::Yellow)),
            ]));
        }
        let left_panel = Paragraph::new(left_lines)
            .wrap(Wrap { trim: true })
            .block(Block::default().borders(Borders::ALL).title(" Details "));
        f.render_widget(left_panel, inspector_chunks[0]);

        let mut right_lines = Vec::new();
        if wt.processes.is_empty() {
            right_lines.push(Line::from(Span::styled(
                "No live processes attributed to this worktree.",
                Style::default().fg(Color::DarkGray),
            )));
        } else {
            for p in wt.processes.iter().take(7) {
                let role_span = match p.role {
                    ProcessRole::AgentOrShell => Span::styled("AGENT ", Style::default().fg(Color::Blue)),
                    ProcessRole::DevStack => Span::styled("DEV   ", Style::default().fg(Color::Yellow)),
                };
                let ports = if p.ports.is_empty() {
                    String::new()
                } else {
                    format!(
                        " [{}]",
                        p.ports
                            .iter()
                            .map(|n| format!(":{n}"))
                            .collect::<Vec<_>>()
                            .join(",")
                    )
                };
                right_lines.push(Line::from(vec![
                    Span::raw(format!("{:<6} ", p.pid)),
                    role_span,
                    Span::raw(format!("{:>8}  {}{}", format_bytes(p.rss_bytes), truncate(&p.args, 36), ports)),
                ]));
            }
        }
        let right_panel = Paragraph::new(right_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Live Processes ({}) ", wt.processes.len())),
        );
        f.render_widget(right_panel, inspector_chunks[1]);
    }

    // 4. Footer status / keybindings
    let footer = Paragraph::new(app.status_msg.as_str()).style(Style::default().fg(Color::Gray));
    f.render_widget(footer, chunks[3]);

    // 5. Confirmation overlay
    if let Some(action) = app.confirm {
        let targets = app.action_targets(visible);
        let msg = match action {
            ConfirmAction::KillDevProcesses => {
                let cnt: usize = targets.iter().map(|w| w.dev_processes().len()).sum();
                format!(
                    "Stop {cnt} dev-stack process(es) across {} worktree(s)?\n(Active agents/shells will NOT be killed)\n\n[y] Confirm   [n/Esc] Cancel",
                    targets.len()
                )
            }
            ConfirmAction::ReapWorktrees => {
                let safe: Vec<&WorktreeInfo> = targets
                    .into_iter()
                    .filter(|w| !w.is_main && w.verdict.is_safely_reapable())
                    .collect();
                let bytes: u64 = safe.iter().filter_map(|w| w.size_bytes).sum();
                format!(
                    "Reap {} safe worktree(s) and free {}?\n(Protected/dirty/active worktrees are skipped)\n\n[y] Confirm   [n/Esc] Cancel",
                    safe.len(),
                    format_bytes(bytes)
                )
            }
        };
        let area = centered_rect(58, 28, f.area());
        f.render_widget(Clear, area);
        let popup = Paragraph::new(msg)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Confirm Action ")
                    .border_style(Style::default().fg(Color::Yellow)),
            );
        f.render_widget(popup, area);
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(v[1])[1]
}
