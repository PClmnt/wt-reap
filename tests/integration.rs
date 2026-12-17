use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git failed to spawn");
    assert!(
        out.status.success(),
        "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn end_to_end_scan_and_safe_clean() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("my-repo");
    std::fs::create_dir_all(&repo).unwrap();

    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.name", "Test"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);

    std::fs::write(repo.join("README.md"), "# hello\n").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "initial"]);

    // 1. Clean worktree (at same commit as main -> safely reapable / merged)
    let wt_clean = tmp.path().join("wt-clean");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/already-merged",
            wt_clean.to_str().unwrap(),
        ],
    );

    // 2. Dirty worktree (uncommitted change -> MUST be protected)
    let wt_dirty = tmp.path().join("wt-dirty");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/wip-dirty",
            wt_dirty.to_str().unwrap(),
        ],
    );
    std::fs::write(wt_dirty.join("untracked.txt"), "keep me\n").unwrap();

    // 3. Unpushed worktree (1 commit ahead of main -> MUST be protected)
    let wt_ahead = tmp.path().join("wt-ahead");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/unpushed-work",
            wt_ahead.to_str().unwrap(),
        ],
    );
    std::fs::write(wt_ahead.join("new.txt"), "important commit\n").unwrap();
    run_git(&wt_ahead, &["add", "."]);
    run_git(&wt_ahead, &["commit", "-m", "unpushed commit"]);

    // 4. Unregistered orphan directory inside an extra root -> safely reapable
    let orphan_root = tmp.path().join("fake-agent-root");
    let orphan_dir = orphan_root.join("leftover-wt");
    std::fs::create_dir_all(&orphan_dir).unwrap();
    std::fs::write(orphan_dir.join("junk.bin"), vec![0u8; 4096]).unwrap();

    let bin = env!("CARGO_BIN_EXE_wt-reap");

    // Scan JSON
    let scan_out = Command::new(bin)
        .args([
            "scan",
            "--repo-path",
            repo.to_str().unwrap(),
            "--root",
            orphan_root.to_str().unwrap(),
            "--offline",
            "--json",
        ])
        .output()
        .expect("wt-reap scan failed");
    assert!(
        scan_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&scan_out.stderr)
    );

    let json: serde_json::Value = serde_json::from_slice(&scan_out.stdout).unwrap();
    let wts = json["worktrees"].as_array().unwrap();

    let verdict_for = |suffix: &str| -> String {
        wts.iter()
            .find(|w| w["path"].as_str().unwrap().ends_with(suffix))
            .unwrap_or_else(|| panic!("missing {suffix} in {wts:#?}"))["verdict"]
            .as_str()
            .unwrap()
            .to_string()
    };

    assert_eq!(verdict_for("my-repo"), "main");
    assert_eq!(verdict_for("wt-clean"), "reapable_merged");
    assert_eq!(verdict_for("wt-dirty"), "dirty");
    assert_eq!(verdict_for("wt-ahead"), "unpushed");
    assert_eq!(verdict_for("leftover-wt"), "orphan");

    // Dry-run clean should leave everything on disk
    let dry_out = Command::new(bin)
        .args([
            "clean",
            "--repo-path",
            repo.to_str().unwrap(),
            "--root",
            orphan_root.to_str().unwrap(),
            "--offline",
        ])
        .output()
        .expect("wt-reap clean dry-run failed");
    assert!(dry_out.status.success());
    assert!(wt_clean.exists());
    assert!(orphan_dir.exists());

    // Actual clean with --yes should remove ONLY wt-clean and leftover-wt
    let clean_out = Command::new(bin)
        .args([
            "clean",
            "--repo-path",
            repo.to_str().unwrap(),
            "--root",
            orphan_root.to_str().unwrap(),
            "--offline",
            "--yes",
        ])
        .output()
        .expect("wt-reap clean --yes failed");
    assert!(
        clean_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&clean_out.stderr)
    );

    assert!(!wt_clean.exists(), "wt-clean should have been reaped");
    assert!(!orphan_dir.exists(), "orphan_dir should have been reaped");
    assert!(repo.exists(), "main checkout must NEVER be removed");
    assert!(wt_dirty.exists(), "dirty worktree must be protected");
    assert!(wt_ahead.exists(), "unpushed worktree must be protected");
}
