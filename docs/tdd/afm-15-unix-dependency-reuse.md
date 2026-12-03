# AFM-15 — Unix dependency reuse

Call `daemon::dependency_reuse::DependencyReuse::prepare` with the source repository, an existing distinct worktree, a `ProjectConfig`, and an absolute per-repository Cargo target path outside the worktree. For example, the source repository can contain this `.fleet/config.toml`.

```toml
junction_paths = ["node_modules", ".venv", "tools/vendor"]
```

Each entry names a directory relative to both roots. The source directory must exist and resolve inside the source repository. A missing source fails preparation before any links are created. Relative paths containing `..` or `.git` (in any ASCII case) and duplicate destinations are rejected. Resolved source aliases into Git metadata are also rejected, including a linked worktree's gitdir and common directory; ordinary source directory aliases remain valid. For a nested entry like `tools/vendor`, the worktree must already contain a real `tools` directory. Any occupied destination, including a dangling or matching symlink, is a conflict. If link creation fails after preflight, preparation rolls back the links created during that attempt.

Apply the returned handle to a direct worker command with `reuse.configure_command(&mut command)`. This sets its working directory and `CARGO_TARGET_DIR`. On Unix, `PtyCommand` is `std::process::Command`, so the same call works before `PtySession::spawn` or ordinary command execution. Cargo creates the shared target directory on demand. Workers can read and write the shared dependency directories through the symlinks according to the underlying filesystem permissions.

After all workers using the links finish, call `reuse.cleanup()` and handle its result. Cleanup checks the recorded links at their original locations, skips replaced entries, and leaves the source directories and shared Cargo artifacts in place. Dropping the handle leaves cleanup to the caller. Keep source, destination and target paths stable during preparation and coordinate cleanup with other filesystem writers. Unix directory-relative operations avoid following symlinked destination parents, but Unix has no portable atomic compare-and-unlink for concurrent replacement of a link.

## Run the offline fixtures

Use stable Rust with the workspace dependencies already cached. Put `node` on `PATH` for the Node test. From the workspace root, run:

```sh
cargo test -p daemon --locked --offline --lib dependency_reuse
cargo test -p daemon --locked --offline --test unix_dependency_reuse
```

- The Node fixture runs `node --test` in a native PTY. The test resolves a local module through `node_modules`; recursive worktree removal leaves that source module intact.
- The Cargo fixture runs `cargo test --offline` for a Rust package with a local path dependency. It verifies that the external shared target still holds build artifacts after cleanup.
- The filesystem tests cover missing sources, invalid paths, symlink escapes, Git metadata aliases (without writing through them), a valid directory alias, occupied destinations, replaced links and parents, and rollback after a conflict that appears after preflight. Both worker tests verify that removing the links preserves the source dependencies.

The first test run failed with `E0432` because the Unix dependency-reuse module did not exist.
