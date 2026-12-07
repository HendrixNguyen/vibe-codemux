# Merging into `main`

[`Protect main with current Rust CI`](https://github.com/HendrixNguyen/vibe-codemux/rules/28551768) is an active GitHub ruleset for `refs/heads/main`. It requires a pull request and both checks below from GitHub Actions. It has no bypass actors. Force pushes and deletion of `main` are blocked.

- `Rust checks (ubuntu-latest)`
- `Rust checks (windows-latest)`

Required checks use GitHub's strict up-to-date policy: if another PR lands first, update your branch from `main` and wait for both checks to pass again. The repository does not use a merge queue, and the workflow does not need a `merge_group` trigger. The rule does not mandate a reviewer count; still follow the repository's ticket review process.

## Merge checklist

1. Open one PR per Notion ticket and use the [PR template](../.github/pull_request_template.md). Explicitly mark a partial delivery as partial. Review the exact diff, required prerequisites, and the evidence for each claimed acceptance criterion. See the [sprint commitment gate](../.agents/skills/vibe-codemux-ticket-workflow/SKILL.md#sprint-commitment-gate).
2. If GitHub reports that the PR is behind, use **Update branch** or merge `origin/main` locally into the PR branch and push. When both branches change `Cargo.toml` or `Cargo.lock`, inspect the combined dependencies and verify the lockfile with Cargo rather than concatenating package records.
3. Confirm the latest PR commit has both required checks green. Use the normal PR merge flow; do not bypass the ruleset.
4. After merge, verify CI on the exact `main` merge commit and comment on the Notion ticket with evidence and any remaining work. Leave a partially delivered ticket open; mark it Done only when all applicable acceptance criteria and required post-merge CI pass.

To inspect the effective rules (with authenticated GitHub CLI access):

```sh
gh api repos/HendrixNguyen/vibe-codemux/rules/branches/main
```

A repository administrator is needed to change the ruleset. If enforcement is unavailable, report it as a blocker; a manual check is not equivalent. See [AFM-96](https://www.notion.so/42a78aa53597814ca688fec67ac884cb) and the [Sprint 1 lockfile repair](https://github.com/HendrixNguyen/vibe-codemux/pull/8) for context.
