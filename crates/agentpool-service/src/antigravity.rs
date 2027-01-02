//! The quota of Google's Antigravity: `agy acp` does not tell it over ACP, but `agy -p /usage` does.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use agentpool_core::services::agent::{
    AgentLaunchTarget, AgentProfile, AgentSource, QuotaMeterUi, QuotaPoolUi,
};
use serde::Deserialize;
use tokio::process::Command;

use crate::agent::launch_target;

/// It takes about 3 seconds, and starts no turn.
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
struct Said {
    command: Usage,
}

#[derive(Deserialize)]
struct Usage {
    data: Data,
}

#[derive(Deserialize)]
struct Data {
    groups: Vec<Group>,
}

/// Models that share their limits.
#[derive(Deserialize)]
struct Group {
    name: String,
    /// "Models within this group: Gemini Neon, ...", by which a pick finds the pool of a model.
    description: Option<String>,
    #[serde(default)]
    buckets: Vec<Bucket>,
}

#[derive(Deserialize)]
struct Bucket {
    id: String,
    window: Option<String>,
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

/// The program, if the agent is `agy`.
fn program(profile: &AgentProfile) -> Option<&Path> {
    match &profile.source {
        AgentSource::Custom { command, .. } if command.file_stem()? == "agy" => Some(command),
        _ => None,
    }
}

pub fn is_it(profile: &AgentProfile) -> bool {
    program(profile).is_some()
}

/// What is left now. `None` if it does not say, as without a login.
pub async fn quota(profile: &AgentProfile) -> Option<Vec<QuotaPoolUi>> {
    program(profile)?;
    let target = launch_target(profile).await.ok()?;
    let AgentLaunchTarget::Profile { command, env, .. } = target else {
        return None;
    };
    let mut command = Command::new(command);
    command
        .envs(env)
        .args(["-p", "/usage", "--output-format", "json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let said = tokio::time::timeout(TIMEOUT, command.output()).await;
    read(&said.ok()?.ok()?.stdout)
}

fn read(said: &[u8]) -> Option<Vec<QuotaPoolUi>> {
    let said: Said = serde_json::from_slice(said).ok()?;
    let pools = said.command.data.groups.into_iter().map(|group| {
        let meters = group.buckets.into_iter().filter_map(meter).collect();
        QuotaPoolUi {
            id: group.name.to_lowercase().replace(' ', "_"),
            label: Some(group.name),
            description: group.description,
            state: None,
            meters,
        }
    });
    let pools: Vec<_> = pools.filter(|pool| !pool.meters.is_empty()).collect();
    (!pools.is_empty()).then_some(pools)
}

fn meter(bucket: Bucket) -> Option<QuotaMeterUi> {
    // One that is used up may lack the fraction, as a zero is often left out. Then it still says
    // when it is reset, which a full one does not.
    let left = bucket
        .remaining_fraction
        .or_else(|| bucket.reset_time.is_some().then_some(0.0))?;
    Some(QuotaMeterUi {
        id: bucket.id,
        label: None,
        // Without the noise of the subtraction.
        used_percent: Some(((1.0 - left) * 1000.0).round() / 10.0),
        used: None,
        limit: None,
        remaining: None,
        unit: None,
        window: bucket.window,
        resets_at: bucket.reset_time,
        status: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_is_left_of_each_group() {
        let said = r#"{"status": "SUCCESS", "response": "...", "command": {"name": "usage", "data": {
            "description": "...", "groups": [
                {"name": "Gemini Models", "description": "Models within this group: Gemini Neon",
                 "buckets": [
                    {"id": "gemini-weekly", "name": "Weekly", "window": "weekly",
                     "remaining_fraction": 0.8201412558555603, "reset_time": "2027-01-02T21:51:54Z"},
                    {"id": "gemini-5h", "window": "5h", "reset_time": "2026-12-30T07:12:03Z"}]},
                {"name": "Claude and GPT models", "buckets": [
                    {"id": "3p-weekly", "window": "weekly", "remaining_fraction": 1},
                    {"id": "3p-5h", "window": "5h"}]},
                {"name": "Empty"}]}}}"#;
        let pools = read(said.as_bytes()).unwrap();
        let used = |pool: &QuotaPoolUi| {
            let meters = pool.meters.iter();
            let meters = meters.map(|meter| (meter.id.clone(), meter.used_percent.unwrap()));
            meters.collect::<Vec<_>>()
        };
        assert_eq!(pools.len(), 2);
        assert_eq!(pools[0].id, "gemini_models");
        let expected = [("gemini-weekly".into(), 18.0), ("gemini-5h".into(), 100.0)];
        assert_eq!(used(&pools[0]), expected);
        assert_eq!(used(&pools[1]), [("3p-weekly".into(), 0.0)]);

        assert!(read(b"Please log in").is_none());
        assert!(read(br#"{"command": {"data": {"groups": []}}}"#).is_none());
    }
}
