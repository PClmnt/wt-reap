use serde::Serialize;
use std::path::PathBuf;
use std::time::SystemTime;

/// Which coding agent harness or tool created/owns this worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    T3,
    Claude,
    Codex,
    Cursor,
    Conductor,
    Git,
}

impl Harness {
    pub fn label(self) -> &'static str {
        match self {
            Harness::T3 => "t3",
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Cursor => "cursor",
            Harness::Conductor => "conductor",
            Harness::Git => "git",
        }
    }
}

/// High-level safety verdict for a worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyVerdict {
    /// Main checkout of a repository — never reaped.
    Main,
    /// Has an active interactive agent, shell, or editor attached.
    Active,
    /// Has uncommitted staged/unstaged changes or untracked files.
    Dirty,
    /// Has local commits not pushed to upstream or present on the default branch.
    Unpushed,
    /// Clean, no unpushed commits, no active agent, and associated PR is merged/closed.
    ReapableMerged,
    /// Clean, no unpushed commits, no active agent.
    ReapableClean,
    /// Unregistered directory left behind in an agent worktree root (not tracked by git).
    Orphan,
}

impl SafetyVerdict {
    pub fn label(self) -> &'static str {
        match self {
            SafetyVerdict::Main => "MAIN",
            SafetyVerdict::Active => "ACTIVE",
            SafetyVerdict::Dirty => "DIRTY",
            SafetyVerdict::Unpushed => "UNPUSHED",
            SafetyVerdict::ReapableMerged => "MERGED",
            SafetyVerdict::ReapableClean => "CLEAN",
            SafetyVerdict::Orphan => "ORPHAN",
        }
    }

    pub fn is_safely_reapable(self) -> bool {
        matches!(
            self,
            SafetyVerdict::ReapableMerged | SafetyVerdict::ReapableClean | SafetyVerdict::Orphan
        )
    }

    /// Lower number = higher priority when sorting by status (reapable first).
    pub fn sort_rank(self) -> u8 {
        match self {
            SafetyVerdict::Orphan => 0,
            SafetyVerdict::ReapableMerged => 1,
            SafetyVerdict::ReapableClean => 2,
            SafetyVerdict::Unpushed => 3,
            SafetyVerdict::Dirty => 4,
            SafetyVerdict::Active => 5,
            SafetyVerdict::Main => 6,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

impl PrState {
    pub fn label(self) -> &'static str {
        match self {
            PrState::Open => "open",
            PrState::Merged => "merged",
            PrState::Closed => "closed",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PrInfo {
    pub number: u64,
    pub state: PrState,
    pub url: String,
    pub title: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessRole {
    /// Interactive agent, shell, or editor — protects the worktree from reaping.
    AgentOrShell,
    /// Background dev server, watcher, test runner, or headless browser.
    DevStack,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    pub rss_bytes: u64,
    pub cpu_pct: f32,
    pub comm: String,
    pub args: String,
    pub cwd: Option<PathBuf>,
    pub ports: Vec<u16>,
    pub role: ProcessRole,
}

#[derive(Debug, Clone, Serialize)]
pub struct SpaceHog {
    pub rel_path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GitStatusInfo {
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    pub detached: bool,
    pub dirty_files: usize,
    pub untracked_files: usize,
    pub ahead_commits: usize,
    pub has_upstream: bool,
    pub merged_into_default: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub repo_name: String,
    pub repo_root: Option<PathBuf>,
    pub harness: Harness,
    pub is_main: bool,
    pub is_orphan_dir: bool,
    pub git: GitStatusInfo,
    pub pr: Option<PrInfo>,
    pub size_bytes: Option<u64>,
    pub space_hogs: Vec<SpaceHog>,
    pub processes: Vec<ProcessInfo>,
    pub last_modified_secs_ago: Option<u64>,
    pub verdict: SafetyVerdict,
}

impl WorktreeInfo {
    pub fn total_rss_bytes(&self) -> u64 {
        self.processes.iter().map(|p| p.rss_bytes).sum()
    }

    pub fn dev_processes(&self) -> Vec<&ProcessInfo> {
        self.processes
            .iter()
            .filter(|p| p.role == ProcessRole::DevStack)
            .collect()
    }

    pub fn active_agent_processes(&self) -> Vec<&ProcessInfo> {
        self.processes
            .iter()
            .filter(|p| p.role == ProcessRole::AgentOrShell)
            .collect()
    }

    pub fn has_active_agent(&self) -> bool {
        !self.active_agent_processes().is_empty()
    }

    pub fn all_ports(&self) -> Vec<u16> {
        let mut ports: Vec<u16> = self
            .processes
            .iter()
            .flat_map(|p| p.ports.iter().copied())
            .collect();
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    pub fn display_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }

    pub fn branch_or_head(&self) -> String {
        if let Some(ref b) = self.git.branch {
            b.clone()
        } else if let Some(ref sha) = self.git.head_sha {
            let short = &sha[..sha.len().min(8)];
            format!("detached@{short}")
        } else if self.is_orphan_dir {
            "(unregistered)".to_string()
        } else {
            "(unknown)".to_string()
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DiskStats {
    pub mount_path: PathBuf,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub used_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanReport {
    pub scanned_at_unix: u64,
    pub duration_ms: u64,
    pub disk: Option<DiskStats>,
    pub worktrees: Vec<WorktreeInfo>,
}

impl ScanReport {
    pub fn total_worktree_bytes(&self) -> u64 {
        self.worktrees
            .iter()
            .filter(|w| !w.is_main)
            .filter_map(|w| w.size_bytes)
            .sum()
    }

    pub fn reclaimable_bytes(&self) -> u64 {
        self.worktrees
            .iter()
            .filter(|w| w.verdict.is_safely_reapable())
            .filter_map(|w| w.size_bytes)
            .sum()
    }

    pub fn reapable_count(&self) -> usize {
        self.worktrees
            .iter()
            .filter(|w| w.verdict.is_safely_reapable())
            .count()
    }

    pub fn orphan_dev_process_count(&self) -> usize {
        self.worktrees
            .iter()
            .filter(|w| !w.is_main && !w.has_active_agent())
            .map(|w| w.dev_processes().len())
            .sum()
    }

    pub fn orphan_dev_rss_bytes(&self) -> u64 {
        self.worktrees
            .iter()
            .filter(|w| !w.is_main && !w.has_active_agent())
            .flat_map(|w| w.dev_processes())
            .map(|p| p.rss_bytes)
            .sum()
    }
}

/// Compute the safety verdict from git, PR, and live process signals.
pub fn compute_verdict(
    is_main: bool,
    is_orphan_dir: bool,
    git: &GitStatusInfo,
    pr: Option<&PrInfo>,
    has_active_agent: bool,
) -> SafetyVerdict {
    if is_main {
        return SafetyVerdict::Main;
    }
    if has_active_agent {
        return SafetyVerdict::Active;
    }
    if is_orphan_dir {
        return SafetyVerdict::Orphan;
    }
    if git.dirty_files > 0 || git.untracked_files > 0 {
        return SafetyVerdict::Dirty;
    }
    if git.ahead_commits > 0 && !git.merged_into_default {
        return SafetyVerdict::Unpushed;
    }
    if let Some(pr_info) = pr {
        if matches!(pr_info.state, PrState::Merged | PrState::Closed) {
            return SafetyVerdict::ReapableMerged;
        }
    }
    if git.merged_into_default {
        return SafetyVerdict::ReapableMerged;
    }
    SafetyVerdict::ReapableClean
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
