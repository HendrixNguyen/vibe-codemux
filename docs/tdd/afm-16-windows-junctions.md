# AFM-16 — Windows worktree dependency junctions

`DependencyReuse::prepare` supports ordinary local NTFS directory junctions on Windows. It uses the configured relative dependency paths, does not run a shell, and rejects occupied names and reparse-point destination parents. The source must resolve within the primary repository; Git metadata is not a dependency. The caller must serialize changes to the worktree paths with preparation and cleanup. Workers must finish before cleanup.

Cleanup checks the original parent and link identity, then deletes only the open, no-follow junction entry. Missing and replaced entries are left alone; permission and other I/O errors remain retryable. Shared source folders and the Cargo target are not removed.

## Verify as a standard Windows user

Run on a local NTFS volume as a standard user, without elevation or Developer Mode:

```powershell
cargo test -p daemon --locked --test windows_dependency_reuse -- --nocapture
```

Record the commit, account privilege/elevation, volume filesystem, and result. The test checks the NTFS mount-point tag, file access through the links, and preservation of source and replacement entries after cleanup. Linux tests cover the wire buffer and existing Unix dependency reuse, not native NTFS behavior.
