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

    /// A throwaway repository with one empty commit on `main`, so the
    /// wrappers have something real to operate on.
    fn temp_repo(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("multicoder-git-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-b", "main"]).unwrap();
        git(
            &dir,
            &[
                "-c",
                "user.name=multicoder",
                "-c",
                "user.email=multicoder@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
        )
        .unwrap();
        dir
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
        git(
            &repo,
            &[
                "-c",
                "user.name=multicoder",
                "-c",
                "user.email=multicoder@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
        )
        .unwrap();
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
