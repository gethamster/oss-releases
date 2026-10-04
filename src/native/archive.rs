use super::NativeProcessConfig;
use crate::model::{Checkpoint, NativeArtifact};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    io::Read,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};
const MAX_BYTES: u64 = 256 * 1024 * 1024;
fn hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub fn artifact(checkpoint: &Checkpoint) -> Result<&NativeArtifact, String> {
    let a = checkpoint
        .artifact
        .as_ref()
        .ok_or("native artifact is missing")?;
    let safe = |value: &str| {
        !value.is_empty()
            && value.len() <= 4096
            && !value.bytes().any(|b| b == 0 || b.is_ascii_control())
    };
    if checkpoint.artifact_protocol_version != Some(1)
        || a.kind != "native-archive"
        || !a.digest.strip_prefix("sha256:").is_some_and(|h| hex(h, 64))
        || a.bytes == 0
        || a.bytes > MAX_BYTES
        || !matches!(a.platform.os.as_str(), "linux" | "darwin")
        || !matches!(a.platform.architecture.as_str(), "arm64" | "x86_64")
        || a.entrypoint.is_empty()
        || a.entrypoint.len() > 64
        || a.entrypoint.iter().any(|v| !safe(v))
        || !relative(Path::new(&a.entrypoint[0]))
        || !safe(&a.build_id)
        || !hex(&a.source.commit, 40)
        || !hex(&a.source.tree, 40)
        || !hex(&a.source.recipe_digest, 64)
        || a.source.commit != checkpoint.commit_sha
        || checkpoint.tree_sha.as_deref() != Some(a.source.tree.as_str())
        || checkpoint.artifact_digest.as_deref() != Some(a.digest.as_str())
        || checkpoint.build_id.as_deref() != Some(a.build_id.as_str())
    {
        return Err("native artifact lacks supported protocol or signed source identity".into());
    }
    Ok(a)
}
fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|p| matches!(p, Component::Normal(_)))
}
pub fn hash_file(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|_| "artifact file unavailable")?;
    let mut h = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|_| "cannot verify artifact bytes")?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("sha256:{}", hex::encode(h.finalize())))
}
/// Extract a fully verified regular-file archive into an immutable private runtime.
pub fn verify(target: &NativeProcessConfig, checkpoint: &Checkpoint) -> Result<PathBuf, String> {
    target.validate()?;
    let a = artifact(checkpoint)?;
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    let architecture = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        std::env::consts::ARCH
    };
    if a.platform.os != os || a.platform.architecture != architecture {
        return Err("native artifact platform differs from deployment host".into());
    }
    let store = target
        .store_root
        .canonicalize()
        .map_err(|_| "native archive store unavailable")?;
    let path = store.join(format!("{}.tar", &a.digest[7..]));
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|_| "verified native archive unavailable")?;
    let meta = file
        .metadata()
        .map_err(|_| "native archive metadata unavailable")?;
    if !meta.is_file() || meta.len() != a.bytes {
        return Err("native archive bytes differ from signed artifact".into());
    }
    let mut contents = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut contents)
        .map_err(|_| "native archive read failed")?;
    if contents.len() as u64 != a.bytes
        || format!("sha256:{}", hex::encode(Sha256::digest(&contents))) != a.digest
    {
        return Err("native archive bytes differ from signed artifact".into());
    }
    fs::create_dir_all(&target.runtime_root).map_err(|_| "native runtime root unavailable")?;
    let root = target
        .runtime_root
        .canonicalize()
        .map_err(|_| "native runtime root unavailable")?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
        .map_err(|_| "native runtime permissions unavailable")?;
    let extracted = root.join("artifacts").join(&a.digest[7..]);
    // A fresh extraction is checked against the signed archive on every deployment.
    fs::create_dir_all(extracted.parent().ok_or("artifact root unavailable")?)
        .map_err(|_| "artifact root unavailable")?;
    let stage = tempfile::tempdir_in(extracted.parent().unwrap())
        .map_err(|_| "native extraction unavailable")?;
    let mut archive = tar::Archive::new(std::io::Cursor::new(contents));
    let mut seen = HashSet::new();
    let mut bytes = 0u64;
    for entry in archive
        .entries()
        .map_err(|_| "invalid native tar archive")?
    {
        let mut entry = entry.map_err(|_| "invalid native archive entry")?;
        let name = entry
            .path()
            .map_err(|_| "invalid native archive path")?
            .into_owned();
        if !relative(&name) || !seen.insert(name.clone()) || seen.len() > 10000 {
            return Err("native archive has unsafe or duplicate paths".into());
        }
        let ty = entry.header().entry_type();
        if !ty.is_file() && !ty.is_dir() {
            return Err("native archive may only contain regular files and directories".into());
        }
        bytes = bytes
            .checked_add(entry.size())
            .filter(|n| *n <= MAX_BYTES)
            .ok_or("native archive expands beyond limit")?;
        let out = stage.path().join(&name);
        if ty.is_dir() {
            fs::create_dir_all(&out).map_err(|_| "archive directory unavailable")?;
        } else {
            fs::create_dir_all(out.parent().ok_or("invalid native path")?)
                .map_err(|_| "archive directory unavailable")?;
            let executable =
                entry.header().mode().map_err(|_| "invalid archive mode")? & 0o111 != 0;
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&out)
                .map_err(|_| "archive file unavailable")?;
            std::io::copy(&mut entry, &mut file).map_err(|_| "archive extraction failed")?;
            file.sync_all().map_err(|_| "archive persistence failed")?;
            fs::set_permissions(
                &out,
                fs::Permissions::from_mode(if executable { 0o555 } else { 0o444 }),
            )
            .map_err(|_| "archive permissions failed")?;
        }
    }
    let entrypoint = stage.path().join(&a.entrypoint[0]);
    if !entrypoint.is_file()
        || fs::metadata(&entrypoint)
            .map_err(|_| "entrypoint unavailable")?
            .permissions()
            .mode()
            & 0o111
            == 0
    {
        return Err("native entrypoint is not an executable regular file".into());
    }
    native_binary(&entrypoint, a)?;
    if extracted.exists() {
        // Verify the whole runtime, including shared libraries and static resources.
        if tree(&extracted)? != tree(stage.path())? {
            return Err("immutable native artifact files were modified".into());
        }
    } else {
        fs::rename(stage.path(), &extracted).map_err(|_| "native artifact installation failed")?;
    }
    Ok(extracted.join(&a.entrypoint[0]))
}

fn tree(root: &Path) -> Result<std::collections::BTreeMap<PathBuf, (String, u32)>, String> {
    fn visit(
        root: &Path,
        path: &Path,
        out: &mut std::collections::BTreeMap<PathBuf, (String, u32)>,
    ) -> Result<(), String> {
        for entry in fs::read_dir(path).map_err(|_| "artifact tree unavailable")? {
            let path = entry.map_err(|_| "artifact tree unavailable")?.path();
            let meta = fs::symlink_metadata(&path).map_err(|_| "artifact metadata unavailable")?;
            let name = path
                .strip_prefix(root)
                .map_err(|_| "artifact path escaped runtime")?
                .to_owned();
            if meta.is_dir() {
                out.insert(name, ("directory".into(), 0));
                visit(root, &path, out)?;
            } else if meta.is_file() {
                out.insert(name, (hash_file(&path)?, meta.permissions().mode() & 0o111));
            } else {
                return Err("native artifact contains a nonregular runtime entry".into());
            }
        }
        Ok(())
    }
    let mut out = std::collections::BTreeMap::new();
    visit(root, root, &mut out)?;
    Ok(out)
}

fn native_binary(path: &Path, a: &NativeArtifact) -> Result<(), String> {
    let mut header = [0u8; 64];
    let count = fs::File::open(path)
        .map_err(|_| "native executable unavailable")?
        .read(&mut header)
        .map_err(|_| "native executable header unavailable")?;
    if count < 20 {
        return Err("entrypoint is not a native executable".into());
    }
    let architecture = match a.platform.os.as_str() {
        "linux" if header[..4] == [0x7f, b'E', b'L', b'F'] && header[4] == 2 => {
            let machine = if header[5] == 1 {
                u16::from_le_bytes([header[18], header[19]])
            } else {
                u16::from_be_bytes([header[18], header[19]])
            };
            match machine {
                183 => "arm64",
                62 => "x86_64",
                _ => "unsupported",
            }
        }
        "darwin" => {
            let cpu = if header[..4] == [0xcf, 0xfa, 0xed, 0xfe] {
                u32::from_le_bytes(header[4..8].try_into().unwrap())
            } else if header[..4] == [0xfe, 0xed, 0xfa, 0xcf] {
                u32::from_be_bytes(header[4..8].try_into().unwrap())
            } else {
                return Err("entrypoint is not a supported native Mach-O executable".into());
            };
            match cpu {
                0x0100000c => "arm64",
                0x01000007 => "x86_64",
                _ => "unsupported",
            }
        }
        _ => return Err("entrypoint is not a native executable for its platform".into()),
    };
    if architecture != a.platform.architecture {
        return Err("native executable architecture differs from signed platform".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NativePlatform, NativeSource};
    fn fixture(contents: Vec<u8>) -> (tempfile::TempDir, NativeProcessConfig, Checkpoint) {
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join("store");
        fs::create_dir(&store).unwrap();
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(&contents)));
        fs::write(store.join(format!("{}.tar", &digest[7..])), &contents).unwrap();
        let a = NativeArtifact {
            kind: "native-archive".into(),
            digest: digest.clone(),
            bytes: contents.len() as u64,
            platform: NativePlatform {
                os: if cfg!(target_os = "macos") {
                    "darwin"
                } else {
                    "linux"
                }
                .into(),
                architecture: if cfg!(target_arch = "aarch64") {
                    "arm64"
                } else {
                    "x86_64"
                }
                .into(),
            },
            entrypoint: vec!["app".into()],
            build_id: "build-native".into(),
            source: NativeSource {
                commit: "a".repeat(40),
                tree: "b".repeat(40),
                recipe_digest: "c".repeat(64),
            },
        };
        let c = Checkpoint {
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            thread_id: Some("thread".into()),
            brief_id: Some("brief".into()),
            run_id: "run".into(),
            branch_ref: "refs/heads/run".into(),
            commit_sha: a.source.commit.clone(),
            validation_id: "validation".into(),
            passed_checks: vec![],
            tree_sha: Some(a.source.tree.clone()),
            expected_main_head: Some("d".repeat(40)),
            artifact_digest: Some(digest),
            build_id: Some(a.build_id.clone()),
            artifact_protocol_version: Some(1),
            artifact: Some(a),
        };
        let t = NativeProcessConfig {
            launcher: None,
            store_root: store,
            runtime_root: root.path().join("runtime"),
            port: 18080,
            preview_port: 18081,
            health_path: "/healthz".into(),
            runtime_env: Default::default(),
        };
        (root, t, c)
    }
    #[test]
    fn signed_archive_cannot_escape_with_links_or_execute_a_shell_entrypoint() {
        let mut tar = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        h.set_mode(0o755);
        h.set_link_name("/bin/sh").unwrap();
        h.set_cksum();
        tar.append_data(&mut h, "app", &[][..]).unwrap();
        let bytes = tar.into_inner().unwrap();
        let (_root, t, c) = fixture(bytes);
        assert!(verify(&t, &c).is_err());
        let mut tar = tar::Builder::new(Vec::new());
        let data = b"#!/bin/sh\necho dangerous shell\n";
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o755);
        h.set_cksum();
        tar.append_data(&mut h, "app", &data[..]).unwrap();
        let (_root, t, c) = fixture(tar.into_inner().unwrap());
        assert!(verify(&t, &c).unwrap_err().contains("native"));
    }
    #[test]
    fn protocol_source_and_entrypoint_bindings_fail_closed() {
        let (_root, _t, mut c) = fixture(vec![0; 512]);
        assert!(artifact(&c).is_ok());
        c.artifact.as_mut().unwrap().source.commit = "f".repeat(40);
        assert!(artifact(&c).is_err());
        c.artifact.as_mut().unwrap().source.commit = c.commit_sha.clone();
        c.artifact.as_mut().unwrap().entrypoint = vec!["../escape".into()];
        assert!(artifact(&c).is_err());
        c.artifact.as_mut().unwrap().entrypoint = vec!["app".into()];
        c.artifact_protocol_version = Some(2);
        assert!(artifact(&c).is_err());
    }
}
