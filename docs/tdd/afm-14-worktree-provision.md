# AFM-14 — Git worktree provisioning

Call `daemon::worktree::provision(repo_path, "T-104", "isolate", None)` on the primary checkout. It reads `base_branch` from the project's `.fleet/config.toml`, resolves a local branch, and creates branch `fleet/t-104-isolate` plus a linked checkout under `~/.agent-fleet/worktrees/<repo-hash>/T-104`. The hash uses the canonical checkout path; pass an explicit root for tests.

Provisioning is local: it does not fetch or change the primary checkout. It creates the branch and checks out the files with libgit2, and writes the standard worktree links after exclusively creating both leaf directories. Reserving those directories explicitly lets a failed call distinguish its own resources from existing paths. Rollback removes only the ticket resources acquired by the call; empty shared parent directories can remain. If cleanup also fails, the error retains the cause and reports the rollback problems. As with Git checkout, do not rename or replace the underlying directories during provisioning. This is rollback for returned errors, not crash recovery.

A symbolic base may have several hops, but every hop must stay under `refs/heads/` and end at a commit. Before creating the branch, provisioning checks the primary and registered linked HEADs, including unborn targets. On rollback it checks again after removing its own worktree. If another checkout selects the branch, or the check fails, cleanup retains the branch and reports why alongside the original error.

Checkout uses libgit2's effective attributes for regular files in the base tree, read through the new worktree's index. A matching `filter.<driver>.required=true` (for example, LFS) stops provisioning rather than leaving a pointer file in a nominally successful checkout. External filter commands are never run; optional drivers may leave unfiltered content. No production Git CLI or LFS installation is needed.

**Concurrency and OS limits.** HEAD inspection across checkouts and the subsequent ref creation/deletion are not one atomic Git operation. Coordinate with external Git clients: do not switch HEAD, rewrite refs/config/attributes, or move/prune worktrees during provisioning. The expected-OID deletion check cannot detect a branch replaced with the same OID. Provisioning conservatively treats ASCII case variants of the ticket ref as aliases on all platforms, including on case-sensitive directories.

## Run the fixture

From the workspace root with stable Rust and Git on PATH:

```sh
cargo test -p daemon --locked --lib worktree_tests
```

The tests create temporary Git repositories, leave the primary checkout on a different commit, and verify the new worktree uses the configured local base. They check native Git interoperability, existing branch/path preservation, unborn and newly selected HEADs, symbolic bases, required filters, concurrent provisioning of the same ticket, and rollback after injected failures. The primary index and working file intentionally contain different edits; both must survive success and rollback.
