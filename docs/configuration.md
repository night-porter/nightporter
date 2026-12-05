---
description: "Every Night Porter setting: config.toml, per-repo override files, defaults, trust rules, schedules, checks and the limits config cannot change."
---

# Configuration reference

You rarely need to edit these files by hand: `nightporter setup` (or `S` in the TUI) walks you
through the basics, and the TUI's **Settings** tab (`5`) shows and changes every key below,
checking each change before it's saved. `e` there opens the file in your editor, with the same
check. To see what actually applies to one repo (its file, the defaults, prompt files and
packs together), use `nightporter repo <owner/name>` or `Enter` on the Repos tab.

Files:

| file | purpose |
|---|---|
| `~/.config/nightporter/config.toml` | global settings, accounts and `[defaults]` |
| `~/.config/nightporter/repos/<forge>/<host>/<owner>/<repo>.toml` | per-repo overrides (any `[defaults]` key, plus `subscribed`) |
| `~/.config/nightporter/packs.lock` | installed packs, pinned |
| `~/.local/share/nightporter/` | state database, job files, worktrees, packs, daemon log |

`NIGHTPORTER_HOME=/some/dir` moves both to `/some/dir/{config,data}` (handy for testing).
Other environment variables: `NIGHTPORTER_LOG` (log filter, e.g. `nightporter=debug`),
`NIGHTPORTER_NO_NOTIFY` (no notifications at all) and `NO_COLOR` (no colours in the TUI).

Repo files are keyed by forge and host (`repos/<forge>/<host>/<owner>/<repo>.toml`), so a
`gitlab.com` repo and a self-hosted GitLab repo with the same `owner/repo` path stay separate.
For each forge's default host (`github.com`, `gitlab.com`, `codeberg.org`), an existing file at
the older `repos/<forge>/<owner>/<repo>.toml` path is still read automatically as a fallback.
The daemon reloads config files—including `[[accounts]]`—when they change. An invalid file is
reported and the previous config stays active. Unknown keys and invalid glob patterns are errors,
so typos don't fail silently.

## Global keys

| key | default | description |
|---|---|---|
| `version` | `1` | config format version |
| `code_dir` | `~/coding` | where your clones live |
| `scan_depth` | `3` | how many folders deep to look for clones (`~/coding/drupal/token` is 2). A clone is matched to an account by its remote's host; see `aliases` below if one is missing from `nightporter repos --all` |
| `poll_interval` | `2m` | never faster than the forge's `X-Poll-Interval` |
| `sweep_interval` | `10m` | open-PR sweep for merge conflicts and CI; it also catches up reviews and comments whose notification was missed |
| `min_free_gb` | `5` | jobs wait when free disk is below this |
| `max_concurrent_jobs` | `2` | across all repos |
| `daily_job_cap` | `50` | jobs per 24h |
| `retention_days` | `30` | history kept in the state db |
| `worktree_idle_days` | `14` | idle worktrees are removed after this; a merged or closed PR's or issue's worktree goes sooner |
| `marketplaces` | `[]` | extra marketplace git URLs |
| `handoff_agent` | `job` | which agent a handoff starts: `job` (the one that ran it), `claude`, `opencode`, `codex`, `gemini`, `agy`, or a handoff-only agent: `pi`, `cursor`, `copilot`, `goose`, `qwen`, `droid`, `kiro` ([details](/herdr#choose-the-agent)) |
| `handoff` | `auto` | where `h` opens a job: `auto`, `herdr`, `rex`, `tmux`, `zellij`, `t3`, `terminal` or `print` ([details](/herdr#take-over-a-job)) |
| `pr_commands` | `true` | act on `/nightporter approve`, `dismiss`, `retry` and `status` in your own comments on a PR or MR (see [From your phone](/daily-use#from-your-phone)). Only the token's own user, checked by user id |
| `check_updates` | `true` | once a day, ask GitHub's public releases API for the latest version number; the TUI header and `nightporter status` then say when there's a new one. Anonymous: GitHub sees your IP and a `nightporter/<version>` user agent, nothing about you or your repos. Night Porter never updates itself |
| `[[accounts]]` | | `forge = "github" \| "gitlab" \| "forgejo"` (`"gitea"` works too), `host` (default github.com / gitlab.com / codeberg.org), `token = "cli" \| "keyring"` (`cli` asks `gh`/`glab`/`tea`; store a keyring token with `nightporter token set <forge> [host]`), `aliases` (other host names your clone remotes use, such as an SSH `Host` alias from `~/.ssh/config`: `["github-work"]`; `git.drupal.org` is built in for `git.drupalcode.org`). See [Forgejo and Gitea](#forgejo-and-gitea) |
| `[notifications]` | all `true` | `needs_approval`, `failed`, `done`, `new_author`: the desktop notification for each kind |
| `[[notifications.targets]]` | none | webhooks and commands that also get notifications; see [Notification targets](#notification-targets) |
| `[jira_sites."<site>"]` | | `in_progress`, `in_review`: the status names that site's workflows use; see [Jira issues](/advanced#jira-issues) |

## Per-repo keys (`[defaults]` or a repo file)

| key | default | description |
|---|---|---|
| `subscribed` | `false` | repo files only |
| `agent` | `claude` | `claude` (Claude Code), `opencode`, `codex`, `gemini` (Gemini CLI 0.67+, experimental) or `agy` (Antigravity CLI, experimental) |
| `agent_args` | `[]` | extra CLI args. A list goes to whichever agent runs (`["--model", "opus"]`); a table sets them per agent (see [Models per agent](#models-per-agent)). Empty: each agent uses its own default model and settings |
| `trigger_agent_args` | `{}` | `agent_args` for one kind of job, e.g. `ci_failure = ["--model", "haiku"]` (see [Models per kind of job](#models-per-kind-of-job)) |
| `plan_first` | `[]` | kinds of job that write a plan and wait for you before changing any code, even at `auto`, e.g. `["fix"]` (see [Plan first](/daily-use#plan-first)) |
| `allow_commands` | `[]` | commands the agent may run (prefix match), e.g. `["npm test"]`. Claude Code and Gemini CLI: Codex has no per-command allow list. `["*"]` (Claude Code) allows any command; the deny list and the sandbox still apply |
| `level` | `draft` | `observe`, `suggest`, `draft`, `auto`, `merge` (see [Merge](/autonomy#merge)) |
| `levels` | `{}` | a level per kind of job on your own PRs, over `level`: `review_comment`, `review`, `comment`, `ci_failure`, `merge_conflict`. E.g. `levels = { ci_failure = "auto", review_comment = "auto", comment = "draft" }`. A job of several kinds gets the lowest. While a schedule window sets a `level`, that level is the default and the most any kind gets |
| `triggers` | all | `review_comment`, `review`, `comment`, `ci_failure`, `merge_conflict` |
| `debounce` | `2m` | quiet time before a batch of events becomes a job |
| `max_concurrent` | `1` | running jobs for this repo |
| `max_ci_attempts` | `3` | automatic CI-fix attempts before giving up (reset when CI goes green). Also the number of rounds per PR with a [review bot](/advanced#review-bots) (never reset) |
| `ci_auto` | `false` | let CI-failure jobs run at `auto`; by default they stop at `draft`, because CI output is untrusted text. `levels.ci_failure = "auto"` opts in the same way |
| `timeout` | `30m` | per agent run and per env command |
| `max_budget_usd` | none | Claude Code only |
| `max_monthly_usd` | none | most this repo's jobs may cost per calendar month (local time), in USD; then they wait for the next month. `nightporter run` still starts one |
| `sandbox` | `true` | OS sandbox for the agent's shell commands. Claude Code: Seatbelt on macOS; needs `bubblewrap` and `socat` on Linux; fails closed. Codex: its own sandbox (`--sandbox workspace-write`, network off; `danger-full-access` when `false`). Gemini CLI: its tool sandbox (Seatbelt on macOS, bubblewrap on Linux; network off). Antigravity CLI (`agy`): passes `--sandbox`. Set `false` for repos whose tests need Docker/DDEV sockets. OpenCode has no sandbox. |
| `sandbox_domains` | `[]` | domains sandboxed commands may reach (Claude Code only; Codex and Gemini CLI jobs have no network) |
| `sandbox_read_allow` | `[]` | extra folders in your home folder that sandboxed commands may read, e.g. `["~/.config/mytool"]`; `["~/"]` lifts the home-folder restriction. The worktree and common toolchain folders (`~/.cargo`, `~/.rustup`, `~/.npm`, `~/.nvm`, `~/go`, `~/.composer`, `~/.cache`, …) are always readable. Claude Code only: Gemini CLI's sandbox reads the worktree, its git dir and the folders on your `PATH`. |
| `prompt` | none | your own extra instructions file (relative to the config dir) |
| `packs` | `[]` | enabled packs |
| `[trust]` | | `roles` (`owner`, `maintainer`, `member`, `collaborator`, `contributor`, `none`), `allow_users`, `deny_users`, `allow_teams` / `deny_teams` (`"org/team"` on GitHub and Forgejo/Gitea, `"group"` on GitLab), `allow_bots` (bots are never trusted by role), `open` |
| `notify` | everywhere | where notifications go: `"desktop"` and/or [target](#notification-targets) names, e.g. `["desktop", "phone"]` |
| `[[schedule]]` | always | `days` (`mon-fri`, `sat,sun`, `weekdays`, `weekends`, `daily`), `windows` (`["08:00-09:00", "22:00-06:00"]`), `tz`, and optionally `level`, `agent`, `notify` for that window; see [Working hours](/advanced#working-hours) |
| `[reply]` | | `style`, `language` (`en`), `footer` (`true`), `attribution` (`footer`: the visible "via Night Porter" line plus a hidden `<!-- nightporter -->` marker; `marker`: the hidden marker only, same as `footer = false`; `none`: no trace at all, replies and status replies read as if you typed them; overrides `footer`; applies to new posts only, old comments keep their marker), `resolve_threads` (`false`; Gitea only on Forgejo/Gitea, see below) |
| `[checks]` | | `protected` (extra globs), `hold` (globs a job may change but that always wait for your approval, at any level; see [Paths that always wait for you](/autonomy#paths-that-always-wait-for-you)), `escalate_on` (`["deps", "size"]`), `max_diff_lines` (`500`), `allow_env_variants` (`false`; `true` lets jobs edit `.env.*` such as `.env.example`, while `.env` stays protected) |
| `[env]` | | `install` (`false`; `true` installs dependencies from the root lockfiles before the agent: composer, npm, pnpm, yarn, cargo), `setup`, `teardown`, `cleanup` (commands), `prompt` (file), `share` (ignored folders such as `vendor` or `node_modules` cloned copy-on-write from your clone into each new worktree, [details](#share-dependency-folders)) |
| `[maintainer]` | | `enabled` (`false`), `level` (`draft`, capped at draft unless `allow_above_draft`), `levels` (a level per verb: `triage`, `reproduce`, `fix`, `review`), `pickup` (`label`, `milestone` (`"@current"`) or, on GitHub, `project` + `iteration` (`"@current"`); `verb` (`fix`), `max_claimed` (`2`): claim and work on unassigned issues; see [Pick up the sprint](/advanced#pick-up-the-sprint)), `triage_new`, `review_new` (`false`: triage every new issue, review every new ready PR/MR by others; see [Triage and review what's new](/advanced#triage-and-review-what-s-new)), `allow_above_draft` (`false`; only in a repo's own file: lets maintainer jobs on that repo go above `draft` through `level` or `levels`), `label` (`nightporter`), `review_requests` (`false`: review PRs when your review is requested, GitHub), `review_verdicts` (`[]`: post reviews as a real review with the agent's outcome when it's listed here: `comment`, `request_changes`, `approve`; always waits for your approval; GitLab has no request-changes API, so that one is a comment), `watch_prs` (`false`: put others' ready, non-draft PRs/MRs in the inbox every `sweep_interval`; allow once queues a review), `review_runs_code` (`false`: reviews only read the code), `review_depth` (`standard`; `quick`: only problems that block a merge; `deep`: reads around each change and tries to disprove each finding before reporting it) |
| `[[jira]]` | | only in a repo's own file, one per source: `site` (as `acli` knows it, e.g. `"acme.atlassian.net"`), `jql`, `paths` (`[]`: the whole repo), `pickup` (`assigned` or `new`), `verb` (`fix`), `max_claimed` (`2`), `priority` (`0`), `creators` (`[]`: anyone), `in_progress`, `in_review` (status names); see [Jira issues](/advanced#jira-issues) |

Arrays in a repo file replace the default, except the trust lists (`allow_users`,
`deny_users`, `allow_teams`, `deny_teams`, `allow_bots`), `checks.protected` and `checks.hold`, which combine
with the global ones. A repo file can add trusted people or protected paths but can't remove a
global deny.

## Limits that config cannot change

All of these, with levels per kind of job and the token scopes each feature needs, are on
[Autonomy and permissions](/autonomy).

- `trust.open = true` caps the level at `suggest`.
- Maintainer mode is capped at `draft`, unless the repo's own file sets
  `maintainer.allow_above_draft = true` (it can't be set in `[defaults]`). A formal review and
  running someone else's code still wait for you.
- A schedule window's `level` is checked like `level`: the caps above still apply, CI-failure jobs
  still stop at `draft` unless `ci_auto` (or `levels.ci_failure` above `draft`), a window's level
  caps every `levels` entry while it's active, and a window can lower maintainer jobs but never
  raise them.
- The secrets, personal-data (card numbers and IBANs in replies; holds for approval), protected-path, history and Night Porter-file checks always run. Protected paths
  include CI configs, CODEOWNERS, `.env*` (`checks.allow_env_variants = true` frees `.env.*` for one repo; `.env` stays), keys, and the agent instruction files `CLAUDE.md`,
  `AGENTS.md`, `GEMINI.md`, `.claude/`, `.opencode/`, `.codex/`, `.gemini/`, `.agent/`, `.agents/`, `.antigravity/`, `.cursor/`.
- Night Porter never merges by default, never force-pushes someone else's work and never closes. At `level = "merge"` it only turns on the forge's own auto-merge, and only where the branch's rules require green checks and an approval of the latest push ([Merge](/autonomy#merge)). It approves a PR only when you opt in with `review_verdicts` and approve that review job yourself.

## Notification targets

Besides the desktop notification, each event can go to webhooks and commands:

```toml
[[notifications.targets]]
name = "phone"
type = "webhook"
url_env = "NIGHTPORTER_NTFY_URL"   # e.g. https://ntfy.sh/my-secret-topic
format = "ntfy"
kinds = ["needs_approval", "failed"]

[[notifications.targets]]
name = "team"
type = "webhook"
url = "https://hooks.slack.com/services/..."
format = "slack"

[[notifications.targets]]
name = "log"
type = "command"
command = ["/usr/local/bin/np-hook", "--quiet"]
```

| key | description |
|---|---|
| `name` | your name for it, used by `notify` lists and `nightporter notify test <name>`. `desktop` is taken |
| `type` | `webhook` or `command` |
| `url` / `url_env` | webhooks: the URL, or the environment variable that holds it (one of the two). The variable must be set where the daemon runs (launchd and systemd don't read your shell profile) |
| `format` | webhooks: `json` (default), `slack`, `discord` or `ntfy` |
| `command` | commands: the program and its arguments. Run without a shell; the event comes as JSON on stdin |
| `kinds` | only these: `needs_approval`, `failed`, `done`, `new_author`. Default: all |

Every event has `kind`, `title` (e.g. `owner/repo#7`), `summary`, and where they apply `repo`,
`number`, `pr_title`, `url` (the PR or MR) and `job`. `json` webhooks and commands get exactly
that. `slack` and `discord` get a short message with the link; `ntfy` gets the PR title and
summary as the message, a `Title`, `Tags` by kind and a `Click` link to the PR.

Sending is best effort: a target gets 10 seconds, failures are logged, nothing is retried.
Webhook URLs are never logged. `nightporter notify test [name]` sends a sample event (ignoring
`kinds`) and prints what worked.

## Examples

A repo that should only ever suggest:

```toml
# repos/github/github.com/acme/payments.toml
subscribed = true
level = "suggest"
[checks]
protected = ["migrations/**", "src/billing/**"]
```

A Drupal module on drupalcode.org with DDEV and maintainer mode:

```toml
# repos/gitlab/git.drupalcode.org/project/token.toml
subscribed = true
allow_commands = ["ddev phpunit", "ddev exec phpcs"]
[maintainer]
enabled = true
[env]
setup = ["ddev config --project-type=drupal11 --project-name=np-{repo}-{n} --auto", "ddev start", "ddev composer install"]
teardown = ["ddev stop"]
cleanup = ["ddev delete -O -y"]
prompt = "prompts/drupal.md"
```

## Models per agent

Leave `agent_args` empty and each agent uses whatever it's set up to use: Claude Code runs with
your own user settings, so the model you picked there (`/model`, or `model` in
`~/.claude/settings.json`) applies to jobs too. To pin a model, give each agent its own list:

```toml
# config.toml
[defaults.agent_args]
claude = ["--model", "opus"]
codex = ["-m", "gpt-5"]
opencode = ["--model", "anthropic/claude-sonnet-5-5"]

# repos/gitlab/git.drupalcode.org/project/token.toml: only Claude changes here, Codex keeps the default above
[agent_args]
claude = ["--model", "sonnet"]
```

Tables merge key by key, so a repo file only needs the agents it changes. Use a table when a
[schedule window](/advanced#working-hours) switches agents: a plain list would hand Claude's
flags to Codex. `nightporter repo <owner/name>` shows the args that apply.

### Models per kind of job

Fixing a lint failure or triaging an issue rarely needs the biggest model. `trigger_agent_args`
takes the same list or per-agent table as `agent_args`, keyed by trigger (`review_comment`,
`review`, `comment`, `ci_failure`, `merge_conflict`) or maintainer verb (`triage`, `reproduce`,
`fix`, `review`):

```toml
[defaults.trigger_agent_args]
ci_failure = ["--model", "haiku"]
merge_conflict = { claude = ["--model", "haiku"] }
triage = { claude = ["--model", "haiku"], codex = ["-m", "gpt-5-mini"] }
```

It applies when every event in the job is that kind; a maintainer job goes by its verb. A job
that batches, say, a review comment and a CI failure uses plain `agent_args`, and so does an
agent a per-agent table doesn't name. `review` covers both a review on your PR and reviewing
someone else's. Only the main agent run uses it: pack `filter` and `pre_push` gates keep
`agent_args`, so a cheap CI model never downgrades a review gate.

Two more keys are steps rather than triggers: `plan` (the plan step of `plan_first`, where a
stronger model often pays off) and `learn` (the job that learns from your fixes). Without them,
those steps use plain `agent_args`.

`nightporter stats` shows what each model cost and how often you had to fix its work, so you can
tell whether a cheaper model is good enough for a kind of job.

## Forgejo and Gitea

One integration covers Forgejo and Gitea: codeberg.org, gitea.com and self-hosted servers.

```toml
[[accounts]]
forge = "forgejo"          # or "gitea"
host = "codeberg.org"      # the default; set it for gitea.com or your own server
token = "keyring"          # or "cli" to use your `tea` login for this host
```

- **Token**: `token = "cli"` reads it from [`tea`](https://gitea.com/gitea/tea) (`tea login helper
  get`, which also refreshes OAuth logins). Otherwise create an access token with the scopes
  `read:user`, `read:notification`, `write:issue`, `write:repository` and `read:organization`, and
  store it with `nightporter token set forgejo <host>`. `forgejo-cli` (`fj`) can't hand out its
  token, so it isn't used.
- **What's watched**: notifications (comments, reviews and line comments on your PRs, and
  `/nightporter` commands and the maintainer label on others' issues and PRs), plus the open-PR
  sweep for merge conflicts and CI. CI means commit statuses, which Forgejo/Gitea Actions,
  Woodpecker and most other CI systems report.
- **Roles**: Forgejo and Gitea don't say how a commenter relates to the repo, so Night Porter asks
  for their repo permission (`owner` → owner, `admin` → maintainer, `write` → collaborator, `read` →
  contributor). Only repo admins can see other people's permission; otherwise the repo owner is
  `owner`, collaborators are `collaborator` and everyone else is `none`, including org members
  who aren't collaborators. Trust them with `allow_teams` or `allow_users`.
- **Replies to line comments** are posted as a one-comment review on the same file and line,
  which the web UI shows in the same conversation. If the agent's push moved that line, it may
  show up as a new conversation. Replies to comments on removed lines go to the PR conversation.
- **Resolving threads** (`resolve_threads`) works on Gitea 1.25 and later. Forgejo has no API for
  it, so the job log says so and the conversation stays open.
- **Merge conflicts** fire after two sweeps in a row see one at the same commit, because the
  server also reports "not mergeable" while it is still checking a new push.
- **Draft PRs** (maintainer `fix`) are opened with a `WIP:` title prefix.

## Share dependency folders

Each job has its own worktree, so `env.install` or `env.setup` would otherwise install a
repo's dependencies from scratch in every one. `env.share` names ignored folders to clone from
your own clone into a new worktree first, so the install only updates what differs:

```toml
[env]
share = ["vendor", "web/core", "node_modules"]
install = true
```

The clone is copy-on-write (APFS on macOS; btrfs or XFS with reflink on Linux): it takes no
extra disk space until the job changes a file, and your own folders are never touched. A
folder is only shared when your clone has it, git ignores it there, the worktree doesn't have
it yet, the job's branch ignores it too (so it can't be committed), nothing in it links outside
it (an `npm link` into your own code), and both are on the same volume; otherwise it's skipped
(never fully copied). Plain relative paths only. On Windows it does nothing.

Share dependency folders, not build output: Cargo's `target/` and similar caches decide what to
rebuild by modification time, and a cloned copy can look newer than the branch's sources.
Read-only reviews of someone else's code never get shared folders.

