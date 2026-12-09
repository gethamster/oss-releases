//! Start git without copying this process, and bound how many run at once.
//!
//! Rust starts a child with `posix_spawn`, which shares this process's memory
//! map until the child execs, only when the program is a path or the child's
//! `PATH` is the parent's. A bare name with a cleared environment and a new
//! `PATH` makes it `fork` instead, which copies the page tables of the whole
//! process and holds its memory-map lock while it does. The Releases service
//! grew to several gigabytes across about a hundred threads, and on 9 December
//! 2026 each of its git observations froze every other thread long enough that
//! a thread inside an SQLite write transaction held it past the 5 s busy timeout:
//! other requests failed with "database is locked", claims were refused and
//! build leases were not renewed.
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
};

/// The most git children this process runs at the same time. Each one is
/// cheap to start once spawned without a fork, but a burst of reconciliations
/// can still ask for dozens at once; the rest wait their turn.
pub(crate) const GIT_CHILDREN: usize = 8;

static RUNNING: Mutex<usize> = Mutex::new(0);
static FREED: Condvar = Condvar::new();

/// NAME as an absolute path found in PATH (the value the child will see), so the
/// child starts with `posix_spawn`. A name that already holds a `/`, or one not
/// found, is returned as it is: spawning it then fails or runs as before.
pub(crate) fn executable(name: &str, path: Option<&OsStr>) -> PathBuf {
    if name.contains('/') {
        return PathBuf::from(name);
    }
    path.into_iter()
        .flat_map(std::env::split_paths)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|candidate| is_executable(candidate))
        .unwrap_or_else(|| PathBuf::from(name))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// One of the GIT_CHILDREN places to run a git child; held until it is dropped.
pub(crate) struct GitSlot(());

impl Drop for GitSlot {
    fn drop(&mut self) {
        let mut running = RUNNING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *running -= 1;
        FREED.notify_one();
    }
}

/// Wait for a free place to run a git child (callers are blocking code, as the
/// git helpers already wait on their child).
pub(crate) fn git_slot() -> GitSlot {
    let mut running = RUNNING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    while *running >= GIT_CHILDREN {
        running = FREED
            .wait(running)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    *running += 1;
    GitSlot(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    #[cfg(unix)]
    fn tool(directory: &Path, name: &str, mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = directory.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn a_bare_name_resolves_to_the_first_executable_on_the_childs_path() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        tool(first.path(), "git", 0o644); // not executable: skipped
        let wanted = tool(second.path(), "git", 0o755);
        let path =
            std::env::join_paths(["relative/dir".as_ref(), first.path(), second.path()]).unwrap();
        assert_eq!(executable("git", Some(&path)), wanted);
        assert!(executable("git", Some(&path)).is_absolute());
    }

    #[test]
    fn a_path_or_an_unknown_name_is_left_as_it_is() {
        assert_eq!(
            executable("/usr/bin/git", None),
            PathBuf::from("/usr/bin/git")
        );
        assert_eq!(
            executable("./git", Some(OsStr::new("/nowhere"))),
            PathBuf::from("./git")
        );
        assert_eq!(
            executable("no-such-tool-here", Some(OsStr::new("/nowhere"))),
            PathBuf::from("no-such-tool-here")
        );
        assert_eq!(executable("git", None), PathBuf::from("git"));
    }

    #[test]
    fn no_more_than_git_children_run_at_once() {
        let peak = Arc::new(AtomicUsize::new(0));
        let now = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(GIT_CHILDREN * 3));
        let threads: Vec<_> = (0..GIT_CHILDREN * 3)
            .map(|_| {
                let (peak, now, start) = (peak.clone(), now.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    let _slot = git_slot();
                    let running = now.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(running, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    now.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert!(peak.load(Ordering::SeqCst) <= GIT_CHILDREN);
    }
}
