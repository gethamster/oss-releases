//! Operator-selected, authenticated Git reads. The configured source identity
//! remains canonical even when its smart HTTP listener runs on this host.
use super::{Provider, Source};
use std::{env, error::Error, path::Path, process::Command};

#[derive(Clone, Copy)]
pub(super) enum Request {
    Observe,
    Checkout,
    Bundle,
    History,
}

impl Request {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Checkout => "checkout",
            Self::Bundle => "bundle",
            Self::History => "history",
        }
    }

    pub(super) fn cache(self, result: &str) {
        eprintln!("source_cache request={} result={result}", self.name());
    }
}

// Require a literal canonical prefix and two plain segments. In particular,
// never reinterpret userinfo, escaped slashes, aliases or traversal as a route.
fn mapped(remote: &str, route: &str) -> Option<String> {
    let (public, listener) = route.split_once('=')?;
    let base = url::Url::parse(public).ok()?;
    let local = url::Url::parse(listener).ok()?;
    if !public.starts_with("https://")
        || !public.ends_with('/')
        || !super::valid_repository_url(public)
        || base.as_str() != public
        || local.host_str() != Some("127.0.0.1")
        || local.scheme() != "http"
        || local.port().is_none()
        || !local.username().is_empty()
        || local.password().is_some()
        || local.query().is_some()
        || local.fragment().is_some()
        || local.path() != "/"
        || local.as_str() != listener
    {
        return None;
    }
    let suffix = remote.strip_prefix(public)?;
    let (owner, repo) = suffix.strip_suffix(".git")?.split_once('/')?;
    if ![owner, repo].iter().all(|s| {
        !s.is_empty()
            && !matches!(*s, "." | "..")
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c))
    }) {
        return None;
    }
    Some(format!("{listener}{suffix}"))
}

pub(crate) fn local(remote: &str) -> Option<String> {
    mapped(remote, &env::var("RELEASES_OUR_GIT_ROUTE").ok()?)
}

impl Source {
    /// An authenticated read route for this exact enrolled repository.
    /// Callers must still resolve and send the current build credential.
    pub fn local_read_route(&self) -> Option<String> {
        if matches!(self.provider, Provider::OurGit)
            && (self.credential_env.is_some() || self.credential_broker.is_some())
        {
            local(&self.remote)
        } else {
            None
        }
    }
}

pub(super) fn read(
    directory: &Path,
    args: &[&str],
    source: &Source,
    request: Request,
) -> Result<String, Box<dyn Error>> {
    if let Some(url) = source.local_read_route() {
        let mut routed = args.to_vec();
        let remote = routed
            .iter_mut()
            .find(|s| **s == source.remote)
            .ok_or("missing Git remote")?;
        *remote = &url;
        if let Ok(result) = super::run_git(directory, &routed, source, Some((&url, request))) {
            return Ok(result);
        }
        request.cache("route_fallback");
    }
    super::run_git(directory, args, source, Some((&source.remote, request)))
}

/// Git writes the received binary pack without protocol framing. Keep the
/// trace private and short-lived. Only its length goes into the journal.
pub(crate) fn measure(command: &mut Command) -> Option<tempfile::NamedTempFile> {
    let file = tempfile::NamedTempFile::new().ok()?;
    command.env("GIT_TRACE_PACKFILE", file.path());
    Some(file)
}

pub(crate) fn record(pack: Option<tempfile::NamedTempFile>, request: &str, route: &str) {
    if let Some(bytes) = pack
        .and_then(|f| f.as_file().metadata().ok())
        .map(|m| m.len())
    {
        eprintln!("source_transfer request={request} route={route} pack_bytes={bytes}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_is_exact_and_only_points_to_loopback() {
        let route = "https://source.example/git/=http://127.0.0.1:8123/";
        let repo = "https://source.example/git/team/repo.git";
        assert_eq!(
            mapped(repo, route).unwrap(),
            "http://127.0.0.1:8123/team/repo.git"
        );
        for bad in [
            "https://source.example.evil/git/team/repo.git",
            "https://source.example/git/../repo.git",
            "https://source.example/git/team/%2frepo.git",
            "https://source.example/git/team/repo.git?x",
            "https://source.example/git/team/sub/repo.git",
        ] {
            assert!(mapped(bad, route).is_none());
        }
        assert!(mapped(repo, &route.replace("127.0.0.1", "192.0.2.1")).is_none());
    }
}
