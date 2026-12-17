use crate::model::GitStatusInfo;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct PorcelainWorktree {
    pub path: PathBuf,
    pub head_sha: Option<String>,
    pub branch: Option<String>,
    pub detached: bool,
    pub bare: bool,
    pub prunable: bool,
}

/// Parse `git worktree list --porcelain` for a repository.
pub fn list_porcelain_worktrees(repo_root: &Path) -> Result<Vec<PorcelainWorktree>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .with_context(|| format!("failed to run git worktree list in {}", repo_root.display()))?;

    if !out.status.success() {
        bail!(
            "git worktree list failed in {}: {}",
            repo_root.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    Ok(parse_porcelain_output(&String::from_utf8_lossy(&out.stdout)))
}

pub fn parse_porcelain_output(stdout: &str) -> Vec<PorcelainWorktree> {
    let mut results = Vec::new();
    let mut current: Option<PorcelainWorktree> = None;

    for raw_line in stdout.lines() {
        let line = raw_line.trim_end();
        if line.is_empty() {
            if let Some(wt) = current.take() {
                results.push(wt);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            if let Some(wt) = current.take() {
                results.push(wt);
            }
            current = Some(PorcelainWorktree {
                path: PathBuf::from(rest),
                head_sha: None,
                branch: None,
                detached: false,
                bare: false,
                prunable: false,
            });
        } else if let Some(ref mut wt) = current {
            if let Some(sha) = line.strip_prefix("HEAD ") {
                wt.head_sha = Some(sha.to_string());
            } else if let Some(branch_ref) = line.strip_prefix("branch ") {
                let short = branch_ref
                    .strip_prefix("refs/heads/")
                    .unwrap_or(branch_ref)
                    .to_string();
                wt.branch = Some(short);
            } else if line == "detached" {
                wt.detached = true;
            } else if line == "bare" {
                wt.bare = true;
            } else if line.starts_with("prunable") {
                wt.prunable = true;
            }
        }
    }
    if let Some(wt) = current {
        results.push(wt);
    }
    results
}

/// Resolve the main repository root (the first entry in `git worktree list`) from any worktree or repo.
pub fn resolve_main_repo_root(path: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let common_raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let common = if Path::new(&common_raw).is_absolute() {
        PathBuf::from(common_raw)
    } else {
        path.join(common_raw)
    };
    let canonical = std::fs::canonicalize(&common).unwrap_or(common);
    // Usually `<repo>/.git` -> parent is `<repo>`
    if canonical.file_name().map(|n| n == ".git").unwrap_or(false) {
        canonical.parent().map(Path::to_path_buf)
    } else {
        Some(canonical)
    }
}

/// Detect the default base ref (e.g. `origin/main`, `origin/master`, `main`, `master`) for a repo.
pub fn detect_default_ref(repo_root: &Path) -> Option<String> {
    // 1. origin/HEAD symbolic ref
    if let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"])
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }

    // 2. Fallback common candidates
    for candidate in ["origin/main", "origin/master", "main", "master"] {
        if let Ok(out) = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["rev-parse", "--verify", "--quiet", candidate])
            .output()
        {
            if out.status.success() {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

/// Inspect dirty files, untracked files, upstream ahead count, and whether HEAD is already
/// reachable from the default branch.
pub fn inspect_worktree_git(
    wt_path: &Path,
    default_ref: Option<&str>,
    porcelain_branch: Option<String>,
    porcelain_sha: Option<String>,
    porcelain_detached: bool,
) -> GitStatusInfo {
    let mut info = GitStatusInfo {
        branch: porcelain_branch,
        head_sha: porcelain_sha,
        detached: porcelain_detached,
        ..Default::default()
    };

    // Fast status check (`--porcelain=v1` avoids lock contention with `--no-optional-locks`)
    if let Ok(out) = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(wt_path)
        .args(["status", "--porcelain=v1", "--untracked-files=normal"])
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if line.starts_with("??") {
                    info.untracked_files += 1;
                } else if !line.is_empty() {
                    info.dirty_files += 1;
                }
            }
        }
    }

    // Check upstream ahead count (`@{upstream}..HEAD`)
    if let Ok(out) = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(wt_path)
        .args(["rev-list", "--count", "@{upstream}..HEAD"])
        .output()
    {
        if out.status.success() {
            info.has_upstream = true;
            info.ahead_commits = String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse::<usize>()
                .unwrap_or(0);
        }
    }

    // Check if HEAD is an ancestor of default_ref (i.e. already merged or 0 commits ahead of main)
    if let Some(base) = default_ref {
        if let Ok(out) = Command::new("git")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .arg("-C")
            .arg(wt_path)
            .args(["merge-base", "--is-ancestor", "HEAD", base])
            .output()
        {
            if out.status.success() {
                info.merged_into_default = true;
                // Even if there was no upstream tracking branch, if HEAD is already in origin/main,
                // there is no unpushed work at risk.
                info.ahead_commits = 0;
            } else if !info.has_upstream {
                // No upstream and NOT in origin/main -> count commits ahead of default_ref!
                if let Ok(cnt_out) = Command::new("git")
                    .env("GIT_OPTIONAL_LOCKS", "0")
                    .arg("-C")
                    .arg(wt_path)
                    .args(["rev-list", "--count", &format!("{base}..HEAD")])
                    .output()
                {
                    if cnt_out.status.success() {
                        info.ahead_commits = String::from_utf8_lossy(&cnt_out.stdout)
                            .trim()
                            .parse::<usize>()
                            .unwrap_or(0);
                    }
                }
            }
        }
    }

    info
}

/// Remove a git worktree via `git worktree remove` (with `--force` only when explicitly requested).
pub fn remove_worktree(repo_root: &Path, wt_path: &Path, force: bool) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_root).args(["worktree", "remove"]);
    if force {
        cmd.arg("--force");
    }
    cmd.arg(wt_path);

    let out = cmd
        .output()
        .with_context(|| format!("failed to invoke git worktree remove for {}", wt_path.display()))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git worktree remove failed: {stderr}");
    }
    Ok(())
}

/// Run `git worktree prune` on a repository.
pub fn prune_worktrees(repo_root: &Path) -> Result<()> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "prune"])
        .output()
        .with_context(|| format!("failed to run git worktree prune in {}", repo_root.display()))?;
    if !out.status.success() {
        bail!(
            "git worktree prune failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Return GitHub `owner/repo` slug if `origin` points to GitHub.
pub fn github_slug(repo_root: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    parse_github_slug(&url)
}

pub fn parse_github_slug(url: &str) -> Option<String> {
    let rest = if let Some(r) = url.strip_prefix("git@github.com:") {
        r
    } else if let Some(r) = url.strip_prefix("https://github.com/") {
        r
    } else if let Some(r) = url.strip_prefix("ssh://git@github.com/") {
        r
    } else {
        return None;
    };
    let clean = rest.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = clean.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_worktrees() {
        let sample = "\
worktree /Users/dev/repo
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /Users/dev/.t3/worktrees/repo/wt-1
HEAD 2222222222222222222222222222222222222222
branch refs/heads/feat/cool

worktree /Users/dev/.codex/worktrees/abc/repo
HEAD 3333333333333333333333333333333333333333
detached
prunable gitdir file points to non-existent location
";
        let wts = parse_porcelain_output(sample);
        assert_eq!(wts.len(), 3);
        assert_eq!(wts[0].branch.as_deref(), Some("main"));
        assert_eq!(wts[1].branch.as_deref(), Some("feat/cool"));
        assert!(wts[2].detached);
        assert!(wts[2].prunable);
    }

    #[test]
    fn parses_github_slugs() {
        assert_eq!(
            parse_github_slug("git@github.com:PClmnt/wt-reap.git").as_deref(),
            Some("PClmnt/wt-reap")
        );
        assert_eq!(
            parse_github_slug("https://github.com/templi-ai/templi.git").as_deref(),
            Some("templi-ai/templi")
        );
        assert_eq!(
            parse_github_slug("ssh://git@github.com/org/repo").as_deref(),
            Some("org/repo")
        );
        assert_eq!(parse_github_slug("https://gitlab.com/a/b.git"), None);
    }
}
