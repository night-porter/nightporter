//! GitHub: notifications polling, PR details, replies, thread resolution, the open-PR sweep.

use super::ghlike::{self, ListItem};
use super::{Cursor, Event, PrInfo, RepoId, Role, Target, Trigger, Verb, newer, now_iso, parse_command};
use crate::forge::ForgeKind;
use crate::http::{Api, Got};
use anyhow::{Context, Result};
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;
use std::fmt::Write as _;

pub struct GitHub {
    pub host: String,
    pub me: String,
    /// The token user's numeric id: commands on PRs are only taken from this id.
    pub me_id: u64,
    pub api: Api,
    /// Watched repos, maintainer labels, and sweep interval (updated on config reload).
    pub watch: std::sync::RwLock<super::WatchConfig>,
    team_cache: super::Ttl<String, Vec<String>>,
    perm_cache: super::Ttl<String, Role>,
}

#[derive(Deserialize)]
struct User {
    login: String,
    #[serde(default)]
    id: u64,
    #[serde(rename = "type", default)]
    kind: String,
}

impl User {
    fn is_bot(&self) -> bool {
        self.kind == "Bot" || self.login.ends_with("[bot]")
    }
}

#[derive(Deserialize)]
struct Thread {
    reason: String,
    updated_at: String,
    subject: Subject,
    repository: Repo,
}
#[derive(Deserialize)]
struct Subject {
    #[serde(rename = "type")]
    kind: String,
    url: Option<String>,
}
#[derive(Deserialize)]
struct Repo {
    full_name: String,
}

#[derive(Deserialize)]
struct Comment {
    id: u64,
    user: User,
    #[serde(default)]
    author_association: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    created_at: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<u64>,
    #[serde(default)]
    in_reply_to_id: Option<u64>,
    /// Set when a GitHub App posted this on the user's behalf.
    #[serde(default)]
    performed_via_github_app: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Review {
    id: u64,
    user: Option<User>,
    #[serde(default)]
    author_association: String,
    #[serde(default)]
    body: String,
    state: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    submitted_at: Option<String>,
}

#[derive(Deserialize)]
struct IssueEvent {
    id: u64,
    event: String,
    actor: Option<User>,
    label: Option<Label>,
    created_at: String,
}
#[derive(Deserialize)]
struct Label {
    name: String,
}

/// Issue numbers of `repo` on one page of Project items whose iteration is `iteration`
/// (`@current`: started on or before `today` and not yet over).
fn iteration_matches(page: &serde_json::Value, repo: &str, iteration: &str, today: &str) -> Vec<u64> {
    let current = |it: &serde_json::Value| -> bool {
        let (Some(start), Some(days)) = (it["startDate"].as_str(), it["duration"].as_i64()) else { return false };
        let Ok(start) = start.parse::<jiff::civil::Date>() else { return false };
        let Ok(today) = today.parse::<jiff::civil::Date>() else { return false };
        start <= today && today < start.checked_add(jiff::Span::new().days(days)).unwrap_or(start)
    };
    page["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|n| n.pointer("/content/repository/nameWithOwner").and_then(|r| r.as_str()).is_some_and(|r| r.eq_ignore_ascii_case(repo)))
        .filter(|n| {
            n.pointer("/fieldValues/nodes").and_then(|v| v.as_array()).into_iter().flatten().any(|it| {
                if iteration == "@current" { current(it) } else { it["title"].as_str().is_some_and(|t| t.eq_ignore_ascii_case(iteration)) }
            })
        })
        .filter_map(|n| n.pointer("/content/number").and_then(serde_json::Value::as_u64))
        .collect()
}

/// What a branch's rulesets leave out of "checks must pass and someone else approves the latest
/// push", or `None` if they require all of it.
fn github_rules_gap(rules: &[serde_json::Value]) -> Option<String> {
    let of = |t: &str| -> Vec<&serde_json::Value> { rules.iter().filter(|r| r["type"] == t).map(|r| &r["parameters"]).collect() };
    let reviewed = of("pull_request")
        .into_iter()
        .any(|p| p["required_approving_review_count"].as_u64().unwrap_or(0) >= 1 && p["require_last_push_approval"] == true);
    let checked = of("required_status_checks").into_iter().any(|p| p["required_status_checks"].as_array().is_some_and(|c| !c.is_empty()));
    match (reviewed, checked) {
        (true, true) => None,
        (false, _) => Some("its rules don't require an approval of the latest push".into()),
        (true, false) => Some("its rules don't require any status checks".into()),
    }
}

/// The same for classic branch protection, which must also bind admins (the token's user often
/// is one, on their own repos).
fn github_protection_gap(p: &serde_json::Value) -> Option<String> {
    if p.pointer("/enforce_admins/enabled") != Some(&serde_json::json!(true)) {
        return Some("its branch protection doesn't apply to admins".into());
    }
    let r = &p["required_pull_request_reviews"];
    let reviewed = r["required_approving_review_count"].as_u64().unwrap_or(0) >= 1 && r["require_last_push_approval"] == true;
    let c = &p["required_status_checks"];
    let checked = ["contexts", "checks"].iter().any(|k| c[*k].as_array().is_some_and(|a| !a.is_empty()));
    match (reviewed, checked) {
        (true, true) => None,
        (false, _) => Some("its branch protection doesn't require an approval of the latest push".into()),
        (true, false) => Some("its branch protection doesn't require any status checks".into()),
    }
}

impl GitHub {
    pub fn new(host: &str, api: Api) -> Self {
        Self {
            host: host.into(),
            me: String::new(),
            me_id: 0,
            api,
            watch: std::sync::RwLock::new(super::WatchConfig::default()),
            team_cache: super::Ttl::default(),
            perm_cache: super::Ttl::default(),
        }
    }

    pub fn api_base(host: &str) -> String {
        if host == "github.com" { "https://api.github.com".into() } else { format!("https://{host}/api/v3") }
    }

    fn repo(&self, full: &str) -> RepoId {
        RepoId::new(ForgeKind::GitHub, &self.host, full)
    }

    pub async fn login(&mut self) -> Result<()> {
        let u: User = self.api.get("/user").await.context("GitHub login")?;
        self.me = u.login;
        self.me_id = u.id;
        Ok(())
    }

    pub async fn poll(&self, cur: &mut Cursor) -> Result<Vec<Event>> {
        let watch = self.watch.read().unwrap().clone();
        // Overlapping window: forges index late and clocks drift. Repeats are de-duplicated.
        let since = cur.since.as_deref().map(super::overlap);
        let mut path = "/notifications?all=true&per_page=50".to_string();
        if let Some(s) = &since {
            let _ = write!(path, "&since={s}");
        }
        let started = now_iso();
        let mut out = Vec::new();
        match self.api.get_cond::<Vec<Thread>>(&path, cur.last_modified.as_deref()).await? {
            Got::NotModified => {}
            Got::Fresh(mut threads, headers) => {
                cur.poll_interval_secs = headers.get("x-poll-interval").and_then(|v| v.to_str().ok()?.parse().ok());
                let mut next = crate::http::next_link(&headers).filter(|u| self.api.is_ours(u));
                for _ in 0..10 {
                    let Some(p) = next.take() else { break };
                    if let Got::Fresh(more, h) = self.api.get_cond::<Vec<Thread>>(&p, None).await? {
                        threads.extend(more);
                        next = crate::http::next_link(&h).filter(|u| self.api.is_ours(u));
                    }
                }
                let mut failed = false;
                for t in threads.iter().filter(|t| watch.subscribed.contains(&t.repository.full_name.to_ascii_lowercase())) {
                    if let Err(e) = self.thread_events(t, since.as_deref(), &mut out).await {
                        tracing::warn!("{}: {e:#}", t.repository.full_name);
                        failed = true;
                    }
                }
                // Only move the window forward when everything was read; otherwise retry it.
                if !failed {
                    cur.last_modified = headers.get("last-modified").and_then(|v| v.to_str().ok()).map(String::from);
                    cur.since = Some(started);
                }
            }
        }
        let catch_up = super::catch_up_since(cur.last_sweep, cur.swept);
        if cur.sweep_due(watch.sweep_every) {
            match self.sweep(cur, catch_up.as_deref()).await {
                Ok(evs) => out.extend(evs),
                Err(e) => tracing::warn!("sweep: {e:#}"),
            }
        }
        Ok(out)
    }

    async fn thread_events(&self, t: &Thread, since: Option<&str>, out: &mut Vec<Event>) -> Result<()> {
        let Some(url) = &t.subject.url else { return Ok(()) };
        let number: u64 = url.rsplit('/').next().and_then(|n| n.parse().ok()).unwrap_or(0);
        if number == 0 {
            return Ok(());
        }
        let start = out.len();
        let repo = self.repo(&t.repository.full_name);
        let r = &t.repository.full_name;
        let since_q = since.map(|s| format!("&since={s}")).unwrap_or_default();
        let after = |ts: &str| newer(ts, since);
        let (target, mine) = match t.subject.kind.as_str() {
            "PullRequest" => {
                let p = ghlike::pull(&self.api, r, number).await?;
                let mine = p.user.login.eq_ignore_ascii_case(&self.me);
                // Still waiting for your review (you haven't submitted one since it was asked for).
                if t.reason == "review_requested"
                    && !mine
                    && p.state == "open"
                    && p.requested_reviewers.iter().any(|u| u.login.eq_ignore_ascii_case(&self.me))
                {
                    out.push(Event::review_request(&repo, number, &p.head.sha, &self.me, self.me_id));
                }
                (Target::Pr, mine)
            }
            "Issue" => (Target::Issue, false),
            _ => return Ok(()),
        };
        tracing::debug!("{r}#{number} reason={} updated={}", t.reason, t.updated_at);

        // Conversation comments (PRs and issues).
        let comments: Vec<Comment> = self.api.get_all(&format!("/repos/{r}/issues/{number}/comments?per_page=100{since_q}"), 10).await?;
        for c in comments.into_iter().filter(|c| after(&c.created_at)) {
            let verb = parse_command(&c.body);
            if !mine && verb.is_none() {
                continue;
            }
            out.push(Self::event(&repo, target, number, Trigger::Comment, format!("gh-{}-ic-{}", self.host, c.id), c, verb));
        }

        if target == Target::Pr && mine {
            let rc: Vec<Comment> = self.api.get_all(&format!("/repos/{r}/pulls/{number}/comments?per_page=100{since_q}"), 10).await?;
            for c in rc.into_iter().filter(|c| after(&c.created_at)) {
                let thread = Some(c.in_reply_to_id.unwrap_or(c.id).to_string());
                let mut e = Self::event(&repo, target, number, Trigger::ReviewComment, format!("gh-{}-rc-{}", self.host, c.id), c, None);
                e.thread = thread;
                out.push(e);
            }
            let reviews: Vec<Review> = self.api.get_all(&format!("/repos/{r}/pulls/{number}/reviews?per_page=100"), 20).await?;
            for rv in reviews {
                let Some(at) = rv.submitted_at.clone() else { continue };
                // Approvals without text need no action; empty COMMENTED reviews are just
                // containers for line comments we already picked up.
                if !after(&at) || rv.state == "APPROVED" || rv.state == "PENDING" || (rv.state == "COMMENTED" && rv.body.trim().is_empty())
                {
                    continue;
                }
                let Some(user) = rv.user else { continue };
                let body =
                    if rv.body.trim().is_empty() { format!("(review: {})", rv.state.to_lowercase().replace('_', " ")) } else { rv.body };
                out.push(Event {
                    is_bot: user.is_bot(),
                    author_id: user.id,
                    author: user.login,
                    role: Role::from_github(&rv.author_association),
                    body,
                    url: rv.html_url,
                    created_at: at,
                    ..Event::new(format!("gh-{}-rv-{}", self.host, rv.id), &repo, target, number, Trigger::Review)
                });
            }
        }

        // Maintainer label requests (on issues or others' PRs).
        let label = self.watch.read().unwrap().labels.get(&r.to_ascii_lowercase()).cloned();
        if !mine && let Some(label) = label {
            let evs: Vec<IssueEvent> = self.api.get_all(&format!("/repos/{r}/issues/{number}/events?per_page=100"), 10).await?;
            for ev in evs.into_iter().filter(|e| e.event == "labeled" && after(&e.created_at)) {
                let (Some(l), Some(actor)) = (&ev.label, &ev.actor) else { continue };
                if !l.name.eq_ignore_ascii_case(&label) {
                    continue;
                }
                let role = self.role_of(r, &actor.login).await.unwrap_or(Role::None);
                out.push(Event {
                    author: actor.login.clone(),
                    author_id: actor.id,
                    role,
                    is_bot: actor.is_bot(),
                    body: format!("(label `{label}` added)"),
                    created_at: ev.created_at,
                    verb: Some(Verb::Fix),
                    ..Event::new(format!("gh-{}-label-{}", self.host, ev.id), &repo, target, number, Trigger::Comment)
                });
            }
        }
        self.verify_roles(&t.repository.full_name, &mut out[start..]).await;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn event(repo: &RepoId, target: Target, number: u64, trigger: Trigger, id: String, c: Comment, verb: Option<Verb>) -> Event {
        Event {
            is_bot: c.user.is_bot(),
            author_id: c.user.id,
            author: c.user.login,
            role: Role::from_github(&c.author_association),
            body: c.body,
            url: c.html_url,
            path: c.path,
            line: c.line,
            created_at: c.created_at,
            verb,
            ..Event::new(id, repo, target, number, trigger)
        }
    }

    /// Collaborator permission → role, cached for an hour. Used for labels (no association) and
    /// to check MEMBER/COLLABORATOR associations, which GitHub also gives read-only users.
    async fn role_of(&self, repo: &str, user: &str) -> Result<Role> {
        #[derive(Deserialize)]
        struct P {
            permission: String,
        }
        let key = format!("{repo}:{}", user.to_ascii_lowercase());
        if let Some(r) = self.perm_cache.get(&key) {
            return Ok(r);
        }
        let p: P = self.api.get(&format!("/repos/{repo}/collaborators/{user}/permission")).await?;
        let r = match p.permission.as_str() {
            "admin" => Role::Owner,
            "maintain" => Role::Maintainer,
            "write" => Role::Collaborator,
            _ => Role::Contributor,
        };
        self.perm_cache.put(key, r);
        Ok(r)
    }

    /// Replace association-based MEMBER/COLLABORATOR with the user's real permission.
    async fn verify_roles(&self, repo: &str, events: &mut [Event]) {
        for e in events.iter_mut().filter(|e| matches!(e.role, Role::Member | Role::Collaborator) && !e.is_bot) {
            e.role = self.role_of(repo, &e.author).await.unwrap_or(Role::Contributor);
        }
    }

    /// Slow sweep of the user's open PRs: merge conflicts and failing CI.
    /// Events are keyed by head SHA so each state fires once per push.
    /// The first sweep after install only records state, so PRs that were already red or
    /// conflicted don't all start jobs at once.
    /// `catch_up`: also re-read reviews and comments since then, in case a notification never
    /// came (GitHub sometimes delivers them late, after the poll window has moved on).
    async fn sweep(&self, cur: &mut Cursor, catch_up: Option<&str>) -> Result<Vec<Event>> {
        let subscribed = self.watch.read().unwrap().subscribed.clone();
        let mut out = Vec::new();
        let mut live = HashSet::new();
        for (repo, n) in self.my_open().await? {
            if !subscribed.contains(&repo.path.to_ascii_lowercase()) {
                continue;
            }
            let key = format!("{}#{n}", repo.key());
            live.insert(key.clone());
            let prev = cur.seen_status.get(&key).cloned().unwrap_or_default();
            let r = self.sweep_pr(&repo, n, &prev).await;
            cur.record(key, r, &mut out);
            if let Some(since) = catch_up
                && let Err(e) = self.pr_events(&repo, n, since, &mut out).await
            {
                tracing::warn!("catch up {repo}#{n}: {e:#}");
            }
        }
        cur.seen_status.retain(|k, _| live.contains(k));
        cur.swept = true;
        Ok(out)
    }

    /// Your PR `n`'s reviews and comments since `since`, as if its notification had come in.
    async fn pr_events(&self, repo: &RepoId, n: u64, since: &str, out: &mut Vec<Event>) -> Result<()> {
        let t = Thread {
            reason: "author".into(),
            updated_at: String::new(),
            subject: Subject { kind: "PullRequest".into(), url: Some(format!("/repos/{}/pulls/{n}", repo.path)) },
            repository: Repo { full_name: repo.path.clone() },
        };
        self.thread_events(&t, Some(since), out).await
    }

    pub async fn rescan(&self, repo: &RepoId, since: &str) -> Result<Vec<Event>> {
        let mut out = Vec::new();
        for (r, n) in self.my_open().await?.into_iter().filter(|(r, _)| r.path.eq_ignore_ascii_case(&repo.path)) {
            self.pr_events(&r, n, since, &mut out).await?;
        }
        Ok(out)
    }

    /// `prev` is last sweep's status: a failed job's log is only read the first time a head is red.
    async fn sweep_pr(&self, repo: &RepoId, n: u64, prev: &str) -> Result<(Vec<Event>, String)> {
        #[derive(Deserialize)]
        struct Runs {
            check_runs: Vec<Run>,
        }
        #[derive(Deserialize)]
        struct Run {
            #[serde(default)]
            id: u64,
            name: String,
            conclusion: Option<String>,
            #[serde(default)]
            html_url: String,
            output: Option<Out>,
        }
        #[derive(Deserialize)]
        struct Out {
            title: Option<String>,
            summary: Option<String>,
        }
        let mut out = Vec::new();
        {
            let r = &repo.path;
            let repo = repo.clone();
            let p = ghlike::pull(&self.api, r, n).await?;
            let mut status = Vec::new();
            if p.mergeable_state.as_deref() == Some("dirty") {
                status.push("conflict".to_string());
                out.push(self.state_event(
                    &repo,
                    n,
                    Trigger::MergeConflict,
                    &p.head.sha,
                    format!("This PR has merge conflicts with `{}`.", p.base.name),
                ));
            }
            let runs: Runs = self.api.get(&format!("/repos/{r}/commits/{}/check-runs?per_page=100", p.head.sha)).await?;
            let failed: Vec<&Run> =
                runs.check_runs.iter().filter(|c| matches!(c.conclusion.as_deref(), Some("failure" | "timed_out"))).collect();
            if failed.is_empty() {
                if runs.check_runs.iter().all(|c| c.conclusion.is_some()) && !runs.check_runs.is_empty() {
                    status.push("green".into());
                }
            } else {
                let red = format!("red@{}", p.head.sha);
                let fresh = !prev.split(',').any(|s| s == red);
                status.push(red);
                let mut body = String::from("CI failed:\n");
                let mut logs = 0;
                for f in failed {
                    let o = f.output.as_ref();
                    let _ = writeln!(
                        body,
                        "- {} ({}) {}\n  {}",
                        f.name,
                        f.html_url,
                        o.and_then(|o| o.title.clone()).unwrap_or_default(),
                        o.and_then(|o| o.summary.clone()).unwrap_or_default().chars().take(800).collect::<String>()
                    );
                    // ponytail: the first 3 Actions jobs only; other CI apps keep just their summary.
                    if fresh && f.html_url.contains("/actions/runs/") && logs < 3 {
                        logs += 1;
                        let tail = self.job_log(r, f.id).await;
                        if !tail.is_empty() {
                            let _ = writeln!(body, "  End of its log:\n```\n{}\n```", tail.replace("```", "'''"));
                        }
                    }
                }
                out.push(self.state_event(&repo, n, Trigger::CiFailure, &p.head.sha, body));
            }
            Ok((out, status.join(",")))
        }
    }

    /// The end of a GitHub Actions job's log; empty when it can't be read (expired, no access).
    async fn job_log(&self, r: &str, id: u64) -> String {
        let url = match self.api.location(&format!("/repos/{r}/actions/jobs/{id}/logs")).await {
            Ok(Some(u)) => u,
            Ok(None) => return String::new(),
            Err(e) => {
                tracing::warn!("log of {r} job {id}: {e:#}");
                return String::new();
            }
        };
        // The signed URL needs no token: stream with a bounded rolling tail so huge Actions logs
        // never OOM the daemon.
        let got: Result<String> = async {
            const MAX_TAIL: usize = 512 * 1024;
            const MAX_READ: usize = 16 * 1024 * 1024;
            let mut resp = crate::http::plain().get(&url).send().await?.error_for_status()?;
            let mut tail: Vec<u8> = Vec::new();
            let mut total = 0usize;
            while let Some(chunk) = resp.chunk().await? {
                total = total.saturating_add(chunk.len());
                tail.extend_from_slice(&chunk);
                if tail.len() > MAX_TAIL * 2 {
                    let keep = tail.len() - MAX_TAIL;
                    tail.drain(..keep);
                }
                if total >= MAX_READ {
                    break;
                }
            }
            Ok(String::from_utf8_lossy(&tail).into_owned())
        }
        .await;
        got.map_or_else(
            |e| {
                tracing::warn!("log of {r} job {id}: {e}");
                String::new()
            },
            |t| super::log_tail(&t),
        )
    }

    fn state_event(&self, repo: &RepoId, n: u64, trigger: Trigger, sha: &str, body: String) -> Event {
        let id = format!("gh-{}-{}-{}#{n}-{sha}", self.host, crate::state::enum_str(&trigger), repo.path);
        Event::state(id, repo, n, trigger, &self.me, body)
    }

    pub async fn my_open(&self) -> Result<Vec<(RepoId, u64)>> {
        #[derive(Deserialize)]
        struct S {
            items: Vec<I>,
        }
        #[derive(Deserialize)]
        struct I {
            number: u64,
            repository_url: String,
        }
        let s: S = self.api.get(&format!("/search/issues?q=is:pr+is:open+author:{}&per_page=100", self.me)).await?;
        Ok(s.items
            .into_iter()
            .filter_map(|i| {
                let full = i.repository_url.split("/repos/").nth(1)?;
                Some((self.repo(full), i.number))
            })
            .collect())
    }

    pub async fn pr(&self, repo: &RepoId, n: u64) -> Result<PrInfo> {
        ghlike::pr(&self.api, repo, n).await
    }

    /// See [`super::Forge::iteration_issues`]. Reads up to 20 pages of 100 items.
    pub async fn iteration_issues(&self, repo: &RepoId, project: &str, iteration: &str, today: &str) -> Result<Vec<u64>> {
        let (owner, number) = project.split_once('/').context("project is \"owner/number\"")?;
        let number: u64 = number.parse().context("project is \"owner/number\"")?;
        let gql = format!("{}/graphql", self.api.base.trim_end_matches("/v3"));
        let mut out = Vec::new();
        let mut after = serde_json::Value::Null;
        for _ in 0..20 {
            // An organization's project, else a user's.
            let mut page = serde_json::Value::Null;
            for kind in ["organization", "user"] {
                let q = json!({
                    "query": format!("query($o:String!,$n:Int!,$a:String){{ {kind}(login:$o){{ projectV2(number:$n){{ items(first:100,after:$a){{ pageInfo{{ hasNextPage endCursor }} nodes{{ content{{ ... on Issue{{ number repository{{ nameWithOwner }} }} }} fieldValues(first:100){{ nodes{{ ... on ProjectV2ItemFieldIterationValue{{ title startDate duration }} }} }} }} }} }} }} }}"),
                    "variables": { "o": owner, "n": number, "a": after }
                });
                let v = self.api.send(Method::POST, &gql, &q).await?;
                if let Some(items) = v.pointer(&format!("/data/{kind}/projectV2/items")).filter(|i| !i.is_null()) {
                    page = items.clone();
                    break;
                }
            }
            anyhow::ensure!(!page.is_null(), "can't read project {project} (does the token have read:project?)");
            out.extend(iteration_matches(&page, &repo.path, iteration, today));
            if page.pointer("/pageInfo/hasNextPage") != Some(&json!(true)) {
                return Ok(out);
            }
            after = page.pointer("/pageInfo/endCursor").cloned().unwrap_or_default();
        }
        tracing::warn!("project {project}: read the first 2000 items only; issues past them aren't picked up");
        Ok(out)
    }

    pub async fn assign(&self, repo: &RepoId, n: u64, on: bool) -> Result<()> {
        let m = if on { Method::POST } else { Method::DELETE };
        self.api.send(m, &format!("/repos/{}/issues/{n}/assignees", repo.path), &json!({ "assignees": [self.me] })).await.map(|_| ())
    }

    pub async fn open_items(&self, repo: &RepoId, target: Target) -> Result<Vec<super::Listed>> {
        // `/issues` lists PRs too (with a `pull_request` key); `/pulls` only PRs.
        let path = match target {
            Target::Issue => format!("/repos/{}/issues?state=open&per_page=100", repo.path),
            Target::Pr => format!("/repos/{}/pulls?state=open&per_page=100", repo.path),
            Target::Jira => anyhow::bail!("a Jira issue isn't on the forge"),
        };
        let items: Vec<ListItem> = self.api.get_all(&path, super::LIST_PAGES).await?;
        Ok(items.into_iter().filter(|i| target == Target::Pr || i.pull_request.is_none()).map(ListItem::listed).collect())
    }

    pub async fn issue(&self, repo: &RepoId, n: u64) -> Result<super::IssueInfo> {
        ghlike::issue(&self.api, repo, n).await
    }

    pub async fn reply(&self, repo: &RepoId, _target: Target, n: u64, to: Option<&Event>, body: &str) -> Result<()> {
        let r = &repo.path;
        match to {
            Some(e) if e.trigger == Trigger::ReviewComment && e.thread.is_some() => {
                let id = e.thread.as_deref().unwrap_or_default();
                self.api.send(Method::POST, &format!("/repos/{r}/pulls/{n}/comments/{id}/replies"), &json!({ "body": body })).await?;
            }
            _ => ghlike::comment(&self.api, repo, n, body).await?,
        }
        Ok(())
    }

    /// Resolve the review thread containing comment `comment_id` (GraphQL only).
    pub async fn resolve(&self, repo: &RepoId, _n: u64, comment_id: &str) -> Result<()> {
        let gql = format!("{}/graphql", self.api.base.trim_end_matches("/v3"));
        let node: serde_json::Value = self.api.get(&format!("/repos/{}/pulls/comments/{comment_id}", repo.path)).await?;
        // Find the thread via the comment's node id.
        let q = json!({
            "query": "query($id:ID!){ node(id:$id){ ... on PullRequestReviewComment { pullRequestReview { pullRequest { reviewThreads(first:100){ nodes { id isResolved comments(first:1){ nodes { databaseId } } } } } } } } }",
            "variables": { "id": node.get("node_id").and_then(|v| v.as_str()).unwrap_or_default() }
        });
        let v = self.api.send(Method::POST, &gql, &q).await?;
        let want: u64 = comment_id.parse().unwrap_or(0);
        let threads = v
            .pointer("/data/node/pullRequestReview/pullRequest/reviewThreads/nodes")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();
        for t in threads {
            let first = t.pointer("/comments/nodes/0/databaseId").and_then(serde_json::Value::as_u64);
            if first == Some(want) && t["isResolved"] == false {
                let m = json!({ "query": "mutation($id:ID!){ resolveReviewThread(input:{threadId:$id}){ thread { id } } }", "variables": { "id": t["id"] } });
                self.api.send(Method::POST, &gql, &m).await?;
            }
        }
        Ok(())
    }

    /// PR `n`'s review threads that are unresolved and not yet answered by you, as the event of
    /// each thread's first comment (same id as when it arrives by notification). GraphQL only:
    /// REST doesn't say whether a thread is resolved.
    // ponytail: first 100 threads; page when a PR has more open ones.
    pub async fn open_threads(&self, repo: &RepoId, n: u64) -> Result<Vec<Event>> {
        let (owner, name) = repo.path.split_once('/').context("repo must be owner/name")?;
        let query = json!({
            "query": "query($o:String!,$r:String!,$n:Int!){ repository(owner:$o,name:$r){ pullRequest(number:$n){ reviewThreads(first:100){ nodes { isResolved first:comments(first:1){ nodes { databaseId author { login __typename } body path line createdAt url } } last:comments(last:1){ nodes { author { login } } } } } } } }",
            "variables": { "o": owner, "r": name, "n": n }
        });
        let v = self.api.send(Method::POST, &format!("{}/graphql", self.api.base.trim_end_matches("/v3")), &query).await?;
        let threads = v.pointer("/data/repository/pullRequest/reviewThreads/nodes").and_then(|t| t.as_array()).cloned().unwrap_or_default();
        let text = |v: &serde_json::Value, p: &str| v.pointer(p).and_then(|x| x.as_str()).unwrap_or_default().to_string();
        let mut out = Vec::new();
        for t in threads {
            let c = &t["first"]["nodes"][0];
            let Some(id) = c["databaseId"].as_u64() else { continue };
            if t["isResolved"] != false || text(&t, "/last/nodes/0/author/login").eq_ignore_ascii_case(&self.me) {
                continue;
            }
            // GraphQL gives an app's login without the `[bot]` that REST (and `allow_bots`) use.
            let is_bot = text(c, "/author/__typename") == "Bot";
            let login = text(c, "/author/login");
            out.push(Event {
                is_bot,
                author: if is_bot && !login.ends_with("[bot]") { format!("{login}[bot]") } else { login },
                body: text(c, "/body"),
                url: text(c, "/url"),
                thread: Some(id.to_string()),
                path: c["path"].as_str().map(String::from),
                line: c["line"].as_u64(),
                created_at: text(c, "/createdAt"),
                ..Event::new(format!("gh-{}-rc-{id}", self.host), repo, Target::Pr, n, Trigger::ReviewComment)
            });
        }
        Ok(out)
    }

    pub async fn review(&self, repo: &RepoId, n: u64, verdict: super::ReviewVerdict, body: &str) -> Result<()> {
        let event = match verdict {
            super::ReviewVerdict::Comment => "COMMENT",
            super::ReviewVerdict::RequestChanges => "REQUEST_CHANGES",
            super::ReviewVerdict::Approve => "APPROVE",
        };
        self.api.send(Method::POST, &format!("/repos/{}/pulls/{n}/reviews", repo.path), &json!({ "event": event, "body": body })).await?;
        Ok(())
    }

    pub async fn open_pr(&self, repo: &RepoId, head: &str, base: &str, title: &str, body: &str, draft: bool) -> Result<String> {
        ghlike::open_pr(&self.api, repo, &json!({ "title": title, "head": head, "base": base, "body": body, "draft": draft })).await
    }

    /// Rulesets first (readable with read access), then classic branch protection (needs admin;
    /// a 403/404 means it can't be proven).
    pub async fn merge_gate(&self, repo: &RepoId, base: &str) -> Result<Option<String>> {
        // Not there on older GitHub Enterprise: then only classic protection can prove it.
        let rules: Vec<serde_json::Value> =
            self.api.get(&format!("/repos/{}/rules/branches/{}", repo.path, crate::http::enc(base))).await.unwrap_or_default();
        if let Some(why) = github_rules_gap(&rules) {
            let classic =
                self.api.get::<serde_json::Value>(&format!("/repos/{}/branches/{}/protection", repo.path, crate::http::enc(base))).await;
            return Ok(match classic {
                Ok(p) => github_protection_gap(&p),
                Err(_) => Some(format!("{why}, and its branch protection isn't readable with this token")),
            });
        }
        Ok(None)
    }

    /// Pinned to `sha`: if anyone pushes after it, GitHub won't merge on this request. Uses the
    /// first merge method the repo allows (merge, squash, rebase).
    pub async fn enable_auto_merge(&self, repo: &RepoId, n: u64, sha: &str) -> Result<()> {
        let pr: serde_json::Value = self.api.get(&format!("/repos/{}/pulls/{n}", repo.path)).await?;
        let r: serde_json::Value = self.api.get(&format!("/repos/{}", repo.path)).await?;
        let method = [("allow_merge_commit", "MERGE"), ("allow_squash_merge", "SQUASH"), ("allow_rebase_merge", "REBASE")]
            .into_iter()
            .find(|(k, _)| r[*k] != false)
            .map_or("MERGE", |(_, m)| m);
        let m = json!({
            "query": "mutation($id:ID!,$m:PullRequestMergeMethod!,$sha:GitObjectID!){ enablePullRequestAutoMerge(input:{pullRequestId:$id,mergeMethod:$m,expectedHeadOid:$sha}){ clientMutationId } }",
            "variables": { "id": pr["node_id"], "m": method, "sha": sha }
        });
        let v = self.api.send(Method::POST, &format!("{}/graphql", self.api.base.trim_end_matches("/v3")), &m).await?;
        if let Some(e) = v.pointer("/errors/0/message").and_then(|m| m.as_str()) {
            anyhow::bail!("{e}");
        }
        Ok(())
    }

    pub async fn controls(&self, repo: &RepoId, _target: Target, n: u64, since: &str) -> Result<Vec<super::ControlComment>> {
        let cs: Vec<Comment> =
            self.api.get_all(&format!("/repos/{}/issues/{n}/comments?per_page=100&since={since}", repo.path), 10).await?;
        Ok(cs
            .into_iter()
            .filter_map(|c| {
                let via_app = c.performed_via_github_app.as_ref().is_some_and(|v| !v.is_null());
                let control = super::control_of(self.me_id, c.user.id, via_app, &c.body, &c.created_at, &c.updated_at, since)?;
                Some(super::ControlComment { id: c.id.to_string(), control })
            })
            .collect())
    }

    pub async fn ack(&self, repo: &RepoId, _target: Target, _n: u64, comment: &str) -> Result<()> {
        ghlike::ack(&self.api, repo, comment).await
    }

    /// `org/team` membership, cached for an hour.
    pub async fn in_team(&self, team: &str, user: &str) -> Result<bool> {
        let (org, slug) = team.split_once('/').context("team must be org/team")?;
        let fetch = async {
            let members: Vec<User> = self.api.get_every(&format!("/orgs/{org}/teams/{slug}/members?per_page=100"), 100).await?;
            Ok(members.into_iter().map(|u| u.login).collect())
        };
        self.team_cache.member(team, user, fetch).await
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn merge_needs_checks_and_an_approval_of_the_latest_push() {
        let v = |j: &str| serde_json::from_str::<serde_json::Value>(j).unwrap();
        let pr = |n: u64, last: bool| {
            format!(
                r#"{{"type":"pull_request","parameters":{{"required_approving_review_count":{n},"require_last_push_approval":{last}}}}}"#
            )
        };
        let ci = r#"{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"ci"}]}}"#;
        let rules = |xs: &[&str]| v(&format!("[{}]", xs.join(","))).as_array().unwrap().clone();
        assert_eq!(super::github_rules_gap(&rules(&[&pr(1, true), ci])), None);
        assert!(super::github_rules_gap(&rules(&[&pr(1, false), ci])).is_some(), "a push after the approval could merge unreviewed");
        assert!(super::github_rules_gap(&rules(&[&pr(0, true), ci])).is_some());
        assert!(super::github_rules_gap(&rules(&[&pr(2, true)])).unwrap().contains("status checks"));
        assert!(super::github_rules_gap(&[]).is_some());
        let classic = v(
            r#"{"enforce_admins":{"enabled":true},"required_pull_request_reviews":{"required_approving_review_count":1,"require_last_push_approval":true},"required_status_checks":{"contexts":["ci"]}}"#,
        );
        assert_eq!(super::github_protection_gap(&classic), None);
        let mut admins_exempt = classic.clone();
        admins_exempt["enforce_admins"]["enabled"] = false.into();
        assert!(super::github_protection_gap(&admins_exempt).unwrap().contains("admins"));
        assert!(super::github_protection_gap(&v("{}")).is_some());
    }

    #[test]
    fn iteration_picks_this_repos_issues_in_the_running_iteration() {
        let item = |n: u64, repo: &str, title: &str, start: &str| {
            serde_json::json!({ "content": { "number": n, "repository": { "nameWithOwner": repo } },
                "fieldValues": { "nodes": [ {}, { "title": title, "startDate": start, "duration": 14 } ] } })
        };
        let page = serde_json::json!({ "nodes": [
            item(1, "o/r", "Sprint 41", "2026-11-02"),
            item(2, "o/r", "Sprint 42", "2026-11-16"),
            item(3, "o/other", "Sprint 42", "2026-11-16"),
            item(4, "O/R", "Sprint 42", "2026-11-16"),
            { "content": {}, "fieldValues": { "nodes": [] } },
        ]});
        assert_eq!(super::iteration_matches(&page, "o/r", "@current", "2026-11-16"), [2, 4]);
        assert_eq!(super::iteration_matches(&page, "o/r", "@current", "2026-11-15"), [1], "the last day of 41");
        assert_eq!(super::iteration_matches(&page, "o/r", "sprint 41", "2026-12-25"), [1]);
    }
}
