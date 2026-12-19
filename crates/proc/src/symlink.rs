//! Symlink capability probe for test suites.

use std::io;

/// Whether this filesystem allows creating symbolic links at all.
///
/// Windows without Developer Mode denies symlink creation, so a symlink-based
/// test would fail for missing privilege rather than a broken guarantee. A
/// probe keeps such a test honest: it runs wherever the OS allows a symlink and
/// skips only where it does not. Other failures are returned, not hidden.
pub fn can_create_symlinks() -> io::Result<bool> {
    let root = tempfile::Builder::new().prefix("egoista-symlink-probe-").tempdir()?;
    let target = root.path().join("target");
    std::fs::write(&target, b"")?;
    let link = root.path().join("link");
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(&target, &link);
    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_file(&target, &link);
    #[cfg(not(any(unix, windows)))]
    let created: io::Result<()> = Err(io::Error::from(io::ErrorKind::Unsupported));
    match created {
        Ok(()) => Ok(true),
        Err(error) if denies_symlinks(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// EPERM, EACCES, ENOSYS, ENOTSUP (and Windows' privilege error).
fn denies_symlinks(error: &io::Error) -> bool {
    if matches!(error.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported) {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = error.raw_os_error() {
        return [libc::EPERM, libc::EACCES, libc::ENOSYS, libc::ENOTSUP].contains(&code);
    }
    #[cfg(windows)]
    if error.raw_os_error() == Some(1314) {
        // ERROR_PRIVILEGE_NOT_HELD
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_support_where_the_host_allows_links() {
        #[cfg(unix)]
        assert!(can_create_symlinks().unwrap());
        #[cfg(not(unix))]
        let _ = can_create_symlinks().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn classifies_denials_and_rethrows_other_failures() {
        for code in [libc::EPERM, libc::EACCES, libc::ENOSYS, libc::ENOTSUP] {
            assert!(denies_symlinks(&io::Error::from_raw_os_error(code)));
        }
        assert!(!denies_symlinks(&io::Error::from_raw_os_error(libc::EEXIST)));
    }
}
