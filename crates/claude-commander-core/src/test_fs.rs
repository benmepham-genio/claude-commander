//! Filesystem helpers shared by core's unit tests.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Set `path`'s mode to `mode` and report whether it actually denies this
/// process every access `mode` withholds from the owner — by trying that access,
/// not by guessing from who we are. Root, or any process holding
/// `CAP_DAC_OVERRIDE`, opens a file whatever its permission bits say, so a test
/// that needs the bits to bite skips when this returns `false`. It says so on
/// stderr, which is test output rather than logging.
///
/// `mode` must withhold owner read or owner write, or there is nothing to
/// probe.
pub(crate) fn chmod_denies_access(path: &Path, mode: u32) -> bool {
    let (read, write) = (mode & 0o400 == 0, mode & 0o200 == 0);
    assert!(read || write, "mode {mode:o} withholds nothing to probe");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    // Probe each withheld access on its own: a combined read+write open fails
    // when either is denied, so it would report both denied when only one is.
    // Opening for write without truncate/create leaves the file as it was.
    let refused = |r: bool, w: bool| OpenOptions::new().read(r).write(w).open(path).is_err();
    let denied = (!read || refused(true, false)) && (!write || refused(false, true));
    if !denied {
        eprintln!(
            "mode {mode:o} does not deny this process access to {} (root?); skipping",
            path.display()
        );
    }
    denied
}
