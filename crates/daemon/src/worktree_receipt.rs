//! Versioned, path-bound provisioning evidence. This is not an authorization to delete:
//! paths and files can be replaced after inspection, including by external Git.

use crate::worktree::repo_hash;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
};

const FILE: &str = "fleet-ownership.json";
const MAX_SIZE: u64 = 4096;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    primary: String,
    repository: String,
    admin: String,
    checkout: String,
}

fn expected(primary: &Path, repository: &Path, admin: &Path, checkout: &Path) -> Receipt {
    Receipt {
        version: 1,
        primary: repo_hash(primary),
        repository: repo_hash(repository),
        admin: repo_hash(admin),
        checkout: repo_hash(checkout),
    }
}

pub(crate) fn write(
    primary: &Path,
    repository: &Path,
    admin: &Path,
    checkout: &Path,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(&expected(primary, repository, admin, checkout))
        .map_err(io::Error::other)?;
    let mut file = fs::File::create_new(admin.join(FILE))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    // Persist the directory entry too, where directory fsync is supported.
    #[cfg(unix)]
    fs::File::open(admin)?.sync_all()?;
    Ok(())
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum Evidence {
    Owned,
    Legacy,
    Foreign,
    Ambiguous,
    Inaccessible,
}

pub(crate) fn inspect(
    primary: &Path,
    repository: &Path,
    admin: &Path,
    checkout: &Path,
) -> (Evidence, &'static str) {
    let path = admin.join(FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return (
                Evidence::Legacy,
                "ownership receipt absent (legacy or foreign)",
            );
        }
        Err(_) => return (Evidence::Inaccessible, "ownership receipt inaccessible"),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > MAX_SIZE {
        return (
            Evidence::Ambiguous,
            "ownership receipt is not a small ordinary file",
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return (Evidence::Ambiguous, "ownership receipt is a reparse point");
        }
    }
    let mut bytes = Vec::new();
    if fs::File::open(path)
        .and_then(|f| f.take(MAX_SIZE + 1).read_to_end(&mut bytes))
        .is_err()
    {
        return (Evidence::Inaccessible, "ownership receipt unreadable");
    }
    if bytes.len() as u64 > MAX_SIZE {
        return (Evidence::Ambiguous, "ownership receipt too large");
    }
    let receipt: Receipt = match serde_json::from_slice(&bytes) {
        Ok(receipt) => receipt,
        Err(_) => return (Evidence::Ambiguous, "malformed ownership receipt"),
    };
    if receipt.version != 1 {
        return (Evidence::Ambiguous, "unsupported ownership receipt version");
    }
    if receipt != expected(primary, repository, admin, checkout) {
        return (Evidence::Foreign, "ownership receipt path binding mismatch");
    }
    (Evidence::Owned, "matching ownership receipt")
}
