# AFM-5: Harness configuration

Sources: [AFM-5](https://www.notion.so/42678aa5359781f3be54f09b62f3a996), Product Specification & Roadmap §4.1, and Research & Technical Specifications §4.1A, read from local exports.

## Configuration contract

`daemon::load_harnesses(home_dir, repo_root)` starts with five built-in profiles (`claude-code`, `codex`, `gemini-cli`, `kilo-code`, `opencode`), then reads `~/.agent-fleet/harnesses.toml` and `<repo>/.fleet/harnesses.toml`. Later files replace entire profiles with the same ID and can add new IDs. Missing files are optional; unreadable files and invalid configurations fail the load. Defaults do not include flags that bypass approvals. Loading does not launch binaries or change daemon startup.

Example override for either file:

```toml
[harnesses.codex]
binary = "codex"
interactive_args = []
headless_args = ["exec", "{prompt}"]
strengths = ["implementation", "testing"]
cost_tier = "medium"
log_parser = "codex-log" # optional
```

## Manual preview

From the repository root, load both sample files without touching your home or repository configuration:

```sh
cargo run -p daemon --example harness_config_demo --locked -- crates/daemon/examples/fixtures/harness-config/home crates/daemon/examples/fixtures/harness-config/repo
```

Expect `codex` to use `codex-project`, `local-agent` to survive from the global file, and the other built-ins to remain. To try your own TOML, pass the home directory and repository root containing the files, not the paths to the files themselves. The demo only reads files and prints profiles.

## TDD evidence

`cargo test -p daemon --test harness_config --locked` failed at **RED `c909523`** with `E0432` because the daemon loader API did not exist. At **GREEN `a852344`**, it passed all seven [integration tests](../../crates/daemon/tests/harness_config.rs).

| User journey | Verified behavior |
| --- | --- |
| Use the registry without editing configuration | Five built-in IDs resolve to their expected binaries; missing files and empty registries leave defaults intact. |
| Customize a harness for a repository | The global file can replace a built-in; the project file can replace that entire profile without inheriting omitted optional fields. Unrelated IDs survive, and the project file works without a global file. |
| Find and fix a bad configuration | Global syntax errors report the correct line with UTF-8 and CRLF input even when a project override exists. Project schema errors report their path and line. Read failures report their path. |

Local Linux: workspace formatting, Clippy (`-D warnings`), locked build, locked tests (28 tests), and workspace metadata checks passed. Instrumented integration tests (`RUSTFLAGS=-Cinstrument-coverage cargo test -p daemon --test harness_config --locked --message-format=json`, followed by `llvm-profdata merge` and `llvm-cov report`) covered **89/94 lines (94.68%)** in `harness_config.rs`; branch coverage and error-source chaining were not tested. Windows and GitHub Actions CI have not run for this branch.
