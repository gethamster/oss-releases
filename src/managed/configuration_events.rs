//! Every change to a project's stored configuration is kept: who made it, when,
//! the revision it replaced, what the project now does (mode, publication and
//! deployment bindings, secret references) and each changed field before and
//! after. Secret references are ids and revisions; values never enter a project
//! record, and a field named like a credential is still redacted here.
//!
//! On 11 Dec 2026 a project was found in deploy mode at a revision nobody could
//! account for: nothing recorded configuration writes.
use super::Project;
use crate::store::Store;
use rusqlite::{Transaction, params};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, error::Error};

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS managed_configuration_events (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        tenant_id TEXT NOT NULL,
        project_id TEXT NOT NULL,
        event_json TEXT NOT NULL CHECK(json_valid(event_json) AND typeof(event_json)='text')
    );
    CREATE INDEX IF NOT EXISTS managed_configuration_events_scope
        ON managed_configuration_events(tenant_id,project_id,seq);";

/// The most changed fields one event lists; the count says how many there were.
const MAX_CHANGES: usize = 200;
/// Field names whose values are never recorded, wherever they appear.
const REDACTED_FIELDS: [&str; 7] = [
    "token",
    "password",
    "private_key",
    "client_key",
    "client_secret",
    "api_key",
    "value",
];
const REDACTED: &str = "[redacted]";

/// Who wrote a configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Actor {
    /// A managed API caller: the bearer token's fingerprint (never the token)
    /// and the name the caller gave in `x-releases-actor`, if any.
    ApiToken {
        token: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// A command of this binary that writes the store directly (for example
    /// `managed-claim` or `managed-reconcile` with an operator file).
    Process {
        command: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },
}

impl Actor {
    /// An API caller authorized with TOKEN, named by the optional header value.
    pub fn api_token(token: &str, name: Option<&str>) -> Self {
        let digest = hex::encode(Sha256::digest(token.as_bytes()));
        Self::ApiToken {
            token: format!("sha256:{}", &digest[..12]),
            name: name.map(printable).filter(|name| !name.is_empty()),
        }
    }

    /// This process: its subcommand and the operating-system user that ran it.
    pub fn this_process() -> Self {
        let command = std::env::args()
            .nth(1)
            .map(|command| format!("releases {}", printable(&command)))
            .unwrap_or_else(|| "releases".into());
        let user = ["SUDO_USER", "USER", "LOGNAME"]
            .iter()
            .find_map(|name| std::env::var(name).ok())
            .map(|user| printable(&user))
            .filter(|user| !user.is_empty());
        Self::Process { command, user }
    }

    fn describe(&self) -> String {
        match self {
            Self::ApiToken { token, name } => match name {
                Some(name) => format!("API token {token} ({name})"),
                None => format!("API token {token}"),
            },
            Self::Process { command, user } => match user {
                Some(user) => format!("{command} as {user}"),
                None => command.clone(),
            },
        }
    }
}

/// At most 128 printable characters of a caller-supplied name.
fn printable(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Leaf paths of a configuration (JSON pointer style); arrays are one leaf.
fn leaves(value: &Value, path: String, out: &mut BTreeMap<String, Value>) {
    match value {
        Value::Object(fields) if !fields.is_empty() => {
            for (name, field) in fields {
                let escaped = name.replace('~', "~0").replace('/', "~1");
                leaves(field, format!("{path}/{escaped}"), out);
            }
        }
        _ => {
            out.insert(path, value.clone());
        }
    }
}

fn redacted(path: &str, value: Value) -> Value {
    let name = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !value.is_null() && REDACTED_FIELDS.iter().any(|field| name == *field) {
        Value::String(REDACTED.into())
    } else {
        value
    }
}

/// Each changed field, before and after; a field that was or is absent is null.
pub(crate) fn changes(before: Option<&Value>, after: &Value) -> Vec<Value> {
    let mut old = BTreeMap::new();
    if let Some(before) = before {
        leaves(before, String::new(), &mut old);
    }
    let mut new = BTreeMap::new();
    leaves(after, String::new(), &mut new);
    let paths: std::collections::BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    paths
        .into_iter()
        .filter(|path| old.get(*path) != new.get(*path))
        .map(|path| {
            json!({
                "path": path,
                "before": redacted(path, old.get(path).cloned().unwrap_or(Value::Null)),
                "after": redacted(path, new.get(path).cloned().unwrap_or(Value::Null)),
            })
        })
        .collect()
}

/// What the project does at this revision.
fn summary(project: &Project) -> Value {
    json!({
        "mode": project.mode,
        "publication": project.publication,
        "deployment": project.deployment,
        "secrets": project.secrets,
    })
}

/// Record that PROJECT (serialized as AFTER) replaced PRIOR in TX. PRIOR is the
/// stored revision and its record, which may be one this binary cannot read.
pub(super) fn record(
    tx: &Transaction<'_>,
    project: &Project,
    after: &str,
    prior: Option<(i64, Option<String>)>,
    actor: &Actor,
) -> Result<(), Box<dyn Error>> {
    let after: Value = serde_json::from_str(after)?;
    let (old_revision, before) = match prior {
        Some((revision, record)) => (
            Some(revision),
            record.and_then(|text| serde_json::from_str::<Value>(&text).ok()),
        ),
        None => (None, None),
    };
    let prior_unreadable = old_revision.is_some() && before.is_none();
    let all = changes(before.as_ref(), &after);
    let old_mode = before
        .as_ref()
        .map(|before| before.get("mode").cloned().unwrap_or(json!("disabled")));
    let mut event = Map::new();
    event.insert("event_type".into(), json!("managed.configuration_changed"));
    event.insert("tenant_id".into(), json!(project.source.tenant_id));
    event.insert("project_id".into(), json!(project.source.project_id));
    event.insert(
        "recorded_at".into(),
        json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
    );
    event.insert("actor".into(), serde_json::to_value(actor)?);
    event.insert("old_revision".into(), json!(old_revision));
    event.insert("new_revision".into(), json!(project.revision));
    event.insert("old_mode".into(), json!(old_mode));
    event.insert("configuration".into(), summary(project));
    if prior_unreadable {
        event.insert("prior_unreadable".into(), json!(true));
    }
    event.insert("changed_fields".into(), json!(all.len()));
    let fields: Vec<String> = all
        .iter()
        .filter_map(|change| change["path"].as_str().map(str::to_string))
        .collect();
    event.insert(
        "changes".into(),
        Value::Array(all.into_iter().take(MAX_CHANGES).collect()),
    );
    tx.execute(
        "INSERT INTO managed_configuration_events(tenant_id,project_id,event_json) VALUES(?1,?2,?3)",
        params![
            project.source.tenant_id,
            project.source.project_id,
            serde_json::to_string(&event)?
        ],
    )?;
    let mode = |value: &Value| value.as_str().unwrap_or("?").to_string();
    eprintln!(
        "managed configuration of {}/{} changed by {}: revision {} -> {}, mode {} -> {}, fields {}",
        project.source.tenant_id,
        project.source.project_id,
        actor.describe(),
        old_revision.map_or("none".into(), |r| r.to_string()),
        project.revision,
        old_mode.as_ref().map_or("none".into(), mode),
        mode(&event["configuration"]["mode"]),
        if fields.is_empty() {
            "none".into()
        } else {
            fields
                .iter()
                .take(20)
                .cloned()
                .collect::<Vec<_>>()
                .join(",")
        },
    );
    Ok(())
}

impl Store {
    /// The project's newest configuration changes, newest first.
    pub fn configuration_events(
        &self,
        tenant: &str,
        project: &str,
        limit: u32,
    ) -> Result<Vec<Value>, Box<dyn Error>> {
        let mut statement = self.conn.prepare(
            "SELECT seq,event_json FROM managed_configuration_events
             WHERE tenant_id=?1 AND project_id=?2 ORDER BY seq DESC LIMIT ?3",
        )?;
        let rows = statement.query_map(params![tenant, project, limit.clamp(1, 100)], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (seq, json) = row?;
            let mut event: Value = serde_json::from_str(&json)?;
            event["seq"] = json!(seq);
            Ok(event)
        })
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_list_each_field_and_redact_credential_names() {
        let before = json!({"mode":"publish","revision":15,"deployment":{"variables":{"SERVICE":"a"}},
            "source":{"token":"old"}});
        let after = json!({"mode":"deploy","revision":16,"deployment":{"variables":{"SERVICE":"b"}},
            "secrets":{"KEY":{"id":"s1","revision":2}},"source":{"token":"new"}});
        let changes = changes(Some(&before), &after);
        assert_eq!(
            changes,
            vec![
                json!({"path":"/deployment/variables/SERVICE","before":"a","after":"b"}),
                json!({"path":"/mode","before":"publish","after":"deploy"}),
                json!({"path":"/revision","before":15,"after":16}),
                json!({"path":"/secrets/KEY/id","before":null,"after":"s1"}),
                json!({"path":"/secrets/KEY/revision","before":null,"after":2}),
                json!({"path":"/source/token","before":REDACTED,"after":REDACTED}),
            ]
        );
    }

    #[test]
    fn an_api_actor_is_a_fingerprint_never_the_token() {
        let actor = Actor::api_token("secret-token-value", Some("max@foundry\n"));
        let text = serde_json::to_string(&actor).unwrap();
        assert!(!text.contains("secret-token-value"));
        assert_eq!(
            serde_json::to_value(&actor).unwrap(),
            json!({"kind":"api_token","token":format!("sha256:{}",
                &hex::encode(Sha256::digest(b"secret-token-value"))[..12]),"name":"max@foundry"})
        );
    }
}
