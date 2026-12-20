//! An independent bare repository for each tenant, repository, remote,
//! branch and history mode. Projects observing that same source share it.
use super::{
    Snapshot, Source, git,
    transport::{self, Request},
};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fs::{self, File},
    path::{Path, PathBuf},
};

pub(super) const HEAD: &str = "refs/cache/head";

/// The sibling lock survives eviction of a damaged repository. Acquire it
/// before taking any Git child slot and keep it until the last local read.
pub(super) struct Cache {
    pub(super) directory: PathBuf,
    _lock: File,
}

impl Cache {
    fn open(source: &Source, root: &Path, history: bool) -> Result<Self, Box<dyn Error>> {
        source.validate()?;
        let identity = (
            &source.tenant_id,
            &source.repository_id,
            &source.provider,
            &source.remote,
            &source.branch,
            history,
        );
        let key = hex::encode(Sha256::digest(serde_json::to_vec(&identity)?));
        fs::create_dir_all(root)?;
        let directory = root.join(key);
        let lock = File::options()
            .create(true)
            .append(true)
            .open(directory.with_extension("lock"))?;
        lock.lock()?;
        fs::create_dir_all(&directory)?;
        git(&directory, &["init", "--quiet", "--bare"], source)?;
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    pub(super) fn refresh(
        source: &Source,
        root: &Path,
        request: Request,
    ) -> Result<Self, Box<dyn Error>> {
        let history = matches!(request, Request::History | Request::Bundle);
        let cache = Self::open(source, root, history)?;
        let branch = format!("refs/heads/{}", source.branch);
        let directory = &cache.directory;
        if let Ok(tip) = git(directory, &["rev-parse", "--verify", HEAD], source) {
            // A cached object alone proves neither current permission nor
            // branch membership. Ask the authorized remote on every reuse.
            let advertised = transport::read(
                directory,
                &[
                    "ls-remote",
                    "--exit-code",
                    "--refs",
                    &source.remote,
                    &branch,
                ],
                source,
                request,
            )?;
            if advertised == format!("{tip}\t{branch}") {
                request.cache("hit");
                return Ok(cache);
            }
        }
        request.cache("miss");
        let update = format!("+{branch}:{HEAD}");
        let mut args = vec!["fetch", "--quiet", "--no-tags"];
        if !history {
            args.push("--depth=1");
        }
        args.extend([source.remote.as_str(), update.as_str()]);
        transport::read(directory, &args, source, request)?;
        Ok(cache)
    }

    pub(super) fn materialize(
        &self,
        source: &Source,
        pin: Option<&str>,
        complete: bool,
    ) -> Result<Snapshot, Box<dyn Error>> {
        let directory = &self.directory;
        let want = pin.unwrap_or(HEAD);
        // A pin that is no longer the tip may only use confirmed ancestry.
        // A shallow boundary or a rewrite sends it to the exact remote fetch.
        if pin.is_some() {
            git(
                directory,
                &["merge-base", "--is-ancestor", want, HEAD],
                source,
            )?;
        }
        let origin = directory.to_str().ok_or("source cache path is not UTF-8")?;
        source
            .materialize(origin, want, complete, None)
            .inspect_err(|_| {
                // The lock lives outside this directory and no other checkout
                // can still be using it.
                let _ = fs::remove_dir_all(directory);
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Provider;
    use std::process::Command;

    fn commit(work: &Path, content: &str) {
        std::fs::write(work.join("README.md"), content).unwrap();
        for args in [
            vec!["add", "README.md"],
            vec![
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                content,
            ],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(work)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }

    fn objects(repository: &Path) -> usize {
        let output = Command::new("git")
            .current_dir(repository)
            .args(["count-objects", "-v"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| line.split_once(": "))
            .filter(|(name, _)| ["count", "in-pack", "packs"].contains(name))
            .map(|(_, value)| value.parse::<usize>().unwrap())
            .sum()
    }

    fn fixture() -> (tempfile::TempDir, Source) {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        assert!(
            Command::new("git")
                .current_dir(&work)
                .args(["init", "--quiet", "-b", "main"])
                .status()
                .unwrap()
                .success()
        );
        commit(&work, "one");
        let source = Source {
            provider: Provider::OurGit,
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            repository_id: "repository".into(),
            remote: work.to_str().unwrap().into(),
            branch: "main".into(),
            credential_env: None,
            credential_broker: None,
            aliases: Vec::new(),
        };
        (root, source)
    }

    #[test]
    fn unchanged_branch_is_observed_without_another_transfer() {
        let (root, source) = fixture();
        let work = PathBuf::from(&source.remote);
        let cache = root.path().join("cache");

        let first = source.observe_retained(Some(&cache)).unwrap();
        assert_eq!(first.revision, source.observe().unwrap().revision);
        assert_eq!(first.source_file("README.md").unwrap(), b"one");
        let retained = Cache::refresh(&source, &cache, Request::Observe)
            .unwrap()
            .directory;
        let stored = objects(&retained);
        assert!(stored > 0);

        let second = source.observe_retained(Some(&cache)).unwrap();
        assert_eq!(second.revision, first.revision);
        assert_eq!(
            objects(&retained),
            stored,
            "an unchanged tip adds no objects"
        );

        commit(&work, "two");
        let third = source.observe_retained(Some(&cache)).unwrap();
        assert_ne!(third.revision.commit_sha, first.revision.commit_sha);
        assert_eq!(third.revision, source.observe().unwrap().revision);
        assert_eq!(third.source_file("README.md").unwrap(), b"two");
        assert!(objects(&retained) > stored);

        // A damaged copy is discarded and the remote is read directly.
        std::fs::remove_dir_all(retained.join("objects")).unwrap();
        let recovered = source.observe_retained(Some(&cache)).unwrap();
        assert_eq!(recovered.revision, third.revision);
    }
    #[test]
    fn cache_lock_covers_local_reads_and_partitions_repositories() {
        let (root, source) = fixture();
        let cache = root.path().join("cache");
        let retained = Cache::refresh(&source, &cache, Request::Observe).unwrap();
        let path = retained.directory.clone();
        let second = File::options()
            .append(true)
            .open(path.with_extension("lock"))
            .unwrap();
        assert!(matches!(
            second.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        let mut other = source.clone();
        other.tenant_id = "other".into();
        assert_ne!(Cache::open(&other, &cache, false).unwrap().directory, path);
        other = source.clone();
        other.repository_id = "other".into();
        assert_ne!(Cache::open(&other, &cache, false).unwrap().directory, path);
        assert_ne!(Cache::open(&source, &cache, true).unwrap().directory, path);
        let revision = retained.materialize(&source, None, false).unwrap().revision;
        assert!(matches!(
            second.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(retained);
        second.try_lock().unwrap();
        drop(second);

        std::thread::scope(|scope| {
            for idx in 0..4 {
                let mut project = source.clone();
                project.project_id = format!("project-{idx}");
                let cache = &cache;
                let revision = &revision;
                let path = path.clone();
                scope.spawn(move || {
                    let hit = Cache::refresh(&project, cache, Request::Observe).unwrap();
                    assert_eq!(hit.directory, path);
                    let checkout = hit.materialize(&project, None, false).unwrap();
                    assert_eq!(checkout.revision.commit_sha, revision.commit_sha);
                    assert_eq!(checkout.revision.project_id, project.project_id);
                });
            }
        });
    }

    #[test]
    fn pinned_reuse_requires_fresh_permission_and_exact_identity() {
        let (root, source) = fixture();
        let cache = root.path().join("cache");
        let pin = source.observe_retained(Some(&cache)).unwrap().revision;
        let checkout = |pin, complete| source.checkout_snapshot(pin, complete, Some(&cache));
        assert_eq!(checkout(&pin, false).unwrap().revision, pin);
        let mut wrong = pin.clone();
        wrong.tree_sha = "0".repeat(40);
        assert!(checkout(&wrong, false).is_err());
        let mut wrong = pin.clone();
        wrong.tenant_id = "other".into();
        assert!(checkout(&wrong, false).is_err());
        commit(Path::new(&source.remote), "two");
        // The old pin must survive the branch moving; its tree is never replaced
        // by the newly advertised tip. A bundle still has complete history.
        for complete in [false, true, true] {
            let snapshot = checkout(&pin, complete).unwrap();
            assert_eq!(snapshot.revision, pin);
            assert_eq!(snapshot.source_file("README.md").unwrap(), b"one");
            if complete {
                snapshot.bundle().unwrap();
            }
        }
        fs::rename(&source.remote, root.path().join("unavailable")).unwrap();
        assert!(checkout(&pin, true).is_err());
        assert!(source.observe_retained(Some(&cache)).is_err());
    }
}
