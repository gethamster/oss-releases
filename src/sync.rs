//! Durable GitHub interoperability with explicitly configured forward-only main imports.
mod managed;
use crate::{
    config::{Config, ProjectConfig},
    model::{ReleaseRecord, ReleaseState},
    store::Store,
};
pub use managed::{ManagedMirror, configure_managed, tick_managed};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::{error::Error, path::Path, process::Command};
#[derive(Debug)]
struct GitPolicyError;
impl std::fmt::Display for GitPolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Git repository policy rejected publication")
    }
}
impl Error for GitPolicyError {}
type Result<T> = std::result::Result<T, Box<dyn Error>>;

thread_local! { static LEASE_SCOPE: std::cell::RefCell<Option<(String,String,String,String)>> = const { std::cell::RefCell::new(None) }; static LEASE_VALID: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> = const { std::cell::RefCell::new(None) }; }
fn fence_connection(conn: &Connection) -> Result<()> {
    let owned=LEASE_SCOPE.with(|scope|->Result<bool> { let scope=scope.borrow();let Some((_,tenant,project,owner))=scope.as_ref() else{return Ok(true)};Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM github_claims WHERE tenant=?1 AND project=?2 AND owner=?3 AND expires>?4)",params![tenant,project,owner,chrono::Utc::now().timestamp()],|r|r.get(0))?) })?;
    if !owned {
        return Err("project synchronization claim lost".into());
    }
    Ok(())
}
fn fence() -> Result<()> {
    if LEASE_VALID.with(|v| {
        v.borrow()
            .as_ref()
            .is_some_and(|v| !v.load(std::sync::atomic::Ordering::SeqCst))
    }) {
        return Err("project synchronization claim lost".into());
    }
    let path =
        LEASE_SCOPE.with(|scope| scope.borrow().as_ref().map(|(path, _, _, _)| path.clone()));
    if let Some(path) = path {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        fence_connection(&conn)?;
    }
    Ok(())
}

struct Lease {
    stop: Option<std::sync::mpsc::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        LEASE_VALID.with(|v| *v.borrow_mut() = None);
        LEASE_SCOPE.with(|v| *v.borrow_mut() = None);
    }
}
fn renew(store: &Store, p: &ProjectConfig, owner: &str) -> Result<Lease> {
    let path = store
        .conn
        .path()
        .ok_or("sync requires persistent database")?
        .to_owned();
    let tenant = p.tenant_id.clone();
    let project = p.project_id.clone();
    let owner = owner.to_owned();
    LEASE_SCOPE.with(|v| {
        *v.borrow_mut() = Some((path.clone(), tenant.clone(), project.clone(), owner.clone()))
    });
    let valid = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let active = valid.clone();
    LEASE_VALID.with(|v| *v.borrow_mut() = Some(valid));
    let (stop, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        loop {
            if rx.recv_timeout(std::time::Duration::from_secs(15)).is_ok() {
                break;
            }
            let now = chrono::Utc::now().timestamp();
            let success=Store::open(&path).and_then(|s|Ok(s.conn.execute("UPDATE github_claims SET expires=?4 WHERE tenant=?1 AND project=?2 AND owner=?3 AND expires>?5",params![tenant,project,owner,now+120,now])? == 1)).unwrap_or(false);
            if !success {
                active.store(false, std::sync::atomic::Ordering::SeqCst);
                break;
            }
        }
    });
    Ok(Lease {
        stop: Some(stop),
        handle: Some(handle),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    pub source_ref: String,
    pub commit_sha: String,
    pub archived_ref: String,
    pub present: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Publication {
    pub release_id: String,
    pub commit_sha: String,
    pub state: String,
    pub branch_published: bool,
    pub tag_published: bool,
    pub attempts: u32,
    pub reason: Option<String>,
}
#[derive(Debug, Serialize)]
pub struct SyncStatus {
    pub schema_version: u32,
    pub tenant_id: String,
    pub project_id: String,
    pub enabled: bool,
    pub observations: Vec<Observation>,
    pub publications: Vec<Publication>,
}

pub(crate) fn schema(conn: &Connection) -> Result<()> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS github_connections (tenant TEXT NOT NULL, project TEXT NOT NULL, enabled INTEGER NOT NULL, PRIMARY KEY(tenant,project));
    CREATE TABLE IF NOT EXISTS github_repository_identities (tenant TEXT NOT NULL,project TEXT NOT NULL,repository TEXT NOT NULL,base_branch TEXT NOT NULL,PRIMARY KEY(tenant,project));
    CREATE TABLE IF NOT EXISTS github_observations (tenant TEXT NOT NULL,project TEXT NOT NULL,source TEXT NOT NULL,sha TEXT NOT NULL,archive TEXT NOT NULL,present INTEGER NOT NULL,PRIMARY KEY(tenant,project,source,sha));
    CREATE TABLE IF NOT EXISTS github_publications (tenant TEXT NOT NULL,project TEXT NOT NULL,id TEXT NOT NULL,sha TEXT NOT NULL,state TEXT NOT NULL DEFAULT 'pending',branch_done INTEGER NOT NULL DEFAULT 0,tag_done INTEGER NOT NULL DEFAULT 0,attempts INTEGER NOT NULL DEFAULT 0,reason TEXT,next_at INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(tenant,project,id));
    CREATE TABLE IF NOT EXISTS github_claims (tenant TEXT NOT NULL,project TEXT NOT NULL,owner TEXT NOT NULL,expires INTEGER NOT NULL,PRIMARY KEY(tenant,project));")?;
    Ok(())
}
pub(crate) fn enqueue(conn: &Connection, record: &ReleaseRecord) -> Result<()> {
    if record.state == ReleaseState::Succeeded {
        let enabled: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM github_connections WHERE tenant=?1 AND project=?2 AND enabled=1)", params![record.tenant_id,record.project_id], |r| r.get(0))?;
        if enabled {
            conn.execute("INSERT OR IGNORE INTO github_publications(tenant,project,id,sha) VALUES(?1,?2,?3,?4)",params![record.tenant_id,record.project_id,release_id(record),record.merge_commit_sha.as_deref().unwrap_or(&record.commit_sha)])?;
        }
    }
    Ok(())
}
pub fn release_id(record: &ReleaseRecord) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for s in [
        &record.tenant_id,
        &record.project_id,
        &record.idempotency_key,
    ] {
        h.update(s.as_bytes());
        h.update([0]);
    }
    hex::encode(h.finalize())
}
pub fn configure(store: &Store, config: &Config) -> Result<()> {
    store.conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<()> {
        store
            .conn
            .execute("UPDATE github_connections SET enabled=0", [])?;
        for p in &config.projects {
            if let Some(g) = &p.github {
                use rusqlite::OptionalExtension;
                let prior:Option<(String,String)>=store.conn.query_row("SELECT repository,base_branch FROM github_repository_identities WHERE tenant=?1 AND project=?2",params![p.tenant_id,p.project_id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
                if prior
                    .as_ref()
                    .is_some_and(|(repo, base)| repo != &g.repository || base != &g.base_branch)
                {
                    return Err(format!(
                        "GitHub connection identity change requires explicit migration: stop synchronization, then run `releases managed-sync-migrate --database <db> --tenant {} --project {} --from {} --to {}`",
                        p.tenant_id, p.project_id, prior.as_ref().map_or("", |(repo, _)| repo), g.repository
                    )
                    .into());
                }
                store.conn.execute(
                    "INSERT OR IGNORE INTO github_repository_identities VALUES(?1,?2,?3,?4)",
                    params![p.tenant_id, p.project_id, g.repository, g.base_branch],
                )?;
            }
            store.conn.execute("INSERT INTO github_connections VALUES(?1,?2,?3) ON CONFLICT(tenant,project) DO UPDATE SET enabled=excluded.enabled",params![p.tenant_id,p.project_id,p.github.as_ref().is_some_and(|g| g.enabled)])?;
        }
        Ok(())
    })();
    store
        .conn
        .execute_batch(if result.is_ok() { "COMMIT" } else { "ROLLBACK" })?;
    result
}
/// Move a project's recorded GitHub repository after the repository was renamed
/// or transferred. Publications, observations and the retained synchronization
/// repository are keyed by tenant and project, so they carry over unchanged.
/// Refused while a synchronizer holds the project's claim.
pub fn migrate_identity(
    store: &Store,
    tenant: &str,
    project: &str,
    from: &str,
    to: &str,
) -> Result<()> {
    store.conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<()> {
        use rusqlite::OptionalExtension;
        let base: String = store
            .conn
            .query_row(
                "SELECT base_branch FROM github_repository_identities WHERE tenant=?1 AND project=?2 AND repository=?3",
                params![tenant, project, from],
                |r| r.get(0),
            )
            .optional()?
            .ok_or("no recorded GitHub connection with that repository")?;
        crate::config::GitHubConfig {
            repository: to.into(),
            base_branch: base,
            credential_env: "UNUSED".into(),
            enabled: false,
        }
        .validate()?;
        let claimed = store
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM github_claims WHERE tenant=?1 AND project=?2 AND expires>?3)",
                params![tenant, project, chrono::Utc::now().timestamp()],
                |r| r.get::<_, bool>(0),
            )?;
        if claimed {
            return Err("project synchronization is running; stop it before migrating".into());
        }
        store.conn.execute(
            "UPDATE github_repository_identities SET repository=?4 WHERE tenant=?1 AND project=?2 AND repository=?3",
            params![tenant, project, from, to],
        )?;
        Ok(())
    })();
    store
        .conn
        .execute_batch(if result.is_ok() { "COMMIT" } else { "ROLLBACK" })?;
    result
}
pub fn status(store: &Store, tenant: &str, project: &str) -> Result<SyncStatus> {
    let mut q=store.conn.prepare("SELECT source,sha,archive,present FROM github_observations WHERE tenant=?1 AND project=?2 ORDER BY source,sha")?;
    let observations = q
        .query_map(params![tenant, project], |r| {
            Ok(Observation {
                source_ref: r.get(0)?,
                commit_sha: r.get(1)?,
                archived_ref: r.get(2)?,
                present: r.get(3)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut q=store.conn.prepare("SELECT id,sha,state,branch_done,tag_done,attempts,reason FROM github_publications WHERE tenant=?1 AND project=?2 ORDER BY rowid")?;
    let publications = q
        .query_map(params![tenant, project], |r| {
            Ok(Publication {
                release_id: r.get(0)?,
                commit_sha: r.get(1)?,
                state: r.get(2)?,
                branch_published: r.get(3)?,
                tag_published: r.get(4)?,
                attempts: r.get(5)?,
                reason: r.get(6)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let enabled=store.conn.query_row("SELECT EXISTS(SELECT 1 FROM github_connections WHERE tenant=?1 AND project=?2 AND enabled=1)",params![tenant,project],|r|r.get(0))?;
    Ok(SyncStatus {
        schema_version: 1,
        tenant_id: tenant.into(),
        project_id: project.into(),
        enabled,
        observations,
        publications,
    })
}
pub fn retry(store: &Store, tenant: &str, project: &str, id: &str) -> Result<()> {
    if store.conn.execute("UPDATE github_publications SET state='pending',attempts=0,next_at=0,reason=NULL WHERE tenant=?1 AND project=?2 AND id=?3 AND state!='published'",params![tenant,project,id])? == 0 {return Err("publication not retryable or not found".into());}
    Ok(())
}
fn git(dir: &Path, args: &[&str], token: Option<&str>) -> Result<String> {
    // Only read from the operator's exact smart HTTP route. Writes and
    // upstream GitHub requests keep their original destinations.
    if token.is_some()
        && matches!(args.first(), Some(&"fetch" | &"ls-remote"))
        && let Some((index, url)) = args.iter().enumerate().find_map(|(i, s)| {
            if s.starts_with("https://github.com/") {
                return None;
            }
            crate::source::transport::local(s).map(|url| (i, url))
        })
    {
        let mut routed = args.to_vec();
        routed[index] = &url;
        if let Ok(output) = run_git(dir, &routed, token, true) {
            return Ok(output);
        }
        eprintln!("source_cache request=sync result=route_fallback");
    }
    run_git(dir, args, token, false)
}

fn run_git(dir: &Path, args: &[&str], token: Option<&str>, local: bool) -> Result<String> {
    fence()?;
    use std::{
        io::Read,
        process::Stdio,
        time::{Duration, Instant},
    };
    let mut output = tempfile::tempfile()?;
    let mut diagnostics = tempfile::tempfile()?;
    let mut c = Command::new("git");
    c.current_dir(dir)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "push.followTags=false",
            "-c",
            "credential.helper=",
        ])
        .args(args);
    c.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes -oConnectTimeout=10");
    c.env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_CONFIG_COUNT");
    if let Some(remote) = args.iter().find(|a| a.starts_with("https://github.com/")) {
        use base64::Engine as _;
        let name = token.ok_or("GitHub credential reference missing")?;
        let secret = crate::github_credential::resolve(name)?;
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{secret}"));
        c.env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", format!("http.{remote}.extraHeader"))
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Basic {encoded}"),
            )
            .env("GIT_CONFIG_KEY_1", "http.followRedirects")
            .env("GIT_CONFIG_VALUE_1", "false");
    } else if let Some(name) = token {
        let secret = std::env::var(name).map_err(|_| "Git credential missing")?;
        if secret.is_empty() || secret.contains(['\r', '\n']) {
            return Err("invalid Git credential".into());
        }
        let remote = args
            .iter()
            .find(|a| a.starts_with("http://") || a.starts_with("https://"))
            .ok_or("authenticated remote missing")?;
        c.env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", format!("http.{remote}.extraHeader"))
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Bearer {secret}"),
            )
            .env("GIT_CONFIG_KEY_1", "http.followRedirects")
            .env("GIT_CONFIG_VALUE_1", "false");
    }
    c.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null");
    c.stdout(Stdio::from(output.try_clone()?))
        .stderr(Stdio::from(diagnostics.try_clone()?));
    if local {
        c.env("NO_PROXY", "127.0.0.1");
    }
    let transfer = args.first() == Some(&"fetch");
    let pack = if transfer {
        crate::source::transport::measure(&mut c)
    } else {
        None
    };
    let mut child = c.spawn()?;
    // The first fetch into a retained repository transfers full history once;
    // every other remote request stays short.
    let deadline = Instant::now() + Duration::from_secs(if transfer { 300 } else { 30 });
    loop {
        if let Some(status) = child.try_wait()? {
            if transfer {
                crate::source::transport::record(
                    pack,
                    "sync",
                    if local { "loopback" } else { "remote" },
                );
            }
            if !status.success() {
                use std::io::{Seek, SeekFrom};
                diagnostics.seek(SeekFrom::Start(0))?;
                let mut detail = String::new();
                diagnostics.take(64 * 1024).read_to_string(&mut detail)?;
                if args.contains(&"push")
                    && [
                        "GH006",
                        "GH013",
                        "protected branch",
                        "pre-receive hook declined",
                        "hook declined",
                    ]
                    .iter()
                    .any(|s| detail.contains(s))
                {
                    return Err(Box::new(GitPolicyError));
                }
                return Err("Git synchronization operation failed".into());
            }
            use std::io::{Seek, SeekFrom};
            output.seek(SeekFrom::Start(0))?;
            let mut text = String::new();
            output
                .take(16 * 1024 * 1024 + 1)
                .read_to_string(&mut text)?;
            if text.len() > 16 * 1024 * 1024 {
                return Err("Git inventory response too large".into());
            }
            fence()?;
            return Ok(text.trim().into());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Git synchronization timed out".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A project's synchronization repository. It persists beside the database so
/// a later cycle reuses fetched history; an in-memory store gets a scratch one.
fn workspace(
    store: &Store,
    p: &ProjectConfig,
) -> Result<(std::path::PathBuf, Option<tempfile::TempDir>, std::fs::File)> {
    use sha2::{Digest, Sha256};
    let (path, scratch) = match store.cache_dir("sync") {
        Some(root) => {
            let key = Sha256::digest(serde_json::to_vec(&(
                &p.tenant_id,
                &p.project_id,
                &p.git_remote,
            ))?);
            (root.join(hex::encode(key)), None)
        }
        None => {
            let scratch = tempfile::tempdir()?;
            (scratch.path().to_owned(), Some(scratch))
        }
    };
    std::fs::create_dir_all(&path)?;
    let lock = std::fs::File::options()
        .create(true)
        .append(true)
        .open(path.join("sync.lock"))?;
    lock.lock()?;
    git(&path, &["init", "--quiet"], None)?;
    Ok((path, scratch, lock))
}

/// Fetch only commits this repository has not retained. The retained ref marks
/// a completed fetch and gives later fetches history to negotiate from.
// ponytail: one ref per fetched commit, never pruned; expire old refs if their
// count ever slows Git.
fn fetch(dir: &Path, remote: &str, commits: &[&str], token: Option<&str>) -> Result<()> {
    let retained = |commit: &str| format!("refs/retained/{commit}");
    let missing: Vec<&str> = commits
        .iter()
        .copied()
        .filter(|commit| {
            let object = format!("{}^{{commit}}", retained(commit));
            git(dir, &["rev-parse", "--verify", "--quiet", &object], None).is_err()
        })
        .collect();
    if missing.is_empty() {
        eprintln!("source_cache request=sync result=hit");
        return Ok(());
    }
    eprintln!("source_cache request=sync result=miss");
    let mut args = vec!["fetch", "--no-tags", remote];
    args.extend(&missing);
    git(dir, &args, token)?;
    for commit in missing {
        git(dir, &["update-ref", &retained(commit), commit], None)?;
    }
    Ok(())
}

fn heads(
    dir: &Path,
    remote: &str,
    token: Option<&str>,
    patterns: &[&str],
) -> Result<Vec<(String, String)>> {
    let mut args = vec!["ls-remote", remote];
    args.extend_from_slice(patterns);
    git(dir, &args, token)?
        .lines()
        .map(|l| {
            let (sha, r) = l.split_once('\t').ok_or("invalid remote response")?;
            if !crate::git::valid_sha(sha)
                || sha.bytes().any(|b| b.is_ascii_uppercase())
                || !Command::new("git")
                    .args(["check-ref-format", r])
                    .status()?
                    .success()
            {
                return Err("invalid remote object".into());
            }
            Ok((r.into(), sha.into()))
        })
        .collect()
}
fn archive(source: &str, sha: &str) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "refs/heads/imports/github/{}/{}",
        hex::encode(Sha256::digest(source)),
        sha
    )
}
fn import(store: &Store, p: &ProjectConfig, dir: &Path) -> Result<()> {
    let g = p.github.as_ref().ok_or("missing GitHub config")?;
    let remote = g.remote();
    let mut refs = heads(dir, &remote, Some(&g.credential_env), &["refs/heads/*"])?;
    let token = crate::github_credential::resolve(&g.credential_env)?;
    refs.extend(open_pr_heads(
        &format!("https://api.github.com/repos/{}/pulls", g.repository),
        &token,
    )?);
    import_refs(store, p, dir, &remote, Some(&g.credential_env), &refs)
}
fn open_pr_heads(endpoint: &str, token: &str) -> Result<Vec<(String, String)>> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?;
    let mut refs = Vec::new();
    for page in 1.. {
        let response = client
            .get(format!("{endpoint}?state=open&per_page=100&page={page}"))
            .header("User-Agent", "releases")
            .bearer_auth(token)
            .send()?
            .error_for_status()?;
        use std::io::Read;
        let mut bytes = Vec::new();
        response.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 1024 * 1024 {
            return Err("GitHub inventory response too large".into());
        }
        let rows: serde_json::Value = serde_json::from_slice(&bytes)?;
        let rows = rows.as_array().ok_or("invalid GitHub PR response")?;
        for r in rows {
            let n = r["number"].as_u64().ok_or("invalid PR identity")?;
            let sha = r["head"]["sha"].as_str().ok_or("missing PR head")?;
            if !crate::git::valid_sha(sha) || sha.bytes().any(|b| b.is_ascii_uppercase()) {
                return Err("invalid PR head".into());
            }
            refs.push((format!("refs/pull/{n}/head"), sha.into()));
        }
        if rows.len() < 100 {
            break;
        }
    }
    Ok(refs)
}

fn import_refs(
    store: &Store,
    p: &ProjectConfig,
    dir: &Path,
    remote: &str,
    github_token: Option<&str>,
    refs: &[(String, String)],
) -> Result<()> {
    let g = p.github.as_ref().ok_or("missing GitHub config")?;
    // Inventory immutable imports once; retained refs still fence every retry.
    let existing: std::collections::BTreeMap<_, _> = heads(
        dir,
        &p.git_remote,
        p.git_bearer_token_env.as_deref(),
        &["refs/heads/imports/github/*"],
    )?
    .into_iter()
    .collect();
    let mut missing = Vec::new();
    for (source, sha) in refs {
        let archived = archive(source, sha);
        if let Some(observed) = existing.get(&archived) {
            if observed != sha {
                return Err("immutable import ref conflict".into());
            }
        } else {
            missing.push((sha, archived));
        }
    }
    // Bound argv and transfer sizes while amortizing authentication and pack work.
    for batch in missing.chunks(64) {
        let hashes: std::collections::BTreeSet<_> =
            batch.iter().map(|(sha, _)| sha.as_str()).collect();
        let hashes: Vec<_> = hashes.into_iter().collect();
        fetch(dir, remote, &hashes, github_token)?;
        let specs: Vec<_> = batch
            .iter()
            .map(|(sha, archived)| format!("{sha}:{archived}"))
            .collect();
        let mut push = vec!["push"];
        if p.atomic_git_http {
            push.push("--atomic");
        }
        push.push(&p.git_remote);
        push.extend(specs.iter().map(String::as_str));
        git(dir, &push, p.git_bearer_token_env.as_deref())?;
    }

    if let Some((_, sha)) = refs
        .iter()
        .find(|(r, _)| r == &format!("refs/heads/{}", g.base_branch))
    {
        fetch(dir, remote, &[sha], github_token)?;
        let base = format!("refs/heads/upstreams/github/base/{}", g.base_branch);
        let old = heads(
            dir,
            &p.git_remote,
            p.git_bearer_token_env.as_deref(),
            &[&base],
        )?
        .first()
        .map(|(_, s)| s.clone())
        .unwrap_or_default();
        git(
            dir,
            &[
                "push",
                &format!("--force-with-lease={base}:{old}"),
                &p.git_remote,
                &format!("{sha}:{base}"),
            ],
            p.git_bearer_token_env.as_deref(),
        )?;
    } else {
        let base = format!("refs/heads/upstreams/github/base/{}", g.base_branch);
        if let Some((_, old)) = heads(
            dir,
            &p.git_remote,
            p.git_bearer_token_env.as_deref(),
            &[&base],
        )?
        .first()
        {
            git(
                dir,
                &[
                    "push",
                    &format!("--force-with-lease={base}:{old}"),
                    &p.git_remote,
                    &format!(":{base}"),
                ],
                p.git_bearer_token_env.as_deref(),
            )?;
        }
    }
    fence()?;
    store.conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<()> {
        fence_connection(&store.conn)?;
        store.conn.execute(
            "UPDATE github_observations SET present=0 WHERE tenant=?1 AND project=?2",
            params![p.tenant_id, p.project_id],
        )?;
        for (source, sha) in refs {
            store.conn.execute("INSERT INTO github_observations VALUES(?1,?2,?3,?4,?5,1) ON CONFLICT(tenant,project,source,sha) DO UPDATE SET present=1",params![p.tenant_id,p.project_id,source,sha,archive(source,sha)])?;
        }
        Ok(())
    })();
    if result.is_ok() {
        store.conn.execute_batch("COMMIT")?;
    } else {
        store.conn.execute_batch("ROLLBACK")?;
    }
    result?;
    Ok(())
}
fn fast_forward_imported_main(
    store: &Store,
    p: &ProjectConfig,
    writer: Option<&str>,
) -> Result<()> {
    let github = p.github.as_ref().ok_or("missing GitHub config")?;
    let (directory, _scratch, _lock) = workspace(store, p)?;
    let dir = directory.as_path();
    let main = format!("refs/heads/{}", p.main_branch);
    let imported = format!("refs/heads/upstreams/github/base/{}", github.base_branch);
    let refs = heads(
        dir,
        &p.git_remote,
        p.git_bearer_token_env.as_deref(),
        &[&main, &imported],
    )?;
    let current = refs
        .iter()
        .find(|(name, _)| name == &main)
        .ok_or("canonical main is absent")?;
    let target = refs
        .iter()
        .find(|(name, _)| name == &imported)
        .ok_or("imported GitHub main is absent")?;
    if current.1 == target.1 {
        return Ok(());
    }
    fetch(
        dir,
        &p.git_remote,
        &[&current.1, &target.1],
        p.git_bearer_token_env.as_deref(),
    )?;
    if git(
        dir,
        &["merge-base", "--is-ancestor", &target.1, &current.1],
        None,
    )
    .is_ok()
    {
        return Ok(());
    }
    git(
        dir,
        &["merge-base", "--is-ancestor", &current.1, &target.1],
        None,
    )?;
    git(
        dir,
        &[
            "push",
            &format!("--force-with-lease={main}:{}", current.1),
            &p.git_remote,
            &format!("{}:{main}", target.1),
        ],
        writer,
    )?;
    Ok(())
}

fn publish(p: &ProjectConfig, dir: &Path, job: &Publication) -> Result<(bool, bool, bool)> {
    let g = p.github.as_ref().ok_or("missing GitHub config")?;
    let remote = g.remote();
    publish_remote(p, dir, job, &remote, Some(&g.credential_env))
}
fn publish_remote(
    p: &ProjectConfig,
    dir: &Path,
    job: &Publication,
    remote: &str,
    github_token: Option<&str>,
) -> Result<(bool, bool, bool)> {
    let g = p.github.as_ref().ok_or("missing GitHub config")?;
    let branch = format!("refs/heads/{}", g.base_branch);
    fetch(
        dir,
        &p.git_remote,
        &[&job.commit_sha],
        p.git_bearer_token_env.as_deref(),
    )?;
    let refs = heads(dir, remote, github_token, &[&branch])?;
    let head = refs.iter().find(|(r, _)| r == &branch).map(|(_, s)| s);
    if head.is_none() {
        return Ok((false, false, true));
    }
    if let Some(head) = head {
        fetch(dir, remote, &[head], github_token)?;
        if head == &job.commit_sha
            || git(
                dir,
                &["merge-base", "--is-ancestor", &job.commit_sha, head],
                None,
            )
            .is_ok()
        {
            return Ok((true, false, false));
        }
        if git(
            dir,
            &["merge-base", "--is-ancestor", head, &job.commit_sha],
            None,
        )
        .is_err()
        {
            return Ok((false, false, true));
        }
    }
    git(
        dir,
        &["push", remote, &format!("{}:{branch}", job.commit_sha)],
        github_token,
    )?;
    Ok((true, false, false))
}
pub fn tick(store: &Store, config: &Config) -> Result<()> {
    tick_with(store, config, import, publish)
}
fn tick_with<I, P>(store: &Store, config: &Config, importer: I, publisher: P) -> Result<()>
where
    I: Fn(&Store, &ProjectConfig, &Path) -> Result<()>,
    P: Fn(&ProjectConfig, &Path, &Publication) -> Result<(bool, bool, bool)>,
{
    for p in config
        .projects
        .iter()
        .filter(|p| p.github.as_ref().is_some_and(|g| g.enabled))
    {
        let now = chrono::Utc::now().timestamp();
        let identity = tempfile::tempdir()?;
        let owner = identity.path().to_string_lossy().into_owned();
        let claimed=store.conn.execute("INSERT INTO github_claims VALUES(?1,?2,?3,?4) ON CONFLICT(tenant,project) DO UPDATE SET owner=excluded.owner,expires=excluded.expires WHERE expires<?5",params![p.tenant_id,p.project_id,owner,now+120,now])?;
        if claimed == 0 {
            continue;
        }
        let lease = renew(store, p, &owner)?;
        let result = (|| -> Result<()> {
            let (dir, _scratch, _lock) = workspace(store, p)?;
            let imported = importer(store, p, &dir);
            for job in status(store, &p.tenant_id, &p.project_id)?.publications {
                let now = chrono::Utc::now().timestamp();
                let due:bool=store.conn.query_row("SELECT next_at<=?4 FROM github_publications WHERE tenant=?1 AND project=?2 AND id=?3",params![p.tenant_id,p.project_id,job.release_id,now],|r|r.get(0))?;
                if !due || job.state == "published" || (job.attempts >= 8 && job.state != "held") {
                    continue;
                }
                let (state, branch, tag, reason) = match publisher(p, &dir, &job) {
                    Ok((b, t, h)) => (
                        if h { "held" } else { "published" },
                        b,
                        t,
                        if h {
                            Some("GitHub ancestry conflict")
                        } else {
                            None
                        },
                    ),
                    Err(ref e) if e.downcast_ref::<GitPolicyError>().is_some() => (
                        "held",
                        job.branch_published,
                        job.tag_published,
                        Some("GitHub ancestry conflict"),
                    ),
                    Err(_) => (
                        "retryable_failure",
                        job.branch_published,
                        job.tag_published,
                        Some(
                            "GitHub publication failed; inspect repository protections and connectivity",
                        ),
                    ),
                };
                fence()?;
                store.conn.execute_batch("BEGIN IMMEDIATE")?;
                if let Err(e) = fence_connection(&store.conn) {
                    store.conn.execute_batch("ROLLBACK")?;
                    return Err(e);
                }
                let updated=store.conn.execute("UPDATE github_publications SET state=?4,branch_done=?5,tag_done=?6,attempts=CASE WHEN ?4='held' THEN 0 ELSE attempts+1 END,reason=?7,next_at=?8 WHERE tenant=?1 AND project=?2 AND id=?3",params![p.tenant_id,p.project_id,job.release_id,state,branch,tag,reason,now+60*(1i64<<job.attempts.min(6))]);
                store.conn.execute_batch(if updated.is_ok() {
                    "COMMIT"
                } else {
                    "ROLLBACK"
                })?;
                updated?;
            }
            imported
        })();
        drop(lease);
        store.conn.execute(
            "DELETE FROM github_claims WHERE tenant=?1 AND project=?2 AND owner=?3",
            params![p.tenant_id, p.project_id, owner],
        )?;
        if result.is_err() {
            eprintln!("GitHub synchronization cycle failed for registered project");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
