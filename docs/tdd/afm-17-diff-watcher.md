# AFM-17 — Worktree diff watcher

Register an already verified linked worktree (not the primary checkout) with its ticket ID, primary repository, path, local branch, and local base. `Watcher` returns a watch receiver with an initial snapshot. Stats compare the configured base tree to the final working-directory content (committed, staged, unstaged, and non-ignored untracked changes without double-counting). Binary files contribute to changed files, not lines. The watcher does not modify Git metadata.

The background worker coalesces native notifications with a bounded wake queue, a 300 ms quiet window, and a 1 s batch ceiling, with a 5 s idle fallback for missed native notifications. It watches linked Git metadata and keeps the last successful snapshot when a scan fails. Registration and teardown are synchronous and should run off the Tokio executor. The caller owns admission/recovery and publication to the ticket UI.

The daemon watches only an explicitly started session whose canonical workspace and ticket match a recovered identity. It registers before readiness and retires the watcher when the PTY session ends. Before publishing the worker exit or starting verification, it scans once more after a normal worker exit so edits made immediately before exit are not lost to debounce. A failed final scan preserves the last good snapshot. Updates are serialized with lane changes and replace only the diff; a watched session without `verify_cmd` publishes a ticket but retains the unverified session's unsupported approval behavior. Recovery alone does not start sessions or watchers. Registration failures fail startup rather than silently publishing an unwatched ticket.

```sh
cargo test -p daemon --locked --test diff_watcher -- --nocapture
```

Fixtures cover net diff, native refresh and teardown, and moving the base ref of a real linked Git worktree.
