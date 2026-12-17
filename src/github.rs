use crate::model::{PrInfo, PrState};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Deserialize)]
struct GhPrRow {
    number: u64,
    state: String,
    #[serde(rename = "headRefName")]
    head_ref_name: String,
    url: String,
    title: String,
}

/// Fetch recent PRs (open, merged, closed) for a repo in a single batched `gh pr list` call,
/// returning a map of `headRefName -> PrInfo`.
/// Gracefully returns an empty map if `gh` is missing, unauthenticated, or offline.
pub fn fetch_prs_for_repo(repo_root: &Path, limit: usize) -> HashMap<String, PrInfo> {
    let mut map = HashMap::new();
    if crate::git::github_slug(repo_root).is_none() {
        return map;
    }

    let out = match Command::new("gh")
        .current_dir(repo_root)
        .args([
            "pr",
            "list",
            "--state",
            "all",
            "--limit",
            &limit.to_string(),
            "--json",
            "number,state,headRefName,url,title",
        ])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return map,
    };

    let rows: Vec<GhPrRow> = match serde_json::from_slice(&out.stdout) {
        Ok(r) => r,
        Err(_) => return map,
    };

    for row in rows {
        let state = match row.state.to_uppercase().as_str() {
            "OPEN" => PrState::Open,
            "MERGED" => PrState::Merged,
            _ => PrState::Closed,
        };
        // Keep the highest PR number (most recent PR) if a branch name was reused
        map.entry(row.head_ref_name)
            .and_modify(|existing: &mut PrInfo| {
                if row.number > existing.number {
                    *existing = PrInfo {
                        number: row.number,
                        state,
                        url: row.url.clone(),
                        title: row.title.clone(),
                    };
                }
            })
            .or_insert(PrInfo {
                number: row.number,
                state,
                url: row.url,
                title: row.title,
            });
    }

    map
}
