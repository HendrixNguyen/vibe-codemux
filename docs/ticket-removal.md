# Remove a ticket from the board

Open a ticket's inspection drawer and select **Remove**. The daemon inspects the worktree and shows the worktree path, local branch, and any warnings. If the ticket has a running session, removal stops that session and waits for its direct PTY child and watcher to exit.

- **Dismiss only** removes the ticket from the board and the daemon's saved ticket state. It keeps the Git checkout, its worktree registration, and the local branch.
- **Delete worktree & branch** removes those resources as well. The daemon requires a Fleet ownership receipt, a matching active project and managed checkout path, and an unlocked Git worktree. Changed or untracked files, unmerged commits, and checks the daemon could not complete require explicit confirmation. This includes tracked files marked `assume-unchanged` or `skip-worktree`. Commit counts use the active project's configured base branch. If the risks change after you review them, the dialog shows the updated inspection and asks you to confirm again.

Another active ticket using the same checkout blocks deletion. An unmanaged nested `.git` entry also blocks deletion, including inside a Git-ignored directory. Editing a previously reviewed file can invalidate confirmation even if the displayed counts stay the same. The daemon reloads `.fleet/config.toml` during inspection and preserves the branch if the configured base or its ancestry changes before branch deletion.

The board updates when the daemon confirms removal. When checkout cleanup fails, the ticket stays on the board. If removal stopped an active session and the ticket stays, its lane changes to **Failed**. Close processes using the worktree before retrying, or select **Dismiss only** to keep the remaining files and branch. Cleanup can remove some files before encountering a lock. On Linux, cleanup stops at mount boundaries, including bind mounts on the same filesystem. Unmount the affected directory before retrying. The daemon removes the branch only after the checkout and Git worktree metadata are gone. If the local branch is retained, the daemon reports its name and the ticket leaves the board.

Processes spawned by the PTY child can outlive it until AFM-42 and AFM-43 add process-tree teardown. On Windows, those processes can keep checkout files or directories locked. On Unix, they can continue running after the checkout is unlinked. Keep other Git commands and filesystem operations on the worktree idle during cleanup.

If the checkout directory is already absent, Fleet checks the retained Git index before removing its metadata. A staged change, a conflict, or an unverifiable index still requires confirmation. A checkout that changes identity during removal is preserved. If its original name becomes occupied during recovery, the daemon reports where it retained the directory.

Fleet moves the complete Git worktree record into quarantine before deleting any of its files. If permissions or a lock prevent the move, the record stays intact and deletion can be retried after a daemon restart. If the move succeeds but the quarantined files cannot be fully removed, Fleet reports their location and keeps the local branch for review.

New provisioning receipts record the original local branch. Cleanup uses that attribution to check the ticket and worktree. Older tickets whose saved label is only their ticket ID need a branch-bearing receipt for cleanup. Dismissal remains available for these tickets and for operator-supplied session IDs.

If the daemon cannot confirm that the direct PTY child exited, it blocks destructive retries. Dismissal keeps the checkout and branch available for manual recovery.
