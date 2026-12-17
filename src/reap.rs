use crate::git::{prune_worktrees, remove_worktree};
use crate::model::{ProcessInfo, ProcessRole, SafetyVerdict, ScanReport, WorktreeInfo};
use anyhow::{bail, Result};
use serde::Serialize;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct CleanPolicy {
    pub merged_only: bool,
    pub only_orphans: bool,
    pub older_than_secs: Option<u64>,
    pub kill_processes: bool,
    pub include_active: bool,
    pub force: bool,
    pub disk_threshold_pct: Option<f64>,
    pub disk_target_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReapOutcome {
    pub path: PathBuf,
    pub repo_name: String,
    pub branch: String,
    pub verdict: SafetyVerdict,
    pub bytes_freed: u64,
    pub processes_killed: usize,
    pub dry_run: bool,
    pub removed: bool,
    pub error: Option<String>,
}

/// Parse human duration strings like `30m`, `12h`, `3d`, `2w`.
pub fn parse_duration_secs(spec: &str) -> Result<u64> {
    let s = spec.trim().to_lowercase();
    if s.is_empty() {
        bail!("empty duration");
    }
    let (num_str, mult) = if let Some(n) = s.strip_suffix('s') {
        (n, 1u64)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60u64)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600u64)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 86400u64)
    } else if let Some(n) = s.strip_suffix('w') {
        (n, 7 * 86400u64)
    } else {
        bail!("unsupported duration '{spec}' (use e.g. 30m, 12h, 3d, 2w)");
    };

    let val: u64 = num_str
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid number in duration '{spec}'"))?;
    Ok(val.saturating_mul(mult))
}

/// Decide which worktrees match the clean policy. Never returns `MAIN` checkouts.
pub fn select_candidates<'a>(report: &'a ScanReport, policy: &CleanPolicy) -> Vec<&'a WorktreeInfo> {
    // If `--disk-threshold` is set and current disk usage is already below threshold, do nothing!
    if let (Some(threshold), Some(ref disk)) = (policy.disk_threshold_pct, &report.disk) {
        if disk.used_pct < threshold {
            return Vec::new();
        }
    }

    let mut eligible: Vec<&WorktreeInfo> = report
        .worktrees
        .iter()
        .filter(|wt| {
            // Absolute invariant: never reap the main checkout
            if wt.is_main || wt.verdict == SafetyVerdict::Main {
                return false;
            }
            if wt.verdict == SafetyVerdict::Active && !policy.include_active {
                return false;
            }
            if policy.only_orphans && wt.verdict != SafetyVerdict::Orphan {
                return false;
            }
            if policy.merged_only && wt.verdict != SafetyVerdict::ReapableMerged {
                return false;
            }
            if !wt.verdict.is_safely_reapable() && !policy.force {
                return false;
            }
            if let Some(min_age) = policy.older_than_secs {
                let age = wt.last_modified_secs_ago.unwrap_or(0);
                if age < min_age {
                    return false;
                }
            }
            // If it has dev processes running and user didn't allow killing them, skip unless force
            if !wt.dev_processes().is_empty() && !policy.kill_processes && !policy.force {
                return false;
            }
            true
        })
        .collect();

    // If disk-threshold + disk-target mode is active, sort oldest/safest first and stop once target is reached
    if let (Some(_threshold), Some(ref disk)) = (policy.disk_threshold_pct, &report.disk) {
        let target_pct = policy.disk_target_pct.unwrap_or(75.0);
        let used_bytes = disk.total_bytes.saturating_sub(disk.available_bytes);
        let target_used = ((disk.total_bytes as f64) * (target_pct / 100.0)) as u64;
        let bytes_needed = used_bytes.saturating_sub(target_used);

        // Prefer merged/orphan first, then oldest first
        eligible.sort_by(|a, b| {
            a.verdict
                .sort_rank()
                .cmp(&b.verdict.sort_rank())
                .then_with(|| {
                    b.last_modified_secs_ago
                        .unwrap_or(0)
                        .cmp(&a.last_modified_secs_ago.unwrap_or(0))
                })
        });

        let mut picked = Vec::new();
        let mut reclaimed = 0u64;
        for wt in eligible {
            picked.push(wt);
            reclaimed = reclaimed.saturating_add(wt.size_bytes.unwrap_or(0));
            if bytes_needed > 0 && reclaimed >= bytes_needed {
                break;
            }
        }
        return picked;
    }

    eligible
}

/// Stop dev-stack processes belonging to a worktree (`SIGTERM`, wait up to `grace_ms`, then `SIGKILL`).
/// Never kills `AgentOrShell` processes unless `include_agents` is true.
pub fn stop_worktree_processes(
    wt: &WorktreeInfo,
    include_agents: bool,
    dry_run: bool,
    grace_ms: u64,
) -> Vec<(u32, String, bool)> {
    let targets: Vec<&ProcessInfo> = wt
        .processes
        .iter()
        .filter(|p| include_agents || p.role == ProcessRole::DevStack)
        .collect();

    if targets.is_empty() {
        return Vec::new();
    }

    if dry_run {
        return targets
            .iter()
            .map(|p| (p.pid, p.comm.clone(), true))
            .collect();
    }

    // 1. Send SIGTERM to all targets
    for p in &targets {
        unsafe {
            libc::kill(p.pid as libc::pid_t, libc::SIGTERM);
        }
    }

    // 2. Wait up to grace_ms for processes to exit cleanly
    let deadline = Instant::now() + Duration::from_millis(grace_ms);
    while Instant::now() < deadline {
        let any_alive = targets.iter().any(|p| is_pid_alive(p.pid));
        if !any_alive {
            break;
        }
        std::thread::sleep(Duration::from_millis(60));
    }

    // 3. SIGKILL any stragglers
    let mut results = Vec::with_capacity(targets.len());
    for p in &targets {
        if is_pid_alive(p.pid) {
            unsafe {
                libc::kill(p.pid as libc::pid_t, libc::SIGKILL);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let stopped = !is_pid_alive(p.pid);
        results.push((p.pid, p.comm.clone(), stopped));
    }

    results
}

fn is_pid_alive(pid: u32) -> bool {
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        true
    } else {
        // EPERM means process exists but owned by someone else; ESRCH means gone
        let err = std::io::Error::last_os_error();
        err.raw_os_error() == Some(libc::EPERM)
    }
}

/// Reap a single worktree (optionally stopping its dev processes first).
pub fn reap_single_worktree(
    wt: &WorktreeInfo,
    kill_processes: bool,
    include_active: bool,
    force: bool,
    dry_run: bool,
) -> ReapOutcome {
    if wt.is_main || wt.verdict == SafetyVerdict::Main {
        return ReapOutcome {
            path: wt.path.clone(),
            repo_name: wt.repo_name.clone(),
            branch: wt.branch_or_head(),
            verdict: wt.verdict,
            bytes_freed: 0,
            processes_killed: 0,
            dry_run,
            removed: false,
            error: Some("refusing to remove main repository checkout".to_string()),
        };
    }

    let killed = if kill_processes {
        stop_worktree_processes(wt, include_active, dry_run, 1500)
            .into_iter()
            .filter(|(_, _, ok)| *ok)
            .count()
    } else {
        0
    };

    if dry_run {
        return ReapOutcome {
            path: wt.path.clone(),
            repo_name: wt.repo_name.clone(),
            branch: wt.branch_or_head(),
            verdict: wt.verdict,
            bytes_freed: wt.size_bytes.unwrap_or(0),
            processes_killed: killed,
            dry_run: true,
            removed: false,
            error: None,
        };
    }

    let removal_result = if wt.is_orphan_dir {
        // Safety guard: only remove orphan directories if they are deep enough (not `/` or `$HOME`)
        if wt.path.components().count() < 4 {
            Err(anyhow::anyhow!(
                "refusing to remove suspiciously shallow orphan path {}",
                wt.path.display()
            ))
        } else {
            std::fs::remove_dir_all(&wt.path)
                .map_err(|e| anyhow::anyhow!("failed to delete orphan dir: {e}"))
        }
    } else if let Some(ref repo_root) = wt.repo_root {
        remove_worktree(repo_root, &wt.path, force)
    } else {
        Err(anyhow::anyhow!("missing parent repository root"))
    };

    match removal_result {
        Ok(()) => ReapOutcome {
            path: wt.path.clone(),
            repo_name: wt.repo_name.clone(),
            branch: wt.branch_or_head(),
            verdict: wt.verdict,
            bytes_freed: wt.size_bytes.unwrap_or(0),
            processes_killed: killed,
            dry_run: false,
            removed: true,
            error: None,
        },
        Err(e) => ReapOutcome {
            path: wt.path.clone(),
            repo_name: wt.repo_name.clone(),
            branch: wt.branch_or_head(),
            verdict: wt.verdict,
            bytes_freed: 0,
            processes_killed: killed,
            dry_run: false,
            removed: false,
            error: Some(e.to_string()),
        },
    }
}

/// Reap a list of selected worktrees and run `git worktree prune` on every affected repo.
pub fn reap_worktrees(
    targets: &[&WorktreeInfo],
    kill_processes: bool,
    include_active: bool,
    force: bool,
    dry_run: bool,
) -> Vec<ReapOutcome> {
    let mut outcomes = Vec::with_capacity(targets.len());
    let mut touched_repos: HashSet<PathBuf> = HashSet::new();

    for wt in targets {
        let outcome = reap_single_worktree(wt, kill_processes, include_active, force, dry_run);
        if outcome.removed {
            if let Some(ref repo_root) = wt.repo_root {
                touched_repos.insert(repo_root.clone());
            }
        }
        outcomes.push(outcome);
    }

    if !dry_run {
        for repo in touched_repos {
            let _ = prune_worktrees(&repo);
        }
    }

    outcomes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_human_durations() {
        assert_eq!(parse_duration_secs("30m").unwrap(), 1800);
        assert_eq!(parse_duration_secs("12h").unwrap(), 43200);
        assert_eq!(parse_duration_secs("3d").unwrap(), 259200);
        assert_eq!(parse_duration_secs("2w").unwrap(), 1209600);
        assert!(parse_duration_secs("abc").is_err());
    }
}
