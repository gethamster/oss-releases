//! GitHub, rather than a branch push or delivery callback, attests the final merge.
use super::{MergedRevision, Provider, Source};
use crate::store::Store;
use reqwest::{blocking::Client, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    io::Read,
    time::{Duration, Instant},
};
use url::Url;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
struct PullRequest {
    number: u64,
    merged_at: Option<String>,
    merge_commit_sha: Option<String>,
    base: Base,
}
#[derive(Deserialize)]
struct Base {
    #[serde(rename = "ref")]
    branch: String,
    repo: Option<Repository>,
}
#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Evidence {
    number: u64,
    repository: String,
    branch: String,
    commit: String,
    merged_at: String,
}

fn repository(source: &Source) -> Result<String> {
    let remote = Url::parse(&source.remote)?;
    if remote.scheme() != "https"
        || remote.host_str() != Some("github.com")
        || remote.port().is_some()
        || !remote.username().is_empty()
        || remote.password().is_some()
        || remote.query().is_some()
        || remote.fragment().is_some()
    {
        return Err("GitHub source requires an exact https://github.com repository URL".into());
    }
    let path = remote.path().trim_start_matches('/').trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<_> = path.split('/').collect();
    if parts.len() != 2
        || parts.iter().any(|part| {
            part.is_empty()
                || matches!(*part, "." | "..")
                || part.len() > 100
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        })
    {
        return Err("invalid GitHub repository identity".into());
    }
    Ok(path.into())
}

fn evidence(pull: PullRequest, repository: &str, branch: &str, commit: &str) -> Option<Evidence> {
    let merged_at = pull.merged_at.filter(|date| !date.is_empty())?;
    if pull.number == 0
        || pull.merge_commit_sha.as_deref() != Some(commit)
        || pull.base.branch != branch
        || !pull.base.repo?.full_name.eq_ignore_ascii_case(repository)
    {
        return None;
    }
    Some(Evidence {
        number: pull.number,
        repository: repository.into(),
        branch: branch.into(),
        commit: commit.into(),
        merged_at,
    })
}

fn read_merge(source: &Source, revision: &MergedRevision, api: &Url) -> Result<Option<Evidence>> {
    let repository = repository(source)?;
    let mut headers = header::HeaderMap::new();
    headers.insert(
        header::ACCEPT,
        header::HeaderValue::from_static("application/vnd.github+json"),
    );
    headers.insert(
        "x-github-api-version",
        header::HeaderValue::from_static("2022-11-28"),
    );
    if let Some(token) = source.credential()? {
        let mut value = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "invalid GitHub source credential")?;
        value.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, value);
    }
    let client = Client::builder()
        .default_headers(headers)
        .user_agent("hamster-managed-source")
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    for page in 1..=10 {
        let mut url = api.join(&format!(
            "repos/{repository}/commits/{}/pulls",
            revision.commit_sha
        ))?;
        url.query_pairs_mut()
            .append_pair("per_page", "100")
            .append_pair("page", &page.to_string());
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or("GitHub merge read timed out")?;
        let response = client
            .get(url)
            .timeout(remaining)
            .send()
            .map_err(|_| "cannot read GitHub merge evidence")?;
        if response.status() != reqwest::StatusCode::OK {
            return Err("GitHub merge evidence was not authorized or available".into());
        }
        let mut bytes = Vec::new();
        response.take(2 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 2 * 1024 * 1024 {
            return Err("GitHub merge evidence exceeds its limit".into());
        }
        let pulls: Vec<PullRequest> =
            serde_json::from_slice(&bytes).map_err(|_| "invalid GitHub merge evidence")?;
        let finished = pulls.len() < 100;
        if let Some(proof) = pulls
            .into_iter()
            .find_map(|pull| evidence(pull, &repository, &source.branch, &revision.commit_sha))
        {
            return Ok(Some(proof));
        }
        if finished {
            return Ok(None);
        }
    }
    Err("GitHub merge evidence exceeds its page limit".into())
}

impl Source {
    /// Check the owning source approval contract for an exact revision.
    pub fn permits_revision(&self, store: &Store, revision: &MergedRevision) -> Result<bool> {
        self.check_scope(revision)?;
        if matches!(self.provider, Provider::OurGit) {
            revision.validate()?;
            return match self.credential_broker {
                Some(super::CredentialBroker::Studio) => {
                    super::credentials::approved(self, revision, false)
                }
                None => Ok(true), // Independently configured hosts own their approval policy.
            };
        }
        self.permits_github_revision_at(store, revision, &Url::parse("https://api.github.com/")?)
    }

    /// Registered machines require a matching accepted Source submission.
    /// Ordinary merge evidence may include imports or outside pull requests.
    /// Studio answers for every Our Git source, however this service reads it:
    /// a source read with a stored token is not an approval, and neither is a
    /// missing answer.
    pub fn permits_registered_runner(&self, revision: &MergedRevision) -> Result<bool> {
        self.check_scope(revision)?;
        revision.validate()?;
        if !matches!(self.provider, Provider::OurGit) {
            return Ok(false);
        }
        super::credentials::approved(self, revision, true)
    }

    fn check_scope(&self, revision: &MergedRevision) -> Result<()> {
        if revision.tenant_id != self.tenant_id
            || revision.project_id != self.project_id
            || revision.repository_id != self.repository_id
            || revision.branch_ref != format!("refs/heads/{}", self.branch)
        {
            return Err("merge evidence does not belong to this source".into());
        }
        Ok(())
    }

    fn permits_github_revision_at(
        &self,
        store: &Store,
        revision: &MergedRevision,
        api: &Url,
    ) -> Result<bool> {
        revision.validate()?;
        let key = hex::encode(Sha256::digest(serde_json::to_vec(&(self, revision))?));
        use rusqlite::OptionalExtension;
        let retained: Option<String> = store
            .conn
            .query_row(
                "SELECT evidence_json FROM github_merge_evidence WHERE id=?1",
                [&key],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(retained) = retained {
            let proof: Evidence = serde_json::from_str(&retained)?;
            return Ok(proof.commit == revision.commit_sha
                && proof.branch == self.branch
                && proof.repository == repository(self)?
                && proof.number > 0
                && !proof.merged_at.is_empty());
        }
        let Some(proof) = read_merge(self, revision, api)? else {
            return Ok(false);
        };
        store.conn.execute("INSERT INTO github_merge_evidence(id,evidence_json) VALUES(?1,?2) ON CONFLICT(id) DO NOTHING",rusqlite::params![key,serde_json::to_string(&proof)?])?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pull(commit: &str) -> serde_json::Value {
        json!({"number":6,"merged_at":"2026-11-04T05:00:39Z","merge_commit_sha":commit,"base":{"ref":"main","repo":{"full_name":"owner/repo"}}})
    }
    #[test]
    fn only_the_exact_final_merge_into_the_configured_branch_is_eligible() {
        let commit = "a".repeat(40);
        assert!(
            evidence(
                serde_json::from_value(pull(&commit)).unwrap(),
                "owner/repo",
                "main",
                &commit
            )
            .is_some()
        );
        for (field, value) in [
            ("merged_at", serde_json::Value::Null),
            ("merge_commit_sha", json!("b".repeat(40))),
        ] {
            let mut value_pull = pull(&commit);
            value_pull[field] = value;
            assert!(
                evidence(
                    serde_json::from_value(value_pull).unwrap(),
                    "owner/repo",
                    "main",
                    &commit
                )
                .is_none()
            );
        }
        assert!(
            evidence(
                serde_json::from_value(pull(&commit)).unwrap(),
                "owner/repo",
                "release",
                &commit
            )
            .is_none()
        );
        assert!(
            evidence(
                serde_json::from_value(pull(&commit)).unwrap(),
                "other/repo",
                "main",
                &commit
            )
            .is_none()
        );
    }

    #[test]
    fn verified_merge_evidence_survives_restart_without_another_api_read() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        let commit = "a".repeat(40);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let payload = serde_json::to_string(&vec![pull(&commit)]).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0; 8192];
            let size = stream.read(&mut buffer).unwrap();
            let request = std::str::from_utf8(&buffer[..size]).unwrap();
            assert!(request.starts_with("GET /repos/owner/repo/commits/"));
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            )
            .unwrap();
        });
        let source = Source {
            provider: Provider::Github,
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            repository_id: "repo".into(),
            remote: "https://github.com/owner/repo.git".into(),
            branch: "main".into(),
            credential_env: None,
            credential_broker: None,
            aliases: Vec::new(),
        };
        let revision = MergedRevision {
            schema_version: 1,
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            repository_id: "repo".into(),
            branch_ref: "refs/heads/main".into(),
            commit_sha: commit,
            tree_sha: "b".repeat(40),
        };
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("store.sqlite");
        let store = Store::open(&path).unwrap();
        assert!(
            source
                .permits_github_revision_at(&store, &revision, &api)
                .unwrap()
        );
        server.join().unwrap();
        drop(store);
        let reopened = Store::open(&path).unwrap();
        assert!(
            source
                .permits_github_revision_at(&reopened, &revision, &api)
                .unwrap()
        );
        let mut different = source;
        different.branch = "other".into();
        assert!(
            different
                .permits_github_revision_at(&reopened, &revision, &api)
                .is_err()
        );
    }
}
