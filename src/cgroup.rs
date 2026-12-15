//! Finds the cgroup v2 directory that holds per-service cgroups.
//!
//! A root supervisor uses `/sys/fs/cgroup/systemg`. A non-root supervisor uses
//! its own cgroup, but only when systemd delegated that cgroup to it
//! (`Delegate=yes`). In that case the supervisor moves every process in its
//! cgroup into a `supervisor` leaf at boot, before it spawns anything, because
//! cgroup v2 refuses to enable controllers for the children of a cgroup that
//! holds processes.

use std::{
    ffi::CString,
    fs,
    io::{self, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use nix::unistd::getuid;
use tracing::warn;

use crate::runtime;

/// Mount point of the unified cgroup v2 hierarchy.
const MOUNT: &str = "/sys/fs/cgroup";

/// Base a root supervisor uses when the manifest names no `root`.
const ROOT_BASE: &str = "/sys/fs/cgroup/systemg";

/// Leaf that holds the supervisor (and services without their own cgroup).
const LEAF: &str = "supervisor";

/// File in the state dir that records the base a non-root supervisor chose.
const RECORD: &str = "cgroup-base";

/// Passes through the base cgroup's process list before evacuation gives up.
const EVACUATE_PASSES: usize = 50;

/// The delegated base a non-root supervisor claimed at boot.
static AUTO_BASE: OnceLock<PathBuf> = OnceLock::new();

/// Claims the delegated cgroup for a non-root supervisor.
///
/// Call once at supervisor boot, after the supervisor holds the runtime lock
/// and before any service spawns. A move that runs
/// while a service forks can pull a child out of the cgroup it just joined, so
/// the move never happens later. A supervisor without a delegated cgroup claims
/// nothing, and `base_for` reports why when a service asks for a cgroup.
pub fn claim_at_boot() {
    if getuid().is_root() {
        return;
    }
    match claim_delegated() {
        Ok(Some(base)) => {
            let _ = AUTO_BASE.set(base);
        }
        Ok(None) => {}
        Err(err) => warn!(
            "cannot claim the delegated cgroup: {err}; services with limits.cgroup get no cgroup"
        ),
    }
}

/// Returns the directory that holds this service's cgroup.
///
/// `explicit` is the manifest's `limits.cgroup.root`, used as given. Without
/// it, a root supervisor uses `/sys/fs/cgroup/systemg` and a non-root
/// supervisor uses the base it claimed at boot.
pub fn base_for(explicit: Option<&str>) -> io::Result<PathBuf> {
    if let Some(root) = explicit {
        return Ok(PathBuf::from(root));
    }

    if getuid().is_root() {
        return Ok(PathBuf::from(ROOT_BASE));
    }
    if let Some(base) = AUTO_BASE.get() {
        return Ok(base.clone());
    }
    let own = own_cgroup()?;
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "the supervisor runs in cgroup {}, which systemd did not delegate to uid {}; \
             start the supervisor from a systemd unit with Delegate=yes \
             (`sysg install-boot` writes one)",
            own.display(),
            getuid()
        ),
    ))
}

/// Enables the named controllers for the children of `base`.
///
/// Writes only to `base`, never above it: the cgroups above belong to systemd.
/// A controller that the parent does not pass down is an error that names the
/// parent.
pub fn enable_controllers(base: &Path, wanted: &[&str]) -> io::Result<()> {
    if wanted.is_empty() {
        return Ok(());
    }
    let available = read_words(&base.join("cgroup.controllers"))?;
    if let Some(missing) = wanted.iter().find(|c| !available.iter().any(|a| a == *c)) {
        let parent = base.parent().unwrap_or(base);
        return Err(io::Error::other(format!(
            "the {missing} controller is not available in {}: {} does not pass it down \
             (start the supervisor from a systemd unit with Delegate=yes)",
            base.display(),
            parent.display()
        )));
    }

    let enabled = read_words(&base.join("cgroup.subtree_control"))?;
    let request: Vec<String> = wanted
        .iter()
        .filter(|c| !enabled.iter().any(|e| e == *c))
        .map(|c| format!("+{c}"))
        .collect();
    if request.is_empty() {
        return Ok(());
    }
    fs::write(base.join("cgroup.subtree_control"), request.join(" ")).map_err(|err| {
        let hint = if err.raw_os_error() == Some(libc::EBUSY) {
            " (the cgroup holds processes; cgroup v2 allows controllers only for a cgroup without processes)"
        } else {
            ""
        };
        io::Error::new(
            err.kind(),
            format!(
                "cannot enable {} in {}: {err}{hint}",
                request.join(" "),
                base.join("cgroup.subtree_control").display()
            ),
        )
    })
}

/// Finds the delegated base, records it, and moves the supervisor into its
/// leaf. Returns `None` when this process has no delegated cgroup.
///
/// A supervisor that re-execs or restarts finds itself in the leaf already.
/// The record tells it the base is the leaf's parent, so it never nests a
/// second leaf. The record is written before the move: a failed write leaves
/// the supervisor where it was.
fn claim_delegated() -> io::Result<Option<PathBuf>> {
    let Ok(own) = own_cgroup() else {
        return Ok(None);
    };
    if let Some(recorded) = read_record()
        && own == recorded.join(LEAF)
        && delegated(&recorded)
    {
        return Ok(Some(recorded));
    }
    if !delegated(&own) {
        return Ok(None);
    }

    let leaf = own.join(LEAF);
    match fs::create_dir(&leaf) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    runtime::create_private_dir(&runtime::state_dir())?;
    runtime::write_private_file(&record_path(), own.as_os_str().as_bytes())?;
    evacuate(&own, &leaf)?;
    Ok(Some(own))
}

/// Moves every process in `base` into `leaf`.
///
/// A process can fork while the list is read, so the pass repeats until the
/// list is empty. A process that exits before its move is skipped.
fn evacuate(base: &Path, leaf: &Path) -> io::Result<()> {
    let mut procs = fs::OpenOptions::new()
        .write(true)
        .open(leaf.join("cgroup.procs"))?;

    for _ in 0..EVACUATE_PASSES {
        let pids = read_words(&base.join("cgroup.procs"))?;
        if pids.is_empty() {
            return Ok(());
        }
        for pid in pids {
            match procs.write_all(pid.as_bytes()) {
                Ok(()) => {}
                Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {}
                Err(err) => {
                    return Err(io::Error::new(
                        err.kind(),
                        format!("cannot move pid {pid} into {}: {err}", leaf.display()),
                    ));
                }
            }
        }
    }
    Err(io::Error::other(format!(
        "processes kept appearing in {} after {EVACUATE_PASSES} passes",
        base.display()
    )))
}

/// The cgroup this process runs in, as a path under the mount point.
fn own_cgroup() -> io::Result<PathBuf> {
    let raw = fs::read_to_string("/proc/self/cgroup")?;
    parse_own_cgroup(&raw).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "no cgroup v2 entry in /proc/self/cgroup (cgroup v1 is not supported)",
        )
    })
}

/// Reads the `0::<path>` line of `/proc/self/cgroup`.
fn parse_own_cgroup(raw: &str) -> Option<PathBuf> {
    let path = raw.lines().find_map(|line| line.strip_prefix("0::"))?;
    let path = path.trim().trim_start_matches('/');
    Some(Path::new(MOUNT).join(path))
}

/// Whether this process may create children in `dir` and move processes into
/// them, which is what systemd grants with `Delegate=yes`.
fn delegated(dir: &Path) -> bool {
    [
        dir.to_path_buf(),
        dir.join("cgroup.procs"),
        dir.join("cgroup.subtree_control"),
    ]
    .iter()
    .all(|path| writable(path))
}

/// Whether the effective user may write `path`.
fn writable(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
}

/// Path of the record of the chosen base.
fn record_path() -> PathBuf {
    runtime::state_dir().join(RECORD)
}

/// The base a previous supervisor recorded, if any.
fn read_record() -> Option<PathBuf> {
    let raw = fs::read_to_string(record_path()).ok()?;
    let raw = raw.trim();
    (!raw.is_empty()).then(|| PathBuf::from(raw))
}

/// Reads a cgroup file as whitespace-separated words.
fn read_words(path: &Path) -> io::Result<Vec<String>> {
    let raw = fs::read_to_string(path).map_err(|err| {
        io::Error::new(err.kind(), format!("cannot read {}: {err}", path.display()))
    })?;
    Ok(raw.split_whitespace().map(str::to_string).collect())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn parses_unified_entry() {
        let raw = "0::/user.slice/user-1000.slice/session-17.scope\n";
        assert_eq!(
            parse_own_cgroup(raw),
            Some(PathBuf::from(
                "/sys/fs/cgroup/user.slice/user-1000.slice/session-17.scope"
            ))
        );
    }

    #[test]
    fn parses_namespace_root() {
        assert_eq!(
            parse_own_cgroup("0::/\n"),
            Some(PathBuf::from("/sys/fs/cgroup"))
        );
    }

    #[test]
    fn rejects_v1_only() {
        assert_eq!(parse_own_cgroup("4:memory:/user.slice\n"), None);
    }

    #[test]
    fn enables_only_missing_controllers() {
        let base = tempdir().expect("tempdir");
        fs::write(base.path().join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(base.path().join("cgroup.subtree_control"), "cpu\n").unwrap();

        enable_controllers(base.path(), &["memory", "cpu"]).expect("enable");

        let written =
            fs::read_to_string(base.path().join("cgroup.subtree_control")).unwrap();
        assert_eq!(written, "+memory");
    }

    #[test]
    fn missing_controller_names_parent() {
        let base = tempdir().expect("tempdir");
        fs::write(base.path().join("cgroup.controllers"), "pids\n").unwrap();
        fs::write(base.path().join("cgroup.subtree_control"), "").unwrap();

        let err = enable_controllers(base.path(), &["memory"]).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("memory controller is not available"),
            "{message}"
        );
        assert!(message.contains("Delegate=yes"), "{message}");
    }
}
