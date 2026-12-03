use super::Artifact;
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Where `ArtifactStore::retain_timed` spent its time. `reused` means the
/// verified bytes were already retained and nothing was written.
#[derive(Clone, Copy, Debug, Default)]
pub struct RetainTimings {
    pub reused: bool,
    pub reading: Duration,
    pub hashing: Duration,
    pub writing: Duration,
    pub syncing: Duration,
}

/// Service-owned durable spool, outside the build sandbox. Destinations retry
/// from these verified bytes without running the build again.
pub struct ArtifactStore {
    root: PathBuf,
    max_bytes: u64,
}

impl ArtifactStore {
    pub fn open(root: impl AsRef<Path>, max_bytes: u64) -> Result<Self, Box<dyn Error>> {
        if max_bytes == 0 {
            return Err("artifact size limit must be positive".into());
        }
        fs::create_dir_all(&root)?;
        Ok(Self {
            root: root.as_ref().canonicalize()?,
            max_bytes,
        })
    }

    fn location(
        &self,
        tenant: &str,
        project: &str,
        artifact: &Artifact,
    ) -> Result<PathBuf, Box<dyn Error>> {
        if tenant.is_empty()
            || project.is_empty()
            || artifact.size > self.max_bytes
            || artifact.sha256.len() != 64
            || !artifact
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("invalid artifact identity or size".into());
        }
        let scope = hex::encode(Sha256::digest(serde_json::to_vec(&(tenant, project))?));
        Ok(self.root.join(scope).join(&artifact.sha256))
    }

    /// Atomically retain exact bytes. Existing content must verify before reuse;
    /// a conflicting or corrupt object is never silently overwritten.
    pub fn retain(
        &self,
        tenant: &str,
        project: &str,
        artifact: &Artifact,
        input: impl Read,
    ) -> Result<PathBuf, Box<dyn Error>> {
        self.retain_timed(tenant, project, artifact, input)
            .map(|(path, _)| path)
    }

    /// `retain`, also reporting where the time went.
    pub fn retain_timed(
        &self,
        tenant: &str,
        project: &str,
        artifact: &Artifact,
        input: impl Read,
    ) -> Result<(PathBuf, RetainTimings), Box<dyn Error>> {
        let path = self.location(tenant, project, artifact)?;
        let mut timings = RetainTimings::default();
        if path.try_exists()? {
            let started = Instant::now();
            self.verify(tenant, project, artifact)?;
            timings.reused = true;
            timings.hashing = started.elapsed();
            return Ok((path, timings));
        }
        let directory = path.parent().ok_or("artifact directory missing")?;
        fs::create_dir_all(directory)?;
        let mut staged = tempfile::NamedTempFile::new_in(directory)?;
        let mut input = input.take(
            artifact
                .size
                .checked_add(1)
                .ok_or("artifact size overflow")?,
        );
        let mut hash = Sha256::new();
        let mut size = 0;
        let mut buffer = [0; 65536];
        loop {
            let started = Instant::now();
            let count = input.read(&mut buffer)?;
            timings.reading += started.elapsed();
            if count == 0 {
                break;
            }
            size += count as u64;
            if size > artifact.size {
                return Err("artifact exceeds declared size".into());
            }
            let started = Instant::now();
            hash.update(&buffer[..count]);
            timings.hashing += started.elapsed();
            let started = Instant::now();
            staged.write_all(&buffer[..count])?;
            timings.writing += started.elapsed();
        }
        if size != artifact.size || hex::encode(hash.finalize()) != artifact.sha256 {
            return Err("artifact bytes do not match their identity".into());
        }
        let started = Instant::now();
        staged.as_file().sync_all()?;
        match staged.persist_noclobber(&path) {
            Ok(_) => {
                #[cfg(unix)]
                fs::File::open(directory)?.sync_all()?;
            }
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                self.verify(tenant, project, artifact)?;
                timings.reused = true;
            }
            Err(error) => return Err(error.error.into()),
        }
        timings.syncing = started.elapsed();
        Ok((path, timings))
    }

    pub(super) fn prune_unrooted(
        &self,
        tenant: &str,
        project: &str,
        roots: &std::collections::BTreeSet<String>,
    ) -> Result<u64, Box<dyn Error>> {
        if tenant.is_empty() || project.is_empty() {
            return Err("invalid artifact identity or size".into());
        }
        let scope = hex::encode(Sha256::digest(serde_json::to_vec(&(tenant, project))?));
        let directory = self.root.join(scope);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => return Ok(0),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error.into()),
        }
        let mut reclaimed = 0u64;
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.len() != 64
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || roots.contains(name)
            {
                continue;
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                continue;
            }
            fs::remove_file(&path)?;
            reclaimed = reclaimed
                .checked_add(metadata.len())
                .ok_or("reclaimed size overflow")?;
        }
        Ok(reclaimed)
    }

    /// Remove only an optional cache whose references the Store has retired.
    pub(super) fn remove_cache_artifact(
        &self,
        tenant: &str,
        project: &str,
        artifact: &Artifact,
    ) -> Result<(), Box<dyn Error>> {
        let path = self.location(tenant, project, artifact)?;
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn verify(
        &self,
        tenant: &str,
        project: &str,
        artifact: &Artifact,
    ) -> Result<PathBuf, Box<dyn Error>> {
        let path = self.location(tenant, project, artifact)?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() || metadata.len() != artifact.size {
            return Err("retained artifact size or file type changed".into());
        }
        let mut input = fs::File::open(&path)?;
        let mut hash = Sha256::new();
        let mut buffer = [0; 65536];
        loop {
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        if hex::encode(hash.finalize()) != artifact.sha256 {
            return Err("retained artifact digest changed".into());
        }
        Ok(path)
    }
}
