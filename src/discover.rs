use crate::git::{
    detect_default_ref, inspect_worktree_git, list_porcelain_worktrees, resolve_main_repo_root,
    PorcelainWorktree,
};
use crate::github::fetch_prs_for_repo;
use crate::model::{
    compute_verdict, now_unix, Harness, PrInfo, ScanReport, WorktreeInfo,
};
use crate::process::{attribute_processes, snapshot_processes};
use crate::size::{disk_stats_for, measure_directory, quick_last_modified_secs};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Additional root directories containing git repos to inspect.
    pub scan_dirs: Vec<PathBuf>,
    /// Explicit git repositories to include.
    pub repos: Vec<PathBuf>,
    /// Extra worktree directories to check for unregistered orphans.
    pub extra_roots: Vec<PathBuf>,
    /// Skip git status checks (fast path for `ps` / `kill`)
    pub skip_git_status: bool,
    /// Skip parallel disk sizing for near-instant process/git scans.
    pub no_size: bool,
    /// Skip `gh pr list` lookups.
    pub offline: bool,
    /// Filter to a specific repository name (case-insensitive substring).
    pub repo_filter: Option<String>,
    /// Filter to a specific harness.
    pub harness_filter: Option<Harness>,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            scan_dirs: Vec::new(),
            repos: Vec::new(),
            extra_roots: Vec::new(),
            skip_git_status: false,
            no_size: false,
            offline: false,
            repo_filter: None,
            harness_filter: None,
        }
    }
}

#[derive(Debug, Clone)]
struct CandidateWorktree {
    path: PathBuf,
    repo_name: String,
    repo_root: Option<PathBuf>,
    harness: Harness,
    is_main: bool,
    is_orphan_dir: bool,
    porcelain: Option<PorcelainWorktree>,
}

/// Detect which harness owns a worktree based on its path.
pub fn detect_harness(path: &Path) -> Harness {
    let s = path.to_string_lossy().to_lowercase();
    if s.contains("/.t3/worktrees/") || s.contains("/.t3/scratch/") {
        Harness::T3
    } else if s.contains("/.claude/worktrees/") {
        Harness::Claude
    } else if s.contains("/.codex/worktrees/") {
        Harness::Codex
    } else if s.contains("/.cursor/worktrees/") {
        Harness::Cursor
    } else if s.contains("/conductor/workspaces/") {
        Harness::Conductor
    } else {
        Harness::Git
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Known agent worktree parent directories under `$HOME`.
fn default_agent_roots(home: &Path) -> Vec<(PathBuf, Harness, usize)> {
    // Tuple: (base_dir, harness, depth_of_worktree_dirs)
    // depth=2: ~/.t3/worktrees/<repo>/<wt>, ~/.codex/worktrees/<id>/<repo>
    // depth=1: ~/.claude/worktrees/<wt>, ~/.cursor/worktrees/<wt>
    vec![
        (home.join(".t3/worktrees"), Harness::T3, 2),
        (home.join(".codex/worktrees"), Harness::Codex, 2),
        (home.join(".claude/worktrees"), Harness::Claude, 1),
        (home.join(".cursor/worktrees"), Harness::Cursor, 2),
        (home.join("conductor/workspaces"), Harness::Conductor, 2),
    ]
}

fn default_dev_dirs(home: &Path) -> Vec<PathBuf> {
    [
        "Development",
        "dev",
        "code",
        "Code",
        "projects",
        "Projects",
        "src",
        "workspace",
        "repos",
    ]
    .iter()
    .map(|d| home.join(d))
    .filter(|p| p.is_dir())
    .collect()
}

fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Discover all repositories and worktrees across agent roots + dev directories,
/// collect git status, PR status, live processes, and disk usage in parallel.
pub fn run_scan(opts: &ScanOptions) -> ScanReport {
    let started = Instant::now();
    let home = home_dir();

    // 1. Collect all seed git repositories
    let mut repo_roots: HashSet<PathBuf> = HashSet::new();

    for r in &opts.repos {
        if let Some(root) = resolve_main_repo_root(r) {
            repo_roots.insert(canonical_or_self(&root));
        }
    }

    let mut scan_dirs = opts.scan_dirs.clone();
    if scan_dirs.is_empty() && opts.repos.is_empty() {
        if let Some(ref h) = home {
            scan_dirs.extend(default_dev_dirs(h));
        }
        // Also include cwd's repo if we're inside one
        if let Ok(cwd) = std::env::current_dir() {
            if let Some(root) = resolve_main_repo_root(&cwd) {
                repo_roots.insert(canonical_or_self(&root));
            }
        }
    }

    for dir in &scan_dirs {
        collect_repos_in_dir(dir, 2, &mut repo_roots);
    }

    // Also inspect known agent worktree roots so we find repos even if they live outside ~/Development
    let mut agent_leaf_dirs: Vec<(PathBuf, Harness)> = Vec::new();
    if opts.repos.is_empty() {
        if let Some(ref h) = home {
            for (root, harness, depth) in default_agent_roots(h) {
                if root.is_dir() {
                    collect_dirs_at_depth(&root, depth, harness, &mut agent_leaf_dirs);
                }
            }
        }
    }
    for extra in &opts.extra_roots {
        if extra.is_dir() {
            collect_dirs_at_depth(extra, 1, detect_harness(extra), &mut agent_leaf_dirs);
        }
    }

    for (leaf, _) in &agent_leaf_dirs {
        if leaf.join(".git").exists() {
            if let Some(root) = resolve_main_repo_root(leaf) {
                repo_roots.insert(canonical_or_self(&root));
            }
        }
    }

    // 2. Enumerate `git worktree list --porcelain` for every discovered repo
    let mut candidates: BTreeMap<PathBuf, CandidateWorktree> = BTreeMap::new();
    let mut default_refs: HashMap<PathBuf, Option<String>> = HashMap::new();

    let repo_list: Vec<PathBuf> = repo_roots.into_iter().collect();
    let repo_results: Vec<(PathBuf, Option<String>, Vec<PorcelainWorktree>)> = repo_list
        .par_iter()
        .map(|repo_root| {
            let def_ref = detect_default_ref(repo_root);
            let wts = list_porcelain_worktrees(repo_root).unwrap_or_default();
            (repo_root.clone(), def_ref, wts)
        })
        .collect();

    for (repo_root, def_ref, wts) in repo_results {
        default_refs.insert(repo_root.clone(), def_ref);
        let repo_name = repo_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| repo_root.display().to_string());

        // Only include repos that actually have >=1 linked worktree (or were explicitly requested)
        let has_linked = wts.len() > 1;
        let explicitly_requested = opts
            .repos
            .iter()
            .any(|r| canonical_or_self(r) == repo_root);
        if !has_linked && !explicitly_requested {
            continue;
        }

        for (idx, wt) in wts.into_iter().enumerate() {
            if wt.bare || wt.prunable || !wt.path.exists() {
                continue;
            }
            let canon = canonical_or_self(&wt.path);
            let is_main = idx == 0 || canon == repo_root;
            let harness = if is_main {
                Harness::Git
            } else {
                detect_harness(&canon)
            };

            candidates.insert(
                canon.clone(),
                CandidateWorktree {
                    path: canon,
                    repo_name: repo_name.clone(),
                    repo_root: Some(repo_root.clone()),
                    harness,
                    is_main,
                    is_orphan_dir: false,
                    porcelain: Some(wt),
                },
            );
        }
    }

    // 3. Any directory inside an agent worktree root that was NOT registered by any git repo
    // is an unregistered orphan directory still eating disk space!
    for (leaf, harness) in agent_leaf_dirs {
        if !leaf.is_dir() {
            continue;
        }
        let canon = canonical_or_self(&leaf);
        if candidates.contains_key(&canon) {
            continue;
        }
        // Infer repo name from parent directory (e.g. ~/.t3/worktrees/<repo>/<wt>)
        let repo_name = canon
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".to_string());

        candidates.insert(
            canon.clone(),
            CandidateWorktree {
                path: canon,
                repo_name,
                repo_root: None,
                harness,
                is_main: false,
                is_orphan_dir: true,
                porcelain: None,
            },
        );
    }

    // Apply early filters before expensive sizing/PR calls
    let filtered_candidates: Vec<CandidateWorktree> = candidates
        .into_values()
        .filter(|c| {
            if let Some(ref rf) = opts.repo_filter {
                if !c.repo_name.to_lowercase().contains(&rf.to_lowercase()) {
                    return false;
                }
            }
            if let Some(hf) = opts.harness_filter {
                if c.harness != hf && !c.is_main {
                    return false;
                }
            }
            true
        })
        .collect();

    // 4. Snapshot processes once for the entire machine & attribute to worktrees
    let wt_paths: Vec<PathBuf> = filtered_candidates.iter().map(|c| c.path.clone()).collect();
    let raw_procs = snapshot_processes();
    let mut proc_map = attribute_processes(&wt_paths, &raw_procs);

    // 5. Fetch GitHub PRs in parallel (one batched `gh pr list` per unique repo)
    let pr_maps: HashMap<PathBuf, HashMap<String, PrInfo>> = if opts.offline {
        HashMap::new()
    } else {
        let unique_repos: Vec<PathBuf> = filtered_candidates
            .iter()
            .filter_map(|c| c.repo_root.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        unique_repos
            .par_iter()
            .map(|repo_root| (repo_root.clone(), fetch_prs_for_repo(repo_root, 200)))
            .collect()
    };

    // 6. Inspect git status + disk usage per worktree in parallel
    let mut worktrees: Vec<WorktreeInfo> = filtered_candidates
        .into_par_iter()
        .map(|cand| {
            let def_ref = cand
                .repo_root
                .as_ref()
                .and_then(|r| default_refs.get(r))
                .and_then(|o| o.as_deref());

            let git_info = if cand.is_orphan_dir {
                Default::default()
            } else if opts.skip_git_status {
                let (p_branch, p_sha, p_det) = match cand.porcelain {
                    Some(ref p) => (p.branch.clone(), p.head_sha.clone(), p.detached),
                    None => (None, None, false),
                };
                crate::model::GitStatusInfo {
                    branch: p_branch,
                    head_sha: p_sha,
                    detached: p_det,
                    ..Default::default()
                }
            } else {
                let (p_branch, p_sha, p_det) = match cand.porcelain {
                    Some(ref p) => (p.branch.clone(), p.head_sha.clone(), p.detached),
                    None => (None, None, false),
                };
                inspect_worktree_git(&cand.path, def_ref, p_branch, p_sha, p_det)
            };

            let pr = cand
                .repo_root
                .as_ref()
                .and_then(|r| pr_maps.get(r))
                .and_then(|m| git_info.branch.as_ref().and_then(|b| m.get(b)))
                .cloned();

            // Skip expensive disk walks on main checkouts (never reaped) or when --no-size is set
            let (size_bytes, space_hogs, last_mod) = if opts.no_size || cand.is_main {
                (None, Vec::new(), quick_last_modified_secs(&cand.path))
            } else {
                let (sz, hogs, lm) = measure_directory(&cand.path);
                (Some(sz), hogs, lm)
            };

            let processes = proc_map.get(&cand.path).cloned().unwrap_or_default();
            let has_active_agent = processes
                .iter()
                .any(|p| p.role == crate::model::ProcessRole::AgentOrShell);

            let verdict = compute_verdict(
                cand.is_main,
                cand.is_orphan_dir,
                &git_info,
                pr.as_ref(),
                has_active_agent,
            );

            WorktreeInfo {
                path: cand.path,
                repo_name: cand.repo_name,
                repo_root: cand.repo_root,
                harness: cand.harness,
                is_main: cand.is_main,
                is_orphan_dir: cand.is_orphan_dir,
                git: git_info,
                pr,
                size_bytes,
                space_hogs,
                processes,
                last_modified_secs_ago: last_mod,
                verdict,
            }
        })
        .collect();

    // Free proc_map early
    proc_map.clear();

    // Default sort: reapable first, then largest disk size descending
    worktrees.sort_by(|a, b| {
        a.verdict
            .sort_rank()
            .cmp(&b.verdict.sort_rank())
            .then_with(|| b.size_bytes.unwrap_or(0).cmp(&a.size_bytes.unwrap_or(0)))
            .then_with(|| a.path.cmp(&b.path))
    });

    let disk = home
        .as_deref()
        .and_then(disk_stats_for)
        .or_else(|| disk_stats_for(Path::new("/")));

    ScanReport {
        scanned_at_unix: now_unix(),
        duration_ms: started.elapsed().as_millis() as u64,
        disk,
        worktrees,
    }
}

fn collect_repos_in_dir(dir: &Path, depth_left: usize, out: &mut HashSet<PathBuf>) {
    if depth_left == 0 || !dir.is_dir() {
        return;
    }
    if dir.join(".git").exists() {
        if let Some(root) = resolve_main_repo_root(dir) {
            out.insert(canonical_or_self(&root));
        }
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if name_s.starts_with('.') || name_s == "node_modules" || name_s == "target" {
            continue;
        }
        collect_repos_in_dir(&p, depth_left - 1, out);
    }
}

fn collect_dirs_at_depth(
    dir: &Path,
    depth: usize,
    harness: Harness,
    out: &mut Vec<(PathBuf, Harness)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        if depth <= 1 {
            out.push((p, harness));
        } else if p.join(".git").exists() {
            // Sometimes a worktree sits shallower than expected
            out.push((p, harness));
        } else {
            collect_dirs_at_depth(&p, depth - 1, harness, out);
        }
    }
}
