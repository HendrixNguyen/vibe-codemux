# AFM-18 — Handoff artifact writer

`daemon::artifact_writer::publish_spec` writes a complete UTF-8 `spec.md` at `.fleet/artifacts/<ticket-id>/spec.md` below a trusted, existing daemon-owned project root. Keep this root outside the tracked worktree and stable during publication. Prompt and constraints are recorded as data, not executed. A filesystem supporting hard links is required for the no-overwrite publish; an unsupported filesystem fails rather than replacing or partially writing the destination.

```sh
cargo test -p daemon --locked --lib artifact_writer
```

`publish_spec` returns a published path with an optional cleanup warning. If removing the temporary hard link fails after publication, the artifact is still reported as published; the warning includes the temporary path and I/O error for diagnosis. The tests cover first-run content, existing and concurrent writers, injected post-publication cleanup failure, invalid ticket IDs, and symlinked parents. This is the writer only. Production auto-creation, the admission transaction and the constraints source remain with AFM-98; AFM-18's end-to-end acceptance is not yet met.
