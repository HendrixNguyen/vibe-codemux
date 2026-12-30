use std::collections::HashSet;
use std::path::PathBuf;

use core_protocol::{RequestError, TaskTicket, TicketLane};
use git2::{Repository, RepositoryState, StatusOptions, build::CheckoutBuilder};

use crate::{worktree, worktree_recovery};

#[derive(Debug, Clone)]
pub(crate) struct MergeParams {
    pub(crate) ticket: TaskTicket,
    pub(crate) primary_checkout: PathBuf,
    pub(crate) worktree_path: PathBuf,
    pub(crate) base_branch: String,
}

pub(crate) fn merge_ready_ticket(params: &MergeParams) -> Result<(), RequestError> {
    if params.ticket.lane != TicketLane::ReadyToMerge {
        return Err(RequestError::InvalidRequest);
    }

    let primary_canonical = params
        .primary_checkout
        .canonicalize()
        .map_err(|_| RequestError::InvalidRequest)?;
    let primary_repo =
        Repository::open(&primary_canonical).map_err(|_| RequestError::InvalidRequest)?;
    if primary_repo.is_worktree() || primary_repo.state() != RepositoryState::Clean {
        return Err(RequestError::InvalidRequest);
    }
    let primary_workdir = primary_repo
        .workdir()
        .and_then(|path| path.canonicalize().ok())
        .ok_or(RequestError::InvalidRequest)?;
    if primary_workdir != primary_canonical {
        return Err(RequestError::InvalidRequest);
    }
    if !is_clean_workdir(&primary_repo)? {
        return Err(RequestError::InvalidRequest);
    }

    worktree_recovery::ordinary_directory(&params.worktree_path)
        .map_err(|_| RequestError::InvalidRequest)?;
    let linked =
        Repository::open(&params.worktree_path).map_err(|_| RequestError::InvalidRequest)?;
    if !linked.is_worktree() || linked.state() != RepositoryState::Clean {
        return Err(RequestError::InvalidRequest);
    }
    let primary_common = primary_repo
        .commondir()
        .canonicalize()
        .map_err(|_| RequestError::InvalidRequest)?;
    let linked_common = linked
        .commondir()
        .canonicalize()
        .map_err(|_| RequestError::InvalidRequest)?;
    if linked_common != primary_common {
        return Err(RequestError::InvalidRequest);
    }
    if !is_clean_workdir(&linked)? {
        return Err(RequestError::InvalidRequest);
    }

    let linked_head = linked.head().map_err(|_| RequestError::InvalidRequest)?;
    if !linked_head.is_branch() {
        return Err(RequestError::InvalidRequest);
    }
    let linked_branch = linked_head
        .shorthand()
        .map_err(|_| RequestError::InvalidRequest)?;
    if linked_branch != params.ticket.branch_name {
        return Err(RequestError::InvalidRequest);
    }
    let ticket_oid = linked_head.target().ok_or(RequestError::InvalidRequest)?;

    let local_base = worktree::resolve_local_base(&primary_repo, &params.base_branch)
        .map_err(|_| RequestError::InvalidRequest)?;
    if local_base
        .branches
        .iter()
        .any(|branch| branch == &params.ticket.branch_name)
    {
        return Err(RequestError::InvalidRequest);
    }
    let base_oid = local_base.tip.map_err(|_| RequestError::InvalidRequest)?;
    let target_branch = local_base
        .branches
        .last()
        .ok_or(RequestError::InvalidRequest)?
        .clone();

    let ticket_ref = primary_repo
        .find_reference(&format!("refs/heads/{}", params.ticket.branch_name))
        .map_err(|_| RequestError::InvalidRequest)?;
    if ticket_ref.target() != Some(ticket_oid) {
        return Err(RequestError::InvalidRequest);
    }

    if ticket_oid == base_oid {
        return Err(RequestError::InvalidRequest);
    }
    if !primary_repo
        .graph_descendant_of(ticket_oid, base_oid)
        .unwrap_or(false)
    {
        return Err(RequestError::InvalidRequest);
    }

    let base_commit = primary_repo
        .find_commit(base_oid)
        .map_err(|_| RequestError::InvalidRequest)?;
    let ticket_commit = primary_repo
        .find_commit(ticket_oid)
        .map_err(|_| RequestError::InvalidRequest)?;
    let base_tree = base_commit
        .tree()
        .map_err(|_| RequestError::InvalidRequest)?;
    let ticket_tree = ticket_commit
        .tree()
        .map_err(|_| RequestError::InvalidRequest)?;
    let diff = primary_repo
        .diff_tree_to_tree(Some(&base_tree), Some(&ticket_tree), None)
        .map_err(|_| RequestError::InvalidRequest)?;
    let stats = diff.stats().map_err(|_| RequestError::InvalidRequest)?;
    if stats.files_changed() == 0 {
        return Err(RequestError::InvalidRequest);
    }

    let target_ref = format!("refs/heads/{target_branch}");
    worktree::ensure_unselected_linked(&primary_repo, &target_ref)
        .map_err(|_| RequestError::InvalidRequest)?;

    let primary_on_target = head_selects_ref(&primary_repo, &target_ref)?;
    let reflog_msg = format!(
        "fleet-daemon: merge {} ({})",
        params.ticket.id, params.ticket.branch_name
    );

    if primary_on_target {
        worktree::check_filters(&primary_repo, &ticket_tree)
            .map_err(|_| RequestError::InvalidRequest)?;
        // `check_filters` mutates the cached in-memory index via `read_tree`;
        // reload the on-disk index before preflight/checkout so `safe()` sees
        // newly added files as new rather than user-deleted.
        primary_repo
            .index()
            .and_then(|mut idx| idx.read(true))
            .map_err(|_| RequestError::SessionIo)?;
        let mut preflight = CheckoutBuilder::new();
        preflight.safe().dry_run();
        primary_repo
            .checkout_tree(ticket_commit.as_object(), Some(&mut preflight))
            .map_err(|_| RequestError::InvalidRequest)?;

        let mut base_ref = primary_repo
            .find_reference(&target_ref)
            .map_err(|_| RequestError::InvalidRequest)?;
        if base_ref.target() != Some(base_oid) {
            return Err(RequestError::InvalidRequest);
        }
        base_ref
            .set_target(ticket_oid, &reflog_msg)
            .map_err(|_| RequestError::SessionIo)?;

        let mut checkout = CheckoutBuilder::new();
        checkout.safe().recreate_missing(true);
        if primary_repo.checkout_head(Some(&mut checkout)).is_err() {
            if let Ok(mut rollback_ref) = primary_repo.find_reference(&target_ref) {
                let _ = rollback_ref.set_target(base_oid, "fleet-daemon: rollback failed merge");
            }
            return Err(RequestError::SessionIo);
        }
    } else {
        let mut base_ref = primary_repo
            .find_reference(&target_ref)
            .map_err(|_| RequestError::InvalidRequest)?;
        if base_ref.target() != Some(base_oid) {
            return Err(RequestError::InvalidRequest);
        }
        base_ref
            .set_target(ticket_oid, &reflog_msg)
            .map_err(|_| RequestError::SessionIo)?;
    }

    Ok(())
}

fn is_clean_workdir(repo: &Repository) -> Result<bool, RequestError> {
    let mut opts = StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false);
    let statuses = repo
        .statuses(Some(&mut opts))
        .map_err(|_| RequestError::InvalidRequest)?;
    Ok(statuses.is_empty())
}

fn head_selects_ref(repo: &Repository, target_ref: &str) -> Result<bool, RequestError> {
    let mut reference = repo
        .find_reference("HEAD")
        .map_err(|_| RequestError::InvalidRequest)?;
    let mut seen = HashSet::new();
    while let Some(target) = reference
        .symbolic_target()
        .map_err(|_| RequestError::InvalidRequest)?
    {
        if target.eq_ignore_ascii_case(target_ref) {
            return Ok(true);
        }
        if !seen.insert(target.to_owned()) {
            return Err(RequestError::InvalidRequest);
        }
        reference = match repo.find_reference(target) {
            Ok(next) => next,
            Err(err) if err.code() == git2::ErrorCode::NotFound => break,
            Err(_) => return Err(RequestError::InvalidRequest),
        };
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use core_protocol::{TicketDiff, TicketTelemetry};
    use git2::Signature;
    use tempfile::TempDir;

    use super::*;

    fn sig() -> Signature<'static> {
        Signature::now("Fleet Test", "fleet@example.com").unwrap()
    }

    fn init_repo_with_main() -> (TempDir, PathBuf, Repository) {
        let temp = TempDir::new().unwrap();
        let primary = temp.path().join("primary");
        fs::create_dir(&primary).unwrap();
        let repo = Repository::init(&primary).unwrap();
        {
            let mut config = repo.config().unwrap();
            config.set_str("user.name", "Fleet Test").unwrap();
            config.set_str("user.email", "fleet@example.com").unwrap();
        }
        fs::write(primary.join("README.md"), "base\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("README.md")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let oid = repo
            .commit(Some("refs/heads/main"), &sig(), &sig(), "init", &tree, &[])
            .unwrap();
        drop(tree);
        repo.set_head("refs/heads/main").unwrap();
        let commit = repo.find_commit(oid).unwrap();
        repo.branch("other", &commit, false).unwrap();
        drop(commit);
        (temp, primary, repo)
    }

    fn ready_ticket(id: &str, branch: &str) -> TaskTicket {
        TaskTicket {
            id: id.into(),
            parent_id: None,
            title: "Test".into(),
            harness_id: "codex".into(),
            branch_name: branch.into(),
            worktree_path: None,
            detached: false,
            lane: TicketLane::ReadyToMerge,
            diff: TicketDiff {
                added: 1,
                removed: 0,
                files_changed: 1,
            },
            telemetry: TicketTelemetry {
                cost_usd: 0.0,
                cache_hit_ratio: 0.0,
            },
        }
    }

    fn add_worktree_commit(
        temp: &TempDir,
        repo: &Repository,
        name: &str,
        file: &str,
        content: &str,
    ) -> PathBuf {
        let wt_path = temp.path().join(name);
        let head_commit = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch(name, &head_commit, false).unwrap();
        let reference = repo.find_reference(&format!("refs/heads/{name}")).unwrap();
        let mut opts = git2::WorktreeAddOptions::new();
        opts.reference(Some(&reference));
        repo.worktree(name, &wt_path, Some(&opts)).unwrap();

        let wt_repo = Repository::open(&wt_path).unwrap();
        fs::write(wt_path.join(file), content).unwrap();
        let mut index = wt_repo.index().unwrap();
        index.add_path(Path::new(file)).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = wt_repo.find_tree(tree_id).unwrap();
        let parent = wt_repo.head().unwrap().peel_to_commit().unwrap();
        wt_repo
            .commit(
                Some("HEAD"),
                &sig(),
                &sig(),
                "ticket commit",
                &tree,
                &[&parent],
            )
            .unwrap();
        wt_path
    }

    #[test]
    fn tc_39_08_unit_clean_dirty_diverged_cross_project_and_alternate_head() {
        let (temp, primary, repo) = init_repo_with_main();

        // Primary HEAD on main fast-forwards main and updates primary workdir.
        let wt_main = add_worktree_commit(&temp, &repo, "T-0", "main_file.txt", "main\n");
        let t0 = ready_ticket("T-0", "T-0");
        merge_ready_ticket(&MergeParams {
            ticket: t0,
            primary_checkout: primary.clone(),
            worktree_path: wt_main,
            base_branch: "main".into(),
        })
        .unwrap();
        assert!(
            primary.join("main_file.txt").exists(),
            "primary workdir should have main_file.txt after fast-forward"
        );

        let wt = add_worktree_commit(&temp, &repo, "T-1", "feature.txt", "hello\n");
        let ticket = ready_ticket("T-1", "T-1");

        // Dirty worktree is refused non-destructively.
        fs::write(wt.join("untracked.txt"), "dirty\n").unwrap();
        let err = merge_ready_ticket(&MergeParams {
            ticket: ticket.clone(),
            primary_checkout: primary.clone(),
            worktree_path: wt.clone(),
            base_branch: "main".into(),
        })
        .unwrap_err();
        assert_eq!(err, RequestError::InvalidRequest);
        fs::remove_file(wt.join("untracked.txt")).unwrap();

        // Dirty primary checkout is refused non-destructively.
        fs::write(primary.join("dirty.txt"), "dirty\n").unwrap();
        let err = merge_ready_ticket(&MergeParams {
            ticket: ticket.clone(),
            primary_checkout: primary.clone(),
            worktree_path: wt.clone(),
            base_branch: "main".into(),
        })
        .unwrap_err();
        assert_eq!(err, RequestError::InvalidRequest);
        fs::remove_file(primary.join("dirty.txt")).unwrap();

        // Cross-project commondir mismatch is refused.
        let (_other_temp, other_primary, _other_repo) = init_repo_with_main();
        let err = merge_ready_ticket(&MergeParams {
            ticket: ticket.clone(),
            primary_checkout: other_primary,
            worktree_path: wt.clone(),
            base_branch: "main".into(),
        })
        .unwrap_err();
        assert_eq!(err, RequestError::InvalidRequest);

        // Alternate HEAD on primary fast-forwards refs/heads/main without changing primary HEAD/workdir.
        repo.set_head("refs/heads/other").unwrap();
        repo.checkout_head(Some(CheckoutBuilder::new().force()))
            .unwrap();
        merge_ready_ticket(&MergeParams {
            ticket: ticket.clone(),
            primary_checkout: primary.clone(),
            worktree_path: wt.clone(),
            base_branch: "main".into(),
        })
        .unwrap();
        assert!(!primary.join("feature.txt").exists());
        assert_eq!(
            repo.find_reference("refs/heads/main").unwrap().target(),
            Repository::open(&wt).unwrap().head().unwrap().target()
        );

        // Diverged base_branch is refused.
        let wt2 = add_worktree_commit(&temp, &repo, "T-2", "second.txt", "two\n");
        let mut t2 = ready_ticket("T-2", "T-2");
        t2.branch_name = "T-2".into();
        // Advance main so T-2 (branched from other) is not a descendant of main.
        let err = merge_ready_ticket(&MergeParams {
            ticket: t2,
            primary_checkout: primary,
            worktree_path: wt2,
            base_branch: "main".into(),
        })
        .unwrap_err();
        assert_eq!(err, RequestError::InvalidRequest);
    }

    #[test]
    fn merge_succeeds_with_unrelated_prunable_worktree() {
        let (temp, primary, repo) = init_repo_with_main();
        let wt = add_worktree_commit(&temp, &repo, "T-10", "feature.txt", "ok\n");
        let stale_path = temp.path().join("stale-detached");
        let head_oid = repo.head().unwrap().target().unwrap();
        let stale_wt = repo.worktree("stale-detached", &stale_path, None).unwrap();
        let stale_repo = Repository::open_from_worktree(&stale_wt).unwrap();
        stale_repo.set_head_detached(head_oid).unwrap();
        drop(stale_repo);
        drop(stale_wt);
        fs::remove_dir_all(&stale_path).unwrap();
        assert!(
            repo.find_worktree("stale-detached")
                .unwrap()
                .is_prunable(None)
                .unwrap()
        );

        let ticket = ready_ticket("T-10", "T-10");
        merge_ready_ticket(&MergeParams {
            ticket,
            primary_checkout: primary.clone(),
            worktree_path: wt.clone(),
            base_branch: "main".into(),
        })
        .unwrap();
        assert!(primary.join("feature.txt").exists());
        assert_eq!(
            repo.find_reference("refs/heads/main").unwrap().target(),
            Repository::open(&wt).unwrap().head().unwrap().target()
        );
    }
}
