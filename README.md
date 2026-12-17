# wt-reap

**Fast, safety-first CLI & TUI for reaping stale AI-agent git worktrees and orphaned dev-server processes.**

Running parallel coding agents (T3 Code, Claude Code, Codex, Cursor, Conductor) quietly leaves behind hundreds of gigabytes of forgotten worktrees (`node_modules`, `.venv`, `.eval-runs`, build caches) and hundreds of orphaned dev processes (`django runserver`, `vite`, `esbuild`, `celery`, `storybook`, headless Chrome) burning RAM and battery.

`git worktree prune` doesn't know about merged PRs, live agent PIDs, or running dev stacks. `htop` shows 300 flat `node`/`python` rows instead of grouping them by worktree.

`wt-reap` is a single native Rust binary (macOS + Linux) that connects all of those signals in one place.

## Features

- **Multi-harness auto-discovery** — Finds linked worktrees across `~/.t3/worktrees`, `~/.codex/worktrees`, `~/.claude/worktrees`, `~/.cursor/worktrees`, `~/conductor/workspaces`, `.claude/worktrees` inside repos, and any git repo under `~/Development` (or `--scan-dir` / `--repo-path`). Also detects unregistered orphan directories left behind on disk.
- **Safety-first verdicts** — Never removes a main checkout (`MAIN`). Protects worktrees with active agents/shells/editors (`ACTIVE`), uncommitted/untracked files (`DIRTY`), or unpushed commits (`UNPUSHED`). Flags clean/merged worktrees (`MERGED`, `CLEAN`, `ORPHAN`).
- **Worktree-grouped process & port view** — Maps every live process (via `/proc` on Linux or batched `ps` + `lsof` on macOS) and listening TCP port to its exact worktree, separating active coding agents/shells from background dev-server stacks.
- **Fast parallel disk sizing + space-hog breakdown** — Uses allocated disk blocks (`st_blocks`) in parallel and surfaces the biggest culprits (`node_modules`, `.venv`, `.eval-runs`, `target`, `.next`, etc.).
- **GitHub PR awareness** — Optional single batched `gh pr list` per repo to highlight merged/closed PRs (pass `--offline` to skip).
- **Interactive TUI + automation-ready CLI** — Browse, filter, sort, kill orphaned dev stacks, or reap worktrees interactively (`wt-reap tui`), or run on a cron/systemd timer with `--disk-threshold 85 --disk-target 75`.

## Install

```bash
cargo install --path .
```

Or build a release binary:

```bash
cargo build --release
# binary at ./target/release/wt-reap
```

## Quick Start

```bash
# 1. One-screen health check of disk usage, reclaimable worktrees, and orphan processes
wt-reap doctor

# 2. Full table of all discovered worktrees (disk, age, procs/RAM, PR status, space hogs)
wt-reap scan

# 3. Interactive TUI (Space select, a select safe, x kill dev procs, d reap, s sort, / filter)
wt-reap tui

# 4. Inspect running dev servers & listening ports grouped by worktree
wt-reap ps
wt-reap ps --orphans

# 5. Stop orphaned dev-server stacks (dry-run by default; pass --yes to send signals)
wt-reap kill --orphans
wt-reap kill --orphans --yes

# 6. Safely reap stale clean/merged worktrees (dry-run by default)
wt-reap clean
wt-reap clean --merged --yes
wt-reap clean --older-than 3d --kill-processes --yes

# 7. Cron / VPS disk-guardian mode (no-op unless disk >= 85%, stops once below 75%)
wt-reap clean --disk-threshold 85 --disk-target 75 --kill-processes --yes
```

## Safety Guarantees

1. **Dry-run by default**: `clean` and `kill` never modify anything without `--yes`.
2. **Main checkouts are untouchable**: Even with `--force`, `wt-reap` refuses to remove a repository's primary checkout.
3. **Active agents are protected**: Live shells, editors, and coding agents (`claude`, `codex`, `agy`, `antigravity`, `t3-code`, `cursor`, `nvim`, `zsh`, etc.) protect their worktree from reaping and are never killed by `wt-reap kill`.
4. **Dirty & unpushed work is protected**: Uncommitted edits, untracked files, and commits ahead of upstream / the default branch are marked `DIRTY` or `UNPUSHED` and skipped unless `--force` is explicitly passed.
5. **Machine-readable output**: Pass `--json` to `scan`, `ps`, `clean`, or `doctor` for scripting or piping into dashboards.

## License

MIT — see [LICENSE](LICENSE).
