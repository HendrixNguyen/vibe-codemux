//! Trusted helper resolution shared by readiness probes and login terminals.

use std::{
    collections::{HashMap, HashSet},
    env,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};

pub(crate) struct TrustedHelperEnvironment {
    path: OsString,
    #[cfg(windows)]
    pub(crate) shell: PathBuf,
}

impl TrustedHelperEnvironment {
    pub(crate) fn new(checkout: &Path) -> io::Result<Self> {
        let path = filter_trusted_path(env::var_os("PATH").as_deref(), checkout)?;
        Ok(Self {
            path,
            #[cfg(windows)]
            shell: system_command_interpreter(checkout)?,
        })
    }

    pub(crate) fn vars(&self) -> impl IntoIterator<Item = (&'static str, &OsStr)> {
        let path = self.path.as_os_str();
        #[cfg(unix)]
        let vars = [("PATH", path)];
        #[cfg(windows)]
        let vars = [
            ("PATH", path),
            ("COMSPEC", self.shell.as_os_str()),
            ("NoDefaultCurrentDirectoryInExePath", OsStr::new("1")),
        ];
        vars
    }
}

#[cfg(windows)]
pub(crate) const AUTH_SHIM_ENV: &str = "FLEET_AUTH_SHIM";
#[cfg(windows)]
pub(crate) const AUTH_SHIM_ARGS: [&str; 4] = ["/d", "/v:off", "/c", "%FLEET_AUTH_SHIM%"];

#[cfg(windows)]
pub(crate) fn quoted_batch_shim(executable: &Path) -> Option<OsString> {
    let ext = executable.extension()?.to_str()?;
    if !ext.eq_ignore_ascii_case("cmd") && !ext.eq_ignore_ascii_case("bat") {
        return None;
    }
    // Expand the quoted path once with AutoRun and delayed expansion disabled.
    let mut quoted = OsString::from("\"");
    quoted.push(executable);
    quoted.push("\"");
    Some(quoted)
}

fn filter_trusted_path(raw_path: Option<&OsStr>, checkout: &Path) -> io::Result<OsString> {
    let mut seen = HashSet::new();
    let mut outside_cache = HashMap::new();
    let trusted_dirs = raw_path
        .into_iter()
        .flat_map(env::split_paths)
        .filter(|dir| {
            dir.is_absolute()
                && seen.insert(dir.clone())
                && dir.is_dir()
                && path_outside_checkout_with(dir, checkout, Some(&mut outside_cache))
        });
    let path = env::join_paths(trusted_dirs).map_err(io::Error::other)?;
    // An empty PATH can re-enable current-directory lookup.
    if path.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "auth helper search requires an absolute PATH directory outside the checkout",
        ));
    }
    Ok(path)
}

// Check the target and every ancestor. A PATH directory in
// the checkout is untrusted even if a symlink leads back out of it.
fn path_outside_checkout_with(
    path: &Path,
    canonical_checkout: &Path,
    mut cache: Option<&mut HashMap<PathBuf, bool>>,
) -> bool {
    path.ancestors().all(|dir| {
        if let Some(&outside) = cache.as_deref().and_then(|map| map.get(dir)) {
            return outside;
        }
        let outside = dir
            .canonicalize()
            .is_ok_and(|target| !target.starts_with(canonical_checkout));
        if let Some(map) = cache.as_deref_mut() {
            map.insert(dir.to_path_buf(), outside);
        }
        outside
    })
}

pub(crate) fn path_outside_checkout(path: &Path, canonical_checkout: &Path) -> bool {
    path_outside_checkout_with(path, canonical_checkout, None)
}

#[cfg(windows)]
fn system_command_interpreter(checkout: &Path) -> io::Result<PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};

    // Query the actual System32 directory instead of trusting process environment.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }
    let mut buffer = vec![0; 32_768];
    // SAFETY: the buffer is writable for the supplied length in UTF-16 units.
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 || len >= buffer.len() {
        return Err(io::Error::last_os_error());
    }
    let system = PathBuf::from(OsString::from_wide(&buffer[..len]));
    let shell = system.join("cmd.exe");
    if !shell.is_file()
        || shell.canonicalize()?.parent() != Some(system.canonicalize()?.as_path())
        || !path_outside_checkout(&shell, checkout)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "auth command interpreter must be in the system directory outside the checkout",
        ));
    }
    Ok(shell)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_trusted_path_deduplicates_and_excludes_checkout_boundaries() {
        let root = tempfile::tempdir().unwrap();
        let checkout = root.path().join("repo");
        let nested = checkout.join("bin");
        let sibling_a = root.path().join("tools-a");
        let sibling_b = root.path().join("tools-b");
        for dir in [&nested, &sibling_a, &sibling_b] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let canonical_checkout = checkout.canonicalize().unwrap();

        #[cfg(unix)]
        let boundary_links = {
            let link_in_to_out = checkout.join("link-out");
            let link_out_to_in = root.path().join("link-in");
            std::os::unix::fs::symlink(&sibling_a, &link_in_to_out).unwrap();
            std::os::unix::fs::symlink(&nested, &link_out_to_in).unwrap();
            assert!(!path_outside_checkout(&link_in_to_out, &canonical_checkout));
            assert!(!path_outside_checkout(&link_out_to_in, &canonical_checkout));
            vec![link_in_to_out, link_out_to_in]
        };
        #[cfg(not(unix))]
        let boundary_links: Vec<PathBuf> = Vec::new();

        let entries = boundary_links.into_iter().chain([
            checkout.clone(),
            nested.clone(),
            PathBuf::from("."),
            PathBuf::from("../relative"),
            sibling_b.clone(),
            sibling_a.clone(),
            sibling_b.clone(),
        ]);

        let raw = env::join_paths(entries).unwrap();
        let filtered = filter_trusted_path(Some(&raw), &canonical_checkout).unwrap();
        let kept: Vec<_> = env::split_paths(&filtered).collect();
        assert_eq!(kept, vec![sibling_b, sibling_a]);

        let only_untrusted = env::join_paths([checkout, nested, PathBuf::from(".")]).unwrap();
        assert_eq!(
            filter_trusted_path(Some(&only_untrusted), &canonical_checkout)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            filter_trusted_path(None, &canonical_checkout)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
