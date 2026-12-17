use crate::model::{PrState, ProcessRole, SafetyVerdict, ScanReport, WorktreeInfo};
use crate::reap::ReapOutcome;
use std::io::IsTerminal;

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const BLUE: &str = "\x1b[34m";
const MAGENTA: &str = "\x1b[35m";
const CYAN: &str = "\x1b[36m";

fn use_color() -> bool {
    std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
}

fn paint(color: &str, text: &str) -> String {
    if use_color() {
        format!("{color}{text}{RESET}")
    } else {
        text.to_string()
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_age(secs: Option<u64>) -> String {
    let Some(s) = secs else {
        return "-".to_string();
    };
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86400 {
        format!("{}h", s / 3600)
    } else {
        format!("{}d", s / 86400)
    }
}

pub fn truncate(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn verdict_badge(v: SafetyVerdict) -> String {
    let padded = format!("{:<8}", v.label());
    match v {
        SafetyVerdict::ReapableMerged => paint(GREEN, &padded),
        SafetyVerdict::ReapableClean => paint(CYAN, &padded),
        SafetyVerdict::Orphan => paint(MAGENTA, &padded),
        SafetyVerdict::Dirty => paint(YELLOW, &padded),
        SafetyVerdict::Unpushed => paint(YELLOW, &padded),
        SafetyVerdict::Active => paint(BLUE, &padded),
        SafetyVerdict::Main => paint(DIM, &padded),
    }
}

fn pr_badge(wt: &WorktreeInfo) -> String {
    match wt.pr {
        Some(ref pr) => {
            let txt = format!("#{} {}", pr.number, pr.state.label());
            match pr.state {
                PrState::Merged => paint(MAGENTA, &txt),
                PrState::Open => paint(GREEN, &txt),
                PrState::Closed => paint(DIM, &txt),
            }
        }
        None => paint(DIM, "-"),
    }
}

pub fn print_scan_table(report: &ScanReport, show_main: bool) {
    let rows: Vec<&WorktreeInfo> = report
        .worktrees
        .iter()
        .filter(|w| show_main || !w.is_main)
        .collect();

    if rows.is_empty() {
        println!("No worktrees found.");
        return;
    }

    println!(
        "{}",
        paint(
            BOLD,
            &format!(
                "{:<8} {:<9} {:<16} {:<30} {:>9} {:>5} {:>10} {:<12} {}",
                "STATUS", "HARNESS", "REPO", "BRANCH / WORKTREE", "DISK", "AGE", "PROCS/RAM", "PR", "NOTES"
            )
        )
    );
    println!("{}", paint(DIM, &"─".repeat(120)));

    for wt in &rows {
        let size_s = wt
            .size_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "-".to_string());
        let age_s = format_age(wt.last_modified_secs_ago);
        let proc_s = if wt.processes.is_empty() {
            "-".to_string()
        } else {
            format!("{} ({})", wt.processes.len(), format_bytes(wt.total_rss_bytes()))
        };

        let mut notes = Vec::new();
        if wt.git.dirty_files > 0 {
            notes.push(format!("{}M", wt.git.dirty_files));
        }
        if wt.git.untracked_files > 0 {
            notes.push(format!("{}?", wt.git.untracked_files));
        }
        if wt.git.ahead_commits > 0 {
            notes.push(format!("+{} ahead", wt.git.ahead_commits));
        }
        let ports = wt.all_ports();
        if !ports.is_empty() {
            let p_str = ports
                .iter()
                .take(3)
                .map(|p| format!(":{p}"))
                .collect::<Vec<_>>()
                .join(",");
            notes.push(p_str);
        }
        if let Some(hog) = wt.space_hogs.first() {
            notes.push(format!("{} {}", hog.rel_path, format_bytes(hog.bytes)));
        }

        let label = format!("{:<30}", truncate(&wt.branch_or_head(), 30));
        let repo = format!("{:<16}", truncate(&wt.repo_name, 16));
        let harness = format!("{:<9}", wt.harness.label());

        println!(
            "{} {} {} {} {:>9} {:>5} {:>10} {:<12} {}",
            verdict_badge(wt.verdict),
            paint(DIM, &harness),
            repo,
            label,
            size_s,
            age_s,
            proc_s,
            pr_badge(wt),
            paint(DIM, &notes.join(" · "))
        );
    }

    println!("{}", paint(DIM, &"─".repeat(120)));
    print_summary_footer(report);
}

pub fn print_summary_footer(report: &ScanReport) {
    let linked_count = report.worktrees.iter().filter(|w| !w.is_main).count();
    let total_sz = format_bytes(report.total_worktree_bytes());
    let reclaim_sz = format_bytes(report.reclaimable_bytes());
    let orphan_procs = report.orphan_dev_process_count();
    let orphan_ram = format_bytes(report.orphan_dev_rss_bytes());

    let disk_str = match report.disk {
        Some(ref d) => format!(
            "Disk {:.1}% used ({} free)",
            d.used_pct,
            format_bytes(d.available_bytes)
        ),
        None => "Disk n/a".to_string(),
    };

    println!(
        "{} worktrees ({}) · {} safe to reap ({}) · {} orphan dev procs ({}) · {} · {}ms",
        paint(BOLD, &linked_count.to_string()),
        total_sz,
        paint(GREEN, &report.reapable_count().to_string()),
        paint(GREEN, &reclaim_sz),
        if orphan_procs > 0 {
            paint(YELLOW, &orphan_procs.to_string())
        } else {
            orphan_procs.to_string()
        },
        orphan_ram,
        disk_str,
        report.duration_ms
    );
}

pub fn print_ps_report(report: &ScanReport, orphans_only: bool) {
    let mut with_procs: Vec<&WorktreeInfo> = report
        .worktrees
        .iter()
        .filter(|w| !w.processes.is_empty())
        .filter(|w| !orphans_only || (!w.is_main && !w.has_active_agent() && !w.dev_processes().is_empty()))
        .collect();

    with_procs.sort_by(|a, b| b.total_rss_bytes().cmp(&a.total_rss_bytes()));

    if with_procs.is_empty() {
        if orphans_only {
            println!("No orphaned dev-stack processes found across worktrees.");
        } else {
            println!("No active processes attributed to any worktree.");
        }
        return;
    }

    for wt in with_procs {
        let ports = wt.all_ports();
        let port_str = if ports.is_empty() {
            String::new()
        } else {
            format!(
                "  ports {}",
                ports
                    .iter()
                    .map(|p| format!(":{p}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        };
        let status_tag = if wt.is_main {
            paint(DIM, "[MAIN]")
        } else if wt.has_active_agent() {
            paint(BLUE, "[ACTIVE AGENT]")
        } else {
            paint(YELLOW, "[ORPHAN STACK]")
        };

        println!(
            "\n{} {} {}  ({} procs · {}{})",
            status_tag,
            paint(BOLD, &wt.repo_name),
            paint(CYAN, &wt.branch_or_head()),
            wt.processes.len(),
            format_bytes(wt.total_rss_bytes()),
            port_str
        );
        println!("  {}", paint(DIM, &wt.path.display().to_string()));

        for p in wt.processes.iter().take(12) {
            let role = match p.role {
                ProcessRole::AgentOrShell => paint(BLUE, "agent "),
                ProcessRole::DevStack => paint(YELLOW, "dev   "),
            };
            let p_ports = if p.ports.is_empty() {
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
            println!(
                "    PID {:<7} {} {:>8}  {:>5.1}%  {}{}",
                p.pid,
                role,
                format_bytes(p.rss_bytes),
                p.cpu_pct,
                truncate(&p.args, 72),
                paint(GREEN, &p_ports)
            );
        }
        if wt.processes.len() > 12 {
            println!(
                "    {}",
                paint(DIM, &format!("... and {} more processes", wt.processes.len() - 12))
            );
        }
    }
    let total_procs: usize = report.worktrees.iter().map(|w| w.processes.len()).sum();
    let total_ram: u64 = report.worktrees.iter().map(|w| w.total_rss_bytes()).sum();
    let active_wts = report
        .worktrees
        .iter()
        .filter(|w| !w.processes.is_empty())
        .count();
    let orphan_procs = report.orphan_dev_process_count();
    let orphan_ram = format_bytes(report.orphan_dev_rss_bytes());
    let disk_str = match report.disk {
        Some(ref d) => format!(
            "Disk {:.1}% used ({} free)",
            d.used_pct,
            format_bytes(d.available_bytes)
        ),
        None => "Disk n/a".to_string(),
    };
    println!(
        "\n{} worktrees with processes ({} procs, {}) · {} orphan dev procs ({}) · {} · {}ms",
        paint(BOLD, &active_wts.to_string()),
        total_procs,
        format_bytes(total_ram),
        if orphan_procs > 0 {
            paint(YELLOW, &orphan_procs.to_string())
        } else {
            orphan_procs.to_string()
        },
        orphan_ram,
        disk_str,
        report.duration_ms
    );
}

pub fn print_doctor(report: &ScanReport) {
    println!("{}", paint(BOLD, "wt-reap doctor"));
    println!("{}", paint(DIM, &"─".repeat(64)));

    if let Some(ref d) = report.disk {
        let pct_str = format!("{:.1}%", d.used_pct);
        let colored = if d.used_pct >= 85.0 {
            paint(RED, &pct_str)
        } else if d.used_pct >= 70.0 {
            paint(YELLOW, &pct_str)
        } else {
            paint(GREEN, &pct_str)
        };
        println!(
            "  Disk usage:       {} used ({} free of {})",
            colored,
            format_bytes(d.available_bytes),
            format_bytes(d.total_bytes)
        );
    }

    let linked = report.worktrees.iter().filter(|w| !w.is_main).count();
    let merged = report
        .worktrees
        .iter()
        .filter(|w| w.verdict == SafetyVerdict::ReapableMerged)
        .count();
    let clean = report
        .worktrees
        .iter()
        .filter(|w| w.verdict == SafetyVerdict::ReapableClean)
        .count();
    let orphans = report
        .worktrees
        .iter()
        .filter(|w| w.verdict == SafetyVerdict::Orphan)
        .count();
    let dirty = report
        .worktrees
        .iter()
        .filter(|w| matches!(w.verdict, SafetyVerdict::Dirty | SafetyVerdict::Unpushed))
        .count();
    let active = report
        .worktrees
        .iter()
        .filter(|w| w.verdict == SafetyVerdict::Active)
        .count();

    println!(
        "  Linked worktrees: {} total ({})",
        linked,
        format_bytes(report.total_worktree_bytes())
    );
    println!(
        "  Breakdown:        {} merged · {} clean · {} orphan dirs · {} dirty/unpushed · {} active",
        paint(GREEN, &merged.to_string()),
        paint(CYAN, &clean.to_string()),
        paint(MAGENTA, &orphans.to_string()),
        paint(YELLOW, &dirty.to_string()),
        paint(BLUE, &active.to_string()),
    );
    println!(
        "  Reclaimable now:  {} across {} safe worktrees",
        paint(GREEN, &format_bytes(report.reclaimable_bytes())),
        report.reapable_count()
    );
    println!(
        "  Orphan dev procs: {} processes holding {}",
        if report.orphan_dev_process_count() > 0 {
            paint(YELLOW, &report.orphan_dev_process_count().to_string())
        } else {
            "0".to_string()
        },
        format_bytes(report.orphan_dev_rss_bytes())
    );

    // Top 3 largest reapable worktrees
    let mut top_reapable: Vec<&WorktreeInfo> = report
        .worktrees
        .iter()
        .filter(|w| w.verdict.is_safely_reapable())
        .collect();
    top_reapable.sort_by(|a, b| b.size_bytes.unwrap_or(0).cmp(&a.size_bytes.unwrap_or(0)));

    if !top_reapable.is_empty() {
        println!("\n{}", paint(BOLD, "  Biggest safe wins:"));
        for wt in top_reapable.into_iter().take(5) {
            println!(
                "    {} {:>9}  {} ({})",
                verdict_badge(wt.verdict),
                wt.size_bytes.map(format_bytes).unwrap_or_else(|| "-".into()),
                truncate(&wt.branch_or_head(), 34),
                wt.repo_name
            );
        }
    }

    println!("\n{}", paint(BOLD, "  Suggested next commands:"));
    if report.orphan_dev_process_count() > 0 {
        println!("    wt-reap kill --orphans --yes   # stop orphaned dev servers");
    }
    if report.reapable_count() > 0 {
        println!("    wt-reap tui                    # interactively inspect & reap");
        println!("    wt-reap clean --yes            # remove all safe clean/merged worktrees");
    } else {
        println!("    All clean — nothing urgent to reap.");
    }
}

pub fn print_reap_outcomes(outcomes: &[ReapOutcome], dry_run: bool) {
    if outcomes.is_empty() {
        println!("No worktrees matched the clean criteria.");
        return;
    }

    let header = if dry_run {
        paint(YELLOW, "DRY RUN — pass --yes to apply these removals:")
    } else {
        paint(GREEN, "Reap results:")
    };
    println!("{header}");

    let mut total_freed = 0u64;
    let mut removed_count = 0usize;
    let mut killed_count = 0usize;

    for o in outcomes {
        let action = if let Some(ref err) = o.error {
            paint(RED, &format!("FAIL ({err})"))
        } else if o.dry_run {
            paint(YELLOW, "WOULD REAP")
        } else {
            paint(GREEN, "REAPED    ")
        };

        total_freed = total_freed.saturating_add(o.bytes_freed);
        if o.removed || o.dry_run {
            removed_count += 1;
        }
        killed_count += o.processes_killed;

        let proc_note = if o.processes_killed > 0 {
            format!(" · {} procs", o.processes_killed)
        } else {
            String::new()
        };

        println!(
            "  {} {:>9}  {} [{}]{}",
            action,
            format_bytes(o.bytes_freed),
            o.path.display(),
            o.branch,
            proc_note
        );
    }

    println!(
        "\nSummary: {} worktrees · {} {} · {} processes {}",
        removed_count,
        format_bytes(total_freed),
        if dry_run { "reclaimable" } else { "freed" },
        killed_count,
        if dry_run { "would stop" } else { "stopped" }
    );
}
