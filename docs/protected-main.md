# Merging into `main`

[`Protect main with current Rust CI`](https://github.com/HendrixNguyen/vibe-codemux/rules/28551768) is an active GitHub ruleset for `refs/heads/main`. It requires a pull request and both checks below from GitHub Actions. It has no bypass actors. Force pushes and deletion of `main` are blocked.

- `Rust checks (ubuntu-latest)`
- `Rust checks (windows-latest)`

Required checks use GitHub's strict up-to-date policy: if another PR lands first, update your branch from `main` and wait for both checks to pass again. The repository does not use a merge queue, and the workflow does not need a `merge_group` trigger. The rule does not mandate a reviewer count; still follow the repository's ticket review process.

## Merge checklist

1. Open one PR per ticket and link its Notion page. Review the diff and the ticket's test evidence.
2. If GitHub reports that the PR is behind, use **Update branch** or merge `origin/main` locally into the PR branch and push. When both branches change `Cargo.toml` or `Cargo.lock`, inspect the combined dependencies and verify the lockfile with Cargo rather than concatenating package records.
3. Confirm the latest PR commit has both required checks green. Use the normal PR merge flow; do not bypass the ruleset. After merge, verify the `main` build and update the ticket.

To inspect the effective rules (with authenticated GitHub CLI access):

```sh
gh api repos/HendrixNguyen/vibe-codemux/rules/branches/main
```

A repository administrator is needed to change the ruleset. If enforcement is unavailable, report it as a blocker; a manual check is not equivalent. See [AFM-96](https://www.notion.so/42a78aa53597814ca688fec67ac884cb) and the [Sprint 1 lockfile repair](https://github.com/HendrixNguyen/vibe-codemux/pull/8) for context.
