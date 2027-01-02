//! GitHub is confined to this source. Use gh's own login and never relay auth output.

use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

use super::Observation;

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Ci {
    /// GitHub owner/name. Give exactly one of pr, run and ref.
    repo: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pr: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run: Option<u64>,
    /// Commit or branch.
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    reference: Option<String>,
    /// With ref only. Exact workflow name.
    #[serde(skip_serializing_if = "Option::is_none")]
    workflow: Option<String>,
}

const QUERY: &str = r#"query($owner:String!, $name:String!, $ref:String!, $endCursor:String) {
  repository(owner:$owner, name:$name) {
    object(expression:$ref) {
      ... on Commit {
        statusCheckRollup {
          contexts(first:100, after:$endCursor) {
            pageInfo { hasNextPage endCursor }
            nodes {
              ... on CheckRun {
                name status conclusion detailsUrl
                checkSuite { workflowRun { workflow { name } } }
              }
              ... on StatusContext { context state targetUrl }
            }
          }
        }
      }
    }
  }
}"#;

async fn command(gh: &str, args: &[&str]) -> Result<Output> {
    let output = Command::new(gh)
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(Duration::from_secs(30), output)
        .await
        .context("gh timed out")?
        .context("Could not run gh. Install the GitHub CLI and run gh auth login.")
}

impl Ci {
    pub fn validate(&self) -> Result<()> {
        let parts: Vec<_> = self.repo.split('/').collect();
        ensure!(
            parts.len() == 2
                && parts.iter().all(|s| !s.is_empty()
                    && !s.starts_with('-')
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))),
            "Give the GitHub repository as owner/name."
        );
        ensure!(
            matches!(
                (self.pr, self.run, &self.reference),
                (Some(1..), None, None) | (None, Some(1..), None) | (None, None, Some(_))
            ),
            "Give exactly one of pr, run or ref."
        );
        ensure!(
            self.reference.as_ref().is_none_or(|s| !s.trim().is_empty()),
            "Give a commit or branch."
        );
        ensure!(
            self.workflow
                .as_ref()
                .is_none_or(|s| self.reference.is_some() && !s.trim().is_empty()),
            "Give a workflow name only with ref."
        );
        Ok(())
    }

    pub async fn check(&self, gh: &str, first: bool) -> Result<Observation> {
        if first {
            let auth = command(
                gh,
                &["auth", "status", "--active", "--hostname", "github.com"],
            )
            .await?;
            ensure!(
                auth.status.success(),
                "gh is not logged in to github.com or could not verify the login. Run gh auth login."
            );
        }
        let mut checks = Checks::default();
        if let Some(pr) = self.pr {
            let output = command(
                gh,
                &[
                    "pr",
                    "checks",
                    &pr.to_string(),
                    "--repo",
                    &self.repo,
                    "--json",
                    "name,workflow,state,link,bucket",
                ],
            )
            .await?;
            // gh also exits nonzero for failed (1), and pending (8) checks.
            if !output.status.success()
                && String::from_utf8_lossy(&output.stderr).contains("no checks reported")
            {
                return Ok(checks.answer());
            }
            let rows = if matches!(output.status.code(), Some(1 | 8)) && !output.stdout.is_empty() {
                serde_json::from_slice(&output.stdout)?
            } else {
                parse(&output)?
            };
            for row in rows.as_array().context("Expected gh pr checks results")? {
                checks.add(
                    &row["name"],
                    &row["workflow"],
                    &row["state"],
                    &row["link"],
                    row["bucket"].as_str(),
                );
            }
        } else if let Some(run) = self.run {
            let output = command(
                gh,
                &[
                    "run",
                    "view",
                    &run.to_string(),
                    "--repo",
                    &self.repo,
                    "--json",
                    "workflowName,status,conclusion,jobs",
                ],
            )
            .await?;
            let run = parse(&output)?;
            checks.pending = run["status"] != "completed";
            checks.failed = !passed(run["conclusion"].as_str().unwrap_or_default());
            for job in run["jobs"]
                .as_array()
                .context("Expected gh run view jobs")?
            {
                checks.add(
                    &job["name"],
                    &run["workflowName"],
                    state(job),
                    &job["url"],
                    None,
                );
            }
        } else if let Some(reference) = &self.reference {
            let (owner, name) = self.repo.split_once('/').context("Give owner/name")?;
            // Raw fields keep branch names out of the query and avoid gh's @file expansion.
            let output = command(
                gh,
                &[
                    "api",
                    "graphql",
                    "--paginate",
                    "--slurp",
                    "-f",
                    &format!("query={QUERY}"),
                    "-f",
                    &format!("owner={owner}"),
                    "-f",
                    &format!("name={name}"),
                    "-f",
                    &format!("ref={reference}"),
                ],
            )
            .await?;
            let pages = parse(&output)?;
            for page in pages.as_array().context("Expected gh api pages")? {
                let commit = &page["data"]["repository"]["object"];
                let Some(rows) = commit["statusCheckRollup"]["contexts"]["nodes"].as_array() else {
                    continue;
                };
                for row in rows {
                    let workflow = &row["checkSuite"]["workflowRun"]["workflow"]["name"];
                    if self
                        .workflow
                        .as_ref()
                        .is_some_and(|wanted| workflow.as_str() != Some(wanted.as_str()))
                    {
                        continue;
                    }
                    if row["context"].is_string() {
                        checks.add(
                            &row["context"],
                            &Value::Null,
                            &row["state"],
                            &row["targetUrl"],
                            None,
                        );
                    } else {
                        checks.add(&row["name"], workflow, state(row), &row["detailsUrl"], None);
                    }
                }
            }
        }
        Ok(checks.answer())
    }
}

fn parse(output: &Output) -> Result<Value> {
    if !output.status.success() {
        bail!(
            "gh failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn state(row: &Value) -> &Value {
    if row["conclusion"].as_str().is_none_or(str::is_empty) {
        &row["status"]
    } else {
        &row["conclusion"]
    }
}

fn passed(state: &str) -> bool {
    matches!(
        state.to_ascii_lowercase().as_str(),
        "success" | "neutral" | "skipped"
    )
}

#[derive(Default)]
struct Checks {
    rows: Vec<Value>,
    pending: bool,
    failed: bool,
}

impl Checks {
    fn add(
        &mut self,
        name: &Value,
        workflow: &Value,
        state: &Value,
        link: &Value,
        bucket: Option<&str>,
    ) {
        let text = state.as_str().unwrap_or_default();
        match bucket {
            Some("pending") => self.pending = true,
            Some("pass" | "skipping") => {}
            Some(_) => self.failed = true,
            None => match text.to_ascii_lowercase().as_str() {
                "" | "expected" | "pending" | "queued" | "waiting" | "requested"
                | "in_progress" | "completed" => self.pending = true,
                _ => self.failed |= !passed(text),
            },
        }
        self.rows
            .push(json!({"name":name, "workflow":workflow, "state":state, "link":link}));
    }

    fn answer(mut self) -> Observation {
        if self.pending || self.rows.is_empty() {
            for row in &mut self.rows {
                if let Some(link) = row["link"].as_str() {
                    row["link"] = json!(link.split(['?', '#']).next());
                }
            }
            Observation::Pending(json!({"checks":self.rows}))
        } else {
            Observation::Matched(json!({"passed":!self.failed, "checks":self.rows}))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[tokio::test]
    async fn gh_checks_pending_failed_and_filtered() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("gh");
        let gh = program.to_str().unwrap();
        let check = |target: Value| {
            let mut target = target;
            target["repo"] = json!("owner/project");
            let ci: Ci = serde_json::from_value(target).unwrap();
            ci.validate().unwrap();
            ci
        };
        let pr = check(json!({"pr":1}));
        assert!(pr.check(gh, true).await.is_err());
        std::fs::write(&program, r#"#!/bin/sh
case "$1 $2 $3" in
  'auth status --active') exit 1 ;;
  'pr checks 1') echo 'no checks reported' >&2; exit 1 ;;
  'pr checks 2') echo '[{"name":"test","workflow":"CI","state":"QUEUED","link":"https://example.org/job?key=value","bucket":"pending"}]'; exit 8 ;;
  'pr checks 3') echo '[{"name":"test","workflow":"CI","state":"FAILURE","link":"url","bucket":"fail"}]'; exit 1 ;;
  'run view 55') echo '{"workflowName":"CI","status":"completed","conclusion":"success","jobs":[{"name":"build","status":"completed","conclusion":"success","url":"url"}]}' ;;
  'api graphql --paginate') echo '[{"data":{"repository":{"object":{"statusCheckRollup":{"contexts":{"nodes":[{"context":"other","state":"PENDING"},{"name":"test","conclusion":"SUCCESS","detailsUrl":"url","checkSuite":{"workflowRun":{"workflow":{"name":"CI"}}}}]}}}}}}]' ;;
  *) exit 2 ;;
esac
"#).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let Err(error) = pr.check(gh, true).await else {
            panic!("no login")
        };
        assert!(error.to_string().contains("not logged in"));
        let Observation::Pending(empty) = pr.check(gh, false).await.unwrap() else {
            panic!()
        };
        assert_eq!(empty["checks"], json!([]));
        let Observation::Pending(data) = check(json!({"pr":2})).check(gh, false).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(data["checks"][0]["link"], "https://example.org/job");
        let Observation::Matched(data) = check(json!({"pr":3})).check(gh, false).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(data["passed"], false);
        for target in [json!({"run":55}), json!({"ref":"main","workflow":"CI"})] {
            let Observation::Matched(data) = check(target).check(gh, false).await.unwrap() else {
                panic!()
            };
            assert_eq!(data["passed"], true);
            assert_eq!(data["checks"].as_array().unwrap().len(), 1);
            assert_eq!(data["checks"][0]["workflow"], "CI");
            assert_eq!(data["checks"][0]["link"], "url");
        }
    }
}
