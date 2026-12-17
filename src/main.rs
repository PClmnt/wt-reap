mod discover;
mod git;
mod github;
mod model;
mod output;
mod process;
mod reap;
mod size;
mod tui;

use crate::discover::{run_scan, ScanOptions};
use crate::model::Harness;
use crate::output::{
    format_bytes, print_doctor, print_ps_report, print_reap_outcomes, print_scan_table,
};
use crate::reap::{parse_duration_secs, reap_worktrees, select_candidates, stop_worktree_processes, CleanPolicy};
use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "wt-reap",
    version,
    about = "Fast, safety-first CLI & TUI for reaping stale AI-agent git worktrees and orphaned dev-server processes"
)]
struct Cli {
    #[command(flatten)]
    global: GlobalOpts,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Clone, Args)]
struct GlobalOpts {
    /// Additional directories to scan for git repositories (defaults to ~/Development, ~/dev, etc.)
    #[arg(long = "scan-dir", global = true)]
    scan_dirs: Vec<PathBuf>,

    /// Explicit git repository path(s) to inspect
    #[arg(long = "repo-path", global = true)]
    repo_paths: Vec<PathBuf>,

    /// Extra worktree root directory to scan for unregistered orphan folders
    #[arg(long = "root", global = true)]
    extra_roots: Vec<PathBuf>,

    /// Filter by repository name (case-insensitive substring)
    #[arg(short = 'r', long = "repo", global = true)]
    repo_filter: Option<String>,

    /// Filter by agent harness
    #[arg(long = "harness", global = true, value_enum)]
    harness: Option<HarnessArg>,

    /// Skip parallel disk sizing (much faster when you only care about processes or git status)
    #[arg(long = "no-size", global = true)]
    no_size: bool,

    /// Skip GitHub PR lookups via `gh`
    #[arg(long = "offline", global = true)]
    offline: bool,

    /// Emit machine-readable JSON
    #[arg(long = "json", global = true)]
    json: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum HarnessArg {
    T3,
    Claude,
    Codex,
    Cursor,
    Conductor,
    Git,
}

impl From<HarnessArg> for Harness {
    fn from(v: HarnessArg) -> Self {
        match v {
            HarnessArg::T3 => Harness::T3,
            HarnessArg::Claude => Harness::Claude,
            HarnessArg::Codex => Harness::Codex,
            HarnessArg::Cursor => Harness::Cursor,
            HarnessArg::Conductor => Harness::Conductor,
            HarnessArg::Git => Harness::Git,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Scan all agent worktrees, disk usage, PR states, and live processes (default)
    #[command(alias = "ls")]
    Scan {
        /// Also show main repository checkouts in the table
        #[arg(long)]
        show_main: bool,
    },

    /// Launch the interactive TUI to inspect worktrees, kill dev stacks, and reap safely
    Tui,

    /// Show running dev-server and agent processes grouped by worktree
    Ps {
        /// Only show orphaned dev stacks (worktrees with no active agent/shell)
        #[arg(long)]
        orphans: bool,
    },

    /// Stop orphaned dev-server processes (never kills active agents/shells by default)
    Kill {
        /// Kill dev-stack processes in all worktrees with no active agent/shell
        #[arg(long)]
        orphans: bool,

        /// Target a specific worktree by branch, folder name, or path substring
        #[arg(long)]
        worktree: Option<String>,

        /// Actually send signals (default is dry-run preview)
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Safely remove stale worktrees (dry-run by default unless --yes is passed)
    #[command(alias = "reap")]
    Clean {
        /// Only reap worktrees whose GitHub PR is merged/closed or branch is in default ref
        #[arg(long)]
        merged: bool,

        /// Only remove unregistered orphan directories left inside agent worktree roots
        #[arg(long)]
        only_orphans: bool,

        /// Only reap worktrees untouched for at least this duration (e.g. 12h, 3d, 2w)
        #[arg(long)]
        older_than: Option<String>,

        /// Also stop dev-stack processes inside worktrees before removing them
        #[arg(long)]
        kill_processes: bool,

        /// Allow reaping even if an active agent/shell process is detected
        #[arg(long)]
        include_active: bool,

        /// Allow removing DIRTY or UNPUSHED worktrees (MAIN checkouts are still never removed)
        #[arg(long)]
        force: bool,

        /// Cron/daemon guard: do nothing unless disk usage >= this percent (e.g. 85)
        #[arg(long)]
        disk_threshold: Option<f64>,

        /// With --disk-threshold, stop reaping once disk usage is projected below this percent (default 75)
        #[arg(long)]
        disk_target: Option<f64>,

        /// Execute removals (omit for dry-run)
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// One-screen health summary of disk usage, reclaimable worktrees, and orphan processes
    Doctor,
}

impl GlobalOpts {
    fn to_scan_options(&self) -> ScanOptions {
        ScanOptions {
            scan_dirs: self.scan_dirs.clone(),
            repos: self.repo_paths.clone(),
            extra_roots: self.extra_roots.clone(),
            skip_git_status: false,
            no_size: self.no_size,
            offline: self.offline,
            repo_filter: self.repo_filter.clone(),
            harness_filter: self.harness.map(Into::into),
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut scan_opts = cli.global.to_scan_options();

    match cli.command.unwrap_or(Commands::Scan { show_main: false }) {
        Commands::Scan { show_main } => {
            let report = run_scan(&scan_opts);
            if cli.global.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_scan_table(&report, show_main);
            }
        }
        Commands::Tui => {
            let report = run_scan(&scan_opts);
            tui::run_tui(scan_opts, report)?;
        }
        Commands::Ps { orphans } => {
            // `ps` doesn't need slow disk walks unless user wants JSON with sizes
            if !cli.global.json {
                scan_opts.no_size = true;
                scan_opts.offline = true;
                scan_opts.skip_git_status = true;
            }
            let report = run_scan(&scan_opts);
            if cli.global.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_ps_report(&report, orphans);
            }
        }
        Commands::Kill {
            orphans,
            worktree,
            yes,
        } => {
            scan_opts.no_size = true;
            scan_opts.offline = true;
            scan_opts.skip_git_status = true;
            let report = run_scan(&scan_opts);

            if !orphans && worktree.is_none() {
                anyhow::bail!("specify --orphans or --worktree <name> (use --yes to apply)");
            }

            let targets: Vec<_> = report
                .worktrees
                .iter()
                .filter(|w| !w.dev_processes().is_empty())
                .filter(|w| {
                    if let Some(ref q) = worktree {
                        let ql = q.to_lowercase();
                        w.branch_or_head().to_lowercase().contains(&ql)
                            || w.display_name().to_lowercase().contains(&ql)
                            || w.path.to_string_lossy().to_lowercase().contains(&ql)
                    } else {
                        !w.is_main && !w.has_active_agent()
                    }
                })
                .collect();

            if targets.is_empty() {
                println!("No matching dev-stack processes found.");
                return Ok(());
            }

            let dry_run = !yes;
            if dry_run {
                println!("DRY RUN — pass --yes to stop these dev-stack processes:");
            }
            let mut total_procs = 0usize;
            let mut total_ram = 0u64;
            for wt in targets {
                let ram: u64 = wt.dev_processes().iter().map(|p| p.rss_bytes).sum();
                let res = stop_worktree_processes(wt, false, dry_run, 1500);
                total_procs += res.len();
                total_ram = total_ram.saturating_add(ram);
                println!(
                    "  {} [{}] — {} process(es) ({})",
                    wt.path.display(),
                    wt.branch_or_head(),
                    res.len(),
                    format_bytes(ram)
                );
            }
            println!(
                "\n{} {} process(es) holding {}.",
                if dry_run { "Would stop" } else { "Stopped" },
                total_procs,
                format_bytes(total_ram)
            );
        }
        Commands::Clean {
            merged,
            only_orphans,
            older_than,
            kill_processes,
            include_active,
            force,
            disk_threshold,
            disk_target,
            yes,
        } => {
            let older_than_secs = match older_than {
                Some(ref s) => Some(parse_duration_secs(s)?),
                None => None,
            };
            let report = run_scan(&scan_opts);
            let policy = CleanPolicy {
                merged_only: merged,
                only_orphans,
                older_than_secs,
                kill_processes,
                include_active,
                force,
                disk_threshold_pct: disk_threshold,
                disk_target_pct: disk_target,
            };

            let candidates = select_candidates(&report, &policy);
            let dry_run = !yes;
            let outcomes =
                reap_worktrees(&candidates, kill_processes, include_active, force, dry_run);

            if cli.global.json {
                println!("{}", serde_json::to_string_pretty(&outcomes)?);
            } else {
                print_reap_outcomes(&outcomes, dry_run);
            }
        }
        Commands::Doctor => {
            let report = run_scan(&scan_opts);
            if cli.global.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_doctor(&report);
            }
        }
    }

    Ok(())
}
