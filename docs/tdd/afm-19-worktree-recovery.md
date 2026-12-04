# AFM-19 — Restart discovery (first slice)

`fleet-daemon --trusted-repo PATH [--worktree-root DIR]` discovers worktrees of the explicitly trusted primary checkout at startup. Repeat `--trusted-repo` for more projects. The worktree root defaults to `<state-dir>/worktrees`; pass the same root used for provisioning if it differs.

Recovery validates both Git directions, the canonical managed path, and the Fleet ticket branch. Valid worktrees (including dirty ones) are retained in the daemon's startup report. Recovery does not open a PTY, mutate the checkout, or infer a repository from its hash on disk. Missing or ambiguous records are reported and preserved. **This slice does not implement pruning.** Do not close the broken-metadata cleanup criterion until the daemon has durable ownership evidence and a guarded per-entry operation.

```sh
cargo test -p daemon --locked --test recovery_startup -- --nocapture
```

The fixture exercises two real startup cycles and checks that a dirty worktree, a moved checkout and its old metadata are preserved.
