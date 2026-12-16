//! Pull requests per branch via the `gh` CLI (missing or unauthenticated
//! `gh` just means no badges).

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ci {
    None,
    Pending,
    Pass,
    Fail,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pr {
    pub number: u64,
    /// `OPEN`, `MERGED` or `CLOSED`.
    pub state: String,
    pub draft: bool,
    /// `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED` or empty.
    pub review: String,
    pub ci: Ci,
    /// Commit the PR head points at.
    pub head_oid: String,
}

impl Pr {
    pub fn merged(&self) -> bool {
        self.state == "MERGED"
    }

    /// `#412 open · CI ✓ · approved`
    pub fn badge(&self) -> String {
        let state = match (self.state.as_str(), self.draft) {
            ("OPEN", true) => "draft",
            ("OPEN", false) => "open",
            ("MERGED", _) => "merged",
            _ => "closed",
        };
        let mut parts = vec![format!("#{} {state}", self.number)];
        if self.state == "OPEN" {
            match self.ci {
                Ci::None => {}
                Ci::Pending => parts.push("CI …".into()),
                Ci::Pass => parts.push("CI ✓".into()),
                Ci::Fail => parts.push("CI ✗".into()),
            }
            match self.review.as_str() {
                "APPROVED" => parts.push("approved".into()),
                "CHANGES_REQUESTED" => parts.push("changes requested".into()),
                "REVIEW_REQUIRED" => parts.push("review".into()),
                _ => {}
            }
        }
        parts.join(" · ")
    }
}

fn ci(rollup: &Value) -> Ci {
    let checks = rollup.as_array().map(Vec::as_slice).unwrap_or_default();
    if checks.is_empty() {
        return Ci::None;
    }
    let mut pending = false;
    for c in checks {
        // CheckRun: status + conclusion; StatusContext: state
        let outcome = c["conclusion"].as_str().filter(|s| !s.is_empty()).or(c["state"].as_str()).unwrap_or("");
        match outcome {
            "FAILURE" | "ERROR" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE" => return Ci::Fail,
            "PENDING" | "EXPECTED" | "" => pending = true,
            _ => {}
        }
        if c["status"].as_str().is_some_and(|s| s != "COMPLETED") {
            pending = true;
        }
    }
    if pending { Ci::Pending } else { Ci::Pass }
}

/// `gh pr list --json …` output → newest PR per head branch.
pub fn parse(json: &str) -> HashMap<String, Pr> {
    let v: Value = serde_json::from_str(json).unwrap_or_default();
    let mut out = HashMap::new();
    for p in v.as_array().into_iter().flatten() {
        let Some(branch) = p["headRefName"].as_str() else { continue };
        // fork PRs can share a branch name with ours
        if p["isCrossRepository"].as_bool() == Some(true) {
            continue;
        }
        // gh lists newest first
        out.entry(branch.to_string()).or_insert_with(|| Pr {
            number: p["number"].as_u64().unwrap_or(0),
            state: p["state"].as_str().unwrap_or("").to_string(),
            draft: p["isDraft"].as_bool().unwrap_or(false),
            review: p["reviewDecision"].as_str().unwrap_or("").to_string(),
            ci: ci(&p["statusCheckRollup"]),
            head_oid: p["headRefOid"].as_str().unwrap_or("").to_string(),
        });
    }
    out
}

/// The 30 most recent PRs of the repo checked out at `dir`; `None` when `gh`
/// is missing, not logged in, or `dir` has no GitHub remote.
pub fn fetch(dir: &Path) -> Option<HashMap<String, Pr>> {
    list(dir, &["--state", "all", "--limit", "30"])
}

/// Newest merged same-repo PR from `branch`, for when it fell out of [`fetch`]'s window.
pub fn merged_for(dir: &Path, branch: &str) -> Option<Pr> {
    list(dir, &["--state", "merged", "--limit", "5", "--head", branch])?.remove(branch)
}

/// Number of the newest PR per branch, far back (no CI state, so one cheap query).
pub fn numbers(dir: &Path) -> Option<HashMap<String, u64>> {
    let prs = list_fields(dir, &["--state", "all", "--limit", "1000"], "number,headRefName,isCrossRepository")?;
    Some(prs.into_iter().map(|(branch, pr)| (branch, pr.number)).collect())
}

fn list(dir: &Path, filter: &[&str]) -> Option<HashMap<String, Pr>> {
    let fields = "number,headRefName,headRefOid,state,isDraft,reviewDecision,statusCheckRollup,isCrossRepository";
    list_fields(dir, filter, fields)
}

fn list_fields(dir: &Path, filter: &[&str], fields: &str) -> Option<HashMap<String, Pr>> {
    let out = Command::new("gh")
        .args(["pr", "list"])
        .args(filter)
        .args(["--json", fields])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| parse(&String::from_utf8_lossy(&out.stdout)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_newest_pr_per_branch_with_ci() {
        let json = r#"[
          {"number":12,"headRefName":"feat/x","headRefOid":"abc","state":"OPEN","isDraft":false,"reviewDecision":"APPROVED",
           "statusCheckRollup":[{"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"},
                                {"__typename":"StatusContext","state":"SUCCESS"}]},
          {"number":11,"headRefName":"feat/y","state":"OPEN","isDraft":true,"reviewDecision":"",
           "statusCheckRollup":[{"status":"IN_PROGRESS","conclusion":""}]},
          {"number":10,"headRefName":"feat/z","state":"OPEN","isDraft":false,"reviewDecision":"REVIEW_REQUIRED",
           "statusCheckRollup":[{"status":"COMPLETED","conclusion":"SUCCESS"},{"status":"COMPLETED","conclusion":"FAILURE"}]},
          {"number":9,"headRefName":"feat/x","state":"MERGED","isDraft":false,"reviewDecision":"","statusCheckRollup":[]}
        ]"#;
        let prs = parse(json);
        assert_eq!(prs["feat/x"].badge(), "#12 open · CI ✓ · approved");
        assert_eq!(prs["feat/x"].head_oid, "abc");
        assert_eq!(prs["feat/y"].badge(), "#11 draft · CI …");
        assert_eq!(prs["feat/z"].badge(), "#10 open · CI ✗ · review");
        let merged = Pr { state: "MERGED".into(), ..prs["feat/x"].clone() };
        assert_eq!(merged.badge(), "#12 merged");
        assert!(parse("not json").is_empty());
    }

    #[test]
    fn drops_cross_repository_prs() {
        let json = r#"[
          {"number":8,"headRefName":"main","isCrossRepository":true,"state":"MERGED","headRefOid":"fork"},
          {"number":7,"headRefName":"main","isCrossRepository":false,"state":"MERGED","headRefOid":"ours"}
        ]"#;
        let prs = parse(json);
        assert_eq!(prs["main"].number, 7);
        assert_eq!(prs["main"].head_oid, "ours");
    }
}
