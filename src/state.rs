//! SQLite state shared by the daemon and any number of TUIs (WAL mode).

use crate::forge::{Event, RepoId, Target};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

pub struct Db(pub Connection);

/// Where an event is in its life. Intake files it as `pending`, `inbox` or `dropped`; after that
/// the only moves are [`Disposition::can_become`]'s (a job finding an event on the PR itself,
/// [`Db::take_event`], takes it whatever it was):
///
/// ```text
/// inbox ──allow──▶ pending ──job──▶ taken ──requeue──▶ pending
///   │ ▲              │
/// ignore/deny  unignore   cap reached
///   ▼ │              ▼
/// dropped ◀──────────┘
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// Trusted; will be batched into a job.
    Pending,
    /// Untrusted author; waits in the inbox.
    Inbox,
    /// Taken by a job.
    Taken,
    /// Ignored (filtered, denied or dismissed). Kept for history.
    Dropped,
}

impl Disposition {
    pub fn can_become(self, to: Disposition) -> bool {
        use Disposition::{Dropped, Inbox, Pending, Taken};
        matches!((self, to), (Inbox, Pending | Dropped) | (Dropped, Inbox) | (Pending, Taken | Dropped) | (Taken, Pending))
    }
}

/// A job's lifecycle. [`JobStatus::can_become`] is the whole table; [`Db::transition`] and
/// [`Db::update_job`] refuse anything else, so a TUI and the daemon racing on one job can't
/// overwrite each other (the loser gets "changed state; reload").
///
/// ```text
///            ┌──────────▶ rejected ◀───────── (any waiting state)
///            │
/// queued ──▶ running ──┬──▶ done | failed
///   ▲                  ├──▶ awaiting_run_approval ──approve──▶ queued
///   │                  ├──▶ awaiting_approval ──approve──▶ approved ──▶ done | failed
///   └──────────── awaiting_approval ──amend──▶ queued (your worktree edits, checked again)
///   └──────────── awaiting_approval ──approve a plan──▶ queued (builds with the plan)
///   │                  ├──▶ approved (auto, clean checks)
///   │                  └──▶ ready (suggest) ──approve──▶ done
///   └─ a daemon error before running ──▶ failed
///
/// any settled state ──dismiss──▶ dismissed ──restore──▶ the state it came from
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    /// Waiting for the user to approve push/post (draft or escalated).
    AwaitingApproval,
    /// Approved in the TUI; the daemon will push/post.
    Approved,
    /// `suggest` level: result ready for the user to copy.
    Ready,
    /// Needs the user's OK to run untrusted code (env setup / tests).
    AwaitingRunApproval,
    Done,
    Failed,
    Rejected,
    /// Put away without acting (nothing pushed or posted). Undo with restore.
    Dismissed,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::AwaitingApproval => "awaiting_approval",
            JobStatus::Approved => "approved",
            JobStatus::Ready => "ready",
            JobStatus::AwaitingRunApproval => "awaiting_run_approval",
            JobStatus::Done => "done",
            JobStatus::Failed => "failed",
            JobStatus::Rejected => "rejected",
            JobStatus::Dismissed => "dismissed",
        }
    }
    pub fn parse(s: &str) -> Self {
        serde_json::from_value(serde_json::Value::String(s.into())).unwrap_or(JobStatus::Failed)
    }
    /// Human label for the TUI (never colour-only).
    pub fn label(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::AwaitingApproval => "NEEDS APPROVAL",
            JobStatus::Approved => "approved, pushing",
            JobStatus::Ready => "ready to copy",
            JobStatus::AwaitingRunApproval => "NEEDS RUN APPROVAL",
            JobStatus::Done => "done",
            JobStatus::Failed => "FAILED",
            JobStatus::Rejected => "rejected",
            JobStatus::Dismissed => "dismissed",
        }
    }
    pub const ALL: [JobStatus; 10] = [
        JobStatus::Queued,
        JobStatus::Running,
        JobStatus::AwaitingApproval,
        JobStatus::Approved,
        JobStatus::Ready,
        JobStatus::AwaitingRunApproval,
        JobStatus::Done,
        JobStatus::Failed,
        JobStatus::Rejected,
        JobStatus::Dismissed,
    ];
    /// Waiting for a decision from you.
    pub fn needs_user(self) -> bool {
        matches!(self, JobStatus::AwaitingApproval | JobStatus::AwaitingRunApproval | JobStatus::Ready)
    }
    /// The daemon owns it: queued, running or delivering. You can't change it (reject a queued one).
    pub fn is_active(self) -> bool {
        matches!(self, JobStatus::Queued | JobStatus::Running | JobStatus::Approved)
    }
    /// Blocks a new job on the same PR (one job per PR at a time). A `ready` suggestion doesn't:
    /// it never touches the PR.
    pub fn holds_pr(self) -> bool {
        (self.is_active() || self.needs_user()) && self != JobStatus::Ready
    }
    /// The whole transition table (see the diagram on [`JobStatus`]).
    pub fn can_become(self, to: JobStatus) -> bool {
        use JobStatus::{Approved, AwaitingApproval, AwaitingRunApproval, Dismissed, Done, Failed, Queued, Ready, Rejected, Running};
        match (self, to) {
            (Queued, Running | Rejected | Failed)
            | (Running, Done | Failed | AwaitingRunApproval | AwaitingApproval | Approved | Ready)
            | (AwaitingRunApproval, Queued)
            | (AwaitingApproval, Approved | Queued)
            | (Approved, Done | Failed)
            | (Ready, Done)
            | (AwaitingRunApproval | AwaitingApproval | Ready, Rejected) => true,
            (from, Dismissed) => !from.is_active() && from != Dismissed,
            (Dismissed, back) => !back.is_active() && back != Dismissed,
            _ => false,
        }
    }
    /// Reject: a queued job or one waiting for you. (A dismissed job only restores to `rejected`.)
    pub fn can_reject(self) -> bool {
        self == JobStatus::Queued || self.needs_user()
    }
    /// What you can do with a job in this state, as `nightporter <action> <id>` (and the TUI keys).
    pub fn actions(self) -> Vec<&'static str> {
        let mut a = Vec::new();
        if self.needs_user() {
            a.push("approve");
        }
        if self.can_reject() {
            a.push("reject");
        }
        if self.can_become(JobStatus::Dismissed) {
            a.push("dismiss");
        }
        if self == JobStatus::Dismissed {
            a.push("restore");
        }
        if !self.is_active() {
            a.push("retry"); // a job waiting for you is rejected first
        }
        if !matches!(self, JobStatus::Running | JobStatus::Approved) {
            a.push("run");
        }
        if self.is_active() {
            a.push("cancel");
        }
        if !self.is_active() && !self.needs_user() {
            a.push("purge");
        }
        a
    }
    /// `'a','b'` of every status matching `f`, for SQL `IN (...)` (built from constants only).
    fn sql(f: impl Fn(JobStatus) -> bool) -> String {
        Self::ALL.into_iter().filter(|s| f(*s)).map(|s| format!("'{}'", s.as_str())).collect::<Vec<_>>().join(",")
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    pub ok: bool,
    /// Blocking checks can't be approved past; only escalations can.
    pub blocking: bool,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: i64,
    pub repo: RepoId,
    pub target: Target,
    pub number: u64,
    pub mode: String,
    pub level: String,
    pub status: JobStatus,
    pub attempt: u32,
    pub created_at: i64,
    pub updated_at: i64,
    pub branch: String,
    pub head_before: String,
    pub head_after: String,
    pub summary: String,
    pub diff: String,
    pub replies: Vec<crate::forge::Reply>,
    pub checks: Vec<CheckResult>,
    pub error: String,
    pub worktree: String,
    pub meta: JobMeta,
}

/// `repo#n`, or `repo ABC-123` for a Jira issue: never a Jira job's internal number.
pub fn place(repo: &RepoId, n: u64, jira: Option<&crate::jira::JiraRef>) -> String {
    jira.map_or_else(|| format!("{repo}#{n}"), |r| format!("{repo} {}", r.key))
}

impl Job {
    /// What it works on, for people: `o/r#12`, or `o/r ABC-123` for a Jira issue.
    pub fn place(&self) -> String {
        place(&self.repo, self.number, self.meta.jira.as_ref())
    }
    /// Its PR/issue in the browser (the Jira issue for a Jira job).
    pub fn url(&self) -> String {
        self.meta.jira.as_ref().map_or_else(|| crate::notify::web_url(&self.repo, self.target, self.number), crate::jira::JiraRef::url)
    }
    /// Someone else's code you haven't approved running at this head: nothing of yours (agent
    /// commands, env hooks, a take-over) may run on it.
    pub fn unapproved_code(&self) -> bool {
        self.meta.untrusted_code && !(self.meta.run_approved && self.meta.run_approved_head == self.head_before)
    }

    /// The replies as one text, without footers: what `nightporter learn` compares.
    pub fn reply_text(&self) -> String {
        self.replies.iter().map(|r| crate::prompts::unsign(&r.body)).collect::<Vec<_>>().join("\n\n---\n\n")
    }
}

/// Extra per-job data needed to deliver after approval.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)] // stored JSON, one flag per fact
pub struct JobMeta {
    /// A `Target::Jira` job's issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jira: Option<crate::jira::JiraRef>,
    #[serde(default)]
    pub push_url: String,
    #[serde(default)]
    pub push_ref: String,
    #[serde(default)]
    pub base: String,
    #[serde(default)]
    pub verb: Option<crate::forge::Verb>,
    #[serde(default)]
    pub clone: String,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub run_approved: bool,
    /// The head SHA the run approval is for; any other head needs a new approval.
    #[serde(default)]
    pub run_approved_head: String,
    #[serde(default)]
    pub untrusted_code: bool,
    #[serde(default)]
    pub build_files: Vec<String>,
    #[serde(default)]
    pub pr_url: String,
    /// The PR/MR or issue title, for notifications.
    #[serde(default)]
    pub title: String,
    /// Indexes of replies already posted (delivery can be retried without double-posting).
    #[serde(default)]
    pub posted: Vec<usize>,
    /// The PR/MR author (reviews of your own PR can't approve or request changes).
    #[serde(default)]
    pub pr_author: String,
    /// A review job's first reply is posted as a review with this outcome (already checked
    /// against `review_verdicts`).
    #[serde(default)]
    pub review: Option<crate::forge::ReviewVerdict>,
    /// Queued by `amend`: the next run commits your worktree edits and checks them, no agent.
    #[serde(default)]
    pub amend: bool,
    /// The status a dismissed job had, so restore can put it back.
    #[serde(default)]
    pub dismissed_from: Option<JobStatus>,
    /// What kind of job ran, with which agent and model (for `nightporter stats`).
    #[serde(default)]
    pub kind: Option<crate::config::JobKind>,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub model: String,
    /// What the agent first wrote (its replies, its plan), kept the first time you edit it: what
    /// `nightporter learn` compares your edit with.
    #[serde(default)]
    pub drafted: String,
    #[serde(default)]
    pub drafted_plan: String,
    /// What you changed with `amend` (capped).
    #[serde(default)]
    pub amend_diff: String,
    /// Someone you don't trust shaped this job: an event let in once from the inbox, a
    /// maintainer request on someone else's issue or PR, or CI output. Never learned from.
    #[serde(default)]
    pub untrusted_input: bool,
    #[serde(default)]
    pub took_over: bool,
    #[serde(default)]
    pub retried: bool,
    /// `nightporter run`: goes before other queued jobs, past the repo's own concurrency.
    #[serde(default)]
    pub front: bool,
    /// A retry that rebuilds an issue's branch from the base instead of continuing it.
    #[serde(default)]
    pub fresh: bool,
    /// For a `fresh` rebuild: the branch head it replaces, so the force-push only overwrites that.
    #[serde(default)]
    pub lease: String,
    /// `plan_first`: the plan, written by the agent and maybe edited by you. While `planning`, the
    /// job waits for you to approve it; after that, the build follows it.
    #[serde(default)]
    pub plan: String,
    #[serde(default)]
    pub planning: bool,
    /// A learn job: the proposed prompt file and where it goes; `baseline` is what the diff is
    /// against, `prompt_before` the file as it was (approving refuses if it changed since); and
    /// the jobs it read.
    #[serde(default)]
    pub proposal: String,
    #[serde(default)]
    pub prompt_path: String,
    #[serde(default)]
    pub baseline: String,
    #[serde(default)]
    pub prompt_before: Option<String>,
    #[serde(default)]
    pub learned_from: Vec<i64>,
    /// An approved learn job read this fix: it doesn't count again.
    #[serde(default)]
    pub learned: bool,
}

/// The inbox reason of an event you let in once (`nightporter inbox allow-once`).
pub const ALLOWED_ONCE: &str = "allowed once";

/// A unix time as local wall-clock text for display (`strftime` format).
pub fn local_time(t: i64, fmt: &str) -> String {
    jiff::Timestamp::from_second(t).map(|t| t.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime(fmt).to_string()).unwrap_or_default()
}

pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let c = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        Self::init(c)
    }

    #[cfg(test)]
    pub fn memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(c: Connection) -> Result<Self> {
        c.busy_timeout(std::time::Duration::from_secs(5))?;
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS events(
               id TEXT PRIMARY KEY, repo TEXT NOT NULL, target TEXT NOT NULL, number INTEGER NOT NULL,
               author TEXT NOT NULL, disposition TEXT NOT NULL, reason TEXT NOT NULL DEFAULT '',
               job_id INTEGER, seen_at INTEGER NOT NULL, json TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS events_pending ON events(disposition, repo, number);
             CREATE TABLE IF NOT EXISTS jobs(
               id INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL, target TEXT NOT NULL,
               number INTEGER NOT NULL, mode TEXT NOT NULL, level TEXT NOT NULL, status TEXT NOT NULL,
               attempt INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
               branch TEXT NOT NULL DEFAULT '', head_before TEXT NOT NULL DEFAULT '',
               head_after TEXT NOT NULL DEFAULT '', summary TEXT NOT NULL DEFAULT '',
               diff TEXT NOT NULL DEFAULT '', replies TEXT NOT NULL DEFAULT '[]',
               checks TEXT NOT NULL DEFAULT '[]', error TEXT NOT NULL DEFAULT '',
               worktree TEXT NOT NULL DEFAULT '', meta TEXT NOT NULL DEFAULT '{}');
             CREATE INDEX IF NOT EXISTS jobs_status ON jobs(status);
             CREATE INDEX IF NOT EXISTS jobs_pr ON jobs(repo, number);
             CREATE INDEX IF NOT EXISTS jobs_item ON jobs(repo, target, number);
             CREATE TABLE IF NOT EXISTS job_log(job_id INTEGER NOT NULL, ts INTEGER NOT NULL, line TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS job_log_job ON job_log(job_id);
             CREATE TABLE IF NOT EXISTS kv(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )?;
        Ok(Db(c))
    }

    // ---- kv ----
    pub fn get(&self, k: &str) -> Result<Option<String>> {
        Ok(self.0.query_row("SELECT v FROM kv WHERE k=?1", [k], |r| r.get(0)).optional()?)
    }
    pub fn set(&self, k: &str, v: &str) -> Result<()> {
        self.0.execute("INSERT INTO kv(k,v) VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v", [k, v])?;
        Ok(())
    }
    pub fn get_json<T: for<'de> Deserialize<'de> + Default>(&self, k: &str) -> Result<T> {
        Ok(self.get(k)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default())
    }
    pub fn set_json<T: Serialize>(&self, k: &str, v: &T) -> Result<()> {
        self.set(k, &serde_json::to_string(v)?)
    }

    // ---- events ----
    /// Insert if new. Returns false when the event was already seen.
    /// How many events from `author` on `repo` are waiting in the inbox.
    pub fn inbox_count(&self, repo: &RepoId, author: &str) -> Result<usize> {
        let n: i64 = self.0.query_row(
            "SELECT COUNT(*) FROM events WHERE disposition = 'inbox' AND repo = ?1 AND author = ?2 COLLATE NOCASE",
            params![repo.key(), author],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(n)?)
    }

    pub fn has_event(&self, id: &str) -> Result<bool> {
        Ok(self.0.query_row("SELECT 1 FROM events WHERE id = ?1", [id], |_| Ok(())).optional()?.is_some())
    }

    pub fn add_event(&self, e: &Event, d: Disposition, reason: &str) -> Result<bool> {
        let n = self.0.execute(
            "INSERT OR IGNORE INTO events(id,repo,target,number,author,disposition,reason,seen_at,json)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                e.id,
                e.repo.key(),
                enum_str(&e.target),
                // Forge PR/issue numbers are far below 2^63; stored as-is and read back with cast_unsigned.
                e.number.cast_signed(),
                e.author,
                enum_str(&d),
                reason,
                now(),
                serde_json::to_string(e)?
            ],
        )?;
        Ok(n == 1)
    }

    /// Move one event `from` → `to`. `false`: it wasn't in `from` (someone else moved it).
    pub fn move_event(&self, id: &str, from: Disposition, to: Disposition, reason: &str) -> Result<bool> {
        anyhow::ensure!(from.can_become(to), "bug: an event can't go from {from:?} to {to:?}");
        Ok(self.0.execute(
            "UPDATE events SET disposition=?3, reason=?4 WHERE id=?1 AND disposition=?2",
            params![id, enum_str(&from), enum_str(&to), reason],
        )? == 1)
    }

    /// Re-classify every inbox event by `author` (after "allow always" / "deny").
    /// `repo`: only that repo's events (a per-repo decision must not release other repos').
    pub fn set_author_disposition(&self, author: &str, repo: Option<&RepoId>, d: Disposition, reason: &str) -> Result<usize> {
        anyhow::ensure!(Disposition::Inbox.can_become(d), "bug: an inbox event can't become {d:?}");
        Ok(self.0.execute(
            "UPDATE events SET disposition=?2, reason=?3 WHERE disposition='inbox' AND author=?1 COLLATE NOCASE
               AND (?4 IS NULL OR repo=?4)",
            params![author, enum_str(&d), reason, repo.map(RepoId::key)],
        )?)
    }

    pub fn events_with(&self, d: Disposition) -> Result<Vec<(Event, i64)>> {
        self.events_where(d, "ORDER BY seen_at")
    }

    /// Inbox events you ignored (not those dropped by filters or a deny), newest first.
    pub fn ignored_events(&self) -> Result<Vec<(Event, i64)>> {
        self.events_where(Disposition::Dropped, "AND reason='ignored' ORDER BY seen_at DESC")
    }

    /// `tail`: a fixed SQL suffix (conditions and order), never user input.
    fn events_where(&self, d: Disposition, tail: &str) -> Result<Vec<(Event, i64)>> {
        let mut st = self.0.prepare(&format!("SELECT json, seen_at FROM events WHERE disposition=?1 {tail}"))?;
        let rows = st.query_map([enum_str(&d)], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (json, seen) = row?;
            out.push((serde_json::from_str(&json)?, seen));
        }
        Ok(out)
    }

    /// Put a job's events back in the queue (e.g. the branch moved under us).
    /// A re-queued CI-fix doesn't count as a new attempt: give the attempt back.
    pub fn requeue_events(&self, job_id: i64) -> Result<usize> {
        let evs = self.job_events(job_id)?;
        if let Some(e) = evs.iter().find(|e| e.trigger == crate::forge::Trigger::CiFailure) {
            let n = self.ci_attempts(&e.repo, e.target, e.number)?;
            self.set_ci_attempts(&e.repo, e.target, e.number, n.saturating_sub(1))?;
            // The attempt didn't happen: don't let its own failure stop it as "the same again".
            self.set_ci_failure(&e.repo, e.target, e.number, "")?;
        }
        Ok(self.0.execute("UPDATE events SET disposition='pending', job_id=NULL, seen_at=?2 WHERE job_id=?1", params![job_id, now()])?)
    }

    /// One of the job's events was let in once from the inbox.
    pub fn job_let_in(&self, job_id: i64) -> Result<bool> {
        Ok(self
            .0
            .query_row("SELECT EXISTS(SELECT 1 FROM events WHERE job_id=?1 AND reason=?2)", params![job_id, ALLOWED_ONCE], |r| r.get(0))?)
    }

    /// Mark fixes as read by an approved learn job (in place: the jobs may be changing meanwhile).
    pub fn mark_learned(&self, ids: &[i64]) -> Result<()> {
        for id in ids {
            self.0.execute("UPDATE jobs SET meta=json_set(meta, '$.learned', json('true')) WHERE id=?1", [id])?;
        }
        Ok(())
    }

    pub fn job_events(&self, job_id: i64) -> Result<Vec<Event>> {
        let mut st = self.0.prepare("SELECT json FROM events WHERE job_id=?1 ORDER BY seen_at")?;
        let rows = st.query_map([job_id], |r| r.get::<_, String>(0))?;
        rows.map(|j| Ok(serde_json::from_str(&j?)?)).collect()
    }

    /// Give a running job one more event, whatever happened to it before (never seen, dropped,
    /// still pending): the job found it on the PR itself.
    pub fn take_event(&self, job_id: i64, e: &Event) -> Result<()> {
        self.add_event(e, Disposition::Taken, "open review thread")?;
        self.0.execute("UPDATE events SET disposition='taken', job_id=?2 WHERE id=?1", params![e.id, job_id])?;
        Ok(())
    }

    // ---- jobs ----
    /// Create a job and atomically take the given pending events.
    pub fn create_job(&mut self, repo: &RepoId, target: Target, number: u64, mode: &str, level: &str, event_ids: &[String]) -> Result<i64> {
        let tx = self.0.transaction()?;
        let attempt: u32 = tx.query_row(
            &format!(
                "SELECT COUNT(*) FROM jobs WHERE repo=?1 AND target=?2 AND number=?3 AND status IN ('{}','{}') AND created_at > ?4",
                JobStatus::Failed.as_str(),
                JobStatus::Done.as_str()
            ),
            params![repo.key(), enum_str(&target), number.cast_signed(), now() - 86400],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO jobs(repo,target,number,mode,level,status,attempt,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,'queued',?6,?7,?7)",
            params![repo.key(), enum_str(&target), number.cast_signed(), mode, level, attempt + 1, now()],
        )?;
        let id = tx.last_insert_rowid();
        for e in event_ids {
            tx.execute("UPDATE events SET disposition='taken', job_id=?2 WHERE id=?1", params![e, id])?;
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn set_meta(&self, id: i64, meta: &JobMeta) -> Result<()> {
        self.0.execute("UPDATE jobs SET meta=?2 WHERE id=?1", params![id, serde_json::to_string(meta)?])?;
        Ok(())
    }

    /// Force a status, skipping the transition table: for seeding tests only.
    #[cfg(test)]
    pub fn set_status(&self, id: i64, s: JobStatus) -> Result<()> {
        self.0.execute("UPDATE jobs SET status=?2, updated_at=?3 WHERE id=?1", params![id, s.as_str(), now()])?;
        Ok(())
    }

    /// Transition only if the job is currently in `from` (prevents TUI/daemon races).
    pub fn transition(&self, id: i64, from: JobStatus, to: JobStatus) -> Result<bool> {
        anyhow::ensure!(from.can_become(to), "bug: a job can't go from {} to {}", from.as_str(), to.as_str());
        Ok(self.0.execute(
            "UPDATE jobs SET status=?3, updated_at=?4 WHERE id=?1 AND status=?2",
            params![id, from.as_str(), to.as_str(), now()],
        )? == 1)
    }

    /// Save `j`. Its status must be the stored one or a legal move from it
    /// ([`JobStatus::can_become`]); otherwise nothing is written and this fails with "changed
    /// state; reload" (the job moved under you, e.g. the daemon started it).
    pub fn update_job(&self, j: &Job) -> Result<()> {
        let from = JobStatus::sql(|s| s == j.status || s.can_become(j.status));
        let n = self.0.execute(
            &format!(
                "UPDATE jobs SET status=?2, level=?3, branch=?4, head_before=?5, head_after=?6, summary=?7, diff=?8,
             replies=?9, checks=?10, error=?11, worktree=?12, updated_at=?13, meta=?14 WHERE id=?1 AND status IN ({from})"
            ),
            params![
                j.id,
                j.status.as_str(),
                j.level,
                j.branch,
                j.head_before,
                j.head_after,
                j.summary,
                j.diff,
                serde_json::to_string(&j.replies)?,
                serde_json::to_string(&j.checks)?,
                j.error,
                j.worktree,
                now(),
                serde_json::to_string(&j.meta)?
            ],
        )?;
        if n == 0 {
            let now = self.job(j.id)?.map_or("gone", |k| k.status.as_str());
            bail!("job {} changed state (it is {now} now, can't become {}); reload", j.id, j.status.as_str());
        }
        Ok(())
    }

    /// Seed a job in any state, skipping the transition table: for tests only.
    #[cfg(test)]
    pub fn seed_job(&self, j: &Job) -> Result<()> {
        self.set_status(j.id, j.status)?;
        self.update_job(j)
    }

    /// Delete a job, its log, and the events it took. Permanent.
    pub fn purge_job(&mut self, id: i64) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute("DELETE FROM job_log WHERE job_id=?1", [id])?;
        tx.execute("DELETE FROM events WHERE job_id=?1", [id])?;
        tx.execute("DELETE FROM jobs WHERE id=?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    /// Fail a job the daemon still owns. `false`: it had already settled (done, waiting for
    /// you, ...), which an error afterwards mustn't overwrite.
    pub fn fail(&self, id: i64, err: &str) -> Result<bool> {
        let from = JobStatus::sql(|s| s.can_become(JobStatus::Failed));
        Ok(self.0.execute(
            &format!("UPDATE jobs SET status='failed', error=?2, updated_at=?3 WHERE id=?1 AND status IN ({from})"),
            params![id, err, now()],
        )? == 1)
    }

    pub fn job(&self, id: i64) -> Result<Option<Job>> {
        Ok(self.0.query_row(&format!("{JOB_SELECT} WHERE id=?1"), [id], row_job).optional()?)
    }

    pub fn jobs_with(&self, s: JobStatus) -> Result<Vec<Job>> {
        let mut st = self.0.prepare(&format!("{JOB_LIST} WHERE status=?1 ORDER BY id"))?;
        let rows = st.query_map([s.as_str()], row_job)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn recent_jobs(&self, limit: usize) -> Result<Vec<Job>> {
        let mut st = self.0.prepare(&format!("{JOB_LIST} ORDER BY id DESC LIMIT ?1"))?;
        let rows = st.query_map([i64::try_from(limit).unwrap_or(i64::MAX)], row_job)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The newest job on each PR/issue that a `/nightporter` command on the forge may act on:
    /// waiting for you, or updated since `since` (bounds the API calls per poll).
    pub fn command_jobs(&self, since: i64) -> Result<Vec<Job>> {
        let mut st = self.0.prepare(&format!(
            "{JOB_LIST} WHERE id IN (SELECT MAX(id) FROM jobs WHERE mode != 'learn' AND target != 'jira' GROUP BY repo, target, number)
               AND (status IN ({}) OR updated_at >= ?1
                    OR EXISTS(SELECT 1 FROM kv WHERE k = 'stopped:' || jobs.repo || '#' || jobs.target || ':' || jobs.number))
               ORDER BY id",
            JobStatus::sql(JobStatus::needs_user)
        ))?;
        let rows = st.query_map([since], row_job)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Save a job only if it is still exactly in `j.status` (an edit made while it waited must not
    /// land on a job that moved on meanwhile). Atomic at the SQL layer.
    pub fn update_waiting(&self, j: &Job) -> Result<()> {
        let n = self.0.execute(
            "UPDATE jobs SET level=?3, branch=?4, head_before=?5, head_after=?6, summary=?7, diff=?8,
             replies=?9, checks=?10, error=?11, worktree=?12, updated_at=?13, meta=?14
             WHERE id=?1 AND status=?2 AND COALESCE(json_extract(meta, '$.planning'), 0)=?15",
            params![
                j.id,
                j.status.as_str(),
                j.level,
                j.branch,
                j.head_before,
                j.head_after,
                j.summary,
                j.diff,
                serde_json::to_string(&j.replies)?,
                serde_json::to_string(&j.checks)?,
                j.error,
                j.worktree,
                now(),
                serde_json::to_string(&j.meta)?,
                i32::from(j.meta.planning),
            ],
        )?;
        anyhow::ensure!(n == 1, "job {} changed meanwhile; nothing saved", j.id);
        Ok(())
    }

    /// Any job on this PR or issue that isn't finished (one job per item at a time).
    pub fn pr_busy(&self, repo: &RepoId, target: Target, number: u64) -> Result<bool> {
        Ok(self.0.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE repo=?1 AND target=?2 AND number=?3 AND status IN ({}))",
                JobStatus::sql(JobStatus::holds_pr)
            ),
            params![repo.key(), enum_str(&target), number.cast_signed()],
            |r| r.get(0),
        )?)
    }

    /// What `repo`'s jobs created since `since` cost, as their agents reported it.
    pub fn cost_since(&self, repo: &RepoId, since: i64) -> Result<f64> {
        Ok(self.0.query_row(
            "SELECT COALESCE(SUM(json_extract(meta, '$.cost_usd')), 0.0) FROM jobs WHERE repo=?1 AND created_at >= ?2",
            params![repo.key(), since],
            |r| r.get(0),
        )?)
    }

    pub fn jobs_since(&self, since: i64) -> Result<u32> {
        Ok(self.0.query_row("SELECT COUNT(*) FROM jobs WHERE created_at >= ?1", [since], |r| r.get(0))?)
    }

    /// Consecutive CI-fix attempts on a PR/item. Reset when CI goes green (see the sweep).
    pub fn ci_attempts(&self, repo: &RepoId, target: Target, number: u64) -> Result<u32> {
        let key = format!("ci:{}#{}:{number}", repo.key(), enum_str(&target));
        let val = match self.get(&key)? {
            Some(v) => Some(v),
            None if target == Target::Pr => self.get(&format!("ci:{}#{number}", repo.key()))?,
            None => None,
        };
        Ok(val.and_then(|v| v.parse().ok()).unwrap_or(0))
    }
    pub fn set_ci_attempts(&self, repo: &RepoId, target: Target, number: u64, n: u32) -> Result<()> {
        if n == 0 {
            self.set_ci_failure(repo, target, number, "")?;
            if target == Target::Pr {
                self.del(&format!("ci:{}#{number}", repo.key()))?;
            }
        }
        self.set(&format!("ci:{}#{}:{number}", repo.key(), enum_str(&target)), &n.to_string())
    }
    /// The last CI failure a fix was tried on (see `daemon::ci_failure_key`); cleared on green.
    pub fn ci_failure(&self, repo: &RepoId, target: Target, number: u64) -> Result<String> {
        let key = format!("cifail:{}#{}:{number}", repo.key(), enum_str(&target));
        let val = match self.get(&key)? {
            Some(v) => Some(v),
            None if target == Target::Pr => self.get(&format!("cifail:{}#{number}", repo.key()))?,
            None => None,
        };
        Ok(val.unwrap_or_default())
    }
    pub fn set_ci_failure(&self, repo: &RepoId, target: Target, number: u64, key: &str) -> Result<()> {
        if key.is_empty() && target == Target::Pr {
            self.del(&format!("cifail:{}#{number}", repo.key()))?;
        }
        self.set(&format!("cifail:{}#{}:{number}", repo.key(), enum_str(&target)), key)
    }

    /// Jobs started by a review bot's comments on a PR/item. Never reset: a cap per item.
    pub fn bot_rounds(&self, repo: &RepoId, target: Target, number: u64) -> Result<u32> {
        let key = format!("bot:{}#{}:{number}", repo.key(), enum_str(&target));
        let val = match self.get(&key)? {
            Some(v) => Some(v),
            None if target == Target::Pr => self.get(&format!("bot:{}#{number}", repo.key()))?,
            None => None,
        };
        Ok(val.and_then(|v| v.parse().ok()).unwrap_or(0))
    }
    pub fn set_bot_rounds(&self, repo: &RepoId, target: Target, number: u64, n: u32) -> Result<()> {
        self.set(&format!("bot:{}#{}:{number}", repo.key(), enum_str(&target)), &n.to_string())
    }

    pub fn log(&self, job: i64, line: &str) -> Result<()> {
        self.0.execute("INSERT INTO job_log(job_id,ts,line) VALUES(?1,?2,?3)", params![job, now(), line])?;
        Ok(())
    }

    /// Every `kv` entry whose key starts with `prefix`: rest of key -> value.
    /// Uses an indexed range scan (`k >= prefix AND k < upper`) on the `kv` primary key.
    pub fn prefixed(&self, prefix: &str) -> Result<HashMap<String, String>> {
        let rows: Vec<(String, String)> = if let Some(upper) = prefix_upper_bound(prefix) {
            let mut st = self.0.prepare("SELECT k, v FROM kv WHERE k >= ?1 AND k < ?2")?;
            let x: Result<Vec<_>, _> = st.query_map(params![prefix, upper], |r| Ok((r.get(0)?, r.get(1)?)))?.collect();
            x?
        } else {
            let mut st = self.0.prepare("SELECT k, v FROM kv WHERE k >= ?1")?;
            let x: Result<Vec<_>, _> = st.query_map([prefix], |r| Ok((r.get(0)?, r.get(1)?)))?.collect();
            x?
        };
        Ok(rows.into_iter().filter_map(|(k, v)| Some((k.strip_prefix(prefix)?.to_string(), v))).collect())
    }

    /// Put a queued job first in line (`nightporter run`). Only that one field, and only while
    /// it's still queued, so a job the daemon just started keeps the meta it saved.
    pub fn set_front(&self, id: i64) -> Result<bool> {
        Ok(self.0.execute("UPDATE jobs SET meta=json_set(meta, '$.front', json('true')) WHERE id=?1 AND status='queued'", [id])? == 1)
    }

    pub fn del(&self, k: &str) -> Result<()> {
        self.0.execute("DELETE FROM kv WHERE k=?1", [k])?;
        Ok(())
    }

    /// What a running job is doing now, and since when. Kept in `kv` so no migration is needed.
    pub fn set_stage(&self, job: i64, stage: &str) -> Result<()> {
        self.set(&format!("stage:{job}"), &format!("{}\t{stage}", now()))
    }

    /// Every job's current stage: job id -> (stage, started at).
    pub fn stages(&self) -> Result<std::collections::HashMap<i64, (String, i64)>> {
        let mut st = self.0.prepare("SELECT substr(k, 7), v FROM kv WHERE k >= 'stage:' AND k < 'stage;'")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = std::collections::HashMap::new();
        for (id, v) in rows.flatten() {
            if let (Ok(id), Some((ts, stage))) = (id.parse(), v.split_once('\t')) {
                out.insert(id, (stage.to_string(), ts.parse().unwrap_or(0)));
            }
        }
        Ok(out)
    }

    /// The newest job on a PR or issue created at `since` or later.
    pub fn latest_job(&self, repo: &RepoId, target: Target, number: u64, since: i64) -> Result<Option<Job>> {
        let mut st =
            self.0.prepare(&format!("{JOB_LIST} WHERE repo=?1 AND target=?2 AND number=?3 AND created_at>=?4 ORDER BY id DESC LIMIT 1"))?;
        Ok(st.query_row(params![repo.key(), enum_str(&target), number.cast_signed(), since], row_job).optional()?)
    }

    pub fn job_log(&self, job: i64) -> Result<Vec<(i64, String)>> {
        let mut st = self.0.prepare("SELECT ts, line FROM job_log WHERE job_id=?1 ORDER BY rowid")?;
        let rows = st.query_map([job], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// On daemon start: anything left `running` died with the previous daemon.
    /// Amending jobs go back to `awaiting_approval` (preserving their earlier work); other
    /// `running` jobs are failed and their events re-queued.
    /// (`approved` jobs are simply delivered again; delivery is idempotent.)
    pub fn recover(&self) -> Result<usize> {
        let ts = now();
        let amended = self.0.execute(
            "UPDATE jobs SET status='awaiting_approval', meta=json_set(meta, '$.amend', json('false')), updated_at=?1
             WHERE status='running' AND COALESCE(json_extract(meta, '$.amend'), 0)=1",
            [ts],
        )?;
        let ids: Vec<i64> =
            self.0.prepare("SELECT id FROM jobs WHERE status='running'")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        for id in ids {
            self.requeue_events(id)?;
        }
        let failed = self.0.execute(
            "UPDATE jobs SET status='failed', error='daemon restarted while job was running; re-queued', updated_at=?1
             WHERE status='running'",
            [ts],
        )?;
        Ok(amended + failed)
    }

    pub fn prune(&self, retention_days: u32) -> Result<()> {
        let cutoff = now() - i64::from(retention_days) * 86400;
        self.0.execute("DELETE FROM job_log WHERE ts < ?1", [cutoff])?;
        let settled = JobStatus::sql(|s| !s.holds_pr());
        self.0.execute(&format!("DELETE FROM jobs WHERE updated_at < ?1 AND status IN ({settled})"), [cutoff])?;
        self.0.execute("DELETE FROM events WHERE seen_at < ?1 AND disposition IN ('taken','dropped','inbox')", [cutoff])?;
        let active = JobStatus::sql(JobStatus::is_active);
        self.0.execute(
            &format!(
                "DELETE FROM kv WHERE k >= 'stage:' AND k < 'stage;' AND CAST(substr(k, 7) AS INTEGER) NOT IN (SELECT id FROM jobs WHERE status IN ({active}))"
            ),
            [],
        )?;
        Ok(())
    }
}

/// Exclusive UTF-8 lexicographical upper bound for all keys starting with `prefix`.
fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(c) = chars.pop() {
        let mut next = u32::from(c) + 1;
        if (0xD800..=0xDFFF).contains(&next) {
            next = 0xE000;
        }
        if let Some(nc) = char::from_u32(next) {
            chars.push(nc);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

const JOB_SELECT: &str = "SELECT id, repo, target, number, mode, level, status, attempt, created_at, updated_at,
  branch, head_before, head_after, summary, diff, replies, checks, error, worktree, meta FROM jobs";
/// Same columns without the diff (can be megabytes). For lists only: never pass a job loaded
/// this way to `update_job`, it would clear the stored diff.
const JOB_LIST: &str = "SELECT id, repo, target, number, mode, level, status, attempt, created_at, updated_at,
  branch, head_before, head_after, summary, '' AS diff, replies, checks, error, worktree, meta FROM jobs";

fn row_job(r: &rusqlite::Row) -> rusqlite::Result<Job> {
    let repo: String = r.get(1)?;
    let target: String = r.get(2)?;
    Ok(Job {
        id: r.get(0)?,
        repo: RepoId::parse_key(&repo).ok_or(rusqlite::Error::InvalidQuery)?,
        target: match target.as_str() {
            "issue" => Target::Issue,
            "jira" => Target::Jira,
            _ => Target::Pr,
        },
        // Written with cast_signed: the bit-exact inverse.
        number: r.get::<_, i64>(3)?.cast_unsigned(),
        mode: r.get(4)?,
        level: r.get(5)?,
        status: JobStatus::parse(&r.get::<_, String>(6)?),
        attempt: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
        branch: r.get(10)?,
        head_before: r.get(11)?,
        head_after: r.get(12)?,
        summary: r.get(13)?,
        diff: r.get(14)?,
        replies: serde_json::from_str(&r.get::<_, String>(15)?).unwrap_or_default(),
        checks: serde_json::from_str(&r.get::<_, String>(16)?).unwrap_or_default(),
        error: r.get(17)?,
        worktree: r.get(18)?,
        meta: serde_json::from_str(&r.get::<_, String>(19)?).unwrap_or_default(),
    })
}

/// Serialise a unit enum to its serde name.
pub fn enum_str<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::forge::{ForgeKind, Role, Trigger};

    pub fn ev(id: &str, n: u64) -> Event {
        Event {
            id: id.into(),
            repo: RepoId::new(ForgeKind::GitHub, "github.com", "o/r"),
            target: Target::Pr,
            number: n,
            trigger: Trigger::ReviewComment,
            author: "alice".into(),
            author_id: 0,
            role: Role::Member,
            is_bot: false,
            body: "fix".into(),
            url: String::new(),
            thread: None,
            path: None,
            line: None,
            created_at: String::new(),
            verb: None,
        }
    }

    #[test]
    fn events_dedupe_and_jobs_take_them() {
        let mut db = Db::memory().unwrap();
        let e = ev("a", 1);
        assert!(db.add_event(&e, Disposition::Pending, "").unwrap());
        assert!(!db.add_event(&e, Disposition::Pending, "").unwrap());
        db.add_event(&ev("b", 1), Disposition::Inbox, "").unwrap();
        assert_eq!(db.events_with(Disposition::Pending).unwrap().len(), 1);
        let id = db.create_job(&e.repo, Target::Pr, 1, "my_prs", "draft", &["a".into()]).unwrap();
        assert!(db.pr_busy(&e.repo, Target::Pr, 1).unwrap());
        assert!(!db.pr_busy(&e.repo, Target::Issue, 1).unwrap(), "issue #1 must not collide with PR #1");
        assert_eq!(db.events_with(Disposition::Pending).unwrap().len(), 0);
        assert_eq!(db.job_events(id).unwrap(), vec![e.clone()]);
        let other = RepoId::new(ForgeKind::GitHub, "github.com", "x/y");
        assert_eq!(db.set_author_disposition("ALICE", Some(&other), Disposition::Pending, "allow").unwrap(), 0);
        assert_eq!(db.set_author_disposition("ALICE", Some(&e.repo), Disposition::Pending, "allow").unwrap(), 1);
    }

    #[test]
    fn stages_are_kept_while_active_and_pruned_after() {
        let mut db = Db::memory().unwrap();
        let r = RepoId::new(ForgeKind::GitHub, "github.com", "o/r");
        let (live, gone) = (
            db.create_job(&r, Target::Pr, 1, "my_prs", "draft", &[]).unwrap(),
            db.create_job(&r, Target::Pr, 2, "my_prs", "draft", &[]).unwrap(),
        );
        db.set_stage(live, "env").unwrap();
        db.set_stage(live, "fix").unwrap();
        db.set_stage(gone, "checks").unwrap();
        db.set_status(gone, JobStatus::Done).unwrap();
        assert_eq!(db.stages().unwrap()[&live].0, "fix");
        db.prune(30).unwrap();
        let st = db.stages().unwrap();
        assert!(st.contains_key(&live) && !st.contains_key(&gone));
    }

    #[test]
    fn transitions_are_guarded() {
        let mut db = Db::memory().unwrap();
        let r = RepoId::new(ForgeKind::GitHub, "github.com", "o/r");
        let id = db.create_job(&r, Target::Pr, 2, "my_prs", "draft", &[]).unwrap();
        assert!(!db.transition(id, JobStatus::AwaitingApproval, JobStatus::Approved).unwrap());
        db.set_status(id, JobStatus::AwaitingApproval).unwrap();
        assert!(db.transition(id, JobStatus::AwaitingApproval, JobStatus::Approved).unwrap());
        assert_eq!(db.job(id).unwrap().unwrap().status, JobStatus::Approved);
        for s in [JobStatus::AwaitingRunApproval, JobStatus::Ready, JobStatus::Rejected] {
            assert_eq!(JobStatus::parse(s.as_str()), s);
        }
    }

    #[test]
    fn lifecycle_table_is_sound() {
        use JobStatus::*;
        // Every state is reachable from `queued`, and every non-final one has a way out.
        let mut seen = vec![Queued];
        while let Some(s) = JobStatus::ALL.into_iter().find(|t| !seen.contains(t) && seen.iter().any(|f| f.can_become(*t))) {
            seen.push(s);
        }
        assert_eq!(
            seen.len(),
            JobStatus::ALL.len(),
            "unreachable: {:?}",
            JobStatus::ALL.iter().filter(|s| !seen.contains(s)).collect::<Vec<_>>()
        );
        for s in JobStatus::ALL {
            assert_eq!(JobStatus::parse(s.as_str()), s);
            assert!(!s.can_become(s), "{s:?} -> itself is a save, not a transition");
            assert!(JobStatus::ALL.iter().any(|t| s.can_become(*t)), "{s:?} is a dead end");
        }
        // You never take a job away from the daemon, and nothing skips your approval.
        for from in [Queued, Running, Approved] {
            assert!(!from.can_become(Dismissed));
        }
        assert!(!Running.can_become(Rejected));
        assert!(!AwaitingApproval.can_become(Done) && !AwaitingRunApproval.can_become(Running));
        assert_eq!(Ready.actions(), ["approve", "reject", "dismiss", "retry", "run"]);
        assert_eq!(Running.actions(), ["cancel"]);
        assert_eq!(Queued.actions(), ["reject", "run", "cancel"]);
        assert_eq!(Dismissed.actions(), ["restore", "retry", "run", "purge"]);
    }

    #[test]
    fn saves_refuse_illegal_or_stale_moves() {
        let mut db = Db::memory().unwrap();
        let r = RepoId::new(ForgeKind::GitHub, "github.com", "o/r");
        let id = db.create_job(&r, Target::Pr, 4, "my_prs", "draft", &[]).unwrap();
        let tui_copy = db.job(id).unwrap().unwrap();
        assert!(db.transition(id, JobStatus::Queued, JobStatus::Running).unwrap(), "the daemon starts it");
        // A stale copy can't drag it back, and an illegal move is a bug, not a no-op.
        assert!(db.update_job(&tui_copy).unwrap_err().to_string().contains("changed state"));
        assert!(db.transition(id, JobStatus::Running, JobStatus::Queued).is_err());
        assert!(!db.transition(id, JobStatus::Queued, JobStatus::Rejected).unwrap());
        db.set_status(id, JobStatus::AwaitingApproval).unwrap();
        assert!(!db.fail(id, "late error").unwrap(), "an error after settling doesn't overwrite it");
        assert_eq!(db.job(id).unwrap().unwrap().status, JobStatus::AwaitingApproval);
        // Events: only from the state they're in.
        db.add_event(&ev("t", 4), Disposition::Pending, "").unwrap();
        db.create_job(&r, Target::Pr, 4, "my_prs", "draft", &["t".into()]).unwrap();
        assert!(!db.move_event("t", Disposition::Inbox, Disposition::Pending, "").unwrap(), "a taken event isn't in the inbox");
        assert!(db.move_event("t", Disposition::Taken, Disposition::Inbox, "").is_err());
    }

    #[test]
    fn recover_fails_running() {
        let mut db = Db::memory().unwrap();
        let r = RepoId::new(ForgeKind::GitHub, "github.com", "o/r");
        let id = db.create_job(&r, Target::Pr, 3, "my_prs", "draft", &[]).unwrap();
        db.set_status(id, JobStatus::Running).unwrap();
        assert_eq!(db.recover().unwrap(), 1);
        assert_eq!(db.job(id).unwrap().unwrap().status, JobStatus::Failed);
        // Its events are pending again.
        let mut db2 = Db::memory().unwrap();
        db2.add_event(&ev("x", 9), Disposition::Pending, "").unwrap();
        let j = db2.create_job(&r, Target::Pr, 9, "my_prs", "draft", &["x".into()]).unwrap();
        db2.set_status(j, JobStatus::Running).unwrap();
        db2.recover().unwrap();
        assert_eq!(db2.events_with(Disposition::Pending).unwrap().len(), 1);
    }

    #[test]
    fn recover_returns_amending_jobs_to_awaiting_approval() {
        let mut db = Db::memory().unwrap();
        let r = RepoId::new(ForgeKind::GitHub, "github.com", "o/r");
        db.add_event(&ev("e1", 5), Disposition::Pending, "").unwrap();
        let id = db.create_job(&r, Target::Pr, 5, "my_prs", "draft", &["e1".into()]).unwrap();
        let mut j = db.job(id).unwrap().unwrap();
        j.status = JobStatus::Running;
        j.meta.amend = true;
        db.seed_job(&j).unwrap();
        assert_eq!(db.recover().unwrap(), 1);
        let after = db.job(id).unwrap().unwrap();
        assert_eq!(after.status, JobStatus::AwaitingApproval);
        assert!(!after.meta.amend);
        assert!(db.events_with(Disposition::Pending).unwrap().is_empty(), "amend recovery must not requeue events");
    }

    #[test]
    fn update_waiting_checks_status_and_planning_atomically() {
        let mut db = Db::memory().unwrap();
        let r = RepoId::new(ForgeKind::GitHub, "github.com", "o/r");
        let id = db.create_job(&r, Target::Pr, 6, "my_prs", "draft", &[]).unwrap();
        db.set_status(id, JobStatus::AwaitingApproval).unwrap();
        let mut stale = db.job(id).unwrap().unwrap();
        stale.summary = "edited".into();
        db.set_status(id, JobStatus::Approved).unwrap();
        assert!(db.update_waiting(&stale).is_err());
        assert_eq!(db.job(id).unwrap().unwrap().summary, "");
    }

    #[test]
    fn prefixed_range_scan_respects_exact_boundaries() {
        let db = Db::memory().unwrap();
        db.set("retry9", "no").unwrap();
        db.set("retry:a", "1").unwrap();
        db.set("retry:b", "2").unwrap();
        db.set("retry;", "no").unwrap();
        let got = db.prefixed("retry:").unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got.get("a").map(String::as_str), Some("1"));
        assert_eq!(got.get("b").map(String::as_str), Some("2"));
    }
}
