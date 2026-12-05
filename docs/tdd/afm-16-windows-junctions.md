# AFM-16 — Windows worktree dependency junctions

`DependencyReuse::prepare` supports ordinary local NTFS directory junctions on Windows. It uses the configured relative dependency paths, does not run a shell, and rejects occupied names and reparse-point destination parents. The source must resolve within the primary repository; Git metadata is not a dependency. The caller must serialize changes to the worktree paths with preparation and cleanup. Workers must finish before cleanup.

Preparation checks the identities of the actual destination ancestors against the source root. Within the same parent, it rejects ordinal case-only duplicates conservatively (including on case-sensitive directories), without folding `ß` into `SS`. It creates the leaf relative to the locked parent with `NtCreateFile` using the `FILE_CREATE` disposition and directory/no-follow options: an occupied name cannot yield a mutation handle. Junction setup and rollback use the returned handle. If rollback fails, the returned `io::Error` retains the original handles in its inner `PrepareRollbackError`, alongside both diagnostics. Keep the error and call `PrepareRollbackError::retry_cleanup` after resolving the failure. A retry checks parent and entry identity, leaves replacements alone, and never recursively deletes an unfinished directory.

Cleanup checks the original parent and link identity, then deletes only the open, no-follow junction entry. Missing and replaced entries are left alone; permission and other I/O errors remain retryable. Shared source folders and the Cargo target are not removed.

## Verify as a standard Windows user

Run on a local NTFS volume as a standard user, without elevation or Developer Mode:

```powershell
cargo test -p daemon --locked --lib dependency_reuse
cargo test -p daemon --locked --test windows_dependency_reuse -- --ignored --exact standard_user_ntfs_acceptance --nocapture
```

Require **one passed acceptance test** from the second command (not zero tests). It checks the test process's elevation, medium integrity and absence of the Administrators SID (even deny-only), then queries the filesystem on the open fixture directory itself before exercising junctions. Record the revision (and any local diff), local volume and Developer Mode setting, both exit codes and the printed evidence. The ordinary hosted test is not standard-user evidence; CI privileges are unchanged. The test checks the NTFS mount-point tag, file access through the links, and preservation of source and replacement entries after cleanup. Linux tests cover the wire buffer and existing Unix dependency reuse, not native NTFS behavior.
