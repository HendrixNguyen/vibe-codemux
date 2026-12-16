# AFM-19 — Restart discovery and ownership receipts

`fleet-daemon --trusted-repo PATH [--worktree-root DIR]` discovers worktrees of explicitly trusted primary checkouts at startup. Repeat `--trusted-repo` for more projects. The worktree root defaults to `<state-dir>/worktrees`; pass the same root used for provisioning if it differs.

Successful Fleet provisioning writes `fleet-ownership.json` in the linked Git admin directory, after checkout and Git validation. Version 1 stores SHA-256 hashes of the canonical primary checkout and Git common directory paths, and the original absolute admin and managed checkout paths. Hashes use Rust's platform-specific encoded path bytes, not file identities; a relocation, different encoding/platform, or copied receipt is not transferable. The receipt is not secret, authenticated, or proof against path replacement. It is deliberately outside the checkout and cannot be committed with the project.

The receipt is exclusively created, written and synced; on Unix the admin directory is also synced. A write or sync failure fails provisioning and invokes its existing rollback, with cleanup failures reported. A process or machine crash can still leave partial metadata or an absent, incomplete, or invalid receipt; such entries are preserved, never upgraded automatically. This is not a transaction with Git, nor a guarantee that all checkout contents survive power loss.

Recovery verifies both Git directions, the exact managed path, and the Fleet ticket branch. Valid legacy worktrees without a receipt are still discoverable but have no receipt-based ownership evidence. Dirty and locked worktrees can be reported; none are started or unlocked. Missing receipts are classified legacy (also potentially foreign); mismatched bindings are foreign; malformed, unsupported, or inconsistent records are ambiguous; inaccessible evidence is reported separately. Only ticket-shaped Git admin names are considered. Entries that do not qualify are preserved with diagnostics. Receipt reads are bounded and reject symlinks, reparse points, and non-regular files. No migration or deletion is attempted.

## Maintenance

Stop the daemon and any Git tools using the repository, including tools using a different daemon state directory. Confirm the selected checkout was deleted and is not a moved worktree. Run:

```sh
fleet-daemon --quarantine-stale-worktree T-19 --trusted-repo /path/to/repo
```

Pass the same `--state-dir` and `--worktree-root` used to provision the ticket. The command rejects a running daemon for that state directory, an existing checkout, a mismatched or absent ownership receipt, a different Git checkout path, and a locked worktree. It moves only the selected admin directory to the printed backup path in the Git common directory. It preserves branches and checkout files.

To undo, stop the same tools and move the backup record back to its original `worktrees/<ticket-id>` location if that destination is still absent. Startup still performs discovery only. The maintenance command relies on operator-exclusive access because external Git repair can modify locked worktree metadata.

```sh
cargo test -p daemon --locked --test recovery_startup
cargo test -p daemon --locked worktree_tests
```

The real Git fixture exercises daemon restarts, receipt gating, legacy and invalid versions, copied receipts, and `git worktree move`, while checking preservation. Provisioning tests inject failure after receipt creation to exercise rollback.
