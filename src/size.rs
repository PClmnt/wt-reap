use crate::model::{DiskStats, SpaceHog};
use rayon::prelude::*;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Heavy artifact directory names we specifically break out in the inspector.
const KNOWN_HOG_NAMES: &[&str] = &[
    "node_modules",
    ".venv",
    "venv",
    ".eval-runs",
    "target",
    ".next",
    ".nuxt",
    ".turbo",
    ".cache",
    "dist",
    "build",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    "coverage",
    ".gradle",
    "Pods",
];

/// Fast work-stealing parallel directory size calculation using allocated disk blocks
/// (`st_blocks * 512` on Unix), plus a breakdown of heavy artifact directories and latest edit mtime.
///
/// Uses composable Rayon work-stealing directly over `std::fs::read_dir` (no channel/sort overhead,
/// no nested thread-pool deadlock, zero `PathBuf`/HashMap churn inside `node_modules` / `.venv`).
pub fn measure_directory(root: &Path) -> (u64, Vec<SpaceHog>, Option<u64>) {
    let latest_mtime_secs = AtomicU64::new(
        std::fs::symlink_metadata(root)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0),
    );

    let (total_bytes, mut hogs) = walk_top(root, root, &latest_mtime_secs);
    hogs.retain(|h| h.bytes >= 10 * 1024 * 1024); // >= 10 MiB
    hogs.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    hogs.truncate(6);

    let latest = latest_mtime_secs.load(Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let secs_ago = if latest > 0 {
        Some(now.saturating_sub(latest))
    } else {
        None
    };

    (total_bytes, hogs, secs_ago)
}

fn update_max_atomic(atom: &AtomicU64, val: u64) {
    let mut cur = atom.load(Ordering::Relaxed);
    while val > cur {
        match atom.compare_exchange_weak(cur, val, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

/// Fast pure-sum walk inside a known heavy artifact directory (e.g. `node_modules`, `.venv`).
/// Zero string allocations, zero mtime checks, full Rayon work-stealing on subdirs.
fn sum_dir_bytes(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let entries: Vec<_> = rd.flatten().collect();
    if entries.is_empty() {
        return 0;
    }

    let mut local_bytes = 0u64;
    let mut subdirs = Vec::new();

    for entry in entries {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            subdirs.push(entry.path());
        } else if ft.is_file() || ft.is_symlink() {
            if let Ok(meta) = entry.metadata() {
                let b = meta.blocks().saturating_mul(512);
                local_bytes = local_bytes.saturating_add(if b > 0 { b } else { meta.len() });
            }
        }
    }

    let sub_bytes: u64 = if subdirs.len() >= 4 {
        subdirs.par_iter().map(|p| sum_dir_bytes(p)).sum()
    } else {
        subdirs.iter().map(|p| sum_dir_bytes(p)).sum()
    };

    local_bytes.saturating_add(sub_bytes)
}

fn walk_top(root: &Path, dir: &Path, latest_mtime: &AtomicU64) -> (u64, Vec<SpaceHog>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, Vec::new());
    };
    let entries: Vec<_> = rd.flatten().collect();
    if entries.is_empty() {
        return (0, Vec::new());
    }

    let mut local_bytes = 0u64;
    let mut normal_subdirs = Vec::new();
    let mut hog_subdirs = Vec::new();

    for entry in entries {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        let name = entry.file_name();
        let name_s = name.to_string_lossy();

        if ft.is_dir() {
            // Never double-count nested agent worktree containers if walking a main repo
            if name_s == "worktrees"
                && dir
                    .file_name()
                    .map(|n| n == ".claude" || n == ".git")
                    .unwrap_or(false)
            {
                continue;
            }
            if KNOWN_HOG_NAMES.contains(&name_s.as_ref()) {
                hog_subdirs.push(path);
            } else {
                normal_subdirs.push(path);
            }
        } else if ft.is_file() || ft.is_symlink() {
            if let Ok(meta) = entry.metadata() {
                let b = meta.blocks().saturating_mul(512);
                local_bytes = local_bytes.saturating_add(if b > 0 { b } else { meta.len() });

                if ft.is_file() {
                    let is_git_noise = dir.ends_with(".git/logs")
                        || dir.ends_with(".git/objects")
                        || name_s == "FETCH_HEAD";
                    if !is_git_noise {
                        if let Ok(mtime) = meta.modified() {
                            if let Ok(d) = mtime.duration_since(UNIX_EPOCH) {
                                update_max_atomic(latest_mtime, d.as_secs());
                            }
                        }
                    }
                }
            }
        }
    }

    let hog_results: Vec<SpaceHog> = hog_subdirs
        .par_iter()
        .map(|p| {
            let bytes = sum_dir_bytes(p);
            let rel_path = p
                .strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .into_owned();
            SpaceHog { rel_path, bytes }
        })
        .collect();

    let normal_results: Vec<(u64, Vec<SpaceHog>)> = normal_subdirs
        .par_iter()
        .map(|p| walk_top(root, p, latest_mtime))
        .collect();

    let mut total = local_bytes;
    let mut all_hogs = Vec::new();
    for h in hog_results {
        total = total.saturating_add(h.bytes);
        all_hogs.push(h);
    }
    for (b, mut hs) in normal_results {
        total = total.saturating_add(b);
        all_hogs.append(&mut hs);
    }

    (total, all_hogs)
}

/// Fast fallback when `--no-size` is requested: check just top-level & `.git` mtime.
pub fn quick_last_modified_secs(root: &Path) -> Option<u64> {
    let mut latest: Option<SystemTime> = None;
    for candidate in [
        root.to_path_buf(),
        root.join(".git"),
        root.join(".git/index"),
        root.join(".git/HEAD"),
    ] {
        if let Ok(meta) = std::fs::metadata(&candidate) {
            if let Ok(mtime) = meta.modified() {
                latest = match latest {
                    Some(prev) if prev >= mtime => Some(prev),
                    _ => Some(mtime),
                };
            }
        }
    }
    latest.and_then(|m| SystemTime::now().duration_since(m).ok().map(|d| d.as_secs()))
}

/// Query filesystem usage stats (`statvfs`) for the mount hosting `path`.
pub fn disk_stats_for(path: &Path) -> Option<DiskStats> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }

    let frag_size = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    let total_bytes = (stat.f_blocks as u64).saturating_mul(frag_size);
    let available_bytes = (stat.f_bavail as u64).saturating_mul(frag_size);
    let used_bytes = total_bytes.saturating_sub(available_bytes);
    let used_pct = if total_bytes > 0 {
        (used_bytes as f64 / total_bytes as f64) * 100.0
    } else {
        0.0
    };

    Some(DiskStats {
        mount_path: path.to_path_buf(),
        total_bytes,
        available_bytes,
        used_pct,
    })
}
