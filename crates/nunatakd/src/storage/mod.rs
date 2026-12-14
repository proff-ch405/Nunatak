//! Storage volumes: configuration, probing, usage and reservations.
//!
//! A volume is a folder with a budget and one or both roles. Nunatak does not
//! ask what the hardware is; it probes how volumes relate (can they hardlink,
//! can they rename between each other) and measures what it needs.
//! See docs/architecture.md, section 5.

pub mod ledger;
pub mod pressure;
pub mod probe;
pub mod size;
pub mod usage;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Name of the folder Nunatak creates and owns inside each volume's path.
pub const OWNED_DIR: &str = "nunatak";

/// What a volume is used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// New data lands here.
    Download,
    /// Verified data is kept and seeded from here.
    Archive,
}

/// A volume as configured by the user.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeSpec {
    pub name: String,
    pub path: PathBuf,
    pub roles: Vec<Role>,
    #[serde(deserialize_with = "size::deserialize")]
    pub budget: u64,
}

impl VolumeSpec {
    pub fn has(&self, role: Role) -> bool {
        self.roles.contains(&role)
    }

    /// The folder Nunatak owns on this volume.
    pub fn owned_dir(&self) -> PathBuf {
        self.path.join(OWNED_DIR)
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SpecError {
    #[error("volume name {0:?} must be 1 to 32 characters of a-z, 0-9, '-' or '_'")]
    BadName(String),
    #[error("volume name {0:?} is used more than once")]
    DuplicateName(String),
    #[error("volume {name:?}: path {path:?} must be absolute")]
    RelativePath { name: String, path: PathBuf },
    #[error("volume {0:?} has no roles; give it download, archive or both")]
    NoRoles(String),
    #[error("volume {0:?} has a budget of zero")]
    ZeroBudget(String),
    #[error("volumes {a:?} and {b:?} overlap: one path is inside the other")]
    Overlap { a: String, b: String },
    #[error("no volume has the {0:?} role")]
    MissingRole(Role),
}

fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Removes `.` components and trailing slashes without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    path.components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect()
}

/// Checks a set of volumes. An empty set is valid: the daemon runs with no
/// storage and says so. A non-empty set needs at least one volume for each role.
pub fn validate(specs: &[VolumeSpec]) -> Result<(), SpecError> {
    let mut names = HashSet::new();
    for s in specs {
        if !valid_name(&s.name) {
            return Err(SpecError::BadName(s.name.clone()));
        }
        if !names.insert(s.name.as_str()) {
            return Err(SpecError::DuplicateName(s.name.clone()));
        }
        if !s.path.is_absolute() {
            return Err(SpecError::RelativePath {
                name: s.name.clone(),
                path: s.path.clone(),
            });
        }
        if s.roles.is_empty() {
            return Err(SpecError::NoRoles(s.name.clone()));
        }
        if s.budget == 0 {
            return Err(SpecError::ZeroBudget(s.name.clone()));
        }
    }
    for (i, a) in specs.iter().enumerate() {
        for b in &specs[i + 1..] {
            let (pa, pb) = (normalize(&a.path), normalize(&b.path));
            if pa.starts_with(&pb) || pb.starts_with(&pa) {
                return Err(SpecError::Overlap {
                    a: a.name.clone(),
                    b: b.name.clone(),
                });
            }
        }
    }
    if !specs.is_empty() {
        for role in [Role::Download, Role::Archive] {
            if !specs.iter().any(|s| s.has(role)) {
                return Err(SpecError::MissingRole(role));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, path: &str, roles: &[Role]) -> VolumeSpec {
        VolumeSpec {
            name: name.into(),
            path: path.into(),
            roles: roles.to_vec(),
            budget: 1,
        }
    }

    #[test]
    fn accepts_common_shapes() {
        use Role::*;
        validate(&[]).unwrap();
        validate(&[spec("all", "/data", &[Download, Archive])]).unwrap();
        validate(&[
            spec("fast", "/fast", &[Download]),
            spec("bulk", "/bulk", &[Archive]),
        ])
        .unwrap();
        validate(&[
            spec("fast", "/data/fast", &[Download]),
            spec("bulk-a", "/data/bulk-a", &[Archive]),
            spec("bulk-b", "/data/bulk-b", &[Archive]),
        ])
        .unwrap();
    }

    #[test]
    fn rejects_bad_sets() {
        use Role::*;
        assert!(matches!(
            validate(&[spec("Fast", "/f", &[Download, Archive])]),
            Err(SpecError::BadName(_))
        ));
        assert!(matches!(
            validate(&[
                spec("a", "/a", &[Download, Archive]),
                spec("a", "/b", &[Archive])
            ]),
            Err(SpecError::DuplicateName(_))
        ));
        assert!(matches!(
            validate(&[spec("a", "data", &[Download, Archive])]),
            Err(SpecError::RelativePath { .. })
        ));
        assert!(matches!(
            validate(&[spec("a", "/a", &[])]),
            Err(SpecError::NoRoles(_))
        ));
        let mut zero = spec("a", "/a", &[Download, Archive]);
        zero.budget = 0;
        assert!(matches!(validate(&[zero]), Err(SpecError::ZeroBudget(_))));
        assert!(matches!(
            validate(&[
                spec("a", "/data", &[Download]),
                spec("b", "/data/./bulk/", &[Archive])
            ]),
            Err(SpecError::Overlap { .. })
        ));
        assert!(matches!(
            validate(&[spec("a", "/a", &[Download])]),
            Err(SpecError::MissingRole(Archive))
        ));
    }

    #[test]
    fn sibling_paths_with_common_prefix_do_not_overlap() {
        use Role::*;
        validate(&[
            spec("a", "/data/fast", &[Download]),
            spec("b", "/data/fast2", &[Archive]),
        ])
        .unwrap();
    }
}
