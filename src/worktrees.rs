//! The worktrees Night Porter made: list them, remove one (into a trash you can undo for a
//! week), bring one back. Removing keeps the branch's commits and any uncommitted changes under
//! a ref in the clone (`refs/nightporter/trash/…`), so a restore gets your work back; ignored
//! files (`node_modules`, `.ddev` state) aren't kept.

use crate::config::Config;
use crate::paths::Paths;
use crate::state::{Db, Job};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

/// How long a removed worktree can be restored.
// ponytail: a fixed week; make it a setting if someone needs longer.
pub const KEEP_SECS: i64 = 7 * 86400;

pub struct Wt {
    /// The newest job that used this worktree.
    pub job: Job,
    pub path: PathBuf,
    /// Removed: when, and the ref holding its work.
    pub trashed: Option<(i64, String)>,
}

impl Wt {
    /// One line for `nightporter worktrees`.
    pub fn line(&self) -> String {
        let c = self.cells();
        format!("{}{:<30} {}{}{}", c.id, c.place, c.state, c.date, c.path)
    }

    /// The parts of [`Wt::line`], padded, for the TUI to colour.
    pub fn cells(&self) -> WtCells {
        let day = |t: i64| crate::state::local_time(t, "%m-%d %H:%M");
        let (state, date) = if let Some((at, _)) = &self.trashed {
            ("KEPT ".to_string(), format!("{:<40} ", format!("{}, restorable until {}", day(*at), day(at + KEEP_SECS))))
        } else {
            let used = self.path.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
            ("last changed ".to_string(), format!("{:<32} ", used.map(|d| day(d.as_secs().cast_signed())).unwrap_or_default()))
        };
        WtCells { id: format!("#{:<4} ", self.job.id), place: self.job.place(), state, date, path: self.path.display().to_string() }
    }
}

pub struct WtCells {
    pub id: String,
    /// Not padded: the caller lines it up.
    pub place: String,
    /// `KEPT ` (removed, restorable) or `last changed `.
    pub state: String,
    pub date: String,
    pub path: String,
}

/// Every worktree that's still there, then every removed one that can still be restored, newest
/// first. One `git for-each-ref` per clone.
pub async fn list(db: &Db) -> Result<Vec<Wt>> {
    let jobs = db.recent_jobs(10_000)?;
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<Wt> = jobs
        .iter()
        .filter(|j| !j.worktree.is_empty() && seen.insert(j.worktree.clone()) && Path::new(&j.worktree).is_dir())
        .map(|j| Wt { job: j.clone(), path: j.worktree.clone().into(), trashed: None })
        .collect();
    let clones: std::collections::BTreeSet<&str> = jobs.iter().map(|j| j.meta.clone.as_str()).filter(|c| !c.is_empty()).collect();
    let mut trashed = vec![];
    for c in clones {
        for (r, slug, at) in crate::git::trash_refs(Path::new(c)).await.unwrap_or_default() {
            // The newest job in this clone on that branch.
            if let Some(j) = jobs.iter().find(|j| j.meta.clone == c && j.branch.replace('/', "-") == slug) {
                trashed.push(Wt { job: j.clone(), path: j.worktree.clone().into(), trashed: Some((at, r)) });
            }
        }
    }
    trashed.sort_by_key(|w| std::cmp::Reverse(w.trashed.as_ref().map(|t| t.0)));
    out.extend(trashed);
    Ok(out)
}

/// Lock file sibling next to a worktree directory (outside the worktree so git never sees it).
pub fn lock_path(wt: &Path) -> PathBuf {
    let mut os = wt.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

/// A held worktree lock. Unlocks explicitly on drop: closing the file isn't enough while a child
/// process forked at the wrong moment still has a copy of it.
pub struct WtLock(std::fs::File);

impl Drop for WtLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Try to take a cross-process exclusive lock on a worktree. Returns `Ok(None)` if another job or
/// process holds it right now.
pub fn try_lock(wt: &Path) -> Result<Option<WtLock>> {
    let path = lock_path(wt);
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(WtLock(f))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Remove the worktree of job `id` (it stays restorable for a week). Returns a message.
pub async fn remove(paths: &Paths, cfg: &Config, db: &Db, id: i64) -> Result<String> {
    let j = db.job(id)?.with_context(|| format!("no job {id}"))?;
    if j.worktree.is_empty() || !Path::new(&j.worktree).is_dir() {
        bail!("job {id} has no worktree left");
    }
    let wt = Path::new(&j.worktree);
    let wt_lock =
        try_lock(wt)?.with_context(|| format!("a job on {} is using its worktree right now; try again once it finishes", j.place()))?;
    if db.pr_busy(&j.repo, j.target, j.number)? {
        bail!("a job on {} is queued, running or waiting for you: finish or dismiss it first", j.place());
    }
    let kept = crate::job::remove(paths, cfg, &j).await?;
    drop(wt_lock);
    let _ = std::fs::remove_file(lock_path(wt));
    Ok(match kept {
        Some(_) => format!("removed {} (u or `nightporter worktrees restore {id}` brings it back for 7 days)", j.worktree),
        None => format!("removed {} (its .git had been changed, so nothing could be kept)", j.worktree),
    })
}

/// Bring back a kept version of job `id`'s worktree: `which` (a trash ref), or the newest. If the
/// worktree exists again, it goes to the trash first, so this is a swap you can undo.
pub async fn restore(db: &Db, id: i64, which: Option<&str>) -> Result<String> {
    let j = db.job(id)?.with_context(|| format!("no job {id}"))?;
    let wt = Path::new(&j.worktree);
    let _wt_lock =
        try_lock(wt)?.with_context(|| format!("a job on {} is using its worktree right now; try again once it finishes", j.place()))?;
    if db.pr_busy(&j.repo, j.target, j.number)? {
        bail!("a job on {} is queued or running: it would reset the worktree", j.place());
    }
    let clone = Path::new(&j.meta.clone);
    let slug = j.branch.replace('/', "-");
    let refs = crate::git::trash_refs(clone).await?;
    let (r, ..) = refs
        .iter()
        .filter(|(r, s, _)| *s == slug && which.is_none_or(|w| w == r))
        .max_by_key(|t| t.2)
        .with_context(|| format!("nothing kept to restore for job {id}"))?;
    let mut swapped = false;
    if wt.exists() {
        // Keep what's there now, then make room. Env cleanup isn't run: it's the same place.
        if crate::git::trash(clone, wt, &j.branch, crate::state::now()).await?.is_none() {
            bail!("{} can't be kept (its .git was changed); remove it first", j.worktree);
        }
        crate::git::remove_worktree(clone, wt, &j.branch).await?;
        swapped = true;
    }
    crate::git::restore(clone, wt, &j.branch, r).await?;
    Ok(if swapped {
        format!("restored {} (what was there is kept too: u on it swaps back)", j.worktree)
    } else {
        format!("restored {}", j.worktree)
    })
}

/// Run an async worktree action from sync code (the TUI).
pub fn block<T>(f: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, cmd: &str) {
        let ok = std::process::Command::new("sh").args(["-c", cmd]).current_dir(dir).status().unwrap().success();
        assert!(ok, "{cmd}");
    }

    #[tokio::test]
    async fn remove_then_restore_keeps_commits_and_uncommitted_changes() {
        let d = tempfile::tempdir().unwrap();
        let clone = d.path().join("clone");
        std::fs::create_dir(&clone).unwrap();
        crate::git::tests::repo(&clone);
        let wt = d.path().join("wt/pr-1");
        let url = clone.to_string_lossy().to_string();
        crate::git::prepare_worktree(&clone, &wt, &url, "refs/heads/main", "nightporter/pr-1").await.unwrap();
        // A local commit (suggest level) plus edits from a handoff, one of them a new file.
        sh(&wt, "echo fix > a.txt && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qam fix");
        sh(&wt, "echo wip >> a.txt && echo new > b.txt");

        let r = crate::git::trash(&clone, &wt, "nightporter/pr-1", 100).await.unwrap().unwrap();
        crate::git::remove_worktree(&clone, &wt, "nightporter/pr-1").await.unwrap();
        assert!(!wt.exists());
        let refs = crate::git::trash_refs(&clone).await.unwrap();
        assert_eq!(refs, vec![(r.clone(), "nightporter-pr-1".into(), 100)]);

        crate::git::restore(&clone, &wt, "nightporter/pr-1", &r).await.unwrap();
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "fix\nwip\n");
        assert_eq!(std::fs::read_to_string(wt.join("b.txt")).unwrap(), "new\n");
        // The local commit is back as a commit, the edits as uncommitted changes.
        let log = crate::git::git(&wt, &["log", "-1", "--format=%s"]).await.unwrap();
        assert_eq!(log, "fix");
        assert_ne!(crate::git::git(&wt, &["status", "--porcelain"]).await.unwrap(), "");
        assert_eq!(crate::git::trash_refs(&clone).await.unwrap(), vec![]);
        // Restoring over a worktree that exists again is refused.
        assert!(crate::git::restore(&clone, &wt, "nightporter/pr-1", &r).await.is_err());
    }

    /// A new job on the PR resets the worktree; your edits from a handoff are kept first, and
    /// restoring them swaps the job's version out (kept too).
    #[tokio::test]
    async fn a_reset_keeps_your_changes_and_restore_swaps() {
        let d = tempfile::tempdir().unwrap();
        let paths = crate::paths::Paths::at(&d.path().join("c"), &d.path().join("d"));
        paths.ensure().unwrap();
        let clone = d.path().join("clone");
        std::fs::create_dir(&clone).unwrap();
        crate::git::tests::repo(&clone);
        let wt = d.path().join("wt/pr-2");
        let url = clone.to_string_lossy().to_string();
        let b = "nightporter/pr-2";
        let (_, _, kept) = crate::git::prepare_worktree(&clone, &wt, &url, "refs/heads/main", b).await.unwrap();
        assert_eq!(kept, None, "a new worktree has nothing to keep");
        let (_, _, kept) = crate::git::prepare_worktree(&clone, &wt, &url, "refs/heads/main", b).await.unwrap();
        assert_eq!(kept, None, "a clean reset keeps nothing");
        sh(&wt, "echo mine > handoff.txt");
        let (_, _, kept) = crate::git::prepare_worktree(&clone, &wt, &url, "refs/heads/main", b).await.unwrap();
        assert!(kept.is_some() && !wt.join("handoff.txt").exists(), "kept, then reset");
        // A local commit (not on the fetched head) is kept too.
        sh(&wt, "echo c > c.txt && git add c.txt && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm local");
        let (_, _, kept2) = crate::git::prepare_worktree(&clone, &wt, &url, "refs/heads/main", b).await.unwrap();
        assert!(kept2.is_some() && kept2 != kept);

        let mut db = Db::open(&paths.db()).unwrap();
        let repo = crate::forge::RepoId::new(crate::forge::ForgeKind::GitHub, "github.com", "o/r");
        let id = db.create_job(&repo, crate::forge::Target::Pr, 2, "my_prs", "draft", &[]).unwrap();
        let mut j = db.job(id).unwrap().unwrap();
        j.status = crate::state::JobStatus::Done;
        j.worktree = wt.to_string_lossy().into();
        j.branch = b.into();
        j.meta.clone = clone.to_string_lossy().into();
        db.seed_job(&j).unwrap();
        let all = list(&db).await.unwrap();
        assert_eq!(all.len(), 3, "the live worktree and two kept versions");
        assert!(all[1].line().contains("KEPT"));

        // Swap in the first kept version (the handoff edit), with the worktree still there.
        let msg = restore(&db, id, kept.as_deref()).await.unwrap();
        assert!(msg.contains("swaps back"), "{msg}");
        assert_eq!(std::fs::read_to_string(wt.join("handoff.txt")).unwrap(), "mine\n");
        assert_eq!(list(&db).await.unwrap().len(), 3, "the version swapped out is kept");

        // Holding the cross-process worktree lock blocks concurrent remove and restore.
        let lock = try_lock(&wt).unwrap().expect("free lock");
        assert!(try_lock(&wt).unwrap().is_none(), "second lock must not succeed");
        let err = restore(&db, id, None).await.unwrap_err().to_string();
        assert!(err.contains("using its worktree"), "{err}");
        drop(lock);
        let lock = try_lock(&wt).unwrap().expect("lock released on drop");
        // What a forked child would hold.
        let copy = lock.0.try_clone().unwrap();
        drop(lock);
        assert!(try_lock(&wt).unwrap().is_some(), "released even while a copy is open");
        drop(copy);
    }
}
