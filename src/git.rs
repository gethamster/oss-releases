use std::{error::Error, path::Path, process::Command};
use tempfile::TempDir;

pub struct GitRepo {
    dir: TempDir,
    main: String,
    branch: String,
    remote: String,
    token_env: Option<String>,
}

fn run(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git").args(args).current_dir(dir).output()?;
    if !output.status.success() {
        return Err(format!(
            "git {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

pub fn valid_sha(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn valid_ref(value: &str) -> bool {
    if !value.starts_with("refs/heads/") {
        return false;
    }
    let Ok(output) = Command::new("git")
        .args(["check-ref-format", value])
        .output()
    else {
        return false;
    };
    output.status.success()
}

impl GitRepo {
    pub fn open(remote: &str, main: &str, branch: &str) -> Result<Self, Box<dyn Error>> {
        Self::open_with_auth(remote, main, branch, None)
    }
    pub fn open_with_auth(
        remote: &str,
        main: &str,
        branch: &str,
        token_env: Option<&str>,
    ) -> Result<Self, Box<dyn Error>> {
        if !valid_ref(branch)
            || !valid_ref(&format!("refs/heads/{main}"))
            || branch == format!("refs/heads/{main}")
        {
            return Err("invalid Run or main branch ref".into());
        }
        let dir = tempfile::tempdir()?;
        run(dir.path(), &["init", "--quiet"])?;
        run(dir.path(), &["remote", "add", "origin", remote])?;
        let main_ref = format!("+refs/heads/{main}:refs/remotes/origin/main");
        let branch_ref = format!("+{branch}:refs/remotes/origin/run");
        let mut fetch = Command::new("git");
        fetch
            .args(["fetch", "--no-tags", "origin", &main_ref, &branch_ref])
            .current_dir(dir.path());
        crate::atomic_git::authorize_git(&mut fetch, token_env)?;
        if !fetch.output()?.status.success() {
            return Err("Git source fetch failed".into());
        }
        Ok(Self {
            dir,
            main: main.into(),
            branch: branch.into(),
            remote: remote.into(),
            token_env: token_env.map(str::to_owned),
        })
    }

    pub fn main_head(&self) -> Result<String, Box<dyn Error>> {
        run(self.dir.path(), &["rev-parse", "refs/remotes/origin/main"])
    }

    pub fn branch_head(&self) -> Result<String, Box<dyn Error>> {
        run(self.dir.path(), &["rev-parse", "refs/remotes/origin/run"])
    }

    pub fn is_descendant(&self, ancestor: &str, descendant: &str) -> bool {
        Command::new("git")
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .current_dir(self.dir.path())
            .status()
            .is_ok_and(|s| s.success())
    }

    pub fn refresh_heads(&self) -> Result<(String, String), Box<dyn Error>> {
        let main = format!("refs/heads/{}", self.main);
        let mut command = Command::new("git");
        command
            .args(["ls-remote", "--heads", "origin", &main, &self.branch])
            .current_dir(self.dir.path());
        crate::atomic_git::authorize_git(&mut command, self.token_env.as_deref())?;
        let result = command.output()?;
        if !result.status.success() {
            return Err("Git head read failed".into());
        }
        let output = String::from_utf8(result.stdout)?;
        let mut main_sha = None;
        let mut branch_sha = None;
        for line in output.lines() {
            let mut parts = line.split_whitespace();
            let Some(sha) = parts.next() else {
                continue;
            };
            match parts.next() {
                Some(reference) if reference == main => main_sha = Some(sha.to_owned()),
                Some(reference) if reference == self.branch => branch_sha = Some(sha.to_owned()),
                _ => {}
            }
        }
        Ok((
            main_sha.ok_or("main branch missing")?,
            branch_sha.ok_or("Run branch missing")?,
        ))
    }

    pub fn tree(&self, commit: &str) -> Result<String, Box<dyn Error>> {
        if !valid_sha(commit) {
            return Err("invalid commit".into());
        }
        run(
            self.dir.path(),
            &["rev-parse", &format!("{commit}^{{tree}}")],
        )
    }

    /// Main is already included in the accepted branch, so this two-parent merge
    /// has exactly the accepted tree. Deterministic metadata permits crash replay.
    pub fn merge_checkpoint(
        &self,
        main: &str,
        checkpoint: &str,
        key: &str,
    ) -> Result<String, Box<dyn Error>> {
        if !valid_sha(main) || !valid_sha(checkpoint) || !self.is_descendant(main, checkpoint) {
            return Err("checkpoint must integrate expected main before promotion".into());
        }
        let tree = self.tree(checkpoint)?;
        let date = run(self.dir.path(), &["show", "-s", "--format=%cI", checkpoint])?;
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Release",
                "-c",
                "user.email=release@localhost",
                "commit-tree",
                &tree,
                "-p",
                main,
                "-p",
                checkpoint,
                "-m",
                &format!("Release checkpoint {key}"),
            ])
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .current_dir(self.dir.path())
            .output()?;
        if !output.status.success() {
            return Err("cannot create release merge commit".into());
        }
        let sha = String::from_utf8(output.stdout)?.trim().to_owned();
        if self.tree(&sha)? != tree {
            return Err("merge tree differs from checkpoint".into());
        }
        Ok(sha)
    }

    pub fn push_main_checked(
        &self,
        sha: &str,
        expected: &str,
        checkpoint: &str,
    ) -> Result<(), Box<dyn Error>> {
        if !self.is_descendant(expected, sha) {
            return Err("promotion is not descendant of main".into());
        }
        crate::atomic_git::push(crate::atomic_git::AtomicPush {
            dir: self.dir.path(),
            remote: &self.remote,
            main: &self.main,
            branch: &self.branch,
            merge: sha,
            expected_main: expected,
            checkpoint,
            token_env: self.token_env.as_deref(),
        })
    }

    pub fn push_main(&self, sha: &str, expected: &str) -> Result<(), Box<dyn Error>> {
        if !valid_sha(expected) || !self.is_descendant(expected, sha) {
            return Err("promotion is not a fast-forward of expected main".into());
        }
        // The lease compares the server's old object ID atomically. The ancestry check
        // above means this command cannot make a non-fast-forward update.
        let lease = format!("--force-with-lease=refs/heads/{}:{expected}", self.main);
        let target = format!("{sha}:refs/heads/{}", self.main);
        run(self.dir.path(), &["push", &lease, "origin", &target])?;
        Ok(())
    }
}
