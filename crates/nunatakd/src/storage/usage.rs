//! Measures how much space Nunatak's own files take on a volume.
//!
//! Only the owned folder is counted, never other data on the same disk.
//! Each inode is counted once, so hardlinked copies are not counted twice.
//! Space is the allocated size, so sparse partial downloads and compressed
//! filesystems are counted as what they really occupy.
//!
//! This is a full walk of the folder and can be slow on network storage with
//! many files. It is used to reconcile, not on every planning pass.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde::Serialize;

use super::probe::PROBE_DIR;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    /// Bytes allocated on disk.
    pub allocated_bytes: u64,
    /// Sum of file lengths.
    pub logical_bytes: u64,
    /// Distinct files (inodes).
    pub files: u64,
}

/// Walks `owned_dir` and totals its files. A missing folder counts as empty.
/// Symlinks are not followed.
pub fn scan(owned_dir: &Path) -> io::Result<Usage> {
    let mut usage = Usage::default();
    let mut seen = HashSet::new();
    let mut stack = vec![owned_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let meta = entry.metadata()?; // does not follow symlinks
            if meta.is_dir() {
                if dir == owned_dir && entry.file_name() == PROBE_DIR {
                    continue;
                }
                stack.push(entry.path());
            } else if meta.is_file() && seen.insert((meta.dev(), meta.ino())) {
                usage.allocated_bytes += meta.blocks() * 512;
                usage.logical_bytes += meta.len();
                usage.files += 1;
            }
        }
    }
    Ok(usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_each_inode_once() {
        let root = tempfile::tempdir().unwrap();
        let owned = root.path().join("nunatak");
        let sub = owned.join("torrents/abc");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("a.bin"), vec![1u8; 10_000]).unwrap();
        fs::write(owned.join("b.bin"), vec![2u8; 5_000]).unwrap();
        fs::hard_link(sub.join("a.bin"), owned.join("a-link.bin")).unwrap();
        std::os::unix::fs::symlink(sub.join("a.bin"), owned.join("a-sym")).unwrap();
        // Probe files and anything outside the owned folder are ignored.
        fs::create_dir_all(owned.join(PROBE_DIR)).unwrap();
        fs::write(owned.join(PROBE_DIR).join("p"), vec![0u8; 50_000]).unwrap();
        fs::write(root.path().join("other.bin"), vec![0u8; 50_000]).unwrap();

        let usage = scan(&owned).unwrap();

        assert_eq!(usage.files, 2);
        assert_eq!(usage.logical_bytes, 15_000);
        assert!(usage.allocated_bytes >= 15_000);
    }

    #[test]
    fn missing_folder_is_empty() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(scan(&root.path().join("none")).unwrap(), Usage::default());
    }
}
