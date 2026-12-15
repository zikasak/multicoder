//! Removing a conversation's worktree from disk. The stored path is treated
//! as untrusted: only folders strictly inside the app's worktrees root are
//! ever removed, and never one that is, or contains, a project folder.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The root every worktree checkout lives under.
pub fn root() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("/"))
        .join(".multicoder/worktrees")
}

/// A worktree to remove, with the project it belongs to.
pub struct Removal {
    pub project: PathBuf,
    pub worktree: PathBuf,
}

/// Removes worktrees on a background thread: a checkout can hold a large
/// build folder, and the main thread must never wait on disk or git.
/// `projects` are every open project folder, none of which may be touched.
pub fn remove_in_background(removals: Vec<Removal>, projects: Vec<PathBuf>) {
    if removals.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let root = root();
        for removal in removals {
            if let Err(err) = remove(&removal, &root, &projects) {
                eprintln!(
                    "worktree: cannot remove {}: {err}",
                    removal.worktree.display()
                );
            }
        }
    });
}

/// The canonical worktree folder if it may be deleted, `Ok(None)` when it
/// doesn't exist, or an error saying why it must be left alone.
fn removable(
    worktree: &Path,
    root: &Path,
    projects: &[PathBuf],
) -> Result<Option<PathBuf>, String> {
    let Ok(worktree) = worktree.canonicalize() else {
        return Ok(None);
    };
    let root = root
        .canonicalize()
        .map_err(|err| format!("worktrees root unavailable: {err}"))?;
    if worktree == root || !worktree.starts_with(&root) {
        return Err("outside the worktrees folder".into());
    }
    for project in projects {
        let project = project.canonicalize().unwrap_or_else(|_| project.clone());
        if project.starts_with(&worktree) {
            return Err(format!("contains project {}", project.display()));
        }
    }
    if worktree.join(".git").is_dir() {
        return Err("holds a repository of its own, not a worktree".into());
    }
    Ok(Some(worktree))
}

fn remove(removal: &Removal, root: &Path, projects: &[PathBuf]) -> Result<(), String> {
    let mut protected = projects.to_vec();
    protected.push(removal.project.clone());
    let Some(worktree) = removable(&removal.worktree, root, &protected)? else {
        return Ok(());
    };
    let git = |args: &[&std::ffi::OsStr]| {
        Command::new("git")
            .arg("-C")
            .arg(&removal.project)
            .args(args)
            .output()
            .is_ok_and(|output| output.status.success())
    };
    // git's own removal also unregisters the worktree, so its branch is not
    // left checked out. A registered worktree git can't remove is left for
    // the user rather than deleted behind git's back.
    let removed = git(&[
        "worktree".as_ref(),
        "remove".as_ref(),
        "--force".as_ref(),
        worktree.as_os_str(),
    ]);
    if removed {
        return Ok(());
    }
    if worktree.join(".git").is_file() {
        return Err("git worktree remove failed".into());
    }
    // A folder git never registered: nothing for git to clean up.
    std::fs::remove_dir_all(&worktree).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("multicoder-worktree-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("worktrees")).unwrap();
        dir
    }

    #[test]
    fn removes_only_folders_inside_the_root() {
        let base = temp_root("inside");
        let root = base.join("worktrees");
        let project = base.join("project");
        let worktree = root.join("project/conversation-1");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join("file.txt"), "x").unwrap();

        let removal = Removal {
            project: project.clone(),
            worktree: worktree.clone(),
        };
        remove(&removal, &root, std::slice::from_ref(&project)).unwrap();
        assert!(!worktree.exists());
        assert!(project.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn removes_a_git_worktree_and_unregisters_it() {
        let base = temp_root("git");
        let root = base.join("worktrees");
        let project = base.join("project");
        let worktree = root.join("project/conversation-1");
        std::fs::create_dir_all(&project).unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&project)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);
        git(&["worktree", "add", "-q", "-b", "conversation-1"]
            .into_iter()
            .chain([worktree.to_str().unwrap()])
            .collect::<Vec<_>>());
        std::fs::write(worktree.join("dirty.txt"), "uncommitted").unwrap();

        let removal = Removal {
            project: project.clone(),
            worktree: worktree.clone(),
        };
        remove(&removal, &root, std::slice::from_ref(&project)).unwrap();
        assert!(!worktree.exists());
        assert!(project.join(".git").is_dir());
        let list = Command::new("git")
            .arg("-C")
            .arg(&project)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        let list = String::from_utf8_lossy(&list.stdout);
        assert!(!list.contains("conversation-1"), "{list}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn refuses_project_folders_and_paths_outside_the_root() {
        let base = temp_root("refuse");
        let root = base.join("worktrees");
        let project = base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let projects = vec![project.clone()];

        // The project itself, the root, and an escape through `..`.
        assert!(removable(&project, &root, &projects).is_err());

        // The removal's own project is protected even when the caller
        // forgot to list it.
        let inside = root.join("inside");
        std::fs::create_dir_all(&inside).unwrap();
        let removal = Removal {
            project: inside.clone(),
            worktree: inside.clone(),
        };
        assert!(remove(&removal, &root, &[]).is_err());
        assert!(inside.exists());
        assert!(removable(&root, &root, &projects).is_err());
        assert!(removable(&root.join("../project"), &root, &projects).is_err());

        // A project opened from inside the root is never removed, nor is
        // any folder holding it.
        let nested = root.join("nested/project");
        std::fs::create_dir_all(&nested).unwrap();
        let projects = vec![project.clone(), nested.clone()];
        assert!(removable(&nested, &root, &projects).is_err());
        assert!(removable(&root.join("nested"), &root, &projects).is_err());

        // A folder with a repository of its own is not a worktree.
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        assert!(removable(&repo, &root, &projects).is_err());

        // A symlink inside the root resolves to where it points.
        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink(&project, &link).unwrap();
            assert!(removable(&link, &root, &projects).is_err());
        }

        // A mocked worktree that was never created is simply skipped.
        assert_eq!(removable(&root.join("missing"), &root, &projects), Ok(None));
        assert!(project.exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
