//! Read the configured release branch without merging or writing any source ref.
//!
//! The source host owns review and merge policy. This snapshot records what was
//! actually merged; it does not interpret a delivery result as approval.
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::{
    error::Error,
    io::{Read, Seek, SeekFrom},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::TempDir;
mod archive;
mod bundle;
mod cache;
pub(crate) mod transport;
use transport::Request;
mod credentials;
mod github;
mod spawn;
mod store;
pub use credentials::BrokerFailure;
pub(crate) use store::schema;

/// Maximum source archive and expanded tree size; transfers and extraction stream to disk.
pub const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Stored inside project configuration, so unknown fields are tolerated; request
/// bodies that carry it are parsed with `managed::strict`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Source {
    pub provider: Provider,
    pub tenant_id: String,
    pub project_id: String,
    pub repository_id: String,
    pub remote: String,
    pub branch: String,
    pub credential_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_broker: Option<CredentialBroker>,
    /// Other HTTPS URLs by which source code names this repository, for
    /// example the URL in a lock file when it differs from `remote`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
}

/// One spelling for a repository URL: no trailing slash and no `.git` suffix.
pub(crate) fn repository_name(url: &str) -> &str {
    let url = url.trim_end_matches('/');
    url.strip_suffix(".git").unwrap_or(url)
}

/// A credential-free HTTPS repository URL, as lock files and recipes write it.
pub(crate) fn valid_repository_url(value: &str) -> bool {
    value.len() <= 1024
        && url::Url::parse(value).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        })
}

/// An installation-owned credential broker; destinations are never supplied by tenants.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialBroker {
    Studio,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Github,
    OurGit,
}

/// Immutable input to a managed build, independent of the delivery agent.
/// A stored record, also nested in stored builds: unknown fields are tolerated.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct MergedRevision {
    pub schema_version: u32,
    pub tenant_id: String,
    pub project_id: String,
    pub repository_id: String,
    pub branch_ref: String,
    pub commit_sha: String,
    pub tree_sha: String,
}

impl MergedRevision {
    pub fn validate(&self) -> Result<(), Box<dyn Error>> {
        if self.schema_version != 1
            || [&self.tenant_id, &self.project_id, &self.repository_id]
                .iter()
                .any(|id| id.is_empty() || id.len() > 256 || id.chars().any(char::is_control))
            || !crate::git::valid_ref(&self.branch_ref)
            || !crate::git::valid_sha(&self.commit_sha)
            || !crate::git::valid_sha(&self.tree_sha)
        {
            return Err("invalid merged source identity".into());
        }
        Ok(())
    }
}

pub struct Snapshot {
    directory: TempDir,
    pub revision: MergedRevision,
}

impl Snapshot {
    pub fn path(&self) -> &Path {
        self.directory.path()
    }

    /// Read a bounded file from the checked-out tree, excluding Git metadata.
    pub(crate) fn source_file(&self, relative: &str) -> Result<Vec<u8>, Box<dyn Error>> {
        self.bounded_file(relative, 65_536)
    }

    /// Read a source-controlled file of at most `limit` bytes. A recipe keeps
    /// the small bound of `source_file`; a lock file needs a larger one.
    pub(crate) fn bounded_file(
        &self,
        relative: &str,
        limit: u64,
    ) -> Result<Vec<u8>, Box<dyn Error>> {
        use std::path::Component;
        if relative.is_empty()
            || relative.len() > 1024
            || relative.chars().any(char::is_control)
            || !Path::new(relative)
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err("recipe must be a relative source-controlled file".into());
        }
        let root = self.path().canonicalize()?;
        let path = self.path().join(relative).canonicalize()?;
        if !path.starts_with(&root)
            || !path.is_file()
            || path
                .strip_prefix(&root)?
                .components()
                .any(|part| part.as_os_str() == ".git")
        {
            return Err("recipe escapes the observed source".into());
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(limit + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err("recipe exceeds size limit".into());
        }
        Ok(bytes)
    }
}

fn git(directory: &Path, args: &[&str], source: &Source) -> Result<String, Box<dyn Error>> {
    run_git(directory, args, source, None)
}

fn run_git(
    directory: &Path,
    args: &[&str],
    source: &Source,
    remote: Option<(&str, Request)>,
) -> Result<String, Box<dyn Error>> {
    // An absolute program keeps posix_spawn: no copy of this process (spawn.rs).
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut command = Command::new(spawn::executable("git", Some(&path)));
    command
        .env_clear()
        .env("PATH", &path)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "fetch.fsckObjects=true",
            "-c",
            "credential.helper=",
            "-c",
            "http.followRedirects=false",
        ])
        .args(args)
        .current_dir(directory)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if let Some((url, _)) = remote
        && let Some(token) = source.credential()?
    {
        let header = match source.provider {
            Provider::Github => format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"))
            ),
            Provider::OurGit => format!("Bearer {token}"),
        };
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", format!("http.{url}.extraHeader"))
            .env("GIT_CONFIG_VALUE_0", format!("Authorization: {header}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut output = tempfile::tempfile()?;
    command.stdout(Stdio::from(output.try_clone()?));
    let _slot = spawn::git_slot();
    let transfer = remote.filter(|_| args.first() == Some(&"fetch"));
    let pack = transfer.and_then(|_| transport::measure(&mut command));
    let mut child = command.spawn()?;
    // Restoring a large verified archive indexes its files on worker storage.
    // Keep remote requests short while allowing bounded local tree operations.
    let deadline = Instant::now()
        + Duration::from_secs(if remote.is_some() && source.remote.contains("://") {
            30
        } else {
            300
        });
    loop {
        if let Some(status) = child.try_wait()? {
            if let Some((url, request)) = transfer {
                transport::record(
                    pack,
                    request.name(),
                    if url == source.remote {
                        "remote"
                    } else {
                        "loopback"
                    },
                );
            }
            if !status.success() {
                return Err("cannot read the configured source branch".into());
            }
            break;
        }
        if Instant::now() >= deadline {
            #[cfg(unix)]
            // SAFETY: the child owns its new process group; kill only that group.
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err("source read timed out".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    output.seek(SeekFrom::Start(0))?;
    let mut result = String::new();
    output.take(65_537).read_to_string(&mut result)?;
    if result.len() > 65_536 {
        return Err("source response exceeds its limit".into());
    }
    Ok(result.trim().to_owned())
}

/// The most entries a recipe's `source_paths` may list.
pub const MAX_SOURCE_PATHS: usize = 32;

/// Check a recipe's `source_paths` before they select a fingerprint. The error
/// says which rule the list breaks, for the person who maintains the recipe.
pub fn check_source_paths(paths: &[String]) -> Result<(), String> {
    use std::path::Component;
    if paths.is_empty() {
        return Err("`source_paths` is empty; list at least one file or directory".into());
    }
    if paths.len() > MAX_SOURCE_PATHS {
        return Err(format!(
            "`source_paths` lists {} entries and at most {MAX_SOURCE_PATHS} are accepted; \
             list a directory instead of several entries inside it",
            paths.len()
        ));
    }
    let literal = |path: &String| {
        !path.is_empty()
            && path.len() <= 1024
            && !path.chars().any(char::is_control)
            && !path.contains([':', '*', '?', '[', '\\'])
            && Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(name) if name != ".git"))
    };
    if let Some(index) = paths.iter().position(|path| !literal(path)) {
        return Err(format!(
            "`source_paths` entry {} is not a relative literal file or directory path",
            index + 1
        ));
    }
    Ok(())
}

impl Source {
    /// Fingerprint exact Git trees and blobs selected by a component recipe.
    pub(crate) fn input_fingerprint(
        &self,
        snapshot: &Snapshot,
        paths: &[String],
    ) -> Result<String, Box<dyn Error>> {
        use sha2::{Digest, Sha256};
        check_source_paths(paths)?;
        let mut args = vec!["ls-tree", "-z", "HEAD", "--"];
        args.extend(paths.iter().map(String::as_str));
        let entries = git(snapshot.path(), &args, self)?;
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
            paths, entries,
        ))?)))
    }

    pub fn observe(&self) -> Result<Snapshot, Box<dyn Error>> {
        self.snapshot(None, false, Request::Observe)
    }

    /// Observe the branch through a retained local copy under `cache`, so an
    /// unchanged branch transfers no objects. The remote still names the tip on
    /// every call; a cache fault falls back to reading the remote directly.
    pub fn observe_retained(&self, cache: Option<&Path>) -> Result<Snapshot, Box<dyn Error>> {
        let Some(root) = cache else {
            return self.observe();
        };
        cache::Cache::refresh(self, root, Request::Observe)
            .and_then(|cache| cache.materialize(self, None, false))
            .or_else(|_| {
                Request::Observe.cache("fallback");
                self.observe()
            })
    }

    /// Materialize a retained merged revision, even after the branch advances.
    pub fn checkout(&self, revision: &MergedRevision) -> Result<Snapshot, Box<dyn Error>> {
        self.checkout_snapshot(revision, false, None)
    }

    /// Retain reachable history when exporting a standalone Git bundle.
    pub fn checkout_for_bundle(
        &self,
        revision: &MergedRevision,
    ) -> Result<Snapshot, Box<dyn Error>> {
        self.checkout_snapshot(revision, true, None)
    }

    fn checkout_snapshot(
        &self,
        revision: &MergedRevision,
        complete: bool,
        root: Option<&Path>,
    ) -> Result<Snapshot, Box<dyn Error>> {
        revision.validate()?;
        if revision.tenant_id != self.tenant_id
            || revision.project_id != self.project_id
            || revision.repository_id != self.repository_id
            || revision.branch_ref != format!("refs/heads/{}", self.branch)
        {
            return Err("retained source does not belong to this project and branch".into());
        }
        let request = if complete {
            Request::Bundle
        } else {
            Request::Checkout
        };
        let pin = Some(revision.commit_sha.as_str());
        if let Some(root) = root {
            let hit = cache::Cache::refresh(self, root, request)
                .and_then(|c| c.materialize(self, pin, complete));
            if let Ok(snapshot) = hit
                && &snapshot.revision == revision
            {
                return Ok(snapshot);
            }
            request.cache("fallback");
        }
        let snapshot = self.snapshot(pin, complete, request)?;
        if &snapshot.revision != revision {
            return Err("source objects differ from the retained merged revision".into());
        }
        Ok(snapshot)
    }

    /// Whether source code that names `repository` means this source.
    pub(crate) fn names(&self, repository: &str) -> bool {
        let wanted = repository_name(repository);
        std::iter::once(&self.remote)
            .chain(&self.aliases)
            .any(|known| repository_name(known) == wanted)
    }

    /// The identity of `commit` when it is on this source's branch, or `None`
    /// when the branch does not contain it. The branch history is kept under
    /// `cache`, so a repeated question transfers only new commits.
    pub(crate) fn revision_on_branch(
        &self,
        commit: &str,
        cache: Option<&Path>,
    ) -> Result<Option<MergedRevision>, Box<dyn Error>> {
        if !crate::git::valid_sha(commit) {
            return Err("invalid source commit".into());
        }
        let (retained, _temporary) = self.history(cache)?;
        let directory = retained.directory.as_path();
        // After a successful fetch these read only local objects: a failure
        // means the branch history does not contain the commit.
        if git(
            directory,
            &["merge-base", "--is-ancestor", commit, cache::HEAD],
            self,
        )
        .is_err()
        {
            return Ok(None);
        }
        let tree_sha = git(
            directory,
            &["rev-parse", &format!("{commit}^{{tree}}")],
            self,
        )?;
        let revision = MergedRevision {
            schema_version: 1,
            tenant_id: self.tenant_id.clone(),
            project_id: self.project_id.clone(),
            repository_id: self.repository_id.clone(),
            branch_ref: format!("refs/heads/{}", self.branch),
            commit_sha: commit.to_owned(),
            tree_sha,
        };
        revision.validate()?;
        Ok(Some(revision))
    }

    /// The branch's own newest commits, tip first and at most `limit`. A merge
    /// counts as one: the commits it brought in are not listed. The history is
    /// kept under `cache` as for [`Source::revision_on_branch`].
    pub(crate) fn recent_revisions(
        &self,
        limit: usize,
        cache: Option<&Path>,
    ) -> Result<Vec<MergedRevision>, Box<dyn Error>> {
        let (retained, _temporary) = self.history(cache)?;
        let listed = git(
            &retained.directory,
            &[
                "log",
                "--first-parent",
                &format!("--max-count={limit}"),
                "--format=%H %T",
                cache::HEAD,
            ],
            self,
        )?;
        listed
            .lines()
            .map(|line| {
                let (commit, tree) = line.split_once(' ').ok_or("invalid source history")?;
                let revision = MergedRevision {
                    schema_version: 1,
                    tenant_id: self.tenant_id.clone(),
                    project_id: self.project_id.clone(),
                    repository_id: self.repository_id.clone(),
                    branch_ref: format!("refs/heads/{}", self.branch),
                    commit_sha: commit.to_owned(),
                    tree_sha: tree.to_owned(),
                };
                revision.validate()?;
                Ok(revision)
            })
            .collect()
    }

    /// Check out one of [`Source::recent_revisions`] from the retained history.
    pub(crate) fn checkout_recent(
        &self,
        revision: &MergedRevision,
        cache: Option<&Path>,
    ) -> Result<Snapshot, Box<dyn Error>> {
        let (retained, _temporary) = self.history(cache)?;
        let snapshot = retained.materialize(self, Some(&revision.commit_sha), false)?;
        if &snapshot.revision != revision {
            return Err("source objects differ from the listed revision".into());
        }
        Ok(snapshot)
    }

    /// The branch's complete history, with the folder it lives in when it is not retained.
    fn history(
        &self,
        cache: Option<&Path>,
    ) -> Result<(cache::Cache, Option<tempfile::TempDir>), Box<dyn Error>> {
        // Two projects may ask about one repository in the same pass. A retained
        // copy that cannot be refreshed now is not the answer: read the remote.
        match cache.map(|root| cache::Cache::refresh(self, root, Request::History)) {
            Some(Ok(directory)) => Ok((directory, None)),
            _ => {
                let temporary = tempfile::tempdir()?;
                if cache.is_some() {
                    Request::History.cache("fallback");
                }
                let directory = cache::Cache::refresh(self, temporary.path(), Request::History)?;
                Ok((directory, Some(temporary)))
            }
        }
    }

    pub(crate) fn validate(&self) -> Result<(), Box<dyn Error>> {
        if self.credential_broker.is_some() && self.credential_env.is_some() {
            return Err("choose one source credential provider".into());
        }
        for value in [&self.tenant_id, &self.project_id, &self.repository_id] {
            if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
                return Err("source identity is missing or invalid".into());
            }
        }
        let reference = format!("refs/heads/{}", self.branch);
        if !crate::git::valid_ref(&reference) || self.branch.starts_with("refs/") {
            return Err("source branch must be a valid short branch name".into());
        }
        if self.remote.is_empty() || self.remote.starts_with('-') || self.remote.contains('\0') {
            return Err("invalid source remote".into());
        }
        if self.aliases.len() > 8 || !self.aliases.iter().all(|alias| valid_repository_url(alias)) {
            return Err("source aliases must be at most 8 credential-free HTTPS URLs".into());
        }
        if self.remote.contains("://") {
            let remote = url::Url::parse(&self.remote)?;
            if !matches!(remote.scheme(), "http" | "https")
                || !remote.username().is_empty()
                || remote.password().is_some()
                || remote.query().is_some()
                || remote.fragment().is_some()
            {
                return Err(
                    "source remote must not contain credentials or query parameters".into(),
                );
            }
        } else if !Path::new(&self.remote).is_absolute() {
            return Err("a local source remote must be an absolute path".into());
        }
        Ok(())
    }

    fn snapshot(
        &self,
        target: Option<&str>,
        complete: bool,
        request: Request,
    ) -> Result<Snapshot, Box<dyn Error>> {
        let reference = format!("refs/heads/{}", self.branch);
        let want = target.unwrap_or(&reference).to_owned();
        self.materialize(&self.remote, &want, complete, Some(request))
    }

    /// Materialize an independent checkout with no borrowed object directories.
    fn materialize(
        &self,
        origin: &str,
        want: &str,
        complete: bool,
        request: Option<Request>,
    ) -> Result<Snapshot, Box<dyn Error>> {
        self.validate()?;
        let directory = tempfile::tempdir()?;
        git(directory.path(), &["init", "--quiet"], self)?;
        git(directory.path(), &["remote", "add", "origin", origin], self)?;
        let mut fetch = vec!["fetch", "--quiet", "--no-tags"];
        if !complete {
            fetch.push("--depth=1");
        }
        fetch.extend([origin, want]);
        if let Some(request) = request {
            transport::read(directory.path(), &fetch, self, request)?;
        } else {
            git(directory.path(), &fetch, self)?;
        }
        let commit_sha = git(
            directory.path(),
            &["rev-parse", "FETCH_HEAD^{commit}"],
            self,
        )?;
        let tree_sha = git(directory.path(), &["rev-parse", "FETCH_HEAD^{tree}"], self)?;
        if !crate::git::valid_sha(&commit_sha) || !crate::git::valid_sha(&tree_sha) {
            return Err("source returned an invalid object identity".into());
        }
        git(
            directory.path(),
            &["checkout", "--quiet", "--detach", &commit_sha],
            self,
        )?;
        Ok(Snapshot {
            directory,
            revision: MergedRevision {
                schema_version: 1,
                tenant_id: self.tenant_id.clone(),
                project_id: self.project_id.clone(),
                repository_id: self.repository_id.clone(),
                branch_ref: format!("refs/heads/{}", self.branch),
                commit_sha,
                tree_sha,
            },
        })
    }
}

impl crate::store::Store {
    /// Check out the frozen build input through this store's isolated source cache.
    pub fn checkout_source(
        &self,
        source: &Source,
        revision: &MergedRevision,
        complete: bool,
    ) -> Result<Snapshot, Box<dyn Error>> {
        source.checkout_snapshot(revision, complete, self.cache_dir("sources").as_deref())
    }
}
