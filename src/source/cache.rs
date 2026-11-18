//! Retained shallow copy of a source branch. An unchanged branch then costs one
//! negotiation instead of a full snapshot transfer on every observation.
use super::{Source, git};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    path::{Path, PathBuf},
};

pub(super) const HEAD: &str = "refs/cache/head";

/// Bring the retained copy to the advertised branch tip and return its path.
// ponytail: superseded snapshots stay until Git's automatic maintenance drops
// them; add an explicit prune if the cache volume becomes a constraint.
pub(super) fn refresh(source: &Source, root: &Path) -> Result<PathBuf, Box<dyn Error>> {
    source.validate()?;
    let reference = format!("refs/heads/{}", source.branch);
    let key = Sha256::digest(format!("{}\0{reference}", source.remote));
    let directory = root.join(hex::encode(key));
    std::fs::create_dir_all(&directory)?;
    git(&directory, &["init", "--quiet", "--bare"], source, false)?;
    // One authenticated request per observation. Git offers the retained tip as
    // a `have`, so an unchanged branch is answered with an empty pack.
    git(
        &directory,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--depth=1",
            &source.remote,
            &format!("+{reference}:{HEAD}"),
        ],
        source,
        true,
    )?;
    Ok(directory)
}

pub(super) const HISTORY: &str = "refs/cache/history";

/// Bring a retained copy of the whole branch history to the advertised tip and
/// return its path. A question about an older commit then needs no transfer.
pub(super) fn history(source: &Source, root: &Path) -> Result<PathBuf, Box<dyn Error>> {
    source.validate()?;
    let reference = format!("refs/heads/{}", source.branch);
    let key = Sha256::digest(format!("history\0{}\0{reference}", source.remote));
    let directory = root.join(hex::encode(key));
    std::fs::create_dir_all(&directory)?;
    git(&directory, &["init", "--quiet", "--bare"], source, false)?;
    git(
        &directory,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            &source.remote,
            &format!("+{reference}:{HISTORY}"),
        ],
        source,
        true,
    )?;
    Ok(directory)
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

    #[test]
    fn unchanged_branch_is_observed_without_another_transfer() {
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
        let cache = root.path().join("cache");

        let first = source.observe_retained(Some(&cache)).unwrap();
        assert_eq!(first.revision, source.observe().unwrap().revision);
        assert_eq!(first.source_file("README.md").unwrap(), b"one");
        let retained = refresh(&source, &cache).unwrap();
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
}
