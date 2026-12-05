//! Split out of `mod.rs` so consumers that only need the scratch directory (the examples)
//! don't import the diff consumer or its fixtures.

use std::path::{Path, PathBuf};

/// A unique scratch directory under the system temp dir, removed on drop. Unique per
/// construction (pid + a monotonic counter), so concurrent runs never collide and a crashed
/// run never makes the next run reuse or delete a directory it did not create.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(label: &str) -> TempDir {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("lumen-{label}-{}-{n}", std::process::id()));
        std::fs::create_dir(&dir).expect("the scratch dir does not exist yet");
        TempDir(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
