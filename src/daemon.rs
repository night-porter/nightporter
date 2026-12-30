//! The daemon: poll forges, classify events, batch them into jobs, run jobs, deliver approvals.

use crate::config::Config;
use crate::forge::{Control, Cursor, Event, Forge, ForgeKind, Mode, RepoId, Trigger};
use crate::http::{self, Api};
use crate::notify::{self, Kind};
use crate::paths::Paths;
use crate::repos::{self, CloneMap};
use crate::state::{Db, Disposition, JobMeta, JobStatus};
use crate::{job, schedule, trust};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

pub struct Ctx {
    pub paths: Paths,
    cfg: RwLock<Arc<Config>>,
    db: Mutex<Db>,
    forges: RwLock<HashMap<(ForgeKind, String), Arc<Forge>>>,
    clones: RwLock<Arc<CloneMap>>,
    /// Jobs with a task in flight, and their repo (for per-repo limits).
    running: Mutex<HashMap<i64, RepoId>>,
    /// Per-clone lock serialising daemon git operations and agent runs against `<clone>/.git`.
    clone_locks: Mutex<HashMap<std::path::PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    /// Last time a recurring warning was logged, so the 5s loop doesn't spam.
    warned: Mutex<HashMap<String, i64>>,
    /// Forges that didn't answer, and when to try them again; their jobs wait meanwhile.
    offline: Mutex<HashMap<(ForgeKind, String), Instant>>,
}

impl Ctx {
    pub fn cfg(&self) -> Arc<Config> {
        self.cfg.read().unwrap().clone()
    }
    /// Short, synchronous DB access. Never hold across an `.await`.
    pub fn db<T>(&self, f: impl FnOnce(&mut Db) -> Result<T>) -> Result<T> {
        f(&mut self.db.lock().unwrap())
    }
    pub fn forge(&self, repo: &RepoId) -> Result<Arc<Forge>> {
        self.forge_by_key(&(repo.forge, repo.host.clone())).with_context(|| format!("no {} account for {}", repo.forge.as_str(), repo.host))
    }
    pub fn forge_by_key(&self, key: &(ForgeKind, String)) -> Option<Arc<Forge>> {
        self.forges.read().unwrap().get(key).cloned()
    }
    pub fn forge_keys(&self) -> Vec<(ForgeKind, String)> {
        self.forges.read().unwrap().keys().cloned().collect()
    }
    #[cfg(test)]
    pub fn set_forge(&self, key: (ForgeKind, String), forge: Arc<Forge>) {
        self.forges.write().unwrap().insert(key, forge);
    }
    pub fn clone_for(&self, repo: &RepoId) -> Option<std::path::PathBuf> {
        let map = self.clones.read().unwrap();
        map.get(repo).or_else(|| map.iter().find(|(k, _)| k.eq_ci(repo)).map(|(_, v)| v)).cloned()
    }
    /// Resolve `repo` to the exact `RepoId` known from local clones (case-insensitive match).
    pub fn canonical_repo(&self, repo: &RepoId) -> Option<RepoId> {
        let map = self.clones.read().unwrap();
        if map.contains_key(repo) { Some(repo.clone()) } else { map.keys().find(|k| k.eq_ci(repo)).cloned() }
    }
    pub fn clones(&self) -> Arc<CloneMap> {
        self.clones.read().unwrap().clone()
    }
    /// Serialise access to a local clone's `.git` dir across concurrent jobs, deliveries and GC,
    /// so no daemon `git` call runs while an agent holds write access to `<clone>/.git`.
    pub async fn lock_clone(&self, clone: &std::path::Path) -> tokio::sync::OwnedMutexGuard<()> {
        let key = std::fs::canonicalize(clone).unwrap_or_else(|_| clone.to_path_buf());
        let lock = self.clone_locks.lock().unwrap().entry(key).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone();
        lock.lock_owned().await
    }
    /// Log a warning at most once per `secs` for the same key.
    pub fn warn_every(&self, key: &str, secs: i64, msg: &str) {
        let now = crate::state::now();
        let mut w = self.warned.lock().unwrap();
        if w.get(key).is_none_or(|t| now - t >= secs) {
            w.insert(key.into(), now);
            tracing::warn!("{msg}");
        }
    }
    /// Notify about `repo`, honouring its `notify` list (or the active window's).
    pub fn notify(&self, repo: &RepoId, ev: &notify::Event) {
        let cfg = self.cfg();
        // Unreadable settings: send everywhere rather than drop it.
        let only = cfg.settings_for(&self.paths, repo).ok().and_then(|s| s.notify);
        notify::send(&cfg.notifications, only.as_deref(), ev);
    }
    pub(crate) fn subscribed(&self, cfg: &Config) -> Vec<(RepoId, crate::config::RepoSettings)> {
        self.clones()
            .keys()
            .filter_map(|r| cfg.settings_for(&self.paths, r).ok().filter(|s| s.subscribed).map(|s| (r.clone(), s)))
            .collect()
    }
}

/// Build forge clients for every configured account and log in.
pub async fn connect(cfg: &Config) -> Result<HashMap<(ForgeKind, String), Arc<Forge>>> {
    let mut out = HashMap::new();
    for a in &cfg.accounts {
        let f = connect_one(a).await?;
        tracing::info!("logged in to {} as {}", a.host(), f.me());
        out.insert((a.forge, a.host().to_string()), Arc::new(f));
    }
    Ok(out)
}

/// Log in to one account.
pub async fn connect_one(a: &crate::config::Account) -> Result<Forge> {
    let host = a.host();
    let token = http::token(a.forge, host, a.token).await?;
    let base = std::env::var("NIGHTPORTER_API_BASE").ok().filter(|_| cfg!(debug_assertions));
    let api = Api::new(&base.unwrap_or_else(|| Forge::api_base(a.forge, host)), token, a.forge == ForgeKind::GitLab)?;
    let mut f = Forge::new(a.forge, host, api);
    f.login().await.with_context(|| format!("log in to {host}"))?;
    Ok(f)
}

/// Ctrl-C or SIGTERM (`nightporter stop`, `kill`, logout). Exiting cleanly matters: launchd and
/// systemd restart a daemon that dies from a signal, but not one that exits with success.
async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut term) = signal(SignalKind::terminate()) else { return std::future::pending().await };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

pub async fn run(paths: Paths) -> Result<()> {
    paths.ensure()?;
    // Single instance: the lock is held for the life of the process.
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(paths.lock())?;
    if lock.try_lock().is_err() {
        // Not an error exit: launchd/systemd would otherwise relaunch this copy every 30s, forever.
        eprintln!("Night Porter is already running ({}); nothing to do", paths.lock().display());
        return Ok(());
    }
    std::fs::write(paths.pid_file(), std::process::id().to_string())?;

    let cfg = Config::load(&paths)?;
    let db = Db::open(&paths.db())?;
    let n = db.recover()?;
    if n > 0 {
        tracing::warn!("{n} job(s) were interrupted by a restart; their requests are queued again");
        notify::send(
            &cfg.notifications,
            None,
            &notify::Event::new(Kind::Failed, "restarted", &format!("{n} interrupted job(s) re-queued")),
        );
    }
    let forges = connect(&cfg).await?;
    let clones = repos::scan(&cfg.code_dir(), cfg.scan_depth, &cfg.accounts);
    tracing::info!("found {} repo remotes under {}", clones.len(), cfg.code_dir().display());
    let ctx = Arc::new(Ctx {
        paths: paths.clone(),
        cfg: RwLock::new(Arc::new(cfg)),
        db: Mutex::new(db),
        forges: RwLock::new(forges),
        clones: RwLock::new(Arc::new(clones)),
        running: Mutex::new(HashMap::new()),
        clone_locks: Mutex::new(HashMap::new()),
        warned: Mutex::new(HashMap::new()),
        offline: Mutex::new(HashMap::new()),
    });

    // Reload config when files change.
    let dirty = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _watcher = watch(&paths, dirty.clone());

    let next_poll: Arc<Mutex<HashMap<(ForgeKind, String), Instant>>> = Arc::new(Mutex::new(HashMap::new()));
    let poll_busy: Mutex<HashMap<(ForgeKind, String), Arc<std::sync::atomic::AtomicBool>>> = Mutex::new(HashMap::new());
    let mut last_scan = Instant::now();
    let mut last_housekeeping: Option<Instant> = None;
    let mut last_jira: Option<Instant> = None;
    let jira_busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            () = shutdown() => { tracing::info!("shutting down"); let _ = std::fs::remove_file(paths.pid_file()); return Ok(()); }
        }
        if dirty.swap(false, std::sync::atomic::Ordering::Relaxed) || last_scan.elapsed() > Duration::from_secs(900) {
            reload(&ctx);
            last_scan = Instant::now();
        }
        let cfg = ctx.cfg();
        for key in ctx.forge_keys() {
            poll_tick(&ctx, key, &next_poll, &poll_busy, cfg.poll_interval);
        }
        jira_tick(&ctx, &mut last_jira, &jira_busy, cfg.sweep_interval);
        if let Err(e) = cancel_jobs(&ctx) {
            tracing::error!("cancel: {e:#}");
        }
        if let Err(e) = dispatch(&ctx) {
            tracing::error!("dispatch: {e:#}");
        }
        if let Err(e) = start_jobs(&ctx) {
            tracing::error!("start jobs: {e:#}");
        }
        if last_housekeeping.is_none_or(|t| t.elapsed() > Duration::from_secs(3600)) {
            last_housekeeping = Some(Instant::now());
            let c = ctx.clone();
            tokio::spawn(async move {
                if let Err(e) = job::housekeeping(&c).await {
                    tracing::warn!("housekeeping: {e:#}");
                }
                if let Err(e) = crate::improve::nudge(&c) {
                    tracing::warn!("learn reminder: {e:#}");
                }
                if c.cfg().check_updates {
                    crate::update::daily_check(&c.db).await;
                }
            });
        }
    }
}

/// Poll one account off the 5s main loop (at most one in-flight poll per account), so slow
/// sweeps or network outages never stall shutdown, cancellation, dispatch, or job starts.
fn poll_tick(
    ctx: &Arc<Ctx>,
    key: (ForgeKind, String),
    next_poll: &Arc<Mutex<HashMap<(ForgeKind, String), Instant>>>,
    busy_map: &Mutex<HashMap<(ForgeKind, String), Arc<std::sync::atomic::AtomicBool>>>,
    poll_interval: Duration,
) {
    if next_poll.lock().unwrap().get(&key).is_some_and(|t| Instant::now() < *t) {
        return;
    }
    let busy = busy_map.lock().unwrap().entry(key.clone()).or_insert_with(|| Arc::new(std::sync::atomic::AtomicBool::new(false))).clone();
    if busy.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let (c, next_poll) = (ctx.clone(), next_poll.clone());
    tokio::spawn(async move {
        struct Done(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let _done = Done(busy);
        let wait = match poll(&c, &key).await {
            Ok(server_min) => poll_interval.max(Duration::from_secs(server_min)),
            Err(e) => {
                tracing::warn!("poll {}: {e:#}", key.1);
                poll_interval * 2
            }
        };
        next_poll.lock().unwrap().insert(key, Instant::now() + wait);
    });
}

/// Jira pickup every `interval`: off the loop (each `acli` call takes a moment), one pass at a time.
fn jira_tick(ctx: &Arc<Ctx>, last: &mut Option<Instant>, busy: &Arc<std::sync::atomic::AtomicBool>, interval: Duration) {
    if last.is_some_and(|t| t.elapsed() < interval) || busy.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    *last = Some(Instant::now());
    let (c, busy) = (ctx.clone(), busy.clone());
    tokio::spawn(async move {
        // Cleared however the pass ends, a panic too, or pickup would stop for good.
        struct Done(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let _done = Done(busy);
        let cfg = c.cfg();
        let err = crate::sweep::jira_pickup(&c, &cfg).await;
        // Shown by `status` and the TUI until a pass goes through.
        let _ = c.db(|d| match &err {
            Some(e) => d.set(JIRA_ERROR, e),
            None => d.del(JIRA_ERROR),
        });
    });
}

/// `kv` key: the last Jira pickup error (an `acli` site left wrong, a login gone, a bad JQL).
pub const JIRA_ERROR: &str = "jira_error";

pub(crate) fn reload(ctx: &Arc<Ctx>) {
    match Config::load(&ctx.paths) {
        Ok(c) => {
            let clones = repos::scan(&c.code_dir(), c.scan_depth, &c.accounts);
            *ctx.clones.write().unwrap() = Arc::new(clones);
            let wanted: HashSet<(ForgeKind, String)> = c.accounts.iter().map(|a| (a.forge, a.host().to_string())).collect();
            let to_add: Vec<crate::config::Account> = {
                let mut forges = ctx.forges.write().unwrap();
                forges.retain(|k, _| wanted.contains(k));
                c.accounts.iter().filter(|a| !forges.contains_key(&(a.forge, a.host().to_string()))).cloned().collect()
            };
            *ctx.cfg.write().unwrap() = Arc::new(c);
            for acct in to_add {
                let c = ctx.clone();
                tokio::spawn(async move {
                    let key = (acct.forge, acct.host().to_string());
                    match connect_one(&acct).await {
                        Ok(f) => {
                            tracing::info!("connected reloaded account {} as {}", acct.host(), f.me());
                            c.forges.write().unwrap().insert(key, Arc::new(f));
                        }
                        Err(e) => tracing::warn!("connect reloaded account {}: {e:#}", acct.host()),
                    }
                });
            }
            tracing::info!("config reloaded");
        }
        Err(e) => tracing::error!("config not reloaded, keeping the previous one: {e:#}"),
    }
}

fn watch(paths: &Paths, dirty: Arc<std::sync::atomic::AtomicBool>) -> Option<::notify::RecommendedWatcher> {
    use ::notify::Watcher;
    let mut w = ::notify::recommended_watcher(move |r: ::notify::Result<::notify::Event>| {
        if r.is_ok_and(|e| e.paths.iter().any(|p| p.extension().is_some_and(|x| x == "toml" || x == "lock"))) {
            dirty.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    })
    .ok()?;
    w.watch(&paths.config_dir, ::notify::RecursiveMode::Recursive).ok()?;
    Some(w)
}

/// Poll one account. Returns the server's minimum poll interval in seconds.
pub(crate) async fn poll(ctx: &Ctx, key: &(ForgeKind, String)) -> Result<u64> {
    let cfg = ctx.cfg();
    let subs = ctx.subscribed(&cfg);
    let Some(forge) = ctx.forge_by_key(key) else {
        return Ok(0);
    };
    let mine: Vec<_> = subs.iter().filter(|(r, _)| r.forge == key.0 && r.host == key.1).collect();
    let set: HashSet<String> = mine.iter().map(|(r, _)| r.path.clone()).collect();
    let labels: HashMap<String, String> =
        mine.iter().filter(|(_, s)| s.maintainer.enabled).map(|(r, s)| (r.path.clone(), s.maintainer.label.clone())).collect();
    forge.watch(set, labels, cfg.sweep_interval);
    if mine.is_empty() {
        return Ok(0);
    }
    let ckey = format!("cursor:{}:{}", key.0.as_str(), key.1);
    let mut cursor: Cursor = ctx.db(|d| d.get_json(&ckey))?;
    let prev_status = cursor.seen_status.clone();
    let events = forge.poll(&mut cursor).await?;
    let me = forge.me().to_string();
    let me_id = forge.me_id();
    // CI newly transitioned to green → reset CI-fix attempt counters.
    for (k, st) in &cursor.seen_status {
        if st.contains("green")
            && !prev_status.get(k).is_some_and(|p| p.contains("green"))
            && let Some((repo, n)) = k.rsplit_once('#')
            && let (Some(r), Ok(n)) = (RepoId::parse_key(repo), n.parse())
        {
            let r = ctx.canonical_repo(&r).unwrap_or(r);
            ctx.db(|d| d.set_ci_attempts(&r, crate::forge::Target::Pr, n, 0))?;
        }
    }
    // Intake first, cursor second: a crash in between re-reads (de-duplicated) instead of losing.
    for e in events {
        // Someone else now holding your old login is never you.
        let who = if e.own(&me, me_id) { me.as_str() } else { "" };
        if let Err(err) = intake(ctx, &cfg, who, e.clone()).await {
            // Keep it visible rather than dropping it (e.g. a broken repo file).
            tracing::warn!("intake {}: {err:#}", e.id);
            ctx.db(|d| d.add_event(&e, Disposition::Inbox, &format!("could not classify: {err:#}")).map(|_| ()))?;
        }
    }
    ctx.db(|d| d.set_json(&ckey, &cursor))?;
    if let Err(e) = crate::sweep::watch_new(ctx, &cfg, key).await {
        tracing::warn!("watch new {}: {e:#}", key.1);
    }
    if let Err(e) = crate::sweep::watch_prs(ctx, &cfg, key).await {
        tracing::warn!("watch prs {}: {e:#}", key.1);
    }
    if let Err(e) = crate::sweep::pickup(ctx, &cfg, key).await {
        tracing::warn!("pickup {}: {e:#}", key.1);
    }
    if cfg.pr_commands
        && let Err(e) = pr_commands(ctx, key).await
    {
        tracing::warn!("pr commands {}: {e:#}", key.1);
    }
    let min = cursor.poll_interval_secs.unwrap_or(0);
    Ok(min)
}

/// Act on `/nightporter approve|dismiss|retry|status` comments you posted on a PR/MR that has a
/// job. Only the token's own user id counts (see `forge::control_of`); each comment is acted on
/// once (its id is recorded before acting) and gets a thumbs-up, or a short reply when it
/// couldn't be done or asked for status.
pub(crate) async fn pr_commands(ctx: &Ctx, key: &(ForgeKind, String)) -> Result<()> {
    // ponytail: newest job per PR, waiting or touched in 3 days; one API call each per poll.
    let jobs = ctx.db(|d| d.command_jobs(crate::state::now() - 3 * 86400))?;
    let Some(forge) = ctx.forge_by_key(key) else {
        return Ok(());
    };
    // A Jira job has no PR/MR of its own number to read commands from.
    for j in jobs.iter().filter(|j| j.repo.forge == key.0 && j.repo.host == key.1 && j.target != crate::forge::Target::Jira) {
        let since = jiff::Timestamp::from_second(j.created_at)?.strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
        let cmds = match forge.controls(&j.repo, j.target, j.number, &since).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("{}#{} commands: {e:#}", j.repo, j.number);
                continue;
            }
        };
        for c in cmds {
            let done_key = format!("cmd:{}:{}", j.repo.key(), c.id);
            if ctx.db(|d| d.get(&done_key))?.is_some() {
                continue;
            }
            ctx.db(|d| d.set(&done_key, "1"))?;
            let res = match &c.control {
                // Your own request, taken in like a review comment you'd want acted on.
                // Only on your own PRs: anywhere else it would run outside maintainer mode's cap.
                Control::Do(_) if j.target != crate::forge::Target::Pr || j.mode != "my_prs" => {
                    Err(anyhow::anyhow!("`/nightporter do` works on your own PRs; here, comment as you would to a teammate"))
                }
                Control::Do(what) => {
                    let id = format!("do-{}-{}", j.repo.key(), c.id);
                    let e = Event::state(id, &j.repo, j.number, Trigger::Comment, forge.me(), what.clone());
                    ctx.db(|d| {
                        d.del(&crate::actions::stop_key(&j.repo, j.target, j.number))?;
                        d.add_event(&e, Disposition::Pending, "asked with /nightporter do").map(|_| None)
                    })
                }
                other => ctx.db(|d| crate::actions::pr_command(d, j.id, other)),
            };
            tracing::info!("job {}: {:?} from a PR comment: {res:?}", j.id, c.control);
            // The command already ran: a broken repo file must not cost it its reply.
            let s = ctx.cfg().settings_for(&ctx.paths, &j.repo).ok();
            let a = s.as_ref().map_or(crate::config::Attribution::Marker, |s| s.reply.attribution().quiet());
            let agent = s.map_or(crate::config::AgentKind::Claude, |s| s.agent);
            let msg = match res {
                Ok(None) => None,
                Ok(Some(msg)) => Some(msg),
                Err(e) if a == crate::config::Attribution::None => Some(format!("{e:#}")),
                Err(e) => Some(format!("Night Porter: {e:#}")),
            };
            let sent = match msg {
                None => forge.ack(&j.repo, j.target, j.number, &c.id).await,
                Some(m) => forge.reply(&j.repo, j.target, j.number, None, &crate::prompts::sign(&m, a, agent)).await,
            };
            if let Err(e) = sent {
                tracing::warn!("job {}: acknowledge command: {e:#}", j.id);
            }
        }
    }
    Ok(())
}

/// The output of a CI failure: the check summaries, without the "CI failed:" line, the per-check
/// header lines (name and run link) and any link. Empty when the forge gave only check names
/// (GitLab jobs, most plain GitHub Actions): names alone can't tell a new error from the old one.
/// ponytail: exact text match; a summary with timings or ids in it never matches (just no early
/// stop). Comparing failing log tails would catch more; add when users hit the cap on repeats.
fn ci_failure_key<'a>(evs: impl Iterator<Item = &'a Event>) -> String {
    let mut lines: Vec<String> = evs
        .flat_map(|e| e.body.lines().skip(1))
        .filter(|l| !(l.starts_with("- ") && l.contains("://")))
        .map(|l| l.split_whitespace().filter(|w| !w.contains("://")).collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect();
    lines.sort();
    lines.join("\n")
}

/// Classify one event: pending (trusted), inbox (unknown author) or dropped.
pub async fn intake(ctx: &Ctx, cfg: &Config, me: &str, mut e: Event) -> Result<()> {
    if let Some(local) = ctx.canonical_repo(&e.repo) {
        e.repo = local;
    }
    let s = cfg.settings_for(&ctx.paths, &e.repo)?;
    let own = e.author.eq_ignore_ascii_case(me);
    let drop = |reason: &str| ctx.db(|d| d.add_event(&e, Disposition::Dropped, reason).map(|_| ()));
    if !s.subscribed {
        return drop("not subscribed");
    }
    // Night Porter's own replies are posted as you; never treat them as new requests.
    if own && e.body.contains(crate::prompts::FOOTER_MARK) {
        return drop("night porter reply");
    }
    // `/nightporter approve` and friends steer jobs (yours only, see `pr_commands`); from anyone
    // they are never requests or review feedback.
    if crate::forge::parse_control(&e.body).is_some() {
        return drop("job command");
    }
    if ctx.db(|d| d.get(&crate::actions::stop_key(&e.repo, e.target, e.number)))?.is_some() {
        return drop("stopped with /nightporter stop");
    }
    match e.mode() {
        Mode::MyPrs => {
            if !s.triggers.contains(&e.trigger) {
                return drop("trigger disabled");
            }
            let state_event = matches!(e.trigger, Trigger::CiFailure | Trigger::MergeConflict);
            if own && !state_event {
                return drop("own comment");
            }
        }
        Mode::Maintainer => {
            if !s.maintainer.enabled {
                return drop("maintainer mode off");
            }
            if e.is_review_request() && !s.maintainer.review_requests {
                return drop("review requests off");
            }
        }
    }
    // Team membership needs the network; resolve only the teams this repo's rules mention.
    let mut teams = HashSet::new();
    // A deny-team lookup that fails must not let the author through: send them to the inbox.
    let mut deny_unknown = false;
    if !own && (!s.trust.allow_teams.is_empty() || !s.trust.deny_teams.is_empty()) {
        let forge = ctx.forge(&e.repo)?;
        for t in s.trust.allow_teams.iter().chain(&s.trust.deny_teams) {
            match forge.in_team(t, &e.author).await {
                Ok(true) => {
                    teams.insert(t.clone());
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!("team {t}: {err:#}");
                    deny_unknown |= s.trust.deny_teams.contains(t);
                }
            }
        }
    }
    let decision =
        if own { trust::Decision::Trusted("self") } else { trust::decide(&s.trust, &e.author, e.role, e.is_bot, |t| teams.contains(t)) };
    let decision = match decision {
        trust::Decision::Trusted(_) if deny_unknown => trust::Decision::Untrusted,
        d => d,
    };
    let (disp, reason) = match decision {
        trust::Decision::Trusted(why) => (Disposition::Pending, why.to_string()),
        trust::Decision::Untrusted => (Disposition::Inbox, "unknown author".into()),
        trust::Decision::Denied => (Disposition::Dropped, "denied".into()),
    };
    let new = ctx.db(|d| d.add_event(&e, disp, &reason))?;
    // One notification per waiting author, not one per comment (a stranger can post a lot).
    if new && disp == Disposition::Inbox && ctx.db(|d| d.inbox_count(&e.repo, &e.author))? == 1 {
        let mut ev = notify::Event::about(
            Kind::NewAuthor,
            &e.repo,
            e.target,
            e.number,
            &format!("@{} is waiting in the inbox: allow or ignore?", e.author),
        );
        ev.title = format!("@{} on {}", e.author, ev.title);
        ctx.notify(&e.repo, &ev);
    }
    Ok(())
}

/// Stop the jobs `nightporter cancel` asked for. A running agent is killed, so the job fails
/// through its normal cleanup (env files restored, teardown run); a job between agent runs stops
/// at its next step ([`crate::job::check_cancel`]). The flag goes once the job is no longer active.
fn cancel_jobs(ctx: &Ctx) -> Result<()> {
    for id in ctx.db(|d| d.prefixed("cancel:"))?.into_keys() {
        let Ok(id) = id.parse::<i64>() else { continue };
        let active = ctx.db(|d| d.job(id))?.is_some_and(|j| j.status.is_active());
        if !active {
            ctx.db(|d| d.del(&format!("cancel:{id}")))?;
        } else if !ctx.running.lock().unwrap().contains_key(&id) {
            // Not started yet (queued again, or approved and waiting for a slot).
            if ctx.db(|d| d.fail(id, "cancelled"))? {
                ctx.db(|d| d.del(&format!("cancel:{id}")))?;
            }
        } else if crate::agent::kill_agents(&ctx.paths.job_dir(id)) > 0 {
            tracing::info!("job {id}: cancelling, agent killed");
        }
    }
    Ok(())
}

/// A PR's or issue's events.
type Group = ((RepoId, crate::forge::Target, u64), Vec<(Event, i64)>, String);

/// Pending events per PR or issue, with the retry flags set for it, in the order to dispatch:
/// started by hand first, then your own PRs; backlog sweeps take what's left, and never the last
/// quarter of the daily cap, so a few hundred queued issues can't crowd out tonight's review comments.
fn pending_groups(ctx: &Ctx) -> Result<Vec<Group>> {
    let mut groups: BTreeMap<(RepoId, crate::forge::Target, u64), Vec<(Event, i64)>> = BTreeMap::new();
    let stopped = ctx.db(|d| d.prefixed("stopped:"))?;
    for (e, seen) in ctx.db(|d| d.events_with(Disposition::Pending))? {
        // Held by `/nightporter stop`; they go ahead after `/nightporter resume`.
        if stopped.contains_key(crate::actions::stop_key(&e.repo, e.target, e.number).trim_start_matches("stopped:")) {
            continue;
        }
        groups.entry((e.repo.clone(), e.target, e.number)).or_default().push((e, seen));
    }
    let mut flags = ctx.db(|d| d.prefixed("retry:"))?;
    let mut groups: Vec<Group> = groups
        .into_iter()
        .map(|((repo, target, n), evs)| {
            let key = crate::actions::retry_key(&repo, target, n);
            let f =
                flags.remove(key.trim_start_matches("retry:")).or_else(|| flags.remove(&format!("{}#{n}", repo.key()))).unwrap_or_default();
            ((repo, target, n), evs, f)
        })
        .collect();
    groups.sort_by_key(|(_, evs, f)| (!crate::actions::retry_flags(f).0, evs.iter().all(|(e, _)| crate::sweep::is_sweep(e))));
    // Flags whose events are gone (dropped, or taken by another job) must not steer a later one.
    for key in flags.keys() {
        ctx.db(|d| d.del(&format!("retry:{key}")))?;
    }
    Ok(groups)
}

/// `max_monthly_usd` reached for `repo` this calendar month (warned about once an hour).
fn over_monthly_budget(ctx: &Ctx, s: &crate::config::RepoSettings, repo: &RepoId, tz_now: &jiff::ZonedDateTime) -> Result<bool> {
    let Some(cap) = s.max_monthly_usd else { return Ok(false) };
    let month = tz_now.first_of_month()?.start_of_day()?.timestamp().as_second();
    let spent = ctx.db(|d| d.cost_since(repo, month))?;
    if spent >= cap {
        let msg = format!("{repo}: monthly budget (${cap:.2}) used up (${spent:.2}); its jobs wait for next month");
        ctx.warn_every(&format!("month:{repo}"), 3600, &msg);
    }
    Ok(spent >= cap)
}

/// Batch pending events into jobs: debounce, schedule, one job per PR, caps. A retry with
/// `now` (`nightporter run`) skips pause, schedule, debounce and caps; a burst skips the
/// schedule and caps.
pub fn dispatch(ctx: &Ctx) -> Result<()> {
    let paused = ctx.db(|d| Ok(crate::actions::paused(d)))?;
    // A burst lifts the daily cap until it has started its own `jobs` (if set).
    let mut burst_left = ctx.db(|d| Ok(crate::actions::burst_left(d)))?.map(|(_, left)| left);
    let cfg = ctx.cfg();
    let groups = pending_groups(ctx)?;
    let now = crate::state::now();
    let tz_now = jiff::ZonedDateTime::now();
    let sweep_cap = cfg.daily_job_cap - cfg.daily_job_cap / 4;
    for ((repo, target, n), evs, flags) in groups {
        let (now_, fresh_over) = crate::actions::retry_flags(&flags);
        let burst_open = burst_left.is_some_and(|l| l != Some(0));
        if paused && !now_ {
            return Ok(()); // sorted: nothing started by hand is left
        }
        let s = match cfg.settings_for(&ctx.paths, &repo) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("{repo}: {e:#}");
                continue;
            }
        };
        if !now_ && !burst_open && !schedule::is_active(&s.schedule, &tz_now).unwrap_or(true) {
            continue;
        }
        let last = evs.iter().map(|(_, t)| *t).max().unwrap_or(now);
        if !now_ && now - last < i64::try_from(s.debounce.as_secs()).unwrap_or(i64::MAX) {
            continue;
        }
        if ctx.db(|d| d.pr_busy(&repo, target, n))? || (!now_ && over_monthly_budget(ctx, &s, &repo, &tz_now)?) {
            continue;
        }
        let today = ctx.db(|d| d.jobs_since(now - 86400))?;
        if now_ || burst_open {
            // Started by hand, or a burst: no daily cap, no sweep reserve.
        } else if today >= cfg.daily_job_cap {
            ctx.warn_every("cap", 3600, &format!("daily job cap ({}) reached; waiting", cfg.daily_job_cap));
            return Ok(());
        } else if today >= sweep_cap && evs.iter().all(|(e, _)| crate::sweep::is_sweep(e)) {
            ctx.warn_every("sweep-cap", 3600, &format!("sweep jobs paused for today ({today} of {} jobs used)", cfg.daily_job_cap));
            return Ok(()); // sorted: only sweep groups are left
        }
        let verb = evs.iter().find_map(|(e, _)| e.verb);
        let mode = if verb.is_some() { Mode::Maintainer } else { Mode::MyPrs };
        let ids: Vec<String> = evs.iter().map(|(e, _)| e.id.clone()).collect();
        if !check_loop_guards(ctx, &repo, target, n, &s, &evs)? {
            continue;
        }
        let kinds: Vec<_> = match verb {
            Some(_) => crate::config::JobKind::of(verb, []).into_iter().collect(),
            None => evs.iter().filter_map(|(e, _)| crate::config::JobKind::of(None, [e.trigger])).collect(),
        };
        // CI output is untrusted text: such jobs wait for you unless the repo opts in.
        let ci = evs.iter().any(|(e, _)| e.trigger == Trigger::CiFailure);
        let level = s.level_for(matches!(mode, Mode::Maintainer), &kinds, ci);
        let id = ctx.db(|d| d.create_job(&repo, target, n, &crate::state::enum_str(&mode), level.as_str(), &ids))?;
        let meta = JobMeta {
            jira: ctx.db(|d| crate::sweep::jira_claim(d, &repo, n))?.map(|c| c.issue),
            verb,
            front: now_,
            fresh: fresh_over.is_some(),
            lease: fresh_over.unwrap_or_default().to_string(),
            ..Default::default()
        };
        if let Some(Some(l)) = burst_left.as_mut() {
            *l = l.saturating_sub(1);
        }
        ctx.db(|d| d.set_meta(id, &meta))?;
        if !flags.is_empty() {
            ctx.db(|d| d.del(&crate::actions::retry_key(&repo, target, n)))?;
            ctx.db(|d| d.del(&format!("retry:{}#{n}", repo.key())))?;
        }
        tracing::info!("job {id}: {} ({} event(s), {})", crate::state::place(&repo, n, meta.jira.as_ref()), ids.len(), level.as_str());
    }
    Ok(())
}

/// Review-bot and CI-fix loop guards. Drops only the offending events (so human comments in the
/// same batch still dispatch on the next tick) and records counters only when both guards pass.
fn check_loop_guards(
    ctx: &Ctx,
    repo: &RepoId,
    target: crate::forge::Target,
    n: u64,
    s: &crate::config::RepoSettings,
    evs: &[(Event, i64)],
) -> Result<bool> {
    let bot_ids: Vec<&String> = evs.iter().filter(|(e, _)| e.is_bot).map(|(e, _)| &e.id).collect();
    let next_bot_rounds = if bot_ids.is_empty() {
        None
    } else {
        let rounds = ctx.db(|d| d.bot_rounds(repo, target, n))?;
        if rounds >= s.max_ci_attempts {
            for id in bot_ids {
                ctx.db(|d| d.move_event(id, Disposition::Pending, Disposition::Dropped, "review-bot rounds exhausted"))?;
            }
            let msg = format!("review bot still has comments after {rounds} rounds; stopped fixing them");
            ctx.notify(repo, &notify::Event::about(Kind::Failed, repo, target, n, &msg));
            return Ok(false);
        }
        Some(rounds + 1)
    };
    let ci_ids: Vec<&String> = evs.iter().filter(|(e, _)| e.trigger == Trigger::CiFailure).map(|(e, _)| &e.id).collect();
    let next_ci = if ci_ids.is_empty() {
        None
    } else {
        let tries = ctx.db(|d| d.ci_attempts(repo, target, n))?;
        let failure = ci_failure_key(evs.iter().map(|(e, _)| e).filter(|e| e.trigger == Trigger::CiFailure));
        // The last fix changed nothing CI can see: another run would burn the same tokens.
        let same = tries > 0 && !failure.is_empty() && ctx.db(|d| d.ci_failure(repo, target, n))? == failure;
        if tries >= s.max_ci_attempts || same {
            let (reason, msg) = if same {
                ("same CI failure as last attempt", "CI fails the same way after the last fix; stopped retrying".to_string())
            } else {
                ("CI-fix attempts exhausted", format!("CI still failing after {tries} attempts; stopped retrying"))
            };
            for id in ci_ids {
                ctx.db(|d| d.move_event(id, Disposition::Pending, Disposition::Dropped, reason))?;
            }
            ctx.notify(repo, &notify::Event::about(Kind::Failed, repo, target, n, &msg));
            return Ok(false);
        }
        Some((tries + 1, failure))
    };
    if let Some(rounds) = next_bot_rounds {
        ctx.db(|d| d.set_bot_rounds(repo, target, n, rounds))?;
    }
    if let Some((tries, failure)) = next_ci {
        ctx.db(|d| d.set_ci_attempts(repo, target, n, tries))?;
        ctx.db(|d| d.set_ci_failure(repo, target, n, &failure))?;
    }
    Ok(true)
}

/// How long jobs wait before a forge that didn't answer is tried again.
const OFFLINE_RETRY: Duration = Duration::from_secs(60);

/// Start queued and approved jobs within concurrency limits.
fn start_jobs(ctx: &Arc<Ctx>) -> Result<()> {
    let cfg = ctx.cfg();
    let mut queued = ctx.db(|d| d.jobs_with(JobStatus::Queued))?;
    queued.sort_by_key(|j| !j.meta.front); // stable: `nightporter run` first, then oldest
    let approved = ctx.db(|d| d.jobs_with(JobStatus::Approved))?;
    // Only while the burst may still start jobs: after its `jobs`, back to normal.
    let burst = ctx.db(|d| Ok(crate::actions::burst_left(d)))?.map(|(b, _)| b);
    let max = burst.map_or(cfg.max_concurrent_jobs, |b| b.concurrency.unwrap_or(cfg.max_concurrent_jobs * 2).max(1));
    for j in approved.into_iter().chain(queued) {
        let running = ctx.running.lock().unwrap().len();
        if running >= max {
            break;
        }
        if ctx.running.lock().unwrap().contains_key(&j.id) {
            continue;
        }
        let key = (j.repo.forge, j.repo.host.clone());
        if ctx.offline.lock().unwrap().get(&key).is_some_and(|t| Instant::now() < *t) {
            continue;
        }
        let s = match cfg.settings_for(&ctx.paths, &j.repo) {
            Ok(s) => s,
            Err(e) => {
                ctx.warn_every(&format!("settings:{}", j.repo.key()), 3600, &format!("job {} waits: {e:#}", j.id));
                continue;
            }
        };
        let same_repo = ctx.running.lock().unwrap().values().filter(|r| **r == j.repo).count();
        let repo_max = if burst.is_some() { s.concurrency().saturating_mul(2) } else { s.concurrency() };
        if (j.status == JobStatus::Approved && same_repo > 0) || (j.status == JobStatus::Queued && !j.meta.front && same_repo >= repo_max) {
            continue;
        }
        if j.status == JobStatus::Queued {
            let free = crate::git::free_gb(&ctx.paths.worktrees_dir()).unwrap_or(u64::MAX);
            if free < cfg.min_free_gb {
                ctx.warn_every("disk", 3600, &format!("only {free} GB free (min {}); jobs wait", cfg.min_free_gb));
                continue;
            }
        }
        ctx.running.lock().unwrap().insert(j.id, j.repo.clone());
        let c = ctx.clone();
        tokio::spawn(async move {
            let id = j.id;
            // Offline (say, a laptop that just woke up): the job stays queued or approved as it is,
            // instead of failing and losing its work.
            if let Some(forge) = c.forge_by_key(&key)
                && let Some(e) = forge.unreachable().await
            {
                c.warn_every(&format!("offline:{}", key.1), 3600, &format!("{} doesn't answer; its jobs wait: {e:#}", key.1));
                c.offline.lock().unwrap().insert(key, Instant::now() + OFFLINE_RETRY);
                c.running.lock().unwrap().remove(&id);
                return;
            }
            let res = if j.status == JobStatus::Approved { job::deliver(&c, id).await } else { job::run(&c, id).await };
            if let Err(e) = res {
                tracing::error!("job {id}: {e:#}");
                let cancelled = c.db(|d| d.get(&format!("cancel:{id}"))).ok().flatten().is_some();
                let _ = c.db(|d| d.fail(id, &if cancelled { "cancelled".to_string() } else { format!("{e:#}") }));
                job::note(&c, &j, Kind::Failed, &format!("job {id} failed: {e:#}"));
            }
            c.running.lock().unwrap().remove(&id);
        });
    }
    Ok(())
}

/// A context for one-off CLI commands (no poll loop). Forge login failures are tolerated.
pub async fn offline_ctx(paths: &Paths, cfg: Config) -> Result<Ctx> {
    let forges = connect(&cfg).await.unwrap_or_else(|e| {
        tracing::warn!("offline: {e:#}");
        HashMap::new()
    });
    let clones = repos::scan(&cfg.code_dir(), cfg.scan_depth, &cfg.accounts);
    Ok(Ctx {
        paths: paths.clone(),
        cfg: RwLock::new(Arc::new(cfg)),
        db: Mutex::new(Db::open(&paths.db())?),
        forges: RwLock::new(forges),
        clones: RwLock::new(Arc::new(clones)),
        running: Mutex::new(HashMap::new()),
        clone_locks: Mutex::new(HashMap::new()),
        warned: Mutex::new(HashMap::new()),
        offline: Mutex::new(HashMap::new()),
    })
}

#[cfg(test)]
pub fn test_ctx(paths: Paths, cfg: Config, clones: CloneMap) -> Ctx {
    Ctx {
        paths,
        cfg: RwLock::new(Arc::new(cfg)),
        db: Mutex::new(Db::memory().unwrap()),
        forges: RwLock::new(HashMap::new()),
        clones: RwLock::new(Arc::new(clones)),
        running: Mutex::new(HashMap::new()),
        clone_locks: Mutex::new(HashMap::new()),
        warned: Mutex::new(HashMap::new()),
        offline: Mutex::new(HashMap::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Level;
    use crate::forge::{Role, Target};

    fn setup(repo_toml: &str) -> (tempfile::TempDir, Ctx, RepoId) {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::at(&d.path().join("c"), &d.path().join("d"));
        paths.ensure().unwrap();
        let repo = RepoId::new(ForgeKind::GitHub, "github.com", "o/r");
        std::fs::create_dir_all(paths.repo_file(&repo).parent().unwrap()).unwrap();
        std::fs::write(paths.repo_file(&repo), repo_toml).unwrap();
        let cfg = Config::parse("[defaults]\ndebounce = \"0s\"").unwrap();
        let mut clones = CloneMap::new();
        clones.insert(repo.clone(), d.path().join("clone"));
        let ctx = test_ctx(paths, cfg, clones);
        (d, ctx, repo)
    }

    fn ev(repo: &RepoId, id: &str, author: &str, role: Role, trigger: Trigger) -> Event {
        Event {
            id: id.into(),
            repo: repo.clone(),
            target: Target::Pr,
            number: 7,
            trigger,
            author: author.into(),
            author_id: 0,
            role,
            is_bot: false,
            body: "please fix".into(),
            url: String::new(),
            thread: None,
            path: None,
            line: None,
            created_at: String::new(),
            verb: None,
        }
    }

    #[tokio::test]
    async fn intake_classifies() {
        let (_d, ctx, repo) = setup("subscribed = true\ntriggers = [\"comment\", \"ci_failure\"]");
        let cfg = ctx.cfg();
        intake(&ctx, &cfg, "me", ev(&repo, "1", "alice", Role::Member, Trigger::Comment)).await.unwrap();
        intake(&ctx, &cfg, "me", ev(&repo, "2", "rando", Role::None, Trigger::Comment)).await.unwrap();
        intake(&ctx, &cfg, "me", ev(&repo, "3", "me", Role::Owner, Trigger::Comment)).await.unwrap();
        intake(&ctx, &cfg, "me", ev(&repo, "4", "me", Role::Owner, Trigger::CiFailure)).await.unwrap();
        intake(&ctx, &cfg, "me", ev(&repo, "5", "alice", Role::Member, Trigger::ReviewComment)).await.unwrap();
        let ids = |d: Disposition| ctx.db(|db| db.events_with(d)).unwrap().into_iter().map(|(e, _)| e.id).collect::<Vec<_>>();
        assert_eq!(ids(Disposition::Pending), vec!["1", "4"]);
        assert_eq!(ids(Disposition::Inbox), vec!["2"]);
        assert_eq!(ids(Disposition::Dropped), vec!["3", "5"]);
    }

    #[tokio::test]
    async fn unsubscribed_repos_are_dropped() {
        let (_d, ctx, repo) = setup("");
        let cfg = ctx.cfg();
        intake(&ctx, &cfg, "me", ev(&repo, "1", "alice", Role::Member, Trigger::Comment)).await.unwrap();
        assert_eq!(ctx.db(|d| d.events_with(Disposition::Pending)).unwrap(), []);
    }

    #[tokio::test]
    async fn dispatch_batches_one_job_per_pr_and_caps_ci() {
        let (_d, ctx, repo) = setup("subscribed = true\nmax_ci_attempts = 1");
        let cfg = ctx.cfg();
        intake(&ctx, &cfg, "me", ev(&repo, "1", "alice", Role::Member, Trigger::Comment)).await.unwrap();
        intake(&ctx, &cfg, "me", ev(&repo, "2", "bob", Role::Owner, Trigger::Review)).await.unwrap();
        dispatch(&ctx).unwrap();
        let jobs = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(ctx.db(|d| d.job_events(jobs[0].id)).unwrap().len(), 2);
        // Busy PR: new events wait.
        intake(&ctx, &cfg, "me", ev(&repo, "3", "alice", Role::Member, Trigger::Comment)).await.unwrap();
        dispatch(&ctx).unwrap();
        assert_eq!(ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap().len(), 1);
        // CI attempts: first allowed, second dropped.
        ctx.db(|d| d.set_status(jobs[0].id, JobStatus::Done)).unwrap();
        intake(&ctx, &cfg, "me", ev(&repo, "4", "me", Role::Owner, Trigger::CiFailure)).await.unwrap();
        dispatch(&ctx).unwrap();
        let j2 = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap();
        assert_eq!(j2.len(), 1);
        ctx.db(|d| d.set_status(j2[0].id, JobStatus::Done)).unwrap();
        intake(&ctx, &cfg, "me", ev(&repo, "5", "me", Role::Owner, Trigger::CiFailure)).await.unwrap();
        dispatch(&ctx).unwrap();
        assert!(ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap().is_empty());
    }

    #[tokio::test]
    async fn identical_ci_failure_stops_early() {
        let (_d, ctx, repo) = setup("subscribed = true\nmax_ci_attempts = 5");
        let cfg = ctx.cfg();
        let ci = |id: &str, run: u32, out: &str| Event {
            body: format!("CI failed:\n- test (https://ci/runs/{run}) failed\n  {out}"),
            ..ev(&repo, id, "me", Role::Owner, Trigger::CiFailure)
        };
        let run = |e: Event| async {
            intake(&ctx, &cfg, "me", e).await.unwrap();
            dispatch(&ctx).unwrap();
            let q = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap();
            for j in &q {
                ctx.db(|d| d.set_status(j.id, JobStatus::Done)).unwrap();
            }
            !q.is_empty()
        };
        assert!(run(ci("1", 1, "assert 1 == 2")).await);
        assert!(run(ci("2", 2, "assert 3 == 4")).await, "a different failure gets another try");
        assert!(!run(ci("3", 3, "assert 3 == 4")).await, "the same failure (other run link) stops");
        let dropped = ctx.db(|d| d.events_with(Disposition::Dropped)).unwrap();
        assert!(dropped.iter().any(|(e, _)| e.id == "3"), "{dropped:?}");
        // Names only (GitLab jobs, bare Actions): no output to compare, so the cap decides.
        let names = |id: &str, run: u32| Event {
            body: format!("CI pipeline failed:\n- test (stage test) https://gl/jobs/{run}"),
            ..ev(&repo, id, "me", Role::Owner, Trigger::CiFailure)
        };
        assert!(run(names("5", 5)).await);
        assert!(run(names("6", 6)).await, "same names, unknown output: retried");
        ctx.db(|d| d.set_ci_attempts(&repo, Target::Pr, 7, 0)).unwrap();
        // Green resets it.
        ctx.db(|d| d.set_ci_attempts(&repo, Target::Pr, 7, 0)).unwrap();
        assert!(run(ci("4", 4, "assert 3 == 4")).await);
    }

    #[tokio::test]
    async fn retry_now_skips_pause_and_goes_first_and_cancel_fails_it() {
        let (_d, ctx, repo) = setup("subscribed = true");
        let cfg = ctx.cfg();
        intake(&ctx, &cfg, "me", ev(&repo, "1", "alice", Role::Member, Trigger::Comment)).await.unwrap();
        dispatch(&ctx).unwrap();
        let first = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap()[0].id;
        ctx.db(|d| d.set_status(first, JobStatus::Done)).unwrap();
        ctx.db(|d| crate::actions::set_paused(d, true)).unwrap();
        ctx.db(|d| crate::actions::retry(d, first, crate::actions::RetryOpts::default())).unwrap();
        dispatch(&ctx).unwrap();
        assert!(ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap().is_empty(), "a plain retry waits while paused");
        ctx.db(|d| d.set_status(first, JobStatus::Done)).unwrap();
        ctx.db(|d| crate::actions::run_now(d, first)).unwrap();
        dispatch(&ctx).unwrap();
        let q = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap();
        assert_eq!(q.len(), 1, "run now starts past pause");
        assert!(q[0].meta.front && q[0].meta.fresh);
        assert_eq!(ctx.db(|d| d.get(&crate::actions::retry_key(&repo, Target::Pr, 7))).unwrap(), None, "the flags are used once");
        ctx.db(|d| d.set_status(q[0].id, JobStatus::Running)).unwrap();
        ctx.db(|d| crate::actions::cancel(d, q[0].id)).unwrap();
        cancel_jobs(&ctx).unwrap();
        let j = ctx.db(|d| d.job(q[0].id)).unwrap().unwrap();
        assert_eq!((j.status, j.error.as_str()), (JobStatus::Failed, "cancelled"));
        cancel_jobs(&ctx).unwrap();
        assert!(ctx.db(|d| d.prefixed("cancel:")).unwrap().is_empty(), "the flag goes with the job");
    }

    #[tokio::test]
    async fn retry_flags_whose_events_are_gone_are_dropped() {
        let (_d, ctx, repo) = setup("subscribed = true");
        ctx.db(|d| d.set(&crate::actions::retry_key(&repo, Target::Pr, 9), "fresh=abc,now")).unwrap();
        dispatch(&ctx).unwrap();
        assert_eq!(ctx.db(|d| d.get(&crate::actions::retry_key(&repo, Target::Pr, 9))).unwrap(), None);
    }

    #[tokio::test]
    async fn burst_jobs_limit_counts_within_one_pass() {
        let (d, ctx, repo) = setup("subscribed = true");
        let cfg = Config::parse("daily_job_cap = 1\n[defaults]\ndebounce = \"0s\"").unwrap();
        let ctx = test_ctx(ctx.paths.clone(), cfg, ctx.clones().as_ref().clone());
        let _ = d;
        let now = crate::state::now();
        ctx.db(|db| {
            crate::actions::set_burst(db, Some(crate::actions::Burst { since: now, until: now + 600, jobs: Some(2), concurrency: None }))
        })
        .unwrap();
        let cfg = ctx.cfg();
        for n in 1..=5 {
            intake(&ctx, &cfg, "me", Event { number: n, ..ev(&repo, &n.to_string(), "alice", Role::Member, Trigger::Comment) })
                .await
                .unwrap();
        }
        dispatch(&ctx).unwrap();
        // The burst's 2, and nothing more: the daily cap (1) is already used up by them.
        assert_eq!(ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn monthly_budget_holds_a_repos_jobs() {
        let (_d, ctx, repo) = setup("subscribed = true\nmax_monthly_usd = 5.0");
        let cfg = ctx.cfg();
        let spent = ctx.db(|d| d.create_job(&repo, crate::forge::Target::Pr, 9, "my_prs", "draft", &[])).unwrap();
        let mut j = ctx.db(|d| d.job(spent)).unwrap().unwrap();
        j.status = JobStatus::Done;
        j.meta.cost_usd = Some(5.5);
        ctx.db(|d| d.seed_job(&j)).unwrap();
        intake(&ctx, &cfg, "me", ev(&repo, "1", "alice", Role::Member, Trigger::Comment)).await.unwrap();
        dispatch(&ctx).unwrap();
        assert!(ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap().is_empty(), "over budget: it waits");
        j.meta.cost_usd = Some(1.0);
        ctx.db(|d| d.seed_job(&j)).unwrap();
        dispatch(&ctx).unwrap();
        assert_eq!(ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn review_bot_rounds_are_capped_per_pr() {
        let (_d, ctx, repo) = setup("subscribed = true\nmax_ci_attempts = 1\n[trust]\nallow_bots = [\"rev[bot]\"]");
        let cfg = ctx.cfg();
        let bot = |id: &str| Event { is_bot: true, ..ev(&repo, id, "rev[bot]", Role::None, Trigger::ReviewComment) };
        intake(&ctx, &cfg, "me", bot("1")).await.unwrap();
        dispatch(&ctx).unwrap();
        let jobs = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap();
        assert_eq!(jobs.len(), 1);
        ctx.db(|d| d.set_status(jobs[0].id, JobStatus::Done)).unwrap();
        // Second round: the bot's comment is dropped, alice's in the same batch still gets a job.
        intake(&ctx, &cfg, "me", bot("2")).await.unwrap();
        intake(&ctx, &cfg, "me", ev(&repo, "3", "alice", Role::Member, Trigger::Comment)).await.unwrap();
        dispatch(&ctx).unwrap();
        assert!(ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap().is_empty());
        dispatch(&ctx).unwrap();
        let j = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap();
        assert_eq!(ctx.db(|d| d.job_events(j[0].id)).unwrap().iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["3"]);
    }

    #[tokio::test]
    async fn ci_failure_jobs_stop_at_draft_unless_opted_in() {
        for (toml, want) in [
            ("subscribed = true\nlevel = \"auto\"", Level::Draft),
            ("subscribed = true\nlevel = \"auto\"\nci_auto = true", Level::Auto),
            ("subscribed = true\nlevels = { ci_failure = \"auto\" }", Level::Auto),
        ] {
            let (_d, ctx, repo) = setup(toml);
            let cfg = ctx.cfg();
            intake(&ctx, &cfg, "me", ev(&repo, "1", "me", Role::Owner, Trigger::CiFailure)).await.unwrap();
            dispatch(&ctx).unwrap();
            let jobs = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap();
            assert_eq!(jobs[0].level, want.as_str(), "{toml}");
        }
    }

    #[tokio::test]
    async fn sweeps_go_last_and_leave_a_quarter_of_the_cap() {
        let (d, ctx, repo) = setup("subscribed = true");
        let cfg = Config::parse("daily_job_cap = 4\n[defaults]\ndebounce = \"0s\"").unwrap();
        let ctx = test_ctx(ctx.paths.clone(), cfg, ctx.clones().as_ref().clone());
        let items: Vec<_> = (1..=5).map(|n| crate::forge::Listed { number: n, author: "a".into(), ..Default::default() }).collect();
        crate::sweep::queue(&ctx, &repo, Target::Issue, crate::forge::Verb::Triage, "me", &items, "sweep").unwrap();
        intake(&ctx, &ctx.cfg(), "me", ev(&repo, "pr", "alice", Role::Member, Trigger::Comment)).await.unwrap();
        dispatch(&ctx).unwrap();
        let jobs = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap();
        let mut nums: Vec<u64> = jobs.iter().map(|j| j.number).collect();
        nums.sort_unstable();
        // Your PR (#7) is in; sweeps stop at 3 of the 4 daily jobs.
        assert_eq!(nums, [1, 2, 7], "{nums:?}");
        assert!(jobs.iter().filter(|j| j.number != 7).all(|j| j.mode == "maintainer"));
        drop(d);
    }

    #[tokio::test]
    async fn paused_dispatches_nothing() {
        let (_d, ctx, repo) = setup("subscribed = true");
        let cfg = ctx.cfg();
        ctx.db(|d| d.set("paused", "1")).unwrap();
        intake(&ctx, &cfg, "me", ev(&repo, "1", "alice", Role::Member, Trigger::Comment)).await.unwrap();
        dispatch(&ctx).unwrap();
        assert!(ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap().is_empty());
    }

    #[tokio::test]
    async fn ci_cap_drops_only_ci_events_and_keeps_bot_budget() {
        let (_d, ctx, repo) = setup("subscribed = true\nmax_ci_attempts = 1\n[trust]\nallow_bots = [\"rev[bot]\"]");
        let cfg = ctx.cfg();
        // Exhaust the single CI attempt.
        intake(&ctx, &cfg, "me", ev(&repo, "ci1", "me", Role::Owner, Trigger::CiFailure)).await.unwrap();
        dispatch(&ctx).unwrap();
        let jobs = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap();
        assert_eq!(jobs.len(), 1);
        ctx.db(|d| d.set_status(jobs[0].id, JobStatus::Done)).unwrap();
        // Batch containing a CI failure + a bot comment + a human comment: CI cap trips,
        // only CI event is dropped, bot rounds aren't consumed, and the remaining comments dispatch next tick.
        intake(&ctx, &cfg, "me", ev(&repo, "ci2", "me", Role::Owner, Trigger::CiFailure)).await.unwrap();
        intake(&ctx, &cfg, "me", Event { is_bot: true, ..ev(&repo, "b1", "rev[bot]", Role::None, Trigger::ReviewComment) }).await.unwrap();
        intake(&ctx, &cfg, "me", ev(&repo, "h1", "alice", Role::Member, Trigger::Comment)).await.unwrap();
        dispatch(&ctx).unwrap();
        assert!(ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap().is_empty());
        assert_eq!(ctx.db(|d| d.bot_rounds(&repo, Target::Pr, 7)).unwrap(), 0, "dropped CI batch must not burn bot_rounds");
        // Next tick dispatches the human + bot comments cleanly.
        dispatch(&ctx).unwrap();
        let queued = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap();
        assert_eq!(queued.len(), 1);
        let mut ev_ids: Vec<String> = ctx.db(|d| d.job_events(queued[0].id)).unwrap().into_iter().map(|e| e.id).collect();
        ev_ids.sort();
        assert_eq!(ev_ids, vec!["b1", "h1"]);
    }

    #[tokio::test]
    async fn approved_delivery_waits_while_another_job_runs_on_same_repo() {
        let (_d, ctx, repo) = setup("subscribed = true");
        let ctx = Arc::new(ctx);
        let running_id = ctx.db(|d| d.create_job(&repo, Target::Pr, 1, "my_prs", "draft", &[])).unwrap();
        let approved_id = ctx.db(|d| d.create_job(&repo, Target::Pr, 2, "my_prs", "draft", &[])).unwrap();
        ctx.db(|d| d.set_status(running_id, JobStatus::Running)).unwrap();
        ctx.db(|d| d.set_status(approved_id, JobStatus::Approved)).unwrap();
        ctx.running.lock().unwrap().insert(running_id, repo.clone());
        start_jobs(&ctx).unwrap();
        assert!(
            !ctx.running.lock().unwrap().contains_key(&approved_id),
            "approved delivery must not overlap an active job on the same clone"
        );
    }

    #[tokio::test]
    async fn jobs_wait_while_their_forge_is_unreachable() {
        use crate::forge::github::GitHub;
        use crate::http::Api;
        let (_d, ctx, repo) = setup("subscribed = true");
        let ctx = Arc::new(ctx);
        // A port nothing listens on any more.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let api = Api::new(&format!("http://127.0.0.1:{port}"), "t".to_string().into(), false).unwrap();
        ctx.set_forge((ForgeKind::GitHub, "github.com".into()), Arc::new(Forge::GitHub(GitHub::new("github.com", api))));
        let queued = ctx.db(|d| d.create_job(&repo, Target::Pr, 1, "my_prs", "draft", &[])).unwrap();
        let approved = ctx.db(|d| d.create_job(&repo, Target::Pr, 2, "my_prs", "draft", &[])).unwrap();
        ctx.db(|d| d.set_status(approved, JobStatus::Approved)).unwrap();
        let idle = async || {
            while !ctx.running.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        for _ in 0..2 {
            start_jobs(&ctx).unwrap();
            tokio::time::timeout(Duration::from_secs(20), idle()).await.unwrap();
            ctx.offline.lock().unwrap().remove(&(ForgeKind::GitHub, "github.com".to_string())).expect("marked offline");
        }
        let status = |id| ctx.db(|d| d.job(id)).unwrap().unwrap().status;
        assert_eq!((status(queued), status(approved)), (JobStatus::Queued, JobStatus::Approved));
        // Not tried again until the wait is over.
        ctx.offline.lock().unwrap().insert((ForgeKind::GitHub, "github.com".into()), Instant::now() + OFFLINE_RETRY);
        start_jobs(&ctx).unwrap();
        assert!(ctx.running.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn lock_clone_serializes_concurrent_access() {
        let (d, ctx, _repo) = setup("subscribed = true");
        let clone = d.path().join("clone");
        std::fs::create_dir_all(&clone).unwrap();
        let ctx = Arc::new(ctx);
        let g = ctx.lock_clone(&clone).await;
        let c2 = ctx.clone();
        let p2 = clone.join(".");
        let acquired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let a2 = acquired.clone();
        let waiter = tokio::spawn(async move {
            let _g2 = c2.lock_clone(&p2).await;
            a2.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!acquired.load(std::sync::atomic::Ordering::SeqCst));
        drop(g);
        waiter.await.unwrap();
        assert!(acquired.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn pr_and_issue_with_same_number_dispatch_separately() {
        let (_d, ctx, repo) = setup("subscribed = true\n[maintainer]\nenabled = true");
        let cfg = ctx.cfg();
        let pr_ev = Event { number: 5, target: Target::Pr, ..ev(&repo, "mr5", "alice", Role::Member, Trigger::Comment) };
        let issue_ev = Event {
            number: 5,
            target: Target::Issue,
            verb: Some(crate::forge::Verb::Triage),
            ..ev(&repo, "iss5", "alice", Role::Member, Trigger::Comment)
        };
        intake(&ctx, &cfg, "me", pr_ev).await.unwrap();
        intake(&ctx, &cfg, "me", issue_ev).await.unwrap();
        dispatch(&ctx).unwrap();
        let mut jobs = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap();
        jobs.sort_by_key(|j| j.target);
        assert_eq!(jobs.len(), 2, "GitLab MR !5 and issue #5 must not merge into one job");
        assert_eq!((jobs[0].target, jobs[0].number), (Target::Pr, 5));
        assert_eq!((jobs[1].target, jobs[1].number), (Target::Issue, 5));
    }

    #[tokio::test]
    async fn mixed_case_repo_from_forge_matches_local_clone() {
        let (d, ctx, repo) = setup("subscribed = true");
        let mut clones = CloneMap::new();
        clones.insert(repo.clone(), d.path().join("clone"));
        let ctx = test_ctx(ctx.paths.clone(), (*ctx.cfg()).clone(), clones);
        let upper = RepoId::new(ForgeKind::GitHub, "github.com", "O/R");
        assert_eq!(ctx.clone_for(&upper), Some(d.path().join("clone")));
        intake(&ctx, &ctx.cfg(), "me", ev(&upper, "c1", "alice", Role::Member, Trigger::Comment)).await.unwrap();
        dispatch(&ctx).unwrap();
        let jobs = ctx.db(|d| d.jobs_with(JobStatus::Queued)).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].repo, repo, "canonicalized to local clone repo casing");
    }
}
