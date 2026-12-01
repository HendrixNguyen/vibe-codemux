# AFM-6: Project configuration

Sources: [AFM-6](https://www.notion.so/42678aa53597818f8d8df4591addff6c), Research & Technical Specifications §4.1A, and Product Specification & Roadmap F2.1/F3.5 (local exports).

`core_protocol::ProjectConfig::load(repo_root)` reads `<repo>/.fleet/config.toml`. A missing file or omitted keys use these defaults: `base_branch = "main"`, `max_depth = 1`, `max_concurrent_workers = 5`, no verification command, and no junction paths. Paths and command strings are read as data; this loader neither acts on them nor enforces worker limits. It rejects unknown keys to catch misspelled limits.

```toml
base_branch = "main"
verify_cmd = "cargo test --quiet"
junction_paths = ["node_modules", ".venv"]
max_depth = 1
max_concurrent_workers = 5
```

## TDD evidence

Command: `cargo test -p core-protocol --lib --locked project_config_tests`.

- **RED `bd6def6`:** failed with `E0432` because `ProjectConfig` and `ProjectConfigError` were not defined.
- **GREEN `9a4b646`:** all five [unit tests](../../crates/core-protocol/src/project_config_tests.rs) passed.

| User journey | Verified behavior |
| --- | --- |
| Start without a config file | Missing `.fleet/config.toml` uses the documented defaults. |
| Override only the settings needed | Partial files preserve explicitly set values (including zero depth) and default only omitted fields. Complete files load all five fields. |
| Fix a broken config | Malformed TOML, negative limits, and misspelled keys report the path and line. An unreadable config reports its path instead of silently defaulting. |

Local Linux: workspace formatting, Clippy (`-D warnings`), locked build, and locked tests (26 tests) passed. Instrumenting the same five tests with `RUSTFLAGS=-Cinstrument-coverage` and running `llvm-profdata merge` and `llvm-cov report` measured **23/28 lines (82.14%)** in `project_config.rs`. Error-source chaining and branch coverage were not tested. Windows and GitHub Actions CI have not run for this branch.
