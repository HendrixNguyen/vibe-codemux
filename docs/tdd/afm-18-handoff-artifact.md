# AFM-18 — Handoff artifact writer

`daemon::artifact_writer::publish_spec` writes a complete UTF-8 `spec.md` at `.fleet/artifacts/<ticket-id>/spec.md` below a trusted, existing daemon-owned project root. Keep this root outside the tracked worktree and stable during publication. Prompt and constraints are recorded as data, not executed. A filesystem supporting hard links is required for the no-overwrite publish; an unsupported filesystem fails rather than replacing or partially writing the destination.

```sh
cargo test -p daemon --locked --lib artifact_writer
```

`CreateTicket` publishes the spec under the daemon's state directory before recording the admission and acknowledging the ticket. A failed snapshot write removes the published spec and fails the admission. The request has no separate constraints field, so the artifact records the prompt verbatim and states that no separate constraints were supplied. On Unix, the spec is created with owner access only.

`publish_spec` returns the path with an optional warning if its temporary hard link could not be removed. The tests cover the writer and the real IPC admission path, including rollback if saving the ticket fails.
