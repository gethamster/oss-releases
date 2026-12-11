//! Operator changes to one project's stored configuration, through the managed
//! API, so they pass the same validation and revision rule as any other writer.
use clap::{Args, Subcommand, ValueEnum};
use reqwest::{StatusCode, blocking::Client};
use serde_json::Value;
use std::{error::Error, time::Duration};

#[derive(Subcommand, Clone)]
pub enum ProjectCommand {
    /// Change the mode of one project. The configuration is read from the
    /// managed API, given the next revision and written back with its mode.
    SetMode(SetMode),
}

#[derive(Args, Clone)]
pub struct SetMode {
    /// The managed API, for example http://127.0.0.1:17461. The bearer token is
    /// read from RELEASES_API_TOKEN.
    #[arg(long, default_value = "http://127.0.0.1:17461")]
    api: String,
    #[arg(long)]
    tenant: String,
    #[arg(long)]
    project: String,
    #[arg(long, value_enum)]
    mode: Mode,
}

#[derive(Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum Mode {
    Disabled,
    BuildOnly,
    Publish,
    Deploy,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::BuildOnly => "build_only",
            Self::Publish => "publish",
            Self::Deploy => "deploy",
        }
    }
}

impl ProjectCommand {
    pub fn run(&self) -> Result<(), Box<dyn Error>> {
        match self {
            Self::SetMode(args) => args.run(),
        }
    }
}

impl SetMode {
    pub fn run(&self) -> Result<(), Box<dyn Error>> {
        let token =
            std::env::var("RELEASES_API_TOKEN").map_err(|_| "RELEASES_API_TOKEN is not set")?;
        let changed = set_mode(&self.api, &token, &self.tenant, &self.project, self.mode)?;
        println!("{changed}");
        Ok(())
    }
}

/// Write `mode` at the next revision and return what changed.
pub(crate) fn set_mode(
    api: &str,
    token: &str,
    tenant: &str,
    project: &str,
    mode: Mode,
) -> Result<Value, Box<dyn Error>> {
    let url = format!(
        "{}/v1/managed/{tenant}/{project}/configuration",
        api.trim_end_matches('/'),
    );
    let client = Client::builder().timeout(Duration::from_secs(30)).build()?;
    let response = client.get(&url).bearer_auth(token).send()?;
    let status = response.status();
    let body: Value = response.json().unwrap_or(Value::Null);
    if !status.is_success() {
        let message = body["message"].as_str().unwrap_or_default();
        return Err(format!("reading the configuration failed with {status}. {message}").into());
    }
    let (configuration, from) = next_mode(body, mode)?;
    let response = client
        .put(&url)
        .bearer_auth(token)
        .header(crate::managed_api::ACTOR_HEADER, operator())
        .json(&configuration)
        .send()?;
    match response.status() {
        status if status.is_success() => {}
        StatusCode::CONFLICT => {
            return Err("the configuration changed or was refused (409). Run the command again to use the newest revision.".into());
        }
        status => return Err(format!("writing the configuration failed with {status}").into()),
    }
    Ok(serde_json::json!({
        "tenant_id": tenant,
        "project_id": project,
        "mode": mode.name(),
        "from_mode": from,
        "revision": configuration["revision"],
    }))
}

/// Who runs this command, for the change record: the user (the one behind sudo)
/// and the host.
fn operator() -> String {
    let user = ["SUDO_USER", "USER", "LOGNAME"]
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .unwrap_or_else(|| "unknown".into());
    let host = std::fs::read_to_string("/etc/hostname")
        .map(|host| host.trim().to_string())
        .unwrap_or_default();
    let who = if host.is_empty() {
        user
    } else {
        format!("{user}@{host}")
    };
    format!("{who} (releases managed-project set-mode)")
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

/// The configuration with `mode` at the next revision, and the mode it had.
fn next_mode(mut configuration: Value, mode: Mode) -> Result<(Value, Value), Box<dyn Error>> {
    if configuration.is_null() {
        return Err(
            "this project has no configuration. Write a complete configuration first.".into(),
        );
    }
    let revision = configuration["revision"]
        .as_u64()
        .ok_or("the configuration has no revision")?;
    let from = configuration["mode"].take();
    configuration["mode"] = mode.name().into();
    configuration["revision"] = (revision + 1).into();
    Ok((configuration, from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn set_mode_changes_only_mode_and_revision() {
        let stored = json!({"mode":"publish","revision":7,"recipe":"release.json"});
        let (next, from) = next_mode(stored, Mode::Deploy).unwrap();
        assert_eq!(
            next,
            json!({"mode":"deploy","revision":8,"recipe":"release.json"})
        );
        assert_eq!(from, "publish");
        assert!(next_mode(Value::Null, Mode::Deploy).is_err());
    }
}
