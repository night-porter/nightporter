---
description: "How Night Porter stays safe when acting on text written by strangers: trust, credential isolation, sandboxing and pre-push checks."
---

# Night Porter threat model

Night Porter reads text written by other people (review comments, issues, merge requests) and
runs a coding agent on your machine because of it. This document says who is trusted, what each
security boundary is, and which protections cannot be turned off.

## Assets

1. **Forge credentials**: GitHub/GitLab/Forgejo tokens, and your git SSH keys.
2. **Your repositories**: their history, branches and the code that gets merged.
3. **Your machine**: files, other projects and secrets in your home directory.
4. **Your reputation**: comments and commits posted under your name.

## Actors

| actor | trusted? | how they reach Night Porter |
|---|---|---|
| You | yes | config files, TUI approvals, `/nightporter approve` etc. in your own PR comments |
| Maintainers (role in `trust.roles`, or allow-listed user, team or bot) | for **requests** | comments and reviews on your PRs, `/nightporter` commands, labels |
| Anyone else on the forge | **no** | comments, issues, MRs, fork code |
| Pack authors | no (reviewed by you at install, pinned to a commit) | prompt files |
| The agent (Claude Code / OpenCode / Codex / Gemini CLI / Antigravity CLI) | **no**; treated as possibly confused or injected | runs in a worktree |

## Boundaries and controls

### B1. Untrusted text never reaches the agent unasked

- Trust rules are checked in this order:
  1. a denied user or team is rejected
  2. a bot is accepted only if it is in `allow_bots`, and is otherwise dropped (bots are never
     trusted by role: anyone with access can install one)
  3. an allowed user or team is accepted
  4. a comment author whose role is in `trust.roles` is accepted
  5. with `trust.open = true`, everyone else is accepted (and the level is capped at `suggest`)
  6. everyone else is untrusted
- GitHub reports `MEMBER`/`COLLABORATOR` for read-only users too, so Night Porter checks the
  author's real repo permission (write or higher counts as collaborator).
- Items from untrusted authors go to the TUI inbox and are not processed until you choose
  allow always, allow once, ignore or deny. "Allow always" on a repo only releases that repo's
  waiting items.
- Global `allow_users` match a username on every configured host. Put host-specific trust in
  repo files if you use several forges.
- Night Porter's own replies carry a hidden marker (unless `reply.attribution = "none"`) and are
  never read back as requests, and `/nightporter` in everything it posts is neutralised, so
  without the marker its posts still can't read as commands.
- When the context for a job is built, comments from untrusted authors are **removed**, not
  quoted.
- Maintainer mode: the *request* must come from a trusted user (a label or a
  `/nightporter <verb>` command). Issue or MR content from others is passed to the agent inside
  clearly marked `UNTRUSTED` blocks, and the job's autonomy is capped at `draft`.
- `trust.open = true` (accept anyone) is capped at `suggest`, so nothing is posted or pushed
  automatically.
- Jobs triggered by failing CI stop at `draft` (unless `ci_auto = true`): CI output is text from
  builds and tools that a PR's code or a third-party check can control.
- Team rules read every page of a team's members. If a `deny_teams` lookup fails, the author goes
  to the inbox instead of being trusted.

### B1a. Job commands in PR comments

`/nightporter approve|dismiss|retry|status` in a PR or MR comment steers Night Porter's newest job
on it (`pr_commands = true` by default; `false` turns it off). Why this is safe to have on:

- Only the token's own user counts, matched by numeric user ID (not login, which can be
  renamed). Trust rules don't apply: maintainers, allow-listed users and bots can't issue them.
  A GitHub comment posted by an app on your behalf (`performed_via_github_app`) doesn't count.
  If the user ID is unknown, nothing counts.
- Anyone who can post as you already holds your forge account (or a token Night Porter itself
  could use), and could push to your branch directly; a comment gives them nothing more.
- Agent-written replies are posted as you, so they are the one way text could come back with
  your user ID: they have `/nightporter` neutralised (command and error replies too) and carry
  the hidden marker unless `reply.attribution = "none"`; comments with the marker are never read
  as commands, and without it the neutralising alone keeps them from being one.
- The comment must be newer than the job, and each comment ID is recorded before it is acted
  on, so an old or repeated comment never acts again (or on a later job).
- `approve` only releases a job waiting for push approval, with no override for blocking checks;
  approving a run of someone else's code (B4) still needs the TUI, which shows the changed build
  files. B3 checks still run before the push. It never touches the PR itself: there is no merge,
  close or forge approval. (The `merge` level, below, is set in config, never from a comment.)
- Command comments, from anyone, are dropped at intake: never a request, never review feedback
  for the agent.

### B1b. The `merge` level

`merge` (opt-in, per repo or per kind of job) lets a pushed PR merge without you. The merge is
the forge's: Night Porter only turns on its auto-merge after the push, so the forge's own branch
rules decide, and they're checked first. Night Porter turns it on only when, read with your
token, the target branch requires passing status checks, at least one approval, and a fresh
approval after any new push; otherwise the job stays at `auto`. The approval must come from
someone else: Night Porter never approves its own PRs, and on GitHub the author can't approve
their own PR anyway. A push after someone's approval needs approving again, so an approval can't
be reused for code it didn't see. `merge` never applies to maintainer jobs unless the repo's own
file opts in, never under `trust.open`, and CI output reaches it only through an explicit
`levels.ci_failure`. The agent still holds no credentials (B2) and never sees the merge step.

Auto-merge is pinned to the SHA Night Porter pushed, so a later push (anyone's) isn't merged on
that request. On GitHub classic branch protection must also apply to admins; on GitLab neither
authors nor committers may approve.

Residual risk: whoever approves is the last check. Branch rules that a repo admin weakens after
the check (between the push and the merge) are the forge's to enforce, and GitHub doesn't show
ruleset bypass lists to non-admins, so a token user on such a list isn't detected.

### B2. The agent holds no forge credentials

- The agent process starts with forge tokens and anything that looks like a secret (`*TOKEN*`,
  `*SECRET*`, `*KEY*`, `*AUTH*`, `*PASSWORD*`, `DATABASE_URL`, ...) removed, except the agent's
  own API key. `SSH_AUTH_SOCK` is removed, `GIT_SSH_COMMAND` fails, credential helpers are
  cleared and git hooks are disabled for the agent's commits. `GH_CONFIG_DIR` and `GLAB_CONFIG_DIR` point to empty directories, so `gh` and `glab`
  inside the agent are logged out.
- The generated agent settings deny `git push`, `gh`, `glab`, `tea`, `fj` and network commands, deny
  reading credential files (`~/.ssh`, `~/.config/gh`, `~/.config/tea`, `~/.git-credentials`, ...) and Night
  Porter's own config, state database, log and other jobs' files, and only
  allow git subcommands that can't write outside the repo (`git log/diff/show/rev-list` and
  `git stash show` take `--output`; only `git stash push` and `pop` are allowed). History is
  read with `for-each-ref`, `cat-file`, `merge-base` and `ls-tree` instead: before each job
  Night Porter itself fetches the upstream's branches and tags into `refs/nightporter/upstream/`,
  so the agent needs no network for it.
- The agent can write to the clone's git dir (it commits there), and Night Porter's own git calls
  read that dir's config outside the sandbox. So the clone's `config` and the worktree's
  `config.worktree`, `commondir` and `gitdir` are compared before and after every agent run; any
  change is put back and the job fails.
- Claude Code runs with `--setting-sources user`, so a branch's `.claude/settings.json` (hooks,
  permission allows) is ignored. Your own `~/.claude/settings.json` still loads (that's where
  your login comes from), but hooks are switched off for jobs (`disableAllHooks`) and Night
  Porter's denies always win over your allows. Your personal allow rules and plugins do apply:
  keep them narrow. `nightporter doctor` warns when you have any.
- The file tools can't read outside the worktree (`blockReadsOutsideWorkingDirectories`), and
  sandboxed commands can't read your home folder except the worktree, its git dir and common
  toolchain folders (`sandbox_read_allow` adds more). The agent's git uses its own config with
  only your name and email.
- Signing keys stay with the daemon. When your git config asks for signed commits, Night Porter
  re-creates the agent's commits signed (`git commit-tree -S`, same tree, author, dates and
  message) before the B3 checks, using the clone's git config, which is compared before and
  after every agent run (above). The agent can't read `~/.gnupg` or `~/.ssh` and its own git
  config turns signing off.
- `allow_commands = ["*"]` (opt-in, Claude Code) allows any command. The deny list still
  applies, but a deny by command prefix is easy to step around (`sh -c`), so the sandbox is the
  boundary: with it on, commands write only in the worktree, read no credentials and reach only
  `sandbox_domains`. With `sandbox = false` as well, the agent's commands run as you.
- `env.install = true` (opt-in) runs lockfile installs outside the sandbox before the agent,
  with your registry logins: package install scripts run as you, as they do when you install by
  hand. Like `env.setup`, it's skipped for read-only reviews and waits for run approval on
  someone else's code (B4).
- The prompt reaches Claude Code, Codex, Gemini CLI and Antigravity CLI on stdin, not as a command-line argument (visible in `ps`).
- **Only Night Porter pushes and posts**, and only after the B3 checks. Merge, force-push and
  close are not implemented at all. A review job can approve or request changes only when the
  repo lists that outcome in `review_verdicts` (opt-in), never on your own PR, and always after
  you approve the job, even at `auto`. The agent's verdict is a word from a fixed set; anything
  else posts a plain comment.
- With Claude Code, the agent's shell commands run in Claude Code's OS sandbox by default
  (`sandbox = true`): no network unless you list domains, and the read denies above also apply
  to commands. It fails closed: if the sandbox can't start, the job fails. Verified in headless
  `-p` mode on macOS (2026-11-05): an allowed `cat` of a read-denied path fails with
  "Operation not permitted" (`cargo test real_agent_smoke -- --ignored`).
- With Codex, Night Porter runs `codex exec --sandbox workspace-write` (writes to the worktree
  only, network off; `read-only` for review jobs; `danger-full-access` only with
  `sandbox = false`) with `--ignore-user-config --ignore-rules --ephemeral`, so your
  `~/.codex/config.toml` (MCP servers, hooks, profiles) and execpolicy rules don't load; the login
  still comes from `CODEX_HOME`. Codex has no per-command allow list, so `allow_commands` and
  `sandbox_domains` don't apply.
- With Gemini CLI (experimental: not yet run against a real Gemini CLI; 0.67 or newer; older versions are refused, since they silently ignore the
  sandbox setting), Night Porter writes a system settings file to the job directory
  (`GEMINI_CLI_SYSTEM_SETTINGS_PATH`, which overrides user and workspace settings) that turns on
  Gemini's tool sandbox with the network off, and turns off hooks, the repo's `.env` and
  auto-update. An admin policy (`--admin-policy`, above your own policies) denies every shell
  command except the allowed git subcommands and `allow_commands`, always denies the deny list,
  web fetch/search and the memory tool, and denies any command that asks for
  `additional_permissions` (Gemini's way to widen the sandbox for one call). It runs with
  `--approval-mode default` (never YOLO), `--extensions none` and no MCP servers. Headless Gemini
  must trust the workspace, so a branch with `.gemini/settings.json` or `.gemini/.env` is refused. A system policy folder (`/etc/gemini-cli/policies`, `/Library/Application Support/GeminiCli/policies`) with any `.toml` in it is refused too: Gemini then drops our admin policy.
- With Antigravity CLI (`agy`, experimental), Night Porter sends the prompt over stdin via `--input-format stream-json --output-format stream-json`, disables slash-command/skill expansion (`--disable-slash-commands`), enables `--sandbox` when `sandbox = true`, and passes a session-only `--settings` file denying web/browser/MCP/destructive commands (and write tools in read-only steps). Because `agy` can still load workspace/user plugins or MCP config that Night Porter cannot strictly block, it is marked experimental and untrusted PR reviews still require run approval (same as Codex and OpenCode).
- Gaps: OpenCode has no sandbox and no read denies (and its prompt is still an argument). Codex's
  sandbox limits writes and network but not reads: its commands can read files in your home
  folder (credentials stay out of its environment, and with the network off it can't send them
  anywhere, but a reply it writes could quote them; draft level shows you every reply first).
  Gemini CLI's sandbox limits reads to the worktree, its git dir, system folders and the folders
  on your `PATH` (with the parent of each `bin`, so `~/.cargo/bin` opens `~/.cargo` including
  `credentials.toml`, and `~/bin` opens your whole home folder); it can't deny paths inside those
  the way Claude Code does. Its sandbox and policy setup have been checked against its source
  (v0.67.0 and main, 2026-11-06), not yet in a real run.
  Repos with `sandbox = false` (e.g. for
  Docker/DDEV tests) run `allow_commands` as you. Keep `allow_commands` small there, and treat
  `auto` mode with that in mind.
- The agent can't redirect the daemon's git: the worktree's `.git` pointer is recorded before the
  agent runs and checked right after, even when the run failed, before anything else touches the
  worktree. A changed pointer removes the worktree, and a reused worktree whose `.git` doesn't
  point into your clone is rebuilt. Diffs, checks and pushes run in your clone on fixed SHAs,
  and every daemon git call disables hooks, fsmonitor and the `ext::` transport.
- The agent runs in its own process group, which is killed when the run ends, so nothing it
  started in the background keeps changing the worktree after the checks.
- Night Porter's config and data directories are readable by you only.

### B3. Pre-push checks

Run on every push, in every mode, including `auto`:

| check | can be disabled? |
|---|---|
| secrets in any commit's patch or message, what a merge commit itself adds, and replies and the PR summary (built-in patterns, plus `gitleaks` if installed — fails closed on errors or a 60s timeout and uses only your clone's `.gitleaks.toml`) | **no** |
| protected paths touched by any commit, not only the net diff, matched case-insensitively (CI configs for GitHub, GitLab, Forgejo/Gitea Actions, Woodpecker and others, `.git`, `.gitattributes`, agent instruction files for Claude, OpenCode, Codex, Cursor, Copilot, Gemini and Antigravity (`.agent/`, `.agents/`, `.antigravity/`), git/editor hooks, `.envrc`, `.ddev`, `.devcontainer`, compose files, plus your globs) | **no** (you can only add to the list; the one opt-out, `checks.allow_env_variants`, frees `.env.*` templates and keeps `.env` protected and the secrets scan on) |
| card numbers (Luhn-valid) and IBANs (mod-97-valid) in replies and the PR summary, minus the well-known test numbers | **no**; sends the job to approval instead of blocking it |
| force-push or history rewrite | **no** |
| Night Porter files in a commit | **no** |
| dependency manifest or lockfile changes | yes (`escalate_on`), with a warning |
| diff size over the limit | yes (`escalate_on`), with a warning |

A failed check never pushes. It sends the job back to manual approval in the TUI; approving
past a blocking failure needs an explicit override. What is pushed is exactly the reviewed
commit SHA. Edits you make before approving go through the same checks: edited replies get the
secrets and personal-data checks again (and `/nightporter` neutralised), and `amend` commits
your worktree changes and runs every check and pack gate on the whole range before the job can
be approved again. `amend` refuses a worktree whose `.git` no longer points into the clone, and
a git config change during it is put back.

### B4. Running other people's code

Any job on a branch you didn't write (any maintainer request on someone else's PR or MR), and any
`reproduce` that runs an environment or allowed commands, needs
your approval **before the agent starts at all**: the branch can carry agent configuration
(CLAUDE.md, GEMINI.md, `.codex/`, opencode.json, plugins) and build scripts. The approval is bound to the head SHA you
saw; if they push again, Night Porter asks again. The same applies to your own PR when its head
branch lives in someone else's fork. Commits someone else pushed to your own branch are not
detected. `reproduce` jobs that may run commands need
the same approval. The TUI shows
which build files changed (`composer.json`, `package.json`, `Makefile`, CI files) before you
approve. Environment commands only ever come from your own config, never from the repository.
Taking over such a job (`h`, `nightporter handoff`) is refused until you've approved the run at
its current head: an interactive agent in that worktree loads the branch's own agent config.

The exception is a `review` with Claude Code or Gemini CLI (unless `review_runs_code = true`):
it doesn't wait for that approval because nothing from the branch runs. There are no allowed
commands and no environment setup or teardown, the agent can't edit files, and its only shell
commands are read-only git (`status`, `rev-parse`, `ls-files`, `ls-tree`, `cat-file`,
`for-each-ref`, `merge-base`, with hooks and fsmonitor off).
Claude Code loads only Night Porter's settings (no project settings, hooks or MCP servers), and
Gemini CLI refuses a branch that carries its own settings. The branch's `CLAUDE.md` or `GEMINI.md`
can still steer what the review says, so read it before you approve the reply. Codex can't be
limited this way (its read-only sandbox still runs any command), and a branch can change
OpenCode's rules, so their reviews wait for approval as before. Environment `cleanup` never runs
on a worktree whose code you didn't approve.

Environment commands run outside the agent's sandbox, and what they do depends on files in the
worktree. So Night Porter copies the files they typically read (`.ddev/`, `.devcontainer/`,
compose files, `Makefile`, `justfile`, `.env`) before the agent runs and puts them back before
teardown and cleanup, and the commands get no model API keys. Scripts your commands call by
name (`composer install`, `npm test`) still run the branch's version: keep environment commands
to repos whose scripts you'd run yourself.

### B5. Packs

Packs contain only TOML, markdown and plain text: no executable code, pinned to a commit SHA. A pack step can
block a job or require approval; it can never relax B1–B4. Updating a pack shows the prompt diff
before it is applied. A step that needs write access shows a warning at install time.

### B5a. Plans and learned instructions

A `plan_first` plan is written by a read-only run (no commits, no write tools) and never posted.
The build only starts once you approve it, in the TUI or CLI: a `/nightporter approve` comment
can't approve a plan, since the plan is never shown on the forge. The approved plan goes into the
build prompt fenced like a request. Approving a plan doesn't approve the build's push: that
follows the repo's level.

A learn job writes your per-repo `prompt` file, which every later job reads. So its input is
limited to jobs that started from trusted people: jobs on someone else's code or issue, jobs that
took an event you let in once from the inbox, and CI-failure jobs (CI logs are third-party text)
are left out. Those facts are recorded on the job when it runs, so a retry can't wash them out,
and jobs from before this was recorded are never read. Learn never writes a prompt file that
`[defaults]` or another repo also reads: it writes the repo's own file. Approving fails if that
file or the repo's `prompt` setting changed after the proposal, so what's written is the diff you
saw. The corrections it reads are fenced
as untrusted data. It runs with no repository, no allowed commands and read-only tools. Nothing
is written until you approve the diff, and the secrets and personal-data checks run on the
proposed file first.

### B6. Credentials at rest

Tokens come from `gh`/`glab`/`tea` or from the OS keychain. They are never stored in config, logs, job
directories or the state database, and they are kept in `secrecy` types in memory.

### B7. Nothing left in your repos

Job files live in `~/.local/share/nightporter/jobs/<id>/`. Worktrees live outside your clones. A
pre-push check rejects any commit containing Night Porter files.

### B8. Network calls of its own

Besides your forges (through `gh`/`glab` or the API) and the git URLs of marketplaces and packs
you add, Night Porter makes one call: with `check_updates = true` (the default), the daemon asks
GitHub's public releases API for the latest version number once a day (`nightporter update` asks
now). It is anonymous: no ID and nothing about you or your repos is sent; GitHub sees your IP
address and the `nightporter/<version>` user agent. Night Porter never downloads or installs an
update itself. Set `check_updates = false` to turn it off.

Notification targets you add (`[[notifications.targets]]`) send each event's kind, repo, PR
number, title and link, job id and a one-line summary to the webhook or command you name;
never diffs, comments or tokens. Webhook URLs are never logged or shown in the TUI; keep them
out of the file with `url_env`. The PR title is untrusted text: Slack messages escape it and
Discord messages can't ping anyone.

### Agent sandboxes

What each agent gets, as Night Porter configures it (`sandbox = true`, the default). Environment
scrubbing, the empty `gh`/`glab` config, the git overrides and the B3 checks apply to all of them.

| Control | Claude Code | Codex | Gemini CLI | Antigravity CLI (`agy`) | OpenCode |
|---|---|---|---|---|---|
| OS sandbox for commands | yes (Seatbelt / bubblewrap), fails closed | yes (Seatbelt / Landlock) | yes (Seatbelt / bubblewrap); version-gated | `--sandbox` (experimental) | **no** |
| Command allow list | yes | **no** (sandbox only) | yes (admin policy) | **no** (session `--settings` deny rules) | yes |
| Commands' network | off, or listed domains | off | off | web/browser/MCP tools denied in `--settings` | **open** |
| Commands' writes | worktree | worktree | worktree, temp folders | sandboxed (`--sandbox`); write tools denied in read-only steps | **anywhere** |
| Commands' reads | worktree, git dir, toolchain folders; secrets inside them denied | **anywhere** | worktree, git dir, system and `PATH` folders | as `agy --sandbox` | **anywhere** |
| File tools outside the worktree | blocked | as commands | as commands | as `agy --sandbox` | denied (`external_directory`) |
| Repo agent config ignored | yes (`--setting-sources user`) | yes (`--ignore-user-config`) | refused if `.gemini/settings.json` or `.gemini/.env` | `--disable-slash-commands`; workspace/user plugins may still load | **no** (`--pure` skips plugins only) |
| Your hooks / MCP / plugins | hooks off; MCP off; plugins load | config not loaded | hooks, extensions, MCP off | MCP/web tools denied via `--settings`; plugins may load | MCP off |
| Prompt off the command line | yes | yes | yes | yes (`--input-format stream-json`) | **no** |

Not supported, and why:

- **Cursor CLI** (`cursor-agent`): a run can't be limited to Night Porter's settings. The repo's
  `.cursor/sandbox.json` overrides your own and can open the network, and the repo's
  `.cursor/hooks.json`, `.cursor/mcp.json` and plugins load; `--disable-project-configs` only skips
  `.cursor/cli.json`, and there is no documented config-directory override. Cursor says a
  locked-down headless mode doesn't exist yet (forum, 2026-10-15). Where its sandbox can't start
  (Linux without Landlock), it asks for approval instead, which `--force` answers yes. Revisit if
  it gets per-run setting sources (its TypeScript SDK has them).
- **Amp** (`amp -x`): no OS sandbox; tools run without asking by default; the repo's
  `.amp/settings.json` overrides user settings, including `amp.permissions`, and
  `--settings-file` only replaces the user file.

## Out of scope

- A trusted maintainer asking for something harmful on purpose. Trust is a decision you make;
  the always-on checks still apply.
- Vulnerabilities in the agent CLIs, git, `gh` or `glab` themselves.
- A machine that is already compromised.

Pack and marketplace sources must be `https://`, `ssh://` or `git@` URLs, and revs can't
look like options.

## Open items before 1.0

- [ ] Independent review of B1–B5 against the implementation
- [ ] Fuzz the trust and context-building code with crafted comments
- [x] Claude Code's sandbox applies in `-p` mode (macOS, real run, 2026-11-05)
- [ ] Same check on Linux (bubblewrap)
- [ ] Sandbox for OpenCode runs (macOS `sandbox-exec`, Linux bubblewrap)
- [ ] Gemini CLI's tool sandbox and admin policy in a real headless run (macOS and Linux)
- [ ] Antigravity CLI (`agy`) sandbox and session settings in a real end-to-end PR job run
- [x] First independent review (2026-11-05): findings fixed, see git history
