use crate::model::{ProcessInfo, ProcessRole};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct RawProcess {
    pub pid: u32,
    pub ppid: u32,
    pub rss_bytes: u64,
    pub cpu_pct: f32,
    pub comm: String,
    pub args: String,
    pub cwd: Option<PathBuf>,
    pub ports: Vec<u16>,
}

/// Snapshot all accessible user processes on the machine, plus their CWDs and listening TCP ports.
pub fn snapshot_processes() -> Vec<RawProcess> {
    let self_pid = std::process::id();

    #[cfg(target_os = "linux")]
    let mut procs = snapshot_linux(self_pid);

    #[cfg(not(target_os = "linux"))]
    let mut procs = snapshot_macos(self_pid);

    procs.sort_by_key(|p| p.pid);
    procs
}

#[cfg(not(target_os = "linux"))]
fn snapshot_macos(self_pid: u32) -> Vec<RawProcess> {
    let mut procs = parse_ps_output(self_pid);
    if procs.is_empty() {
        return procs;
    }

    let cwds = fetch_lsof_cwds();
    let ports = fetch_lsof_listening_ports();

    for p in &mut procs {
        if let Some(c) = cwds.get(&p.pid) {
            p.cwd = Some(c.clone());
        }
        if let Some(ps) = ports.get(&p.pid) {
            p.ports = ps.clone();
        }
    }

    procs
}

#[cfg(not(target_os = "linux"))]
fn parse_ps_output(self_pid: u32) -> Vec<RawProcess> {
    let Ok(out) = Command::new("ps")
        .args(["-axo", "pid=,ppid=,rss=,%cpu=,comm="])
        .output()
    else {
        return Vec::new();
    };
    let Ok(args_out) = Command::new("ps").args(["-axo", "pid=,args="]).output() else {
        return Vec::new();
    };

    let mut args_map: HashMap<u32, String> = HashMap::new();
    for line in String::from_utf8_lossy(&args_out.stdout).lines() {
        let trimmed = line.trim_start();
        if let Some((pid_str, rest)) = trimmed.split_once(char::is_whitespace) {
            if let Ok(pid) = pid_str.parse::<u32>() {
                args_map.insert(pid, rest.trim().to_string());
            }
        }
    }

    let mut procs = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 5 {
            continue;
        }
        let Ok(pid) = parts[0].parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let ppid = parts[1].parse::<u32>().unwrap_or(0);
        let rss_kb = parts[2].parse::<u64>().unwrap_or(0);
        let cpu_pct = parts[3].parse::<f32>().unwrap_or(0.0);
        let comm_full = parts[4..].join(" ");
        let comm = Path::new(&comm_full)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or(comm_full);
        let args = args_map.remove(&pid).unwrap_or_else(|| comm.clone());

        procs.push(RawProcess {
            pid,
            ppid,
            rss_bytes: rss_kb.saturating_mul(1024),
            cpu_pct,
            comm,
            args,
            cwd: None,
            ports: Vec::new(),
        });
    }
    procs
}

#[cfg(not(target_os = "linux"))]
fn fetch_lsof_cwds() -> HashMap<u32, PathBuf> {
    let mut map = HashMap::new();
    let Ok(out) = Command::new("lsof")
        .args(["-a", "-d", "cwd", "-Fn"])
        .output()
    else {
        return map;
    };

    let mut current_pid: Option<u32> = None;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(pid_str) = line.strip_prefix('p') {
            current_pid = pid_str.parse::<u32>().ok();
        } else if let Some(path_str) = line.strip_prefix('n') {
            if let Some(pid) = current_pid {
                if path_str.starts_with('/') {
                    map.insert(pid, PathBuf::from(path_str));
                }
            }
        }
    }
    map
}

#[cfg(not(target_os = "linux"))]
fn fetch_lsof_listening_ports() -> HashMap<u32, Vec<u16>> {
    let mut map: HashMap<u32, Vec<u16>> = HashMap::new();
    let Ok(out) = Command::new("lsof")
        .args(["-iTCP", "-sTCP:LISTEN", "-P", "-n", "-Fn"])
        .output()
    else {
        return map;
    };

    let mut current_pid: Option<u32> = None;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(pid_str) = line.strip_prefix('p') {
            current_pid = pid_str.parse::<u32>().ok();
        } else if let Some(net_str) = line.strip_prefix('n') {
            if let Some(pid) = current_pid {
                if let Some(port) = extract_port_from_lsof_name(net_str) {
                    let entry = map.entry(pid).or_default();
                    if !entry.contains(&port) {
                        entry.push(port);
                    }
                }
            }
        }
    }
    map
}

#[cfg(target_os = "linux")]
fn snapshot_linux(self_pid: u32) -> Vec<RawProcess> {
    let mut procs = Vec::new();
    let ports_map = fetch_linux_listening_ports();

    let Ok(entries) = std::fs::read_dir("/proc") else {
        return procs;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let pdir = entry.path();
        let Ok(status_text) = std::fs::read_to_string(pdir.join("status")) else {
            continue;
        };

        let mut ppid: u32 = 0;
        let mut rss_kb: u64 = 0;
        let mut comm = String::new();
        for line in status_text.lines() {
            if let Some(v) = line.strip_prefix("Name:") {
                comm = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("PPid:") {
                ppid = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("VmRSS:") {
                rss_kb = v
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
            }
        }

        let args = std::fs::read(pdir.join("cmdline"))
            .map(|bytes| {
                bytes
                    .split(|b| *b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();

        if args.is_empty() && rss_kb == 0 {
            continue; // kernel thread
        }

        let cwd = std::fs::read_link(pdir.join("cwd")).ok();
        let ports = ports_map.get(&pid).cloned().unwrap_or_default();

        procs.push(RawProcess {
            pid,
            ppid,
            rss_bytes: rss_kb.saturating_mul(1024),
            cpu_pct: 0.0,
            comm: if comm.is_empty() {
                args.split_whitespace().next().unwrap_or("?").to_string()
            } else {
                comm
            },
            args: if args.is_empty() { comm } else { args },
            cwd,
            ports,
        });
    }

    procs
}

#[cfg(target_os = "linux")]
fn fetch_linux_listening_ports() -> HashMap<u32, Vec<u16>> {
    let mut map: HashMap<u32, Vec<u16>> = HashMap::new();
    let Ok(out) = Command::new("ss").args(["-tlnpH"]).output() else {
        return map;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 {
            continue;
        }
        let Some(port) = extract_port_from_lsof_name(cols[3]) else {
            continue;
        };
        let rest = cols[4..].join(" ");
        for seg in rest.split("pid=").skip(1) {
            let pid_digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(pid) = pid_digits.parse::<u32>() {
                let entry = map.entry(pid).or_default();
                if !entry.contains(&port) {
                    entry.push(port);
                }
            }
        }
    }
    map
}

pub fn extract_port_from_lsof_name(name: &str) -> Option<u16> {
    // e.g. "*:4200", "127.0.0.1:8000", "[::1]:5173"
    let (_, port_part) = name.rsplit_once(':')?;
    let digits: String = port_part.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u16>().ok()
}

/// Classify whether a process is an interactive agent/shell/editor (protect worktree)
/// or a background dev-stack / test / browser process.
pub fn classify_process_role(comm: &str, args: &str) -> ProcessRole {
    let comm_l = comm.to_lowercase();
    let args_l = args.to_lowercase();

    // Direct shell / editor / agent binaries
    const AGENT_OR_SHELL_COMMS: &[&str] = &[
        "zsh",
        "-zsh",
        "bash",
        "-bash",
        "fish",
        "-fish",
        "sh",
        "nu",
        "tmux",
        "nvim",
        "vim",
        "vi",
        "hx",
        "emacs",
        "claude",
        "codex",
        "agy",
        "antigravity",
        "opencode",
        "aider",
        "cursor",
        "windsurf",
        "t3-code",
        "ssh",
        "sshd",
        "mosh-server",
    ];

    if AGENT_OR_SHELL_COMMS.contains(&comm_l.as_str()) {
        return ProcessRole::AgentOrShell;
    }

    // Node/python/electron wrappers actually hosting a coding agent or its MCP sidecars
    const AGENT_ARG_PATTERNS: &[&str] = &[
        "@anthropic-ai/claude-code",
        "/claude-code/",
        "claude --",
        "@openai/codex",
        "/codex/",
        "antigravity-acp",
        "t3-code",
        "opencode",
        "cursor-agent",
        "claude-agent",
        "mcp-server",
        "workshop mcp",
        "cua-driver mcp",
        "mcp-remote",
    ];

    if AGENT_ARG_PATTERNS.iter().any(|pat| args_l.contains(pat)) {
        return ProcessRole::AgentOrShell;
    }

    ProcessRole::DevStack
}

/// Attribute processes to their most-specific matching worktree path.
/// Returns a map from worktree canonical path -> Vec<ProcessInfo>.
pub fn attribute_processes(
    worktree_paths: &[PathBuf],
    raw_processes: &[RawProcess],
) -> HashMap<PathBuf, Vec<ProcessInfo>> {
    // Sort longest paths first so nested worktrees (e.g. `<repo>/.claude/worktrees/x`)
    // always win over `<repo>`.
    let mut sorted_paths: Vec<(PathBuf, String)> = worktree_paths
        .iter()
        .map(|p| (p.clone(), p.to_string_lossy().into_owned()))
        .collect();
    sorted_paths.sort_by(|a, b| b.1.len().cmp(&a.1.len()));

    let mut result: HashMap<PathBuf, Vec<ProcessInfo>> = HashMap::new();

    for raw in raw_processes {
        let matched_path = sorted_paths.iter().find_map(|(wt_path, wt_str)| {
            // 1. Check CWD prefix match
            if let Some(ref cwd) = raw.cwd {
                if cwd == wt_path || cwd.starts_with(wt_path) {
                    return Some(wt_path.clone());
                }
            }
            // 2. Check args path boundary match
            if path_appears_in_args(&raw.args, wt_str) {
                return Some(wt_path.clone());
            }
            None
        });

        if let Some(wt_path) = matched_path {
            let role = classify_process_role(&raw.comm, &raw.args);
            result.entry(wt_path).or_default().push(ProcessInfo {
                pid: raw.pid,
                ppid: raw.ppid,
                rss_bytes: raw.rss_bytes,
                cpu_pct: raw.cpu_pct,
                comm: raw.comm.clone(),
                args: raw.args.clone(),
                cwd: raw.cwd.clone(),
                ports: raw.ports.clone(),
                role,
            });
        }
    }

    // Sort processes inside each worktree by RSS descending
    for list in result.values_mut() {
        list.sort_by(|a, b| b.rss_bytes.cmp(&a.rss_bytes));
    }

    result
}

/// True if `needle` appears in `args` followed by a path/arg boundary (`/`, whitespace, quote, `=`, `:`, or EOL).
pub fn path_appears_in_args(args: &str, needle: &str) -> bool {
    if needle.is_empty() || needle == "/" {
        return false;
    }
    let mut search_from = 0;
    while let Some(rel_idx) = args[search_from..].find(needle) {
        let start = search_from + rel_idx;
        let end = start + needle.len();

        let left_ok = start == 0
            || matches!(
                args.as_bytes()[start - 1],
                b' ' | b'\t' | b'=' | b':' | b'"' | b'\'' | b','
            );
        let right_ok = end == args.len()
            || matches!(
                args.as_bytes()[end],
                b'/' | b' ' | b'\t' | b'"' | b'\'' | b':' | b',' | b')'
            );

        if left_ok && right_ok {
            return true;
        }
        search_from = start + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_extraction_handles_ipv4_ipv6_wildcard() {
        assert_eq!(extract_port_from_lsof_name("*:4200"), Some(4200));
        assert_eq!(extract_port_from_lsof_name("127.0.0.1:8000"), Some(8000));
        assert_eq!(extract_port_from_lsof_name("[::1]:5173"), Some(5173));
        assert_eq!(extract_port_from_lsof_name("localhost"), None);
    }

    #[test]
    fn path_boundary_prevents_prefix_collision() {
        let wt1 = "/home/user/.t3/worktrees/app/wt-1";
        assert!(path_appears_in_args(
            "python /home/user/.t3/worktrees/app/wt-1/manage.py runserver",
            wt1
        ));
        assert!(path_appears_in_args(
            "chrome --user-data-dir=/home/user/.t3/worktrees/app/wt-1/.browser",
            wt1
        ));
        assert!(!path_appears_in_args(
            "python /home/user/.t3/worktrees/app/wt-10/manage.py runserver",
            wt1
        ));
    }

    #[test]
    fn classifies_agents_vs_dev_stack() {
        assert_eq!(
            classify_process_role("claude", "claude --resume"),
            ProcessRole::AgentOrShell
        );
        assert_eq!(
            classify_process_role("node", "node /opt/bin/@anthropic-ai/claude-code/cli.js"),
            ProcessRole::AgentOrShell
        );
        assert_eq!(
            classify_process_role("node", "node /repo/node_modules/.bin/vite --port 5173"),
            ProcessRole::DevStack
        );
        assert_eq!(
            classify_process_role("python3", "python3 manage.py runserver 0.0.0.0:8000"),
            ProcessRole::DevStack
        );
    }
}
