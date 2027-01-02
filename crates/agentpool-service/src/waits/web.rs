//! HTTP probes never include the request URL in errors or observations.

use std::time::Duration;

use anyhow::{Result, ensure};
use reqwest::{Client, Url, redirect};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Observation;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Http {
    /// HTTP or HTTPS. GET, without following redirects.
    url: String,
    /// Omit to accept any response status.
    status: Option<u16>,
}

#[derive(Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub registry: Registry,
    name: String,
    /// Exact published version.
    version: String,
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Registry {
    Pypi,
    Crates,
    Npm,
}

impl Registry {
    pub fn base(self) -> &'static str {
        match self {
            Self::Pypi => "https://pypi.org/pypi",
            Self::Crates => "https://crates.io/api/v1/crates",
            Self::Npm => "https://registry.npmjs.org",
        }
    }
}

pub struct Endpoint {
    client: Client,
    url: Url,
    status: Option<u16>,
    package: Option<Package>,
}

impl Http {
    pub fn endpoint(self) -> Result<Endpoint> {
        let url = Url::parse(&self.url)?;
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "Give an HTTP or HTTPS URL."
        );
        ensure!(
            self.status.is_none_or(|s| (100..=599).contains(&s)),
            "Invalid HTTP status."
        );
        Ok(Endpoint {
            client: client()?,
            url,
            status: self.status,
            package: None,
        })
    }
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!(
            "agentpool-mcp/",
            env!("CARGO_PKG_VERSION"),
            " (https://github.com/phil65/agentpool-rs)"
        ))
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?)
}

impl Package {
    pub fn endpoint(&self, base: &str) -> Result<Endpoint> {
        for field in [&self.name, &self.version] {
            ensure!(
                !matches!(field.trim(), "" | "." | ".."),
                "Give a package name and version."
            );
        }
        let mut url = Url::parse(base)?;
        {
            let mut path = url.path_segments_mut().expect("registry base");
            path.push(&self.name).push(&self.version);
            if matches!(self.registry, Registry::Pypi) {
                path.push("json");
            }
        }
        Ok(Endpoint {
            client: client()?,
            url,
            status: Some(200),
            package: Some(self.clone()),
        })
    }
}

impl Endpoint {
    pub fn summary(&self) -> Value {
        let mut url = self.url.clone();
        url.set_query(None);
        url.set_fragment(None);
        let _ = url.set_password(None);
        let _ = url.set_username("");
        let mut summary = json!({"url":url.as_str()});
        if let Some(status) = self.status {
            summary["status"] = json!(status);
        }
        summary
    }

    pub async fn check(&self) -> Result<Observation> {
        let response = match self.client.get(self.url.clone()).send().await {
            Ok(response) => response,
            Err(error) => {
                let reason = if error.is_timeout() {
                    "request timed out"
                } else {
                    "no response"
                };
                return Ok(Observation::Pending(json!({"error":reason})));
            }
        };
        let status = response.status().as_u16();
        let data = json!({"status":status});
        if self.status.is_some_and(|wanted| wanted != status) {
            return Ok(Observation::Pending(data));
        }
        let Some(package) = &self.package else {
            return Ok(Observation::Matched(data));
        };
        // npm also accepts tags and ranges. A successful response alone is not an exact version.
        let Ok(body) = response.json::<Value>().await else {
            return Ok(Observation::Pending(
                json!({"status":status, "error":"invalid registry response"}),
            ));
        };
        let version = match package.registry {
            Registry::Pypi => &body["info"]["version"],
            Registry::Crates => &body["version"]["num"],
            Registry::Npm => &body["version"],
        };
        if version.as_str() == Some(package.version.as_str()) {
            return Ok(Observation::Matched(json!(package)));
        }
        Ok(Observation::Pending(
            json!({"status":status, "version":version}),
        ))
    }
}
