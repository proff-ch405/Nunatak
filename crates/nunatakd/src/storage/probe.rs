//! Probes what each volume can do, by trying it.
//!
//! For every volume: can Nunatak create its folder and write to it, how much
//! space does the filesystem report, and do hardlinks work inside it. For
//! every pair of volumes: do hardlinks and renames work between them. A pair
//! that passes both can move data with zero copies.
//!
//! Probes are blocking filesystem calls; run them on a blocking thread.
//! Two folders on the same disk can still fail: hardlinks and renames do not
//! cross mount points.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use super::VolumeSpec;

/// Folder for probe files inside each volume's owned folder.
pub const PROBE_DIR: &str = ".probe";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeProbe {
    pub name: String,
    /// The folder exists (or was created) and a file could be written in it.
    pub ok: bool,
    pub error: Option<String>,
    /// Device ID of the filesystem holding the owned folder.
    pub dev: Option<u64>,
    pub total_bytes: Option<u64>,
    /// Space available to an unprivileged writer, as the filesystem reports it.
    pub available_bytes: Option<u64>,
    /// Hardlinks work inside this volume (needed for cross-seeding duplicates).
    pub hardlink_within: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PairProbe {
    pub a: String,
    pub b: String,
    pub same_device: bool,
    pub hardlink: bool,
    pub rename: bool,
}

impl PairProbe {
    /// Data can move between the pair without copying.
    pub fn zero_copy(&self) -> bool {
        self.hardlink && self.rename
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProbeReport {
    /// Seconds since the Unix epoch.
    pub probed_at: u64,
    pub volumes: Vec<VolumeProbe>,
    pub pairs: Vec<PairProbe>,
}

impl ProbeReport {
    pub fn volume(&self, name: &str) -> Option<&VolumeProbe> {
        self.volumes.iter().find(|v| v.name == name)
    }

    pub fn pair(&self, a: &str, b: &str) -> Option<&PairProbe> {
        self.pairs
            .iter()
            .find(|p| (p.a == a && p.b == b) || (p.a == b && p.b == a))
    }
}

fn unique_tag() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{}-{}-{}",
        std::process::id(),
        nanos,
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn probe_dir(spec: &VolumeSpec) -> PathBuf {
    spec.owned_dir().join(PROBE_DIR)
}

/// Removes a probe file, ignoring a file that is already gone.
fn remove(path: &Path) {
    if let Err(e) = fs::remove_file(path)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), "cannot remove probe file: {e}");
    }
}

fn touch(path: &Path) -> io::Result<()> {
    fs::write(path, b"nunatak probe\n")
}

fn try_hardlink(from_dir: &Path, to_dir: &Path) -> bool {
    let tag = unique_tag();
    let src = from_dir.join(format!("link-src-{tag}"));
    let dst = to_dir.join(format!("link-dst-{tag}"));
    let ok = touch(&src).is_ok() && fs::hard_link(&src, &dst).is_ok();
    remove(&dst);
    remove(&src);
    ok
}

fn try_rename(from_dir: &Path, to_dir: &Path) -> bool {
    let tag = unique_tag();
    let src = from_dir.join(format!("rename-src-{tag}"));
    let dst = to_dir.join(format!("rename-dst-{tag}"));
    let ok = touch(&src).is_ok() && fs::rename(&src, &dst).is_ok();
    remove(&dst);
    remove(&src);
    ok
}

fn probe_volume(spec: &VolumeSpec) -> VolumeProbe {
    let mut out = VolumeProbe {
        name: spec.name.clone(),
        ok: false,
        error: None,
        dev: None,
        total_bytes: None,
        available_bytes: None,
        hardlink_within: false,
    };
    if !spec.path.is_dir() {
        out.error = Some(format!("{} is not a folder", spec.path.display()));
        return out;
    }
    let dir = probe_dir(spec);
    if let Err(e) = fs::create_dir_all(&dir) {
        out.error = Some(format!("cannot create {}: {e}", dir.display()));
        return out;
    }
    let test_file = dir.join(format!("write-{}", unique_tag()));
    let written = touch(&test_file);
    remove(&test_file);
    if let Err(e) = written {
        out.error = Some(format!("cannot write in {}: {e}", dir.display()));
        return out;
    }
    match fs::metadata(&dir) {
        Ok(m) => out.dev = Some(m.dev()),
        Err(e) => {
            out.error = Some(format!("cannot read {}: {e}", dir.display()));
            return out;
        }
    }
    match rustix::fs::statvfs(&dir) {
        Ok(st) => {
            out.total_bytes = Some(st.f_blocks.saturating_mul(st.f_frsize));
            out.available_bytes = Some(st.f_bavail.saturating_mul(st.f_frsize));
        }
        Err(e) => tracing::warn!(volume = %spec.name, "cannot read free space: {e}"),
    }
    out.hardlink_within = try_hardlink(&dir, &dir);
    out.ok = true;
    out
}

/// Probes every volume and every pair of volumes.
pub fn probe(specs: &[VolumeSpec]) -> ProbeReport {
    let volumes: Vec<VolumeProbe> = specs.iter().map(probe_volume).collect();
    let mut pairs = Vec::new();
    for (i, a) in specs.iter().enumerate() {
        for (j, b) in specs.iter().enumerate().skip(i + 1) {
            let (pa, pb) = (&volumes[i], &volumes[j]);
            let usable = pa.ok && pb.ok;
            let (da, db) = (probe_dir(a), probe_dir(b));
            pairs.push(PairProbe {
                a: a.name.clone(),
                b: b.name.clone(),
                same_device: usable && pa.dev == pb.dev,
                hardlink: usable && try_hardlink(&da, &db),
                rename: usable && try_rename(&da, &db),
            });
        }
    }
    let probed_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    ProbeReport {
        probed_at,
        volumes,
        pairs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Role;

    fn spec(name: &str, path: &Path) -> VolumeSpec {
        VolumeSpec {
            name: name.into(),
            path: path.into(),
            roles: vec![Role::Download, Role::Archive],
            budget: 1 << 30,
        }
    }

    fn leftover_files(dir: &Path) -> usize {
        fs::read_dir(dir).map(|r| r.count()).unwrap_or(0)
    }

    #[test]
    fn same_filesystem_pair_is_zero_copy() {
        let root = tempfile::tempdir().unwrap();
        let (a, b) = (root.path().join("a"), root.path().join("b"));
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let specs = [spec("a", &a), spec("b", &b)];

        let report = probe(&specs);

        let va = report.volume("a").unwrap();
        assert!(va.ok, "{:?}", va.error);
        assert!(va.hardlink_within);
        assert!(va.available_bytes.is_some());
        let pair = report.pair("b", "a").unwrap();
        assert!(pair.same_device);
        assert!(pair.zero_copy());
        // Probe files are cleaned up.
        assert_eq!(leftover_files(&probe_dir(&specs[0])), 0);
        assert_eq!(leftover_files(&probe_dir(&specs[1])), 0);
    }

    #[test]
    fn missing_folder_is_reported_not_created() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("not-mounted");
        let ok = root.path().join("ok");
        fs::create_dir(&ok).unwrap();

        let report = probe(&[spec("gone", &missing), spec("ok", &ok)]);

        let gone = report.volume("gone").unwrap();
        assert!(!gone.ok);
        assert!(gone.error.as_deref().unwrap().contains("not a folder"));
        assert!(!missing.exists(), "an unmounted path must not be created");
        assert!(!report.pair("gone", "ok").unwrap().zero_copy());
    }

    #[test]
    fn different_filesystems_are_not_zero_copy() {
        // /dev/shm is a separate tmpfs on most Linux systems. Skip where it is not.
        let shm = Path::new("/dev/shm");
        let disk = tempfile::tempdir().unwrap();
        let Ok(mem) = tempfile::tempdir_in(shm) else {
            eprintln!("skipped: /dev/shm is not available");
            return;
        };
        let same =
            fs::metadata(disk.path()).unwrap().dev() == fs::metadata(mem.path()).unwrap().dev();
        if same {
            eprintln!("skipped: /dev/shm is on the same filesystem as the temp folder");
            return;
        }

        let report = probe(&[spec("disk", disk.path()), spec("mem", mem.path())]);

        let pair = report.pair("disk", "mem").unwrap();
        assert!(!pair.same_device);
        assert!(!pair.hardlink);
        assert!(!pair.rename);
    }
}
