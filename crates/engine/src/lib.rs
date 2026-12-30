//! Keeps a directory in step with a Trove index (docs/protocol.md §7).
//!
//! The same steps run on every computer and on the server's own disk:
//!
//! 1. [`scan`] finds what changed on disk since `base`.
//! 2. [`plan`] turns that into operations that are valid in order.
//! 3. The operations are committed, over the network or directly.
//! 4. [`record`] writes the answers into `base`.
//! 5. [`apply`] brings the disk to the state of the index.

#[cfg(windows)]
#[path = "access_windows.rs"]
pub mod access;
pub mod apply;
pub mod away;
pub mod client;
pub mod fs;
pub mod memfs;
pub mod plan;
#[cfg_attr(windows, path = "realfs_windows.rs")]
pub mod realfs;
pub mod record;
pub mod scan;
pub mod state;
pub mod touched;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

/// One item that could not sync, and why (docs/protocol.md §9).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Issue {
    pub issue: &'static str,
    pub path: String,
    pub detail: String,
}

impl Issue {
    pub fn new(issue: &'static str, path: &str, detail: impl ToString) -> Issue {
        Issue { issue, path: path.into(), detail: detail.to_string() }
    }
    pub fn from_io(path: &str, e: &std::io::Error) -> Issue {
        use std::io::ErrorKind::*;
        let issue = match e.kind() {
            PermissionDenied | ReadOnlyFilesystem => "no_permission",
            StorageFull | QuotaExceeded => "disk_full",
            InvalidFilename => "name_unsupported",
            _ => "file_busy",
        };
        // Windows refuses to give out data that is not on this computer.
        #[cfg(windows)]
        if matches!(e.raw_os_error(), Some(358..=404 | 426 | 434 | 475)) {
            return Issue::new(
                "cloud_only",
                path,
                format!("This file is online only, and it cannot be read: {e}"),
            );
        }
        Issue::new(issue, path, e)
    }
}
