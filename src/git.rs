//! Thin wrappers around the `git` CLI that manage the worktrees
//! conversations run in. Every function here runs `git` and blocks, so
//! callers must run them on a dedicated thread, never on the GPUI main
//! thread.

use std::path::Path;
use std::process::Command;

/// Runs `git -C repo <args>` and returns its trimmed stdout, or an error
/// carrying git's stderr.
fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|err| format!("could not run git: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(stderr.trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The ref a worktree cut "from origin" starts at: the remote's default
/// branch where it is known, otherwise the usual candidates, remote
/// tracking first.
pub fn default_branch(repo: &Path) -> Result<String, String> {
    if let Ok(branch) = git(
        repo,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) && !branch.is_empty()
    {
        return Ok(branch);
    }
    for candidate in ["origin/main", "origin/master", "main", "master"] {
        if git(repo, &["rev-parse", "--verify", "--quiet", candidate]).is_ok() {
            return Ok(candidate.to_string());
        }
    }
    Err("no default branch found: fetch origin or check out a branch first".into())
}

/// Fetches origin so the local copy of its branches is current, and
/// repoints the cached `origin/HEAD` at the remote's current default:
/// a plain fetch updates the tracking refs but leaves that symbolic ref
/// where the clone left it, so a remote whose default branch moved would
/// otherwise still resolve to the old one. The repoint is best-effort — a
/// remote that cannot report a HEAD has no default to track, and the
/// tracking refs are fresh regardless. A repository without an origin
/// remote has nothing to fetch from, so there is nothing to update.
pub fn fetch_origin(repo: &Path) -> Result<(), String> {
    if git(repo, &["remote", "get-url", "origin"]).is_err() {
        return Ok(());
    }
    git(repo, &["fetch", "origin"])?;
    // Best-effort: an empty or HEAD-less remote cannot report a default,
    // and that is not a failure of the fetch.
    let _ = git(repo, &["remote", "set-head", "origin", "--auto"]);
    Ok(())
}

/// The ref a worktree cut from `branch` starts at, after bringing the
/// local copy up to date. The local branch when origin does not know it,
/// or when it already holds everything the remote has — and, when it is
/// diverged, its unpushed commits are the newest work, so they stay too.
/// A strictly behind local copy is fast-forwarded; when the branch is
/// checked out somewhere the fast-forward cannot reach, the remote copy
/// is the only fresh one, and the cut comes from it.
pub fn sync_branch(repo: &Path, branch: &str) -> Result<String, String> {
    let remote = format!("refs/remotes/origin/{branch}");
    if git(repo, &["rev-parse", "--verify", "--quiet", &remote]).is_err() {
        return Ok(branch.to_string());
    }
    // The local copy holds everything the remote has.
    if git(repo, &["merge-base", "--is-ancestor", &remote, branch]).is_ok() {
        return Ok(branch.to_string());
    }
    // Diverged history: the local copy has commits the remote never saw.
    if git(repo, &["merge-base", "--is-ancestor", branch, &remote]).is_err() {
        return Ok(branch.to_string());
    }
    // Strictly behind: fast-forward the local copy, when nothing holds
    // the branch checked out.
    if git(
        repo,
        &["fetch", ".", &format!("{remote}:refs/heads/{branch}")],
    )
    .is_ok()
    {
        return Ok(branch.to_string());
    }
    Ok(format!("origin/{branch}"))
}

/// The project's local branches, in the order git lists them.
pub fn branches(repo: &Path) -> Result<Vec<String>, String> {
    let out = git(
        repo,
        &["for-each-ref", "refs/heads", "--format=%(refname:short)"],
    )?;
    Ok(out
        .lines()
        .map(str::to_string)
        .filter(|line| !line.is_empty())
        .collect())
}

/// Creates `target` as a worktree of `repo` on a fresh `branch`, cut from
/// `from`.
pub fn add_worktree(repo: &Path, target: &Path, branch: &str, from: &str) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("could not create {}: {err}", parent.display()))?;
    }
    let target = target.to_string_lossy().into_owned();
    git(repo, &["worktree", "add", "-b", branch, &target, from])?;
    Ok(())
}

/// Removes a worktree and deletes the branch made for it. A worktree whose
/// folder is already gone is pruned instead of removed.
pub fn remove_worktree(repo: &Path, target: &Path, branch: &str) -> Result<(), String> {
    let target = target.to_string_lossy().into_owned();
    if git(repo, &["worktree", "remove", "--force", &target]).is_err() {
        git(repo, &["worktree", "prune"])?;
    }
    git(repo, &["branch", "-D", branch])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// An empty commit in `repo`, with the identity git needs to make one.
    fn commit(repo: &Path, message: &str) {
        git(
            repo,
            &[
                "-c",
                "user.name=multicoder",
                "-c",
                "user.email=multicoder@example.com",
                "commit",
                "--allow-empty",
                "-m",
                message,
            ],
        )
        .unwrap();
    }

    /// A throwaway repository with one empty commit on `main`, so the
    /// wrappers have something real to operate on.
    fn temp_repo(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("multicoder-git-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-b", "main"]).unwrap();
        commit(&dir, "init");
        dir
    }

    /// A repository on `main` with a `feature` branch, a bare origin it
    /// pushed to, and a second clone that can push through the origin —
    /// so the tests can move origin behind the repo's back. Returns the
    /// repo, the origin and the clone.
    fn origin_repo(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("multicoder-git-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let bare = base.join("bare.git");
        let repo = base.join("repo");
        let other = base.join("other");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        git(&bare, &["init", "--bare", "-b", "main"]).unwrap();
        git(&repo, &["init", "-b", "main"]).unwrap();
        commit(&repo, "init");
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        git(&repo, &["push", "origin", "main"]).unwrap();
        git(&repo, &["branch", "feature"]).unwrap();
        git(&repo, &["push", "origin", "feature"]).unwrap();
        git(&repo, &["fetch", "origin"]).unwrap();
        git(
            &bare,
            &["clone", bare.to_str().unwrap(), other.to_str().unwrap()],
        )
        .unwrap();
        git(&other, &["checkout", "feature"]).unwrap();
        (repo, bare, other)
    }

    #[test]
    fn worktree_round_trip() {
        let repo = temp_repo("round-trip");
        // A fresh repository has no origin, so the default branch falls
        // back to the local one.
        assert_eq!(default_branch(&repo).unwrap(), "main");
        assert_eq!(branches(&repo).unwrap(), vec!["main".to_string()]);

        // A worktree cut from HEAD lands on the fresh branch…
        let target = repo.parent().unwrap().join("multicoder-git-round-trip-wt");
        add_worktree(&repo, &target, "multicoder/conversation-1", "HEAD").unwrap();
        assert!(target.join(".git").exists());
        let head = Command::new("git")
            .arg("-C")
            .arg(&target)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&head.stdout).trim(),
            "multicoder/conversation-1"
        );

        // …and removing it takes the checkout and the branch with it.
        remove_worktree(&repo, &target, "multicoder/conversation-1").unwrap();
        assert!(!target.exists());
        assert!(
            !branches(&repo)
                .unwrap()
                .iter()
                .any(|branch| { branch == "multicoder/conversation-1" })
        );

        // A named branch works as the cut-off point too.
        git(&repo, &["branch", "feature"]).unwrap();
        let target = repo.parent().unwrap().join("multicoder-git-round-trip-wt2");
        add_worktree(&repo, &target, "multicoder/conversation-2", "feature").unwrap();
        remove_worktree(&repo, &target, "multicoder/conversation-2").unwrap();
        assert!(!target.exists());

        std::fs::remove_dir_all(&repo).ok();
    }

    #[test]
    fn fetch_origin_brings_the_local_copy_up_to_date() {
        let (repo, bare, other) = origin_repo("fetch-origin");
        commit(&other, "second");
        git(&other, &["push", "origin", "feature"]).unwrap();

        // The repo's copy of the branch is behind until it fetches.
        let stale = git(&repo, &["rev-parse", "refs/remotes/origin/feature"]).unwrap();
        assert_eq!(stale, git(&repo, &["rev-parse", "feature"]).unwrap());
        fetch_origin(&repo).unwrap();
        let fresh = git(&repo, &["rev-parse", "refs/remotes/origin/feature"]).unwrap();
        assert_ne!(stale, fresh);
        assert_eq!(fresh, git(&other, &["rev-parse", "feature"]).unwrap());

        // A repository without origin has nothing to fetch from, and
        // that is not an error.
        let lone = temp_repo("fetch-origin-lone");
        fetch_origin(&lone).unwrap();

        std::fs::remove_dir_all(lone).ok();
        std::fs::remove_dir_all(&bare.parent().unwrap()).ok();
    }

    #[test]
    fn fetch_origin_repoints_a_stale_default_branch() {
        // A clone records origin/HEAD at the default branch it was cloned
        // from. When the remote's default later moves to another branch, a
        // plain fetch updates the tracking refs but leaves origin/HEAD
        // naming the old default; fetch_origin must repoint it so the
        // worktree is cut from the current default.
        let base = std::env::temp_dir().join(format!("multicoder-git-head-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let bare = base.join("bare.git");
        let work = base.join("work");
        let clone = base.join("clone");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        git(&bare, &["init", "--bare", "-b", "main"]).unwrap();
        git(&work, &["init", "-b", "main"]).unwrap();
        commit(&work, "init");
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        git(&work, &["push", "origin", "main"]).unwrap();
        // Clone while main is the default: origin/HEAD records main.
        git(
            &base,
            &["clone", bare.to_str().unwrap(), clone.to_str().unwrap()],
        )
        .unwrap();
        assert_eq!(
            git(
                &clone,
                &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]
            )
            .unwrap(),
            "origin/main"
        );
        // The remote's default later moves to a new branch.
        git(&work, &["checkout", "-qb", "master"]).unwrap();
        commit(&work, "master tip");
        git(&work, &["push", "origin", "master"]).unwrap();
        git(&bare, &["symbolic-ref", "HEAD", "refs/heads/master"]).unwrap();
        // The clone's cached origin/HEAD is stale: default_branch still
        // names the old default until fetch_origin repoints it.
        assert_eq!(default_branch(&clone).unwrap(), "origin/main");
        fetch_origin(&clone).unwrap();
        assert_eq!(default_branch(&clone).unwrap(), "origin/master");

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn sync_branch_cuts_from_the_freshest_copy() {
        let (repo, bare, other) = origin_repo("sync-branch");
        // origin/feature moves ahead of the repo's copy.
        commit(&other, "second");
        git(&other, &["push", "origin", "feature"]).unwrap();
        fetch_origin(&repo).unwrap();

        // The local copy is behind and free: it is fast-forwarded, and
        // the cut comes from the local branch.
        assert_eq!(sync_branch(&repo, "feature").unwrap(), "feature");
        assert_eq!(
            git(&repo, &["rev-parse", "feature"]).unwrap(),
            git(&other, &["rev-parse", "feature"]).unwrap()
        );

        // origin moves again while the branch is checked out in the
        // repo, so the local copy cannot be updated in place: the cut
        // comes from the remote copy instead.
        commit(&other, "third");
        git(&other, &["push", "origin", "feature"]).unwrap();
        fetch_origin(&repo).unwrap();
        git(&repo, &["checkout", "feature"]).unwrap();
        assert_eq!(sync_branch(&repo, "feature").unwrap(), "origin/feature");
        assert_ne!(
            git(&repo, &["rev-parse", "feature"]).unwrap(),
            git(&repo, &["rev-parse", "refs/remotes/origin/feature"]).unwrap()
        );

        // Diverged: the local copy holds commits the remote never saw,
        // so the cut stays on the local branch.
        commit(&repo, "local only");
        let diverged = git(&repo, &["rev-parse", "feature"]).unwrap();
        assert_eq!(sync_branch(&repo, "feature").unwrap(), "feature");
        assert_eq!(git(&repo, &["rev-parse", "feature"]).unwrap(), diverged);

        // A repository without origin keeps its local branch as it is.
        let lone = temp_repo("sync-branch-lone");
        assert_eq!(sync_branch(&lone, "main").unwrap(), "main");

        std::fs::remove_dir_all(lone).ok();
        std::fs::remove_dir_all(&bare.parent().unwrap()).ok();
    }

    #[test]
    fn default_branch_follows_origin() {
        let base =
            std::env::temp_dir().join(format!("multicoder-git-origin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let bare = base.join("bare.git");
        let repo = base.join("repo");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        // A bare repository stands in for origin.
        git(&bare, &["init", "--bare", "-b", "main"]).unwrap();
        git(&repo, &["init", "-b", "main"]).unwrap();
        commit(&repo, "init");
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        git(&repo, &["push", "origin", "main"]).unwrap();
        git(&repo, &["fetch", "origin"]).unwrap();
        // A clone records origin/HEAD; stand in for it the same way.
        git(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        )
        .unwrap();
        assert_eq!(default_branch(&repo).unwrap(), "origin/main");

        // Without origin/HEAD the probe finds the remote branch anyway.
        git(&repo, &["symbolic-ref", "-d", "refs/remotes/origin/HEAD"]).unwrap();
        assert_eq!(default_branch(&repo).unwrap(), "origin/main");

        std::fs::remove_dir_all(&base).ok();
    }
}
