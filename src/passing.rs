//! The folder for what `cai` keeps only while it works: briefs, copies of them, and the whole work
//! of an order that names no place for its result.
//!
//! Some of it is confidential, so it has to go however `cai` ends. A folder that is removed on the
//! way out is not enough: a signal outside an attempt ends the program at once, and SIGKILL leaves
//! it no time in any case.

use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};

use anyhow::{Context, Result};

/// Waits for the end of its input, which comes when `cai` is gone, and removes the folder. It tries
/// again for a moment, because a harness that is just ending may still be writing there.
const SWEEP: &str = r#"trap '' HUP INT TERM
read -r _
for _ in 1 2 3 4 5; do rm -rf -- "$1" && exit; sleep 1; done"#;

/// Gone when it is dropped, and also when the program ends without dropping anything.
pub struct Passing {
    // First, so that on the usual way out there is nothing left for the sweeper.
    dir: tempfile::TempDir,
    /// Held open by this process alone: no harness inherits it. Its end wakes the sweeper.
    _tied: ChildStdin,
}

impl Passing {
    /// Makes the folder, and from here on all temporary files of this process lie in it.
    pub fn new() -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("cai-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .context("cannot create a folder to work in")?;
        let mut sweeper = Command::new("/bin/sh")
            .args(["-c", SWEEP, "sh"])
            .arg(dir.path())
            .current_dir("/")
            .stdin(Stdio::piped())
            // Whoever reads what `cai` prints waits for the last holder of that pipe.
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // A group of its own: what is sent to the whole group of `cai` must not reach it.
            .process_group(0)
            .spawn()
            .context("cannot start /bin/sh, which clears up after cai")?;
        let tied = sweeper.stdin.take().context("the sweeper has no input")?;
        // Only the first folder of a process can be the place for everything; there is one.
        let _ = tempfile::env::override_temp_dir(dir.path());
        Ok(Self { dir, _tied: tied })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}
