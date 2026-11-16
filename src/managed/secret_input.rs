//! Memory-backed logs keep secret bytes off the worker filesystem.
use std::{error::Error, fs::File};

#[cfg(target_os = "linux")]
fn memory_file() -> Result<File, Box<dyn Error>> {
    use std::os::fd::FromRawFd;
    // The worker explicitly passes this log descriptor to its SDK child.
    // SAFETY: the static name is NUL terminated; ownership of a valid fd is transferred once.
    let fd = unsafe { libc::memfd_create(c"release-secret".as_ptr(), 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: memfd_create returned a new descriptor owned by this function.
    Ok(unsafe { File::from_raw_fd(fd) })
}
#[cfg(target_os = "macos")]
fn memory_file() -> Result<File, Box<dyn Error>> {
    // An unlinked descriptor keeps transient SDK diagnostics out of retained files.
    Ok(tempfile::tempfile()?)
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn memory_file() -> Result<File, Box<dyn Error>> {
    Err("build secret injection requires the Linux memory-backed worker".into())
}
pub(super) fn log_file(has_secrets: bool) -> Result<File, Box<dyn Error>> {
    if has_secrets {
        memory_file()
    } else {
        Ok(tempfile::tempfile()?)
    }
}
pub(super) fn redact(bytes: &[u8], secret: &[u8]) -> Vec<u8> {
    if secret.is_empty() {
        return bytes.to_vec();
    }
    let mut output = Vec::with_capacity(bytes.len());
    let mut offset = 0;
    while offset < bytes.len() {
        if bytes[offset..].starts_with(secret) {
            output.extend_from_slice(b"[REDACTED]");
            offset += secret.len();
        } else {
            output.push(bytes[offset]);
            offset += 1;
        }
    }
    output
}
#[cfg(test)]
mod tests {
    #[test]
    fn redacts_repeated_and_multiline_values_before_retention() {
        assert_eq!(
            super::redact(b"prefix secret\nvalue secret\nvalue", b"secret\nvalue"),
            b"prefix [REDACTED] [REDACTED]"
        );
    }
}
