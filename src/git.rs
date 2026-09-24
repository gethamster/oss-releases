use std::{error::Error, path::Path, process::Command};
use tempfile::TempDir;

pub struct GitRepo {
    dir: TempDir,
    main: String,
    branch: String,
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
        run(
            dir.path(),
            &["fetch", "--no-tags", "origin", &main_ref, &branch_ref],
        )?;
        Ok(Self {
            dir,
            main: main.into(),
            branch: branch.into(),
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
        let output = run(
            self.dir.path(),
            &["ls-remote", "--heads", "origin", &main, &self.branch],
        )?;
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
