---
description: "Night Porter recipes: levels per repo, working hours, trust rules, limits and budgets, sandboxing, DDEV and Docker environments, maintainer mode and replies."
---

# Advanced recipes

Each recipe goes in `~/.config/nightporter/config.toml` under `[defaults]`, or in a repo file
(`repos/<forge>/<owner>/<repo>.toml`) to apply to one repo. The daemon picks up changes when you
save. See the [configuration reference](/configuration) for every key.

## Different levels per repo

Let it run on its own on a side project, but only suggest on the one that pays the bills:

```toml
# config.toml
[defaults]
level = "draft"
```

```toml
# repos/github/me/dotfiles.toml
subscribed = true
level = "auto"
```

```toml
# repos/github/acme/payments.toml
subscribed = true
level = "suggest"
[checks]
protected = ["migrations/**", "src/billing/**"]
```

## Working hours

Several windows a day, a window across midnight, and a different timezone:

```toml
[[defaults.schedule]]
days = "mon-fri"
windows = ["08:00-09:00", "17:00-22:00"]

[[defaults.schedule]]
days = "sat,sun"
windows = ["22:00-06:00"]
tz = "Europe/Zurich"
```

Events outside the windows are queued and run when the next window opens.

A window can also change the `level`, `agent` and `notify` list while it is open. Draft and a
desktop notification during the day, auto and your phone overnight:

```toml
[defaults]
notify = ["desktop"]

[[defaults.schedule]]
days = "mon-fri"
windows = ["09:00-18:00"]
level = "draft"

[[defaults.schedule]]
days = "daily"
windows = ["18:00-09:00"]
level = "auto"
notify = ["phone"]          # a [[notifications.targets]] name
```

The first window that is open wins. What it doesn't set comes from the repo's settings. Names in
`notify` must be `desktop` or a target, or the config won't load. The level is chosen when a
job is created, the agent when it starts, and the `notify` list when the notification is sent.
A window's `level` can't get past the [limits](/configuration#limits-that-config-cannot-change):
with `trust.open` it still stops at `suggest`, and CI-failure jobs still stop at `draft` unless
`ci_auto` is on. The TUI's schedule field only edits days and times; use `e` for the rest.

## Who it listens to

```toml
[defaults.trust]
roles = ["owner", "maintainer", "member", "collaborator"]
allow_users = ["alice"]
deny_users = ["mallory"]
allow_teams = ["acme/core"]
allow_bots = ["coderabbitai[bot]"]
```

A repo file can add people to these lists, but it can’t remove a global deny. Everyone else
goes to the inbox.

Bots are never trusted by role. A bot that isn’t in `allow_bots` is dropped, not sent to the inbox,
so add review bots like CodeRabbit by name if you want Night Porter to act on them.

### Review bots

Once a bot is in `allow_bots`, every job on your own PR also reads the PR's review threads and
takes the bot's unresolved ones that you haven't answered yet, so the agent works through the
whole review, not only the comment that started the job. That covers a job started by a failing
"review score" check (Greptile's confidence gate, say) and comments the bot left before you
allowed it. GitHub only for now.

```toml
[defaults.trust]
allow_bots = ["greptile-apps[bot]"]
```

After a job pushes commits for a bot's findings, Night Porter asks the bot for a new review when
it has a command for that (Greptile: an `@greptile review` comment, posted as you). The new
review's comments start the next job. This stops after `max_ci_attempts` rounds (3) per PR:
further comments from the bot on that PR are dropped and you get a notification.

`trust.open = true` lets anyone through, and caps the level at `suggest`.

## Only some triggers

```toml
# repos/github/acme/web.toml
subscribed = true
triggers = ["ci_failure", "merge_conflict"]   # leave review comments to humans
```

The triggers are `review_comment`, `review`, `comment`, `ci_failure` and `merge_conflict`.

## Limits and budgets

```toml
# config.toml
max_concurrent_jobs = 2
daily_job_cap = 50
min_free_gb = 5

[defaults]
timeout = "30m"
max_budget_usd = 2.0      # Claude Code only
max_ci_attempts = 3
```

## Agent options

```toml
[defaults]
agent = "claude"                                # or "opencode", "codex", "gemini"
agent_args = ["--model", "opus"]
allow_commands = ["npm test", "npm run lint"]   # prefix match, Claude Code and Gemini CLI
prompt = "prompts/house-style.md"               # relative to the config dir
```

`allow_commands = ["*"]` (Claude Code) lets the agent run any command, which it needs to run a
project's checks the way CI does (`APP_KEY=… php artisan test`, pipes, one-off scripts). The deny
list still applies (no `git push`, no forge CLIs), and with the sandbox on every command stays
inside it: writes only in the worktree, no credentials, no network beyond `sandbox_domains`. With
`sandbox = false` it means any command as you, so don't combine the two on repos you don't own.

`nightporter repo <owner/name>` shows what all of this adds up to for one repo, including the
contents of your prompt files and the repo's own `CLAUDE.md` / `AGENTS.md`.

## Sandboxing

With Claude Code, every shell command the agent runs goes in the OS sandbox (Seatbelt on macOS,
bubblewrap on Linux). If the sandbox can’t start, the job doesn’t run.

Commands can't read your home folder, apart from the worktree and common toolchain folders
(`~/.cargo`, `~/.rustup`, `~/.npm`, `~/.nvm`, `~/go`, `~/.composer`, `~/.cache` and similar).
Credential files inside those (`~/.cargo/credentials.toml`, `~/.composer/auth.json`, …) stay
blocked. If a build needs something else, allow that folder:

```toml
[defaults]
sandbox_read_allow = ["~/.config/mytool"]
```

The agent gets its own git config with only your name and email (as git would use them in that
repo), so your `~/.gitconfig` with its credential helpers stays out of reach.

Commands have no network access unless you allow a domain:

```toml
[defaults]
sandbox_domains = ["registry.npmjs.org"]
```

Tests that need Docker or DDEV sockets don’t work inside the sandbox. Turn it off for that repo
only:

```toml
# repos/gitlab/project/token.toml
sandbox = false
```

### Codex

With `agent = "codex"`, Night Porter runs `codex exec` in Codex's own OS sandbox:
`--sandbox workspace-write` with the network off, `read-only` for review jobs, and
`danger-full-access` only when `sandbox = false`. Your `~/.codex/config.toml` and execpolicy rules
are ignored (`--ignore-user-config --ignore-rules --ephemeral`); the login still comes from
`CODEX_HOME`. Codex has no per-command allow list, so `allow_commands` and `sandbox_domains`
don't apply, and `max_budget_usd` is Claude Code only. Install it with
`npm install -g @openai/codex` or `brew install --cask codex`, then run `codex` once to log in.

### Gemini CLI

::: warning Experimental
Gemini CLI support is new in 0.3 and hasn't been run against a real Gemini CLI yet, only
against tests. Try it on a repo where `draft` or `suggest` is the level, and
[report](/reporting-issues) what you see.
:::

With `agent = "gemini"`, Night Porter runs `gemini -p` (0.67 or newer; older versions are
refused because they ignore the sandbox setting) with:

- its own system settings file (`GEMINI_CLI_SYSTEM_SETTINGS_PATH`, which wins over your
  `~/.gemini/settings.json`): Gemini's tool sandbox on (Seatbelt on macOS, bubblewrap on Linux),
  network off for commands, hooks off, auto-update off, the repo's `.env` not loaded;
- its own admin policy (`--admin-policy`, which wins over your policies): only the git
  subcommands Night Porter allows plus your `allow_commands`, the usual deny list, no web tools,
  and no command may ask to widen the sandbox;
- `--approval-mode default` (never YOLO), `--extensions none` and no MCP servers.

The sandbox lets commands read the worktree, its git dir and the folders on your `PATH` (plus
their parent when they end in `bin`, e.g. `~/.cargo`), and write the worktree and temp folders.
`sandbox_read_allow` and `sandbox_domains` don't apply. A branch that carries
`.gemini/settings.json` or `.gemini/.env` isn't run with Gemini CLI: headless Gemini has to trust
the workspace, and it would load those files. `sandbox = false` turns the tool sandbox off.
Gemini CLI itself won't edit build files (`package.json`, lockfiles, `Cargo.toml`,
`Makefile`, `Dockerfile`, …) without a person confirming, so in these unattended runs it can't
change them. Gemini CLI reports no cost, so `max_budget_usd` doesn't apply. Install it with
`npm install -g @google/gemini-cli`; it needs a paid `GEMINI_API_KEY` in the daemon's
environment, or a Gemini Code Assist Standard/Enterprise login (Google moved consumer accounts to
Antigravity in June 2026).

### Antigravity CLI (`agy`)

::: warning Experimental
Antigravity CLI support is new in 0.9. Its headless streaming flags have been checked against a live
`agy` CLI, while full end-to-end PR job isolation is still experimental. Start on a repo at `draft`
or `suggest` and [report](/reporting-issues) what you see.
:::

With `agent = "agy"`, Night Porter runs `agy` in headless `stream-json` mode (`--input-format
stream-json --output-format stream-json --disable-slash-commands`, `--print-timeout`, and
`--sandbox` when `sandbox = true`), feeding the prompt over stdin so it never appears in `ps`. It
also passes a session-only `--settings` file that denies web/browser/MCP and destructive shell
commands (and denies write/command tools during read-only steps).

Because `agy` can still load workspace or user plugins and MCP config that Night Porter cannot
strictly disable, untrusted PR reviews with `agy` require run approval before the agent starts
(same as Codex and OpenCode). `allow_commands`, `sandbox_domains`, `sandbox_read_allow` and
`max_budget_usd` don't apply. You can also take over any job in Antigravity CLI interactively with
`handoff_agent = "agy"` (`agy -i`).

Cursor CLI and Amp aren't supported: neither can run a job with only Night Porter's settings
(both load sandbox, hook or permission files from the repo, which override yours) and a sandbox
that fails closed. See the [threat model](/threat-model#agent-sandboxes).

OpenCode has no sandbox.

## Dependencies and tests

A fresh worktree has no `vendor/` or `node_modules/`, and the agent's commands have no network,
so by default it can't run your tests. Let Night Porter install from your lockfiles before the
agent starts:

```toml
[defaults.env]
install = true
```

It runs the install for each lockfile in the repo root: `composer install`, `npm ci`,
`pnpm install --frozen-lockfile`, `yarn install --frozen-lockfile`, `cargo fetch --locked`. These
run outside the sandbox with your own tools and registry logins, like `env.setup` commands, so
the repo's install scripts run as you. They never run for a read-only review of someone else's
code, and other people's branches wait for your run approval first. A failed install doesn't
stop the job; the agent says what it couldn't run.

With that and `allow_commands = ["*"]`, the agent runs the tests, linters and static analysis
that cover its change and says which ones it ran.

## Signed commits

If your git config has `commit.gpgsign = true`, Night Porter signs the agent's commits with your
own signing setup (GPG or SSH key, whatever `git commit -S` uses in that clone). The agent never
sees the key: its commits are unsigned, and the daemon re-creates them signed before the checks
run, so the commit you review is the one that's pushed. If signing fails (a key waiting for a
passphrase, say), the job waits for you with a failed `signing` check. Nothing to configure.

## Environments (DDEV, Docker, …)

Start a stack before the agent runs and stop it afterwards. Each worktree gets its own:

```toml
# repos/gitlab/project/token.toml
subscribed = true
allow_commands = ["ddev phpunit", "ddev exec phpcs"]
[env]
setup = ["ddev config --project-type=drupal11 --project-name=np-{repo}-{n} --auto", "ddev start", "ddev composer install"]
teardown = ["ddev stop"]
cleanup = ["ddev delete -O -y"]
prompt = "prompts/drupal.md"
```

`teardown` runs after each job, `cleanup` when the worktree is removed.

## Maintainer mode

Work on other people’s issues and MRs, but only when a trusted person asks: with the label, or a
`/nightporter triage`, `reproduce`, `fix` or `review` comment.

```toml
[defaults.maintainer]    # or [maintainer] in a repo file
enabled = true
label = "nightporter"
```

Maintainer mode is capped at `draft`, so you always approve before anything is pushed or posted.

- The label means the same as `/nightporter fix`.
- `fix` on an issue pushes a new `nightporter/issue-<n>` branch and opens a **draft** PR/MR that
  closes the issue.
- `triage`, `review` and `reproduce` only reply; they never push code.
- When the work would run someone else’s code (their PR, or `reproduce` with an environment or
  allowed commands), the job first waits as **NEEDS RUN APPROVAL**. Check the build files it lists,
  then press `a` to let it run on that exact commit.
- `review` doesn't run the PR's code, so with Claude Code or Gemini CLI it starts without that
  approval: no tests, no environment, read-only. Set `review_runs_code = true` to have reviews run
  your `allow_commands` (tests) too, after you approve the run. Codex and OpenCode reviews always
  wait for approval.
- `triage` first checks whether the code already does what the issue asks. If it does, the reply
  says so, with the files, commits and release tags that show it, and recommends closing the
  issue. Night Porter never closes it for you.
- Replies stick to the code. A check the agent didn't run is marked "Not verified locally."; why
  it didn't is in the job log, not in the comment.

### Review requests

When someone asks for your review on a GitHub PR, Night Porter can prepare one: the agent reads
the PR and writes a review (summary, issues with file and line, security, tests, a verdict)
that waits for you in the TUI.

```toml
[maintainer]
enabled = true
review_requests = true
level = "suggest"          # optional: copy-paste text, nothing is posted
```

It runs once per PR head while your review is still requested, so a re-request after new pushes
gets a fresh review, and none is made once you've submitted yours. At `draft` (the default),
approving the job posts the review as a PR comment. GitHub only for now.

### Approve or request changes

By default a review is posted as a comment. To post it as a real review, list the outcomes
Night Porter may use:

```toml
[maintainer]
review_verdicts = ["request_changes", "approve"]   # also "comment"
```

The agent ends each review with `approve`, `request_changes` or `comment`. If its outcome is in
the list, the job shows it (`the first one as a review: APPROVE`) and approving the job posts
the review with that outcome. Otherwise, or on your own PR, it's a plain comment. These jobs
always wait for you, even at `auto`. On GitLab, approve posts a note and approves the MR;
GitLab has no API to request changes, so that one is a note.

### Watch every ready PR

Review requests only cover PRs you were asked to look at. To see the rest:

```toml
[maintainer]
enabled = true
watch_prs = true
```

Every `sweep_interval` (10 minutes), Night Porter lists the repo's open PRs/MRs and puts each
ready one by someone else in the inbox. Drafts wait until they're marked ready. In the inbox,
`o` (allow once) queues a review and `i` ignores the PR for good. The first look at a repo
fills the inbox with its open PRs without notifying you; after that each new one notifies.
`a` (allow always) trusts the PR's author on the repo, as for any inbox item.

### Pick up the sprint

Give Night Porter its own share of the sprint: it claims unassigned issues that match, assigns
them to you (the token's user), says so in a comment, and works on them, a few at a time.

```toml
# repos/github/acme/api.toml
[maintainer]
enabled = true

[maintainer.pickup]
milestone = "@current"   # or a title, e.g. "Sprint 42"; or use label = "sprint-42"
# GitHub Projects instead: project = "acme/5", iteration = "@current" (needs read:project)
verb = "fix"             # triage, reproduce or fix (opens a draft PR/MR)
max_claimed = 2          # most issues held at once, so teammates still find work
```

Every `sweep_interval` it looks again. An issue frees its slot when it closes (a merged PR that
closes it), or when its job ends without a PR to wait on (a triage, or a fix that found nothing to
change), and it's unassigned again. If a job fails or you reject or dismiss it, the issue is
unassigned with a comment that it's free again, and it isn't claimed a second time. Issues
assigned to anyone are never touched, and handing one back leaves anyone else on it. Jobs follow the maintainer
level (`draft` unless the repo [opts in](/autonomy#maintainer-mode)), and go through the same
queue, schedule and caps as sweeps.

On GitLab the token's user needs at least the Reporter role to assign issues. A GitHub Project
iteration (`project = "owner/number"`, `iteration = "@current"` or its title) picks the issues of
this repo in the iteration running today; the token needs `read:project`
(`gh auth refresh --scopes read:project`).

### Triage and review what's new

```toml
[maintainer]
enabled = true
triage_new = true   # a triage comment on every new issue
review_new = true   # a review of every new ready PR/MR by someone else
```

From the moment you turn each on (the backlog is left to `nightporter sweep`; off and on again
starts afresh), every `sweep_interval`. Each issue or PR is handled once. Your own are skipped,
and so are drafts and authors on `trust.deny_users` or `deny_teams`.
Both run at the maintainer level, so they wait for you unless the repo
[opts in](/autonomy#maintainer-mode). `review_new` replaces `watch_prs`'s inbox step for the
PRs it reviews.

### Work through the backlog

`nightporter sweep` queues a maintainer job for each open issue in a repo (or each open PR/MR by
someone else, with `--prs`), oldest first. It's how you go through a module with hundreds of
open issues and find the ones that are already done.

```sh
nightporter sweep project/token --dry-run                    # list what would be queued
nightporter sweep project/token --older-than 90d             # triage everything older than 3 months
nightporter sweep project/token --newer-than 14d --verb fix  # draft MRs for the last two weeks
nightporter sweep project/token --label "Needs work" --label Bug --limit 20
nightporter sweep project/token --prs                        # review open MRs from others
nightporter sweep project/token --milestone @current --unassigned --verb fix
```

| flag | what it does |
|---|---|
| `--verb` | `triage` (default for issues), `reproduce`, `fix` (draft PR/MR per issue) or `review` (default with `--prs`) |
| `--label` | only items with this label; repeat it and all must match |
| `--milestone` | only items in this milestone; `@current` is the open one due soonest |
| `--unassigned` | only items nobody is assigned to |
| `--older-than`, `--newer-than` | only items opened more than / less than this long ago (`90d`, `14d`, `12h`) |
| `--limit` | at most this many, oldest first |
| `--dry-run` | list them, queue nothing (works before the repo is subscribed) |

The repo must be subscribed with maintainer mode on. Sweep jobs go through the same queue as
everything else: your schedule, `max_concurrent_jobs` and `daily_job_cap` apply, and every reply
or draft MR waits for your approval. Your own PRs always go first, and sweep jobs never use the
last quarter of the daily cap, so a big backlog can't hold up review comments on your PRs. A
large backlog takes a few days at the default cap of 50; raise `daily_job_cap` to go faster.
Running the same sweep again only queues items it hasn't queued before.

For a sweep that only reads, set `level = "suggest"` under `[maintainer]`: triage replies then
show up in the TUI as copy-paste text and nothing is posted.

### Jira issues

Night Porter can work on Jira Cloud issues too, through Atlassian's
[`acli`](https://developer.atlassian.com/cloud/acli/). Log `acli` in to each site once
(`acli jira auth login --site acme.atlassian.net`); Night Porter uses those logins. Map a site's
issues to a repo with `[[jira]]` in that repo's own file, as many as you need: one project can
feed several repos, and several projects one repo.

```toml
# repos/github/acme/web.toml
[[jira]]
site = "acme.atlassian.net"
jql = "project = FE"          # which issues; no ORDER BY
paths = ["frontend/"]         # optional: the part of the repo they belong in
pickup = "assigned"           # or "new"
verb = "fix"                  # triage, reproduce or fix
max_claimed = 2
```

- **`pickup = "assigned"`** (the default) works on issues someone assigned to you. Night Porter
  never assigns or unassigns them; when it hands one back it says so in a comment and leaves it
  with you.
- **`pickup = "new"`** claims unassigned issues created after the entry was added, by assigning
  them to you, but only if nobody took them in the meantime. Handing one back unassigns it only
  if it's still yours.

`creators = ["<account id>", …]` limits either mode to issues those people created (the
creator, unlike the reporter, can't be changed later). Issues in a Done status are never picked
up, and an issue Night Porter let go of (handed back, done, its PR merged) isn't claimed again.

Every `sweep_interval` it settles what it holds, then claims more up to `max_claimed`, with a
comment on each. The job works on a `nightporter/jira/<site>/ABC-123` branch (`<site>`: the
first part of its address, e.g. `acme`) and opens a PR titled
`ABC-123: …`, so Jira's GitHub or GitLab app links them; it also comments the PR's link on the
issue. Replies go to the issue as Jira comments. The issue's text and comments are
[untrusted](/threat-model) unless you created the issue and wrote every comment, and jobs follow
the maintainer level like any other.

**Status.** While the PR is a draft the issue moves to In Progress; once it's ready for review,
to In Review. Night Porter never moves an issue to Done, and an issue someone already moved on
is left where it is. It lets go of the issue when the PR merges or closes. Workflows name their
statuses differently, so it tries these in order and remembers, per project, the one that
worked:

- In Progress: `In Progress`, `Doing`, `In Development`
- In Review: `In Review`, `Code Review`, `Review`, `Testing`, `QA`

Name your own for a whole site in `config.toml`, or for one entry:

```toml
# config.toml
[jira_sites."acme.atlassian.net"]
in_progress = ["Doing"]
in_review = ["Reviewing"]
```

If no name works, the log says so once, with the issue's status.

**Several repos, one issue.** When entries in different repos match the same issue, the one
with the highest `priority` (default `0`) claims it, then repo names in order; the others log a
warning. `paths` tells the agent where the work belongs, and changes outside them need your
approval. `nightporter doctor` checks `acli`'s logins, runs each entry's JQL, and warns about
entries that overlap.

**One `acli`.** `acli` has one current site. Night Porter takes a lock, switches to the site it
needs, checks it got there, and switches back. The lock (`~/.config/acli/nightporter.lock`) is
shared by every Night Porter on the machine, but your terminal's `acli` doesn't take it, so
avoid switching sites by hand while the daemon is busy with Jira; if the switch back goes wrong,
the log says which site to switch to. When pickup fails, `nightporter status` lists each failing
entry and the TUI header shows JIRA ERROR.

## Replies

```toml
[defaults.reply]
style = "concise"          # detailed-tech-lead, non-technical, or one from an enabled pack
language = "German"
footer = true              # "via Night Porter (Claude Code)"
# attribution = "none"     # footer (default) | marker (hidden <!-- nightporter --> only) | none
resolve_threads = false
```

Some teams don't want a hidden `<!-- nightporter -->` in the page source of every reply, for
example when auditors read the PRs. Set `attribution = "none"` in that repo's file: no footer, no
marker, and command replies drop the "Night Porter:" prefix. Night Porter still tells its posts
apart (only your PRs' non-command comments are read, and `/nightporter` is neutralised in
everything it posts). Comments posted before the change keep their marker; editing them would
leave it in the edit history anyway. The `nightporter/issue-N` branch name and the 👍 on your
commands stay.

## Packs

Packs add review steps, reply styles and environment presets. They’re pinned to a commit, and
they can only make the rules stricter.

```sh
nightporter market add <git-url>         # a marketplace: a git repo with a marketplace.toml
nightporter market list
nightporter pack add <name>              # from a marketplace
nightporter pack add <git-url>@<sha>     # or straight from git, pinned
nightporter pack list
nightporter pack env <pack>/<env>        # print an [env] preset to paste into a repo file
```

```toml
[defaults]
packs = ["a11y"]
```

To write your own, see [Writing packs](/writing-packs).

## Testing a config

`NIGHTPORTER_HOME=/some/dir` moves the config and the state to `/some/dir/{config,data}`, so you
can try things without touching your real setup.
