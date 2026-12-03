# AFM-14 — Git worktree provisioning

Call `daemon::worktree::provision(repo_path, "T-104", "isolate", None)` on the primary checkout. It reads `base_branch` from the project's `.fleet/config.toml`, resolves a local branch, and creates branch `fleet/t-104-isolate` plus a linked checkout under `~/.agent-fleet/worktrees/<repo-hash>/T-104`. The hash uses the canonical checkout path; pass an explicit root for tests.

Provisioning is local: it does not fetch or change the primary checkout. It creates the branch and checks out the files with libgit2, and writes the standard worktree links after exclusively creating both leaf directories. Reserving those directories explicitly lets a failed call distinguish its own resources from existing paths. Rollback removes only the ticket resources acquired by the call; empty shared parent directories can remain. If cleanup also fails, the error retains the cause and reports the rollback problems. As with Git checkout, do not rename or replace the underlying directories during provisioning. This is rollback for returned errors, not crash recovery.

## Run the fixture

From the workspace root with stable Rust and Git on PATH:

```sh
cargo test -p daemon --locked --lib worktree_tests
```

The tests create temporary Git repositories, leave the primary checkout on a different commit, and verify the new worktree uses the configured local base. They check native Git interoperability, existing branch/path preservation, invalid input, concurrent provisioning of the same ticket, and rollback after injected failures.
