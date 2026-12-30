//! Lead Agent capability matrix (`.fleet/LEAD_CONTEXT.md`), Git exclude
//! management, and Lead vs Child prompt/environment injection.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use core_protocol::{
    AuthReadiness, CostTier, HarnessProfile, ProjectHarness, load_harnesses_with_reader,
    resolve_executable,
};
use git2::Repository;
use tempfile::NamedTempFile;

use crate::project_state::read_regular_config_file;
use crate::pty::PtyCommand;
use crate::worktree_recovery::ordinary_directory;

pub const LEAD_CONTEXT_REL_PATH: &str = ".fleet/LEAD_CONTEXT.md";
pub const FLEET_LEAD_CONTEXT_PATH_ENV: &str = "FLEET_LEAD_CONTEXT_PATH";
pub const FLEET_LEAD_SYSTEM_PROMPT_ENV: &str = "FLEET_LEAD_SYSTEM_PROMPT";
pub const MANAGED_HEADER: &str = "<!-- managed-by: fleet-daemon lead-context v1 -->";

const EXCLUDE_ENTRY: &[u8] = b".fleet/LEAD_CONTEXT.md";
const LEAD_SYSTEM_PROMPT_DIRECTIVE: &str = "You are the Lead Agent for this workspace. Read .fleet/LEAD_CONTEXT.md for installed harness capabilities, cost tiers, and fleet-ctl/MCP delegation rules before delegating subtasks.";

static EXCLUDE_LOCK: Mutex<()> = Mutex::new(());

pub fn lead_system_prompt_directive() -> &'static str {
    LEAD_SYSTEM_PROMPT_DIRECTIVE
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessCapability {
    pub command_name: String,
    pub available: bool,
    pub supports_headless: bool,
    pub auth_readiness: AuthReadiness,
    pub cost_tier: CostTier,
    pub strengths: Vec<String>,
}

/// Collect installed harness capabilities for `workspace`, reusing live probed
/// status when the worktree's configured binary matches `probed`.
pub fn collect_capabilities(
    workspace: &Path,
    probed: Option<&BTreeMap<String, ProjectHarness>>,
) -> io::Result<BTreeMap<String, HarnessCapability>> {
    let home = env::home_dir().ok_or_else(|| io::Error::other("home directory unavailable"))?;
    let profiles = load_harnesses_with_reader(&home, workspace, read_regular_config_file)
        .map_err(io::Error::other)?;
    Ok(collect_capabilities_from(&profiles, workspace, probed))
}

/// Pure inner capability collector over pre-loaded `profiles`.
pub fn collect_capabilities_from(
    profiles: &BTreeMap<String, HarnessProfile>,
    workspace: &Path,
    probed: Option<&BTreeMap<String, ProjectHarness>>,
) -> BTreeMap<String, HarnessCapability> {
    let mut capabilities = BTreeMap::new();
    for (id, profile) in profiles {
        let (available, auth_readiness) = match probed
            .and_then(|map| map.get(id))
            .filter(|entry| entry.binary == profile.binary)
        {
            Some(entry) => (entry.available, entry.auth_readiness),
            None => {
                let installed = resolve_executable(&profile.binary, workspace).is_some();
                let auth = if installed {
                    AuthReadiness::Unknown
                } else {
                    AuthReadiness::NotInstalled
                };
                (installed, auth)
            }
        };
        let strengths = profile
            .strengths
            .iter()
            .map(|strength| sanitize_table_cell(strength))
            .filter(|strength| !strength.is_empty())
            .collect();
        capabilities.insert(
            id.clone(),
            HarnessCapability {
                command_name: sanitize_command_name(&profile.binary),
                available,
                supports_headless: !profile.headless_args.is_empty(),
                auth_readiness,
                cost_tier: profile.cost_tier,
                strengths,
            },
        );
    }
    capabilities
}

fn sanitize_command_name(binary: &str) -> String {
    let basename = binary
        .split(['/', '\\'])
        .rfind(|segment| !segment.is_empty())
        .unwrap_or(binary);
    let cleaned: String = basename
        .chars()
        .filter(|ch| !ch.is_control() && *ch != '|' && *ch != '`')
        .collect();
    if cleaned.is_empty() {
        "unknown".to_owned()
    } else {
        cleaned
    }
}

fn sanitize_table_cell(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\r' | '\n' | '\t' => out.push(' '),
            '|' => out.push_str("\\|"),
            '`' => out.push('\''),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.trim().to_owned()
}

fn format_auth_readiness(auth: AuthReadiness) -> &'static str {
    match auth {
        AuthReadiness::Ready => "ready",
        AuthReadiness::NotSignedIn => "not-signed-in",
        AuthReadiness::NotInstalled => "not-installed",
        AuthReadiness::Unknown => "unknown",
    }
}

fn format_cost_tier(tier: CostTier) -> &'static str {
    match tier {
        CostTier::Low => "low",
        CostTier::Medium => "medium",
        CostTier::High => "high",
    }
}

/// Render `.fleet/LEAD_CONTEXT.md` deterministically from `capabilities`.
pub fn render_lead_context(capabilities: &BTreeMap<String, HarnessCapability>) -> String {
    let mut out = String::with_capacity(2048);
    out.push_str(MANAGED_HEADER);
    out.push_str("\n\n# Fleet Lead Agent Context\n\n");
    out.push_str(
        "You are the Lead Agent for this workspace. Use the capability matrix and delegation rules below to route subtasks to the best installed harness via `fleet-ctl` or `fleet-ctl mcp-stdio`.\n\n",
    );
    out.push_str("## Installed Harnesses & Capabilities\n\n");
    out.push_str("| Harness ID | Command | Status | Auth | Headless | Cost Tier | Strengths |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- | --- |\n");
    for (id, cap) in capabilities {
        let id_cell = sanitize_table_cell(id);
        let cmd_cell = sanitize_table_cell(&cap.command_name);
        let status = if cap.available {
            "installed"
        } else {
            "missing"
        };
        let auth = format_auth_readiness(cap.auth_readiness);
        let headless = if cap.supports_headless { "yes" } else { "no" };
        let cost = format_cost_tier(cap.cost_tier);
        let strengths = if cap.strengths.is_empty() {
            "general".to_owned()
        } else {
            cap.strengths.join(", ")
        };
        out.push_str(&format!(
            "| {id_cell} | {cmd_cell} | {status} | {auth} | {headless} | {cost} | {strengths} |\n"
        ));
    }

    out.push_str("\n## Delegation Rules\n\n");
    out.push_str("1. **Installed & Ready Filter:** Only delegate to harnesses with `Status = installed` (prefer `Auth = ready`; avoid `not-signed-in` or `missing`).\n");
    out.push_str("2. **Strength-First Routing:**\n");
    out.push_str("   - `codex` (`medium` cost): `fast-implementation`, `unit-testing`, `isolated-bugfix` — use for scoped backend/logic fixes, unit test suites, and fast self-contained implementations.\n");
    out.push_str("   - `gemini-cli` (`low` cost, command `agy`): `large-context-reading`, `frontend-ui`, `documentation` — use for broad multi-file codebase reading/audits, frontend/UI styling and components, and technical documentation.\n");
    out.push_str("   - `claude-code` (`high` cost): `architecture`, `complex-refactoring`, `multi-step-planning` — use for architectural design, multi-file structural refactors, and complex planning when lower-cost harnesses do not cover the scope.\n");
    out.push_str("   - `opencode` (`medium` cost): `implementation`, `code-navigation` — use for codebase navigation or general implementation when primary harnesses are unavailable.\n");
    out.push_str("   - `kilo-code` (`medium` cost): `implementation`, `refactoring` — use for general implementation or refactoring when primary harnesses are unavailable.\n");
    out.push_str("3. **Cost Tie-Breaker:** When multiple installed harnesses equally match a task's strengths and auth readiness, prefer lower `Cost Tier` (`low` < `medium` < `high`), then lexicographic `Harness ID`.\n");
    out.push_str("4. **Headless Preference:** Prefer `Headless = yes` for autonomous child workers (`--mode headless`).\n");
    out.push_str("5. **Scope & Verification:** Assign disjoint files, include `--verify-cmd` where applicable, and run `fleet-ctl inspect-diff` before `fleet-ctl merge`.\n\n");

    out.push_str("## Orchestration Commands\n\n");
    out.push_str("The daemon sets `$FLEET_TICKET_ID` in your environment. `fleet-ctl spawn` and MCP `spawn_worker` automatically attach `$FLEET_TICKET_ID` as `parent_id` unless overridden via `--parent-id <ID>`.\n\n");
    out.push_str("### `fleet-ctl` CLI\n\n");
    out.push_str("- `fleet-ctl list-harnesses [--json]`\n");
    out.push_str("- `fleet-ctl spawn --harness <ID> --title <TITLE> [--prompt-file <PATH>] [--verify-cmd <CMD>] [--base-branch <BRANCH>] [--mode interactive|headless] [--parent-id <ID>] [--json]`\n");
    out.push_str("- `fleet-ctl status [--ticket <ID>] [--json]`\n");
    out.push_str("- `fleet-ctl inspect-diff --ticket <ID> [--json]`\n");
    out.push_str("- `fleet-ctl send --ticket <ID> <MESSAGE> [--json]`\n");
    out.push_str("- `fleet-ctl merge --ticket <ID> [--json]`\n");
    out.push_str("- `fleet-ctl abort --ticket <ID> [--json]`\n");
    out.push_str("- `fleet-ctl notify [--ticket ID] --event PreToolUse|Notification|Stop [--hook-stdin]`\n\n");
    out.push_str("### `fleet-ctl mcp-stdio` Tools\n\n");
    out.push_str(
        "`list_harnesses`, `spawn_worker`, `get_ticket_status`, `inspect_diff`, `send_message`, `merge_ticket`, `abort_ticket`\n",
    );
    out
}

/// Parse the rendered `## Installed Harnesses & Capabilities` table in `markdown`
/// and select the highest-ranked harness matching `required_strengths`.
pub fn select_harness_from_context(
    markdown: &str,
    required_strengths: &[&str],
    require_headless: bool,
) -> Option<String> {
    if required_strengths.is_empty() {
        return None;
    }

    let mut in_table = false;
    let mut best: Option<((usize, u8, u8), String)> = None;

    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed == "## Installed Harnesses & Capabilities" {
            in_table = true;
            continue;
        }
        if !in_table {
            continue;
        }
        if trimmed.starts_with("## ") {
            break;
        }
        if !trimmed.starts_with('|') {
            continue;
        }
        let cells = split_markdown_row(trimmed);
        if cells.len() != 7 {
            continue;
        }
        let id = cells[0].trim();
        if id == "Harness ID" || id.chars().all(|c| c == '-' || c == ' ') {
            continue;
        }
        let status = cells[2].trim();
        let auth = cells[3].trim();
        let headless = cells[4].trim();
        let cost_tier = cells[5].trim();
        let strengths_cell = cells[6].trim();

        if status != "installed" {
            continue;
        }
        if require_headless && headless != "yes" {
            continue;
        }
        let auth_rank = match auth {
            "ready" => 2,
            "unknown" => 1,
            "not-installed" | "not-signed-in" => continue,
            _ => 0,
        };
        let cost_rank = match cost_tier {
            "low" => 0,
            "medium" => 1,
            "high" => 2,
            _ => 3,
        };

        let row_strengths: Vec<&str> = strengths_cell
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let matched_strengths = required_strengths
            .iter()
            .filter(|req| row_strengths.contains(req))
            .count();
        if matched_strengths == 0 {
            continue;
        }

        let candidate_id = id.to_owned();
        let replace = match &best {
            None => true,
            Some(((best_matches, best_auth, best_cost), best_id)) => {
                (matched_strengths, auth_rank) > (*best_matches, *best_auth)
                    || ((matched_strengths, auth_rank) == (*best_matches, *best_auth)
                        && (cost_rank < *best_cost
                            || (cost_rank == *best_cost && candidate_id < *best_id)))
            }
        };
        if replace {
            best = Some(((matched_strengths, auth_rank, cost_rank), candidate_id));
        }
    }

    best.map(|(_, id)| id)
}

fn split_markdown_row(line: &str) -> Vec<String> {
    let inner = line
        .trim()
        .strip_prefix('|')
        .unwrap_or(line)
        .strip_suffix('|')
        .unwrap_or(line);
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            current.push('|');
            chars.next();
        } else if ch == '|' {
            cells.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    cells.push(current);
    cells
}

/// Ensure `.fleet/LEAD_CONTEXT.md` is listed in `<commondir>/info/exclude`
/// without altering any existing user entries, comments, or line endings.
pub fn ensure_git_exclude(repo: &Repository) -> io::Result<()> {
    let _guard = EXCLUDE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let commondir = repo.commondir();
    ordinary_directory(commondir).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    let info_dir = commondir.join("info");
    match fs::symlink_metadata(&info_dir) {
        Ok(_) => ordinary_directory(&info_dir)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(&info_dir)?;
            ordinary_directory(&info_dir)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        }
        Err(err) => return Err(err),
    }

    let exclude_path = info_dir.join("exclude");
    let (existing, existing_perms): (Vec<u8>, Option<Permissions>) =
        match fs::symlink_metadata(&exclude_path) {
            Ok(meta) => {
                if !meta.is_file() || meta.file_type().is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "git info/exclude must be a regular file",
                    ));
                }
                #[cfg(windows)]
                if crate::dependency_reuse::windows::reparse(&meta) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "git info/exclude must not be a reparse point",
                    ));
                }
                (fs::read(&exclude_path)?, Some(meta.permissions()))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => (Vec::new(), None),
            Err(err) => return Err(err),
        };

    if is_exclude_active(&existing) {
        return Ok(());
    }

    let eol: &[u8] = if existing.windows(2).any(|w| w == b"\r\n") {
        b"\r\n"
    } else {
        b"\n"
    };

    let mut updated = Vec::with_capacity(existing.len() + EXCLUDE_ENTRY.len() + eol.len() * 2);
    updated.extend_from_slice(&existing);
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        updated.extend_from_slice(eol);
    }
    updated.extend_from_slice(EXCLUDE_ENTRY);
    updated.extend_from_slice(eol);

    let mut temp = NamedTempFile::new_in(&info_dir)?;
    temp.write_all(&updated)?;
    if let Some(perms) = existing_perms {
        temp.as_file().set_permissions(perms)?;
    }
    temp.as_file().sync_all()?;
    temp.persist(&exclude_path).map_err(|error| error.error)?;
    Ok(())
}

fn is_exclude_active(bytes: &[u8]) -> bool {
    let mut active = false;
    for raw_line in bytes.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line == EXCLUDE_ENTRY || line == b"/.fleet/LEAD_CONTEXT.md" {
            active = true;
        } else if line == b"!.fleet/LEAD_CONTEXT.md" || line == b"!/.fleet/LEAD_CONTEXT.md" {
            active = false;
        }
    }
    active
}

pub struct LeadContextGuard {
    path: PathBuf,
    directory_created: bool,
    installed: Vec<u8>,
}

impl LeadContextGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn install(workspace: &Path, content: String) -> io::Result<Self> {
        ordinary_directory(workspace)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

        let repo = Repository::open(workspace).map_err(io::Error::other)?;
        if repo.is_bare() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "lead context requires a non-bare git worktree",
            ));
        }
        let expected_workdir = repo
            .workdir()
            .and_then(|dir| dir.canonicalize().ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing git workdir"))?;
        let canonical_workspace = workspace.canonicalize()?;
        if expected_workdir != canonical_workspace {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "workspace is not the root of its git worktree",
            ));
        }

        let rel_path = Path::new(LEAD_CONTEXT_REL_PATH);
        let tracked_in_index = repo
            .index()
            .map_err(io::Error::other)?
            .get_path(rel_path, 0)
            .is_some();
        let tracked_in_head = repo
            .head()
            .ok()
            .and_then(|head| head.peel_to_tree().ok())
            .and_then(|tree| tree.get_path(rel_path).ok())
            .is_some();
        if tracked_in_index || tracked_in_head {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "refusing to overwrite git-tracked .fleet/LEAD_CONTEXT.md",
            ));
        }

        let fleet_dir = workspace.join(".fleet");
        let directory_created = match fs::symlink_metadata(&fleet_dir) {
            Ok(_) => {
                ordinary_directory(&fleet_dir)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                false
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => true,
            Err(err) => return Err(err),
        };

        let path = fleet_dir.join("LEAD_CONTEXT.md");
        if !directory_created {
            match fs::symlink_metadata(&path) {
                Ok(meta) => {
                    if !meta.is_file() || meta.file_type().is_symlink() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            ".fleet/LEAD_CONTEXT.md must be a regular file",
                        ));
                    }
                    #[cfg(windows)]
                    if crate::dependency_reuse::windows::reparse(&meta) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            ".fleet/LEAD_CONTEXT.md must not be a reparse point",
                        ));
                    }
                    let existing = fs::read(&path)?;
                    if !existing.starts_with(MANAGED_HEADER.as_bytes()) {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "refusing to overwrite unmanaged .fleet/LEAD_CONTEXT.md",
                        ));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }

        // Ensure Git ignores .fleet/LEAD_CONTEXT.md BEFORE materializing it.
        ensure_git_exclude(&repo)?;

        if directory_created {
            fs::create_dir(&fleet_dir)?;
        }
        let installed = content.into_bytes();
        let write_result = (|| -> io::Result<()> {
            let mut temp = NamedTempFile::new_in(&fleet_dir)?;
            temp.write_all(&installed)?;
            temp.as_file().sync_all()?;
            temp.persist(&path).map_err(|error| error.error)?;
            Ok(())
        })();
        if let Err(error) = write_result {
            if directory_created {
                let _ = fs::remove_dir(&fleet_dir);
            }
            return Err(error);
        }

        Ok(Self {
            path,
            directory_created,
            installed,
        })
    }
}

impl Drop for LeadContextGuard {
    fn drop(&mut self) {
        let Some(directory) = self.path.parent() else {
            return;
        };
        let Some(workspace) = directory.parent() else {
            return;
        };

        #[cfg(windows)]
        let (Ok(_workspace_handle), Ok(directory_handle)) = (
            crate::dependency_reuse::windows::lock_directory(workspace),
            crate::dependency_reuse::windows::lock_directory(directory),
        ) else {
            return;
        };
        #[cfg(unix)]
        if ordinary_directory(workspace)
            .and_then(|()| ordinary_directory(directory))
            .is_err()
        {
            return;
        }

        if let Ok(metadata) = self.path.symlink_metadata()
            && metadata.is_file()
            && !metadata.file_type().is_symlink()
        {
            #[cfg(windows)]
            if crate::dependency_reuse::windows::reparse(&metadata) {
                return;
            }
            if let Ok(current) = fs::read(&self.path)
                && (current == self.installed || current.starts_with(MANAGED_HEADER.as_bytes()))
            {
                let _ = fs::remove_file(&self.path);
            }
        }

        #[cfg(windows)]
        drop(directory_handle);

        if self.directory_created {
            let _ = fs::remove_dir(directory);
        }
    }
}

pub(crate) fn is_managed_lead_context_file(workspace: &Path) -> bool {
    if ordinary_directory(workspace).is_err() {
        return false;
    }
    let fleet_dir = workspace.join(".fleet");
    if ordinary_directory(&fleet_dir).is_err() {
        return false;
    }
    #[cfg(windows)]
    let Ok(_fleet_lock) = crate::dependency_reuse::windows::lock_directory(&fleet_dir) else {
        return false;
    };

    let path = fleet_dir.join("LEAD_CONTEXT.md");
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return false;
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    if crate::dependency_reuse::windows::reparse(&meta) {
        return false;
    }

    #[cfg(unix)]
    let opened = {
        use rustix::fs::{Mode, OFlags, open};
        open(
            &path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(io::Error::from)
    };
    #[cfg(windows)]
    let opened = File::open(&path);

    let Ok(mut file) = opened else {
        return false;
    };
    let Ok(file_meta) = file.metadata() else {
        return false;
    };
    if !file_meta.is_file() {
        return false;
    }
    #[cfg(windows)]
    if crate::dependency_reuse::windows::reparse(&file_meta) {
        return false;
    }

    let mut prefix = [0u8; MANAGED_HEADER.len()];
    file.read_exact(&mut prefix).is_ok() && prefix == MANAGED_HEADER.as_bytes()
}

pub(crate) fn configure_command(
    command: &mut PtyCommand,
    harness: &str,
    template_args: &[String],
    launch_args: &mut Vec<String>,
    workspace: &Path,
    is_lead: bool,
    probed_harnesses: Option<&BTreeMap<String, ProjectHarness>>,
) -> io::Result<Option<LeadContextGuard>> {
    if !is_lead {
        command.env_remove(FLEET_LEAD_CONTEXT_PATH_ENV);
        command.env_remove(FLEET_LEAD_SYSTEM_PROMPT_ENV);
        return Ok(None);
    }

    let capabilities = collect_capabilities(workspace, probed_harnesses)?;
    let markdown = render_lead_context(&capabilities);
    let guard = LeadContextGuard::install(workspace, markdown)?;

    command.env(FLEET_LEAD_CONTEXT_PATH_ENV, LEAD_CONTEXT_REL_PATH);
    command.env(FLEET_LEAD_SYSTEM_PROMPT_ENV, lead_system_prompt_directive());

    if harness == "claude-code" && !has_system_prompt_arg(template_args) {
        let insert_at = launch_args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(launch_args.len());
        launch_args.splice(
            insert_at..insert_at,
            [
                "--append-system-prompt".to_owned(),
                lead_system_prompt_directive().to_owned(),
            ],
        );
    }

    Ok(Some(guard))
}

fn has_system_prompt_arg(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| {
            matches!(
                arg.as_str(),
                "--append-system-prompt"
                    | "--append-system-prompt-file"
                    | "--system-prompt"
                    | "--system-prompt-file"
            ) || arg.starts_with("--append-system-prompt=")
                || arg.starts_with("--append-system-prompt-file=")
                || arg.starts_with("--system-prompt=")
                || arg.starts_with("--system-prompt-file=")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_protocol::default_profiles;
    use git2::Signature;

    fn init_repo(dir: &Path) -> Repository {
        let repo = Repository::init(dir).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        fs::write(dir.join("README.md"), "base\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("README.md")).unwrap();
        let tree_id = index.write_tree().unwrap();
        let sig = Signature::now("Test", "test@example.invalid").unwrap();
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            "initial",
            &repo.find_tree(tree_id).unwrap(),
            &[],
        )
        .unwrap();
        repo
    }

    fn matrix_with_defaults() -> BTreeMap<String, HarnessCapability> {
        let mut caps = BTreeMap::new();
        for (id, profile) in default_profiles() {
            caps.insert(
                id,
                HarnessCapability {
                    command_name: sanitize_command_name(&profile.binary),
                    available: true,
                    supports_headless: !profile.headless_args.is_empty(),
                    auth_readiness: AuthReadiness::Ready,
                    cost_tier: profile.cost_tier,
                    strengths: profile.strengths,
                },
            );
        }
        caps
    }

    #[test]
    fn tc_41_01_deterministic_markdown_and_matrix_completeness() {
        let caps = matrix_with_defaults();
        let first = render_lead_context(&caps);
        let second = render_lead_context(&caps);
        assert_eq!(first, second);
        assert!(first.starts_with(MANAGED_HEADER));

        let ids: Vec<&str> = [
            "claude-code",
            "codex",
            "gemini-cli",
            "kilo-code",
            "opencode",
        ]
        .into_iter()
        .collect();
        let mut last_pos = 0;
        for id in ids {
            let needle = format!("| {id} |");
            let pos = first.find(&needle).expect("missing harness row");
            assert!(pos >= last_pos, "rows not in lexicographic order");
            last_pos = pos;
        }

        for expected in [
            "installed",
            "ready",
            "yes",
            "low",
            "medium",
            "high",
            "fast-implementation, unit-testing, isolated-bugfix",
            "large-context-reading, frontend-ui, documentation",
            "$FLEET_TICKET_ID",
            "fleet-ctl list-harnesses",
            "fleet-ctl spawn",
            "fleet-ctl status",
            "fleet-ctl inspect-diff",
            "fleet-ctl send",
            "fleet-ctl merge",
            "fleet-ctl abort",
            "fleet-ctl notify",
            "fleet-ctl mcp-stdio",
            "list_harnesses",
            "spawn_worker",
            "get_ticket_status",
            "inspect_diff",
            "send_message",
            "merge_ticket",
            "abort_ticket",
        ] {
            assert!(first.contains(expected), "missing {expected}");
        }
    }

    #[test]
    fn tc_41_02_zero_secret_or_host_path_leakage_and_cell_sanitization() {
        let temp = tempfile::Builder::new()
            .prefix("afm41 spaced ")
            .tempdir()
            .unwrap();
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "unix-custom".to_owned(),
            HarnessProfile {
                binary: "/Users/alice/secret/my-agent".to_owned(),
                interactive_args: Vec::new(),
                headless_args: vec!["-p".to_owned(), "{prompt}".to_owned()],
                strengths: vec!["fast|pipe".to_owned(), "line1\nline2".to_owned()],
                cost_tier: CostTier::Low,
                log_parser: None,
                prompt_patterns: None,
            },
        );
        profiles.insert(
            "win-custom".to_owned(),
            HarnessProfile {
                binary: r"C:\Users\alice\bin\agent.exe".to_owned(),
                interactive_args: Vec::new(),
                headless_args: Vec::new(),
                strengths: Vec::new(),
                cost_tier: CostTier::High,
                log_parser: None,
                prompt_patterns: None,
            },
        );

        let caps = collect_capabilities_from(&profiles, temp.path(), None);
        let md = render_lead_context(&caps);
        assert!(md.contains("| unix-custom | my-agent |"));
        assert!(md.contains("| win-custom | agent.exe |"));
        assert!(md.contains("fast\\|pipe, line1 line2"));
        assert!(!md.contains("/Users/alice"));
        assert!(!md.contains(r"C:\Users\alice"));
        assert!(!md.contains("line1\nline2"));
    }

    #[test]
    fn tc_41_03_git_exclude_idempotency_linked_worktree_and_verbatim_preservation() {
        let temp = tempfile::Builder::new()
            .prefix("afm41 spaced ")
            .tempdir()
            .unwrap();
        let primary_dir = temp.path().join("primary");
        fs::create_dir_all(&primary_dir).unwrap();
        let primary = init_repo(&primary_dir);

        let worktree_dir = temp.path().join("linked-wt");
        primary
            .worktree(
                "wt-1",
                &worktree_dir,
                Some(&git2::WorktreeAddOptions::new()),
            )
            .unwrap();
        let linked = Repository::open(&worktree_dir).unwrap();

        let exclude_path = primary_dir.join(".git/info/exclude");
        let worktree_exclude = primary_dir.join(".git/worktrees/wt-1/info/exclude");
        let _ = fs::remove_dir_all(primary_dir.join(".git/info"));

        // Seed exclude with CRLF, comment, and NO trailing newline after first call creates info/
        ensure_git_exclude(&linked).unwrap();
        assert!(exclude_path.is_file());
        assert!(!worktree_exclude.exists());

        let seeded = b"# user comment\r\n*.log";
        fs::write(&exclude_path, seeded).unwrap();
        ensure_git_exclude(&linked).unwrap();
        ensure_git_exclude(&primary).unwrap();
        let after = fs::read(&exclude_path).unwrap();
        assert_eq!(
            after,
            b"# user comment\r\n*.log\r\n.fleet/LEAD_CONTEXT.md\r\n"
        );

        // Concurrent calls from multiple threads never duplicate or corrupt
        let worktree_path = worktree_dir.clone();
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let repo = Repository::open(&worktree_path).unwrap();
                    ensure_git_exclude(&repo).unwrap();
                });
            }
        });
        let final_bytes = fs::read(&exclude_path).unwrap();
        let matches = String::from_utf8_lossy(&final_bytes)
            .lines()
            .filter(|line| *line == ".fleet/LEAD_CONTEXT.md")
            .count();
        assert_eq!(matches, 1);

        // Drop does not delete the shared exclude entry
        let guard =
            LeadContextGuard::install(&worktree_dir, format!("{MANAGED_HEADER}\nhi\n")).unwrap();
        drop(guard);
        assert!(is_exclude_active(&fs::read(&exclude_path).unwrap()));
    }

    #[test]
    fn tc_41_04_symlinks_reparse_tracked_and_unmanaged_refusals() {
        let temp = tempfile::Builder::new()
            .prefix("afm41 spaced ")
            .tempdir()
            .unwrap();
        let repo_dir = temp.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let repo = init_repo(&repo_dir);

        // (a) Regular file at .fleet
        fs::write(repo_dir.join(".fleet"), "not a dir").unwrap();
        let err = LeadContextGuard::install(&repo_dir, format!("{MANAGED_HEADER}\nhi\n"))
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        fs::remove_file(repo_dir.join(".fleet")).unwrap();

        #[cfg(unix)]
        {
            let target = temp.path().join("outside");
            fs::create_dir_all(&target).unwrap();
            std::os::unix::fs::symlink(&target, repo_dir.join(".fleet")).unwrap();
            let err = LeadContextGuard::install(&repo_dir, format!("{MANAGED_HEADER}\nhi\n"))
                .err()
                .unwrap();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            fs::remove_file(repo_dir.join(".fleet")).unwrap();

            fs::create_dir_all(repo_dir.join(".fleet")).unwrap();
            let target_file = temp.path().join("outside.md");
            fs::write(&target_file, "x").unwrap();
            std::os::unix::fs::symlink(&target_file, repo_dir.join(LEAD_CONTEXT_REL_PATH)).unwrap();
            let err = LeadContextGuard::install(&repo_dir, format!("{MANAGED_HEADER}\nhi\n"))
                .err()
                .unwrap();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            fs::remove_dir_all(repo_dir.join(".fleet")).unwrap();

            fs::create_dir_all(repo_dir.join(".git/info")).unwrap();
            let exclude = repo_dir.join(".git/info/exclude");
            let _ = fs::remove_file(&exclude);
            std::os::unix::fs::symlink(&target_file, &exclude).unwrap();
            let err = ensure_git_exclude(&repo).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            fs::remove_file(&exclude).unwrap();
        }

        #[cfg(windows)]
        {
            let target = temp.path().join("junction-target");
            fs::create_dir_all(&target).unwrap();
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(repo_dir.join(".fleet"))
                .arg(&target)
                .status()
                .unwrap();
            assert!(status.success());
            let err = LeadContextGuard::install(&repo_dir, format!("{MANAGED_HEADER}\nhi\n"))
                .err()
                .unwrap();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            fs::remove_dir(repo_dir.join(".fleet")).unwrap();
        }

        // (e) Unmanaged untracked .fleet/LEAD_CONTEXT.md refused
        fs::create_dir_all(repo_dir.join(".fleet")).unwrap();
        fs::write(repo_dir.join(LEAD_CONTEXT_REL_PATH), "user-authored").unwrap();
        let err = LeadContextGuard::install(&repo_dir, format!("{MANAGED_HEADER}\nhi\n"))
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(repo_dir.join(LEAD_CONTEXT_REL_PATH)).unwrap(),
            "user-authored"
        );

        // (f) Stale managed file is cleanly refreshed
        fs::write(
            repo_dir.join(LEAD_CONTEXT_REL_PATH),
            format!("{MANAGED_HEADER}\nstale\n"),
        )
        .unwrap();
        let guard =
            LeadContextGuard::install(&repo_dir, format!("{MANAGED_HEADER}\nfresh\n")).unwrap();
        assert_eq!(
            fs::read_to_string(repo_dir.join(LEAD_CONTEXT_REL_PATH)).unwrap(),
            format!("{MANAGED_HEADER}\nfresh\n")
        );
        drop(guard);
        assert!(!repo_dir.join(LEAD_CONTEXT_REL_PATH).exists());

        // (d) Git-tracked .fleet/LEAD_CONTEXT.md refused
        fs::create_dir_all(repo_dir.join(".fleet")).unwrap();
        fs::write(repo_dir.join(LEAD_CONTEXT_REL_PATH), "tracked").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(LEAD_CONTEXT_REL_PATH)).unwrap();
        index.write().unwrap();
        let err = LeadContextGuard::install(&repo_dir, format!("{MANAGED_HEADER}\nhi\n"))
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(repo_dir.join(LEAD_CONTEXT_REL_PATH)).unwrap(),
            "tracked"
        );
    }

    #[test]
    fn tc_41_05_drop_cleanup_preserves_existing_fleet_dir_and_config() {
        let temp = tempfile::Builder::new()
            .prefix("afm41 spaced ")
            .tempdir()
            .unwrap();
        let repo_dir = temp.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let _repo = init_repo(&repo_dir);

        // Case 1: .fleet/ did not exist -> Drop removes both file and empty .fleet/
        let guard = LeadContextGuard::install(&repo_dir, format!("{MANAGED_HEADER}\n1\n")).unwrap();
        assert!(repo_dir.join(LEAD_CONTEXT_REL_PATH).is_file());
        drop(guard);
        assert!(!repo_dir.join(LEAD_CONTEXT_REL_PATH).exists());
        assert!(!repo_dir.join(".fleet").exists());

        // Case 2: .fleet/config.toml existed -> Drop removes only LEAD_CONTEXT.md
        fs::create_dir_all(repo_dir.join(".fleet")).unwrap();
        fs::write(
            repo_dir.join(".fleet/config.toml"),
            "base_branch = 'main'\n",
        )
        .unwrap();
        let guard = LeadContextGuard::install(&repo_dir, format!("{MANAGED_HEADER}\n2\n")).unwrap();
        drop(guard);
        assert!(!repo_dir.join(LEAD_CONTEXT_REL_PATH).exists());
        assert!(repo_dir.join(".fleet/config.toml").is_file());
    }

    #[test]
    fn tc_41_07_ac1_offline_delegation_matrix_routing() {
        let mut caps = matrix_with_defaults();
        let md = render_lead_context(&caps);
        assert_eq!(
            select_harness_from_context(&md, &["unit-testing", "isolated-bugfix"], true).as_deref(),
            Some("codex")
        );
        assert_eq!(
            select_harness_from_context(&md, &["large-context-reading", "frontend-ui"], true)
                .as_deref(),
            Some("gemini-cli")
        );
        assert_eq!(
            select_harness_from_context(&md, &["architecture", "complex-refactoring"], true)
                .as_deref(),
            Some("claude-code")
        );

        // When codex is not-signed-in, never pick codex; route implementation+code-navigation -> opencode
        caps.get_mut("codex").unwrap().auth_readiness = AuthReadiness::NotSignedIn;
        let md_no_codex = render_lead_context(&caps);
        assert_eq!(
            select_harness_from_context(&md_no_codex, &["implementation", "code-navigation"], true)
                .as_deref(),
            Some("opencode")
        );

        // Cost tie-breaker prefers low (gemini-cli) over medium (codex) when strengths tie
        caps.get_mut("codex").unwrap().auth_readiness = AuthReadiness::Ready;
        caps.get_mut("codex")
            .unwrap()
            .strengths
            .push("shared-skill".to_owned());
        caps.get_mut("gemini-cli")
            .unwrap()
            .strengths
            .push("shared-skill".to_owned());
        let md_tie = render_lead_context(&caps);
        assert_eq!(
            select_harness_from_context(&md_tie, &["shared-skill"], true).as_deref(),
            Some("gemini-cli")
        );
    }

    #[test]
    fn tc_41_11_probed_auth_merge_and_worktree_override() {
        let temp = tempfile::Builder::new()
            .prefix("afm41 spaced ")
            .tempdir()
            .unwrap();
        let mut profiles = default_profiles();
        profiles.get_mut("codex").unwrap().binary = "codex".to_owned();
        profiles.get_mut("gemini-cli").unwrap().binary = "agy".to_owned();
        // Worktree overrides opencode binary to something nonexistent != probed.binary
        profiles.get_mut("opencode").unwrap().binary = "nonexistent-opencode-bin".to_owned();

        let mut probed = BTreeMap::new();
        probed.insert(
            "codex".to_owned(),
            ProjectHarness {
                binary: "codex".to_owned(),
                available: true,
                supports_headless: true,
                auth_readiness: AuthReadiness::Ready,
                supports_in_app_login: false,
            },
        );
        probed.insert(
            "gemini-cli".to_owned(),
            ProjectHarness {
                binary: "agy".to_owned(),
                available: true,
                supports_headless: true,
                auth_readiness: AuthReadiness::NotSignedIn,
                supports_in_app_login: false,
            },
        );
        probed.insert(
            "opencode".to_owned(),
            ProjectHarness {
                binary: "opencode".to_owned(),
                available: true,
                supports_headless: true,
                auth_readiness: AuthReadiness::Ready,
                supports_in_app_login: false,
            },
        );

        let caps = collect_capabilities_from(&profiles, temp.path(), Some(&probed));
        assert!(caps["codex"].available);
        assert_eq!(caps["codex"].auth_readiness, AuthReadiness::Ready);
        assert!(caps["gemini-cli"].available);
        assert_eq!(
            caps["gemini-cli"].auth_readiness,
            AuthReadiness::NotSignedIn
        );
        // opencode binary differed from probed -> freshly checked against worktree binary
        assert!(!caps["opencode"].available);
        assert_eq!(caps["opencode"].auth_readiness, AuthReadiness::NotInstalled);
    }

    #[test]
    fn tc_41_14_is_managed_lead_context_file_rejects_symlinks_and_unmanaged() {
        let temp = tempfile::Builder::new()
            .prefix("afm41 spaced ")
            .tempdir()
            .unwrap();
        let workspace = temp.path().join("ws");
        fs::create_dir_all(&workspace).unwrap();

        // 1. Regular managed file -> true
        fs::create_dir_all(workspace.join(".fleet")).unwrap();
        fs::write(
            workspace.join(LEAD_CONTEXT_REL_PATH),
            format!("{MANAGED_HEADER}\nbody\n"),
        )
        .unwrap();
        assert!(is_managed_lead_context_file(&workspace));

        // 2. Unmanaged regular file -> false
        fs::write(workspace.join(LEAD_CONTEXT_REL_PATH), "user content\n").unwrap();
        assert!(!is_managed_lead_context_file(&workspace));

        #[cfg(unix)]
        {
            // 3. Symlinked .fleet/LEAD_CONTEXT.md targeting managed file -> false
            let outside_file = temp.path().join("outside-managed.md");
            fs::write(&outside_file, format!("{MANAGED_HEADER}\nspoofed\n")).unwrap();
            fs::remove_file(workspace.join(LEAD_CONTEXT_REL_PATH)).unwrap();
            std::os::unix::fs::symlink(&outside_file, workspace.join(LEAD_CONTEXT_REL_PATH))
                .unwrap();
            assert!(!is_managed_lead_context_file(&workspace));

            // 4. Symlinked .fleet/ directory containing managed file -> false
            fs::remove_dir_all(workspace.join(".fleet")).unwrap();
            let outside_dir = temp.path().join("outside-fleet");
            fs::create_dir_all(&outside_dir).unwrap();
            fs::write(
                outside_dir.join("LEAD_CONTEXT.md"),
                format!("{MANAGED_HEADER}\nspoofed\n"),
            )
            .unwrap();
            std::os::unix::fs::symlink(&outside_dir, workspace.join(".fleet")).unwrap();
            assert!(!is_managed_lead_context_file(&workspace));
        }

        #[cfg(windows)]
        {
            // 3. NTFS junction .fleet/ directory containing managed file -> false
            fs::remove_dir_all(workspace.join(".fleet")).unwrap();
            let outside_dir = temp.path().join("outside-fleet");
            fs::create_dir_all(&outside_dir).unwrap();
            fs::write(
                outside_dir.join("LEAD_CONTEXT.md"),
                format!("{MANAGED_HEADER}\nspoofed\n"),
            )
            .unwrap();
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(workspace.join(".fleet"))
                .arg(&outside_dir)
                .status()
                .unwrap();
            assert!(status.success());
            assert!(!is_managed_lead_context_file(&workspace));
        }
    }
}
