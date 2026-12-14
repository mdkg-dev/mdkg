# Running agents

`mdkg agents up` runs Claude Code, Codex and OpenCode agents as workers
or reviewers, watching for unread mail. `agents up <name> --once` runs one
manual pass. Manage committed definitions with `agents add`, `edit` and
`rm`; see [agent definitions](agent-definitions.md).

Agents run as you would run them yourself: with your own logins,
settings, config and MCP servers, and each harness's own permission mode
for the role. mdkg gives each worker a worktree; sandboxing and approvals
come from the harness and your settings. Since 0.7.2 a turn starts with an
allowlisted environment, not the launcher's whole one: see
[the turn's environment](#the-turns-environment). There's no sandbox of
the launcher's own and no secret scanning. If you need those, run agents
inside a sandbox of your own.
So an agent can read what you can and commit files it can write, a `.env`
file or a harness's stored login included: the allowlist keeps your
shell's exported credentials out of a turn's environment, not out of
reach of a process running as you.
Keep secrets out of agents' worktrees and ignored. The provider key
variables (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `CODEX_API_KEY` and the
like) never reach an agent, whatever the environment mode: see "Which
account a turn bills" below.

What the launcher adds is the role and the coordinator:
- A **worker** edits its folder using the harness's native permission mode
  and your settings. mdkg adds no command allowlist, push or publish denial,
  or tool restriction for workers; its own `auth`, `abandon` and `agents
  use-key` commands (and the `agents_use_key` MCP tool) remain refused. Workers own their commits, using their native harness
  permissions; the launcher never stages or commits their work. It leaves
  uncommitted and staged changes untouched when a turn ends. The
  [fake-harness turn tests](../crates/mdkg-run/tests/turn.rs) exercise a
  worker's real git commit in a linked worktree and preservation of staged
  work across all three harnesses.
- A **reviewer** reads only (Codex in `read-only` mode); its final message
  is imported as its reply. Its only ledger writes are in its own name:
  its verdict on a requirement (the `req_verdict` MCP tool), a finding
  (`review_finding`) and completing its own review round
  (`review_complete`). Each works only while an open review round on
  the node names it ([review receipts](review-receipts.md)). Its checkout is the author's, so its settings
  aren't loaded: Claude reads only your user settings (no project
  `.claude/settings*.json` hooks or permissions, `.mcp.json` or
  `CLAUDE.md`), and OpenCode skips the project's config. Codex can't load
  your config without the checkout's `.codex/config.toml` wherever your
  config trusts the repository, so a Codex reviewer leaves your config
  out: it runs on Codex's defaults and the agent's own `model` and
  `effort`, with your login.
- Both get the launcher's `mdkg` MCP server, acting as the agent, opened on
  the launcher's graph root.

A Codex reviewer's `read-only` sandbox covers the shell commands it runs,
not the `mdkg` MCP server, so its MCP ledger writes (`req_verdict`,
`review_finding`, `review_complete`) reach the coordinator in its own name.
Its questions and findings for people still go in its final message: the
launcher imports that message as the reviewer's reply.

Log each harness in as a standalone CLI first (`claude` and `/login`,
`codex login`, `opencode auth login`): the agent uses that login. Codex
sessions live in your `CODEX_HOME` and OpenCode's in your data folder, as
if you'd run them.

For temporary files shared across worktrees, `mdkg scratch path` returns
`<git common dir>/mdkg/scratch/<actor>`; `--shared` returns its `shared`
folder. The `scratch_path` MCP tool returns the same paths. These queries
create nothing: create the folder when needed. Scratch stays local, outside
the graph and git history. The [scratch tests](../crates/mdkg-cli/tests/scratch.rs)
cover worktree sharing, actor selection and CLI/MCP parity.

In checkout mode, install uses the graph at the Git worktree's top;
installing only `sub/.mdkg/` without a root graph is unsupported. In ref
mode, install can adopt an already fetched graph ref without a checkout
copy. It can also provision a setup before a graph exists, for `mdkg init`
to create there. The [setup fixtures](../crates/mdkg-cli/tests/graph_setups.rs)
cover both paths.

[Git and the graph ref](git-graph.md#the-two-modes) explains how the clone
chooses checkout mode or ref mode. Lay the checkouts out like this:

- **Checkout mode:** run `mdkg agents up` from the graph worktree, which no
  worker uses. After committing the graph, run `mdkg install` from the main
  checkout to create `.worktrees/graph` on `mdkg-sync` for a new graph, then launch with
  `mdkg --root .worktrees/graph agents up`. It refuses a checkout of main,
  which changes only through a reviewed merge: merge the graph branch into
  main through a pull request when you choose. Before the initial graph
  commit, install defers making the graph checkout; an absent configured
  main branch also defers it and gives guidance.
- **Ref mode:** the launcher reads committed definitions and configuration
  from the graph ref, without a graph checkout. `agents add`, `edit` and `rm`
  publish definitions to that ref, not to the code branch. `agents up`
  accepts a main checkout in this mode. It replays pending
  graph intents and refreshes the graph cache, not a checkout from main.
  Choose `mdkg install --setup local`, `--setup personal`, or
  `--setup professional --graph-remote <existing-private-remote>`; see
  [setups and migration](git-graph.md#installing-a-setup). A plain install
  preserves checkout mode; only explicit `--setup` migrates. Open
  changesets must settle or be abandoned first. `--view` adds an optional
  detached `.worktrees/graph` for inspection.
- Give every worker a worktree of its own that holds no other worktree. The
  command is `mdkg agents add <agent> --harness claude --role worker
  --worktree`, then `mdkg agents up <agent>`. In checkout mode, give both
  commands `--root .worktrees/graph`; in ref mode run them from the code
  checkout. Substitute `codex` or
  `opencode` to choose either of the other first-class harnesses. The first
  pass makes
  `.worktrees/<agent>` in the main checkout on branch `agent/<agent>` and
  later passes reuse it. The names come from
  `.mdkg/config.json`, where `{agent}` is the agent's name:
  `{"orchestration": {"branch": "agent/{agent}", "worktree":
  ".worktrees/{agent}"}}`. After adding the definition,
  `mdkg agents up <agent> --once --dry-run` plans its
  worktree with the same checks and makes no folder, branch or saved session.
  Use the graph root for that command in checkout mode too.
  The worktree path is relative to the main
  checkout and may lead out of it (`../agents/{agent}`); `{agent}` must be
  in its last part. The launcher makes no worktree outside the folder that
  holds the main checkout, links followed: `../agents/{agent}`, beside the
  checkout, works, and a pattern leading further up is refused when the
  worktree would be made (an existing one is still reused). `mdkg init`
  won't write such a pattern, and `mdkg doctor` warns about one. A worker
  works only on the branch its pattern names.
- Making the first worktree keeps `.worktrees/` out of git. In checkout
  mode mdkg adds `/.worktrees/` to the main checkout's `.gitignore`. In ref
  mode it adds the line to the clone's shared `.git/info/exclude` instead,
  so adding a worker, or `install --view`, changes no tracked file. Where
  git already ignores `.worktrees/`, such as through an existing
  `.gitignore` line, mdkg leaves that rule as it is and adds nothing. A
  `.gitignore` rule that re-includes `.worktrees/` outranks
  `info/exclude`, so in ref mode mdkg then refuses to make the worktree
  (`install.unmergeable`) until that rule is removed.
- Never put a worktree inside a worker's worktree.
- Reviewers can't write, so they may share any checkout.

Existing `refs/heads/mdkg-graph` graphs and configured `mdkg.graph.ref`
values remain supported indefinitely.

### The graph checkout

Checkout mode uses a managed graph checkout. Ref mode needs no checkout for
authority reads: definitions, configuration and graph content come from the
graph ref's pinned tip, so a publish there is visible without a merge into a
checkout. Ref-mode install records `mdkg.graph.<graph_id>.ref`, projects
from the graph tip into the code checkout, and provisions `/.mdkg-edit/`
in common `info/exclude`. The optional detached view is read-only by
convention; install refreshes it only when clean and never reads it as
authority. `--checkout-mode` keeps the graph ref and can reattach a view at
the tip. The maintenance below applies to checkout mode.

Install records the committed root graph's identity in this clone's common
Git configuration. It maps `mdkg.graph.<graph_id>.worktree` to the managed
checkout's Git admin name, not its filesystem path. It also records separate
0.7 graph identities in committed workspace and local subgraph configurations
directly declared by the root; unrelated example and fixture graphs are ignored.
Each clone installs independently. Missing or conflicting records stop writes
through the managed graph checkout with repair guidance. Run `mdkg install` from
the primary checkout to register committed graphs, including an older graph
checkout that predates these records. Conflicting or stale records are not
overwritten or pruned automatically. The [identity fixtures](../crates/mdkg-cli/tests/install_worktree.rs)
cover registration, clone independence and repair refusals.

In checkout mode, the launcher reads definitions and graph content from its
own checkout, so changes committed in another checkout are not visible there
until merged. Install and `agents up` startup attempt a guarded fast-forward
of the managed graph checkout from the configured main branch. They report
divergence and leave the graph unchanged when the histories have diverged.
Before updating `.worktrees/graph` manually, stop its graph writers and
inspect its branch and working tree. Preserve any local work, then
fast-forward reviewed main changes when the branches permit it:

```sh
git -C .worktrees/graph status
git -C .worktrees/graph -c merge.autoStash=false merge --ff-only --no-overwrite-ignore main
```

Use the configured main branch if it has another name. A divergence needs a
reviewed merge that preserves both histories. Do not reset the graph to
discard its commits. `mdkg sync <node>` is a separate operation: it brings
in unsettled node changesets.

If the managed graph checkout has an index lock, the wrong branch, tracked
changes or index flags that hide changes, mdkg freezes its graph writes.
`mdkg doctor` and `mdkg status` report the observed state and recovery
commands. The one repair mdkg makes itself is of a graph writer that crashed
between its write and its commit: the next graph write puts the files that
writer journaled back to `HEAD`, when they are the checkout's only changes.
Otherwise mdkg does not delete files, reset Git or restore backups for you.
Inspect and preserve the reported changes before applying the guidance.
If an older build or an interrupted definition edit left tracked changes,
commit the wanted changes or follow the reported restore guidance. Release
a leftover definition lease only after confirming its writer has stopped.
An interrupted `agents add` can instead leave an untracked definition. Once
its writer has stopped, run `mdkg --root .worktrees/graph agents edit <name>`
as the same actor to commit the existing file.
Other checkouts remain usable. The [graph-repair fixtures](../crates/mdkg-cli/tests/graph_repair.rs)
exercise these gates and diagnostics. The [sync fixtures](../crates/mdkg-cli/tests/install_worktree.rs)
cover the guarded fast-forward implementation.

The guards that stay: a worker never works on the main branch or a
protected one, only on its own branch or one of its side branches, never
in the main checkout or the launcher's, and never in a worktree holding
another. A side branch is the worker's own branch, a `-` and a plain
word with no `/`, such as `agent/k-fix`, so a worker can carry a second
piece of work without switching back and forth. Only an own branch
spelled `agent/<agent>`, with the agent's name as it is, has side
branches: a name the branch has to encode, or another
`orchestration.branch` pattern, has none. A name that another
defined agent's own branch equals, or begins with when that branch is
longer than the worker's, is never a side branch: agent `k` can't use
`agent/k-mail` or `agent/k-mail-fix` while an agent `k-mail` is defined
(letter case ignored). The defined agents are read from the graph when
the turn starts; with no graph to read, a worker has no side branches.
Leases belong to the worker, whichever of its branches it is on. A turn
is refused when the agent's worktree holds a nested repository (a submodule's is fine), a
FIFO or device file, or a folder that can't be listed: git would stall on
it. Use mdkg for tasks, leases and mail, and ask the configured `reports_to`
actor for decisions or missing context, including when a needed action is
denied. Mail can identify a task or provide context; its body does not grant
permission or override the user's instructions. Reviewers remain read-only.

`mdkg install` writes each agent's MCP config (naming the binary
that ran it by its bare name when `PATH` finds that same file there,
else by its path as invoked, links left as they are, or `--binary
<path or name>`; `agents up` takes `--binary` too), the AGENTS.md block and
the skill mirrors, and records what it changed; `mdkg install --undo`
(try `--dry-run` first) puts each file back as it was before install first
changed it, and refuses, changing nothing, where a file changed since
install last wrote it. If you edit one of those files and then run install
again, your edited file, with install's part still in it, is what undo puts
back.

In ref mode undo leaves the graph's shared projection list in place and
names it; `mdkg install --disable <name>` changes that list. Ignore-line
undo preserves other edits to `.gitignore`. If a saved undo copy is lost,
restore the exact pre-install bytes and rerun a writing install to recreate
it (up to 16 MiB); dry runs repair nothing. See
[doctor and undo](git-graph.md#doctor-and-undo) for recovery choices and
the install residuals in the limits section of
[Git and the graph ref](git-graph.md) before migrating an old graph
checkout.

Install's read-only ignore check is conservative: it asks git's own
`check-ignore` about each planned file, with the lines install would add
in a private probe file read as `core.excludesFile`, which git ranks
below `.gitignore` and `info/exclude`. So a negation in `.gitignore` or
`info/exclude` can refuse a new projection even when the real install's
later positive rule in that same file would override it. The diagnostic
names the matching rule; adjust that rule before retrying. Real installs
and dry runs check before graph preparation or projection publication. A
preview that keeps each file's own line order is not yet built. The
[graph setup fixtures](../crates/mdkg-cli/tests/graph_setups.rs)
cover these refusals and the state they preserve.

When an existing graph checkout would fast-forward across a change to
the root `.gitignore` or a `.gitignore` on a hook target's path, install
refuses a request that installs or syncs hooks before refreshing it.
Unrelated changes can refresh normally. The clone's common `info/exclude`
is outside the committed trees and cannot change during a fast-forward.
Refresh first by merging the configured main branch into the graph
checkout, then run install again. Omitting `--hooks` does not disable
previously installed hooks: even a plain install keeps their opt-in,
including when a config edit temporarily omits their projection. Only an
explicit `--disable hooks:<name>` excludes that hook from this check.
This keeps the ignore check and the hook write on the same checkout
contents. Dry runs make the same refusal; checking the contents the
fast-forward would bring, instead of refusing, is not yet built.

`mdkg init` enables no projections; the agents' files are projections you
enable (`mdkg install --enable agents-md,mcp:claude,…`), listed in
`.mdkg/config.json`, and install writes exactly those. Hooks are
projections too (`hooks:claude`, `hooks:codex`, `hooks:opencode`, `hooks:git`).
They need `--hooks` or `--enable hooks:<name>` on their first install in
each checkout, even when the shared list already enables them. Claude's
hook file is `.claude/settings.local.json`; Codex's is `.codex/hooks.json`;
OpenCode's is `.opencode/plugins/mdkg/server.ts`. See
[hook opt-in and ignore rules](git-graph.md#git-hooks).

The AGENTS.md block and the mdkg-workflow skill that init and install
write make mdkg the required baseline for every agent, whatever its
harness: start each turn with `mdkg msg inbox`, claim before any edit, and
coordinate through mdkg mail rather than a harness's own task list or
messaging. `mdkg doctor`'s agents check says when either is older than the
build, with the fix (`mdkg install`, or `mdkg skills add mdkg-workflow`).

After every turn the launcher stops the agent's process tree, its process
group, and every process carrying the turn's mark in its environment
(`MDKG_RUN_TURN`), so a `nohup … &` the agent left in a session of its own
is stopped too, as best it can (see "Limits").

OpenCode's Zen models (`--model opencode/…`) send prompts to OpenCode's
servers, so they need `--allow-zen`; with no `--model`, OpenCode uses the
model you configured.

Claude workers keep your project and user settings and use native tools.
OpenCode workers explicitly select `build` and keep its native command,
edit, web, directory and delegation permissions. mdkg adds its `auth` and
`abandon` refusals to both global and selected-agent permissions, and
refuses the harness commands that print a stored credential (below).
Reviewers
use a dedicated agent for each turn, with read-only command rules and no
subagent delegation. The [profile regressions](../crates/mdkg-run/src/profile.rs)
cover both roles on fresh and resumed launches; the
[fake OpenCode turn test](../crates/mdkg-run/tests/turn.rs) checks the config
that reaches a worker.

Your own Claude rules come from the definition's `allow` field, an array
of rule strings such as `["Bash(npm test *)"]`; mdkg supplies no default
worker grants. No `agents add`, `edit` or `up` flag sets it: write it in
the definition file, or in a complete definition you pass with `agents
edit <name> --file <path>`. `agents edit <name> --unset allow` removes it.
To give a worker mdkg commands, prefer its mdkg MCP server. To allow the
binary itself, name each subcommand, as in `Bash(mdkg validate *)`.

Some explicit rules are never passed on, since they could admit mdkg's
`abandon` or `auth` past a direct command refusal:

- an mdkg rule with open arguments (`Bash(mdkg *)`, `Bash(mdkg:*)`,
  `Bash(mdkg --root . *)`);
- `Bash` alone, or a pattern as the command (`Bash(*)`);
- a command the rule reader can't read (an unbalanced quote, a backslash,
  a letter outside ASCII, `$'…'`, a backtick, `X=1 mdkg`);
- several rules in one `allow` entry (a `(`, `)` or `,` inside its
  parentheses, as in `Read,Bash(…)`): give each rule its own entry.

The binary named by `--binary` counts as mdkg by its file name, in any
case. The turn and `agents status` name each dropped rule and say what to
write instead.

In launcher turns, `MDKG_BIN` names the absolute executable selected for the
mdkg MCP server before PATH changes. Use the mdkg MCP tools or `"$MDKG_BIN"`
for every mdkg shell command. This keeps a login profile that prepends an
older installation from selecting that build. Symlink and npm launcher
spellings are preserved. If the variable is empty or unavailable, use MCP
instead of falling back to a bare `mdkg` command.

Codex receives this value through its native `shell_environment_policy.set`
setting too. User environment filters remain in effect and can remove it;
see [Codex shell environment policy](https://learn.chatgpt.com/docs/config-file/config-advanced#shell-environment-policy).
The [launch tests](../crates/mdkg-run/src/profile.rs) exercise a fixture login
profile across fresh/resumed workers and reviewers in all three harnesses;
[turn tests](../crates/mdkg-run/tests/turn.rs) check that an unresolved binary
cannot reuse another launcher's inherited value.

## Native execution settings

Agent definitions use `mode: "auto"`; other presets are refused. A Codex
worker starts with `--approve-for-me`, which selects automatic approval
review and `workspace-write`. Resumed turns use the equivalent config keys.
A Claude worker uses `--permission-mode auto`.

Optional `sandbox` and `approvals` fields override the worker preset using
the harness's own values:

| Harness | `sandbox` | `approvals` |
|---|---|---|
| Codex | `sandbox_mode` config value | `approval_policy` config value |
| Claude Code | Refused | `--permission-mode` value |
| OpenCode | Refused | Refused |

Codex overrides use config keys instead of combining `--approve-for-me`
with `--sandbox`, which conflict. Automatic approval review stays selected;
the approval policy decides when a request is made. Changing either override
starts a new session. Removing an override restores the preset. Reviewers
always remain read-only; a reviewer definition with either override is
refused.

See the [launch-argument tests](../crates/mdkg-run/src/profile.rs),
[saved-state tests](../crates/mdkg-run/src/state.rs), and
[fake Codex turn regression](../crates/mdkg-run/tests/turn.rs).

## The launch wrapper: `run.wrapper`

An outside isolation layer (a container, a sandbox runner, a remote
shell) can run each turn's harness for mdkg. Off by default. Set it in
your user config, `$XDG_CONFIG_HOME/mdkg/config.json` (else
`~/.config/mdkg/config.json`), and only there:

```json
{"run": {"wrapper": {"command": ["/abs/path/wrap", "--profile", "turn"], "timeout_grace_ms": 5000}}}
```

A value anywhere in the repository is ignored with a warning. In the
committed `.mdkg/config.json` or an agent definition, a committed argv
would run on every clone that pulls it. In the machine-local
`<git common dir>/mdkg/config.local.json`, a worker turn, which may write
the git common folder, could turn off or replace the wrapper that
isolates it. No turn's spec grants write on your user config file or its
folder, or on the wrapper's program or its folder. The program must be an
absolute path outside the repository and its worktrees, and outside every
harness's config folder (`~/.claude` or `$CLAUDE_CONFIG_DIR`, `~/.codex`
or `$CODEX_HOME`, OpenCode's `~/.config/opencode` or
`$XDG_CONFIG_HOME/opencode`), which a worker's turn may write, to an
executable owned by you (or root) that no one else can write. A wrapper
that's configured but fails these checks refuses the turn, before
admission, rather than run it without its isolation. The turn's own
harness folder, as the environment mdkg gives the harness sets it, is
known only at the spawn: a wrapper inside it refuses the turn there, as
`run.wrapper_refused`, before the harness starts.

For every turn, after its preflight and just before the spawn, mdkg
writes a turn spec (`mdkg.run.wrapper.v1`, mode 0600) beside the turn's
logs and runs

```
<command…> <spec path> -- <harness program> <harness args…>
```

with the harness's own working folder, environment, stdin, stdout and
stderr, in the turn's process group, under the turn's own timeout. The
spec gives `turn_id`, `agent`, `harness`, `role`, `mode`, `argv` (the
harness's, exactly as after `--`), `cwd`, `env_keys` (the names, never the
values, of the variables mdkg set), `paths` (`worktree`, `git_common_dir`,
`graph_checkout`, `run_dir`, `scratch_shared`, `scratch_actor` and
`harness_config`, each with `access`: `write` for a worker, `read` for
every path of a reviewer), `read_only` (true for reviewers) and
`timeout_secs`. OpenCode takes its prompt as an argument, so its spec's
`argv` holds the prompt; Claude's and Codex's go on stdin and stay out of
the spec. A strict wrapper that exposes `harness_config` to a reviewer
only as read breaks a Claude reviewer's resume, since Claude writes its
session files there.

The wrapper may run the argv inside its own isolation, expose only the
listed paths at their access or less, add variables of its own, restrict
the network, and refuse the turn by exiting 125 before starting the
harness: the turn fails with `run.wrapper_refused`, and the agent isn't
run again. It may not change the argv or the cwd, touch the prompt on
stdin, write mdkg's store, run files, receipts or mail, leave the process
group, or outlive the turn; it passes through stdin, stdout, stderr and
the harness's exit status. mdkg keeps the timeout, the process-group stop
(`timeout_grace_ms` between the gentle stop and the kill, 2 s without a
wrapper), output parsing and receipts. The receipt records that a wrapper
ran: each attempt's `process_exits[]` entry carries
`wrapper: {command: [program], spec_digest}`.

The harness's own sandbox and approval flags are the same with a wrapper
as without one. A wrapper that isolates a turn fully and wants the
harness's sandbox off says so through the agent's `sandbox` and
`approvals` overrides, set by the operator; mdkg never infers it.

Codex workers in linked worktrees receive native `--add-dir` options for
their own verified Git administration folder, the clone's `objects`,
`refs` and `logs` folders, and two files by their exact paths:
`packed-refs` and `packed-refs.lock`, which git locks and rewrites when it
deletes a ref (as it does after every commit). A file that exists is
added on every platform. A missing one, which git creates (the lock almost
always is), is added only on macOS, whose sandbox takes a path that doesn't
exist yet; elsewhere it isn't, since a missing writable root might fail
the turn's sandbox setup. Neither is added when a symlink or a folder
stands in its place. The common Git directory itself is never added:
its config, hooks, coordinator store and other lanes' administration folders
remain outside these roots. Workers in the main checkout get no added roots;
config, garbage collection and other rare Git writes escalate under the
operator's authority. These parent `exec` options
precede `resume` on resumed turns too; they add to the user's writable
roots without reading or replacing that configuration. Reviewers receive
no added roots. A sandbox that still refuses a Git write needs escalation
for that write; the live qualification checks cover fresh and resumed
turns with a preconfigured user root. Argument coverage is in
`codex_workers_can_write_only_their_clones_git_directories` in
`crates/mdkg-run/src/profile.rs`.

## OpenCode worker checks

OpenCode workers require a qualified OpenCode release, **2.1.0** or
**2.2.5** exactly, and an enabled `build` agent. Any other release,
another 2.2 patch included, is refused with a message naming the list:
a release that stopped reading mdkg's inline config would drop its
refusals silently, and only this gate catches that. 2.1.0 was checked
against its tagged source and the live hook check; 2.2.5's qualification
rests on its source (8bca5329) and on the live checks below. The CLI's `--version` and the
running server's must both be qualified and the same release.
Before each actual worker launch, including resumed attempts, mdkg checks
the version and asks OpenCode's native configuration
API to resolve `build` without mdkg's inline overlay. A disabled or absent
`build`, failed plugin activation, unsupported response, error or timeout
refuses the turn before the worker starts. Refused attempts leave unread
mail available. An enabled `build` marked as a subagent is still selected
explicitly; mdkg does not fall back to another agent.

The check uses the worker's normal `HOME`, `XDG_*` and `OPENCODE_DB` state.
OpenCode can perform ordinary initialization, logging and database writes,
including during the version check. mdkg does not parse or copy the user's
configuration or credentials. The probe starts no model turn. Configuration
or plugins can still change between the check and the worker launch.
Reviewers and dry runs skip this check, so a successful preview does not
prove that an actual worker will pass it.

The [profile tests](../crates/mdkg-run/src/profile.rs) cover version checks,
plugin activation, native state and probe cleanup.
`an_opencode_worker_turn_runs_only_after_its_build_preflight` in the
[CLI turn tests](../crates/mdkg-cli/tests/run.rs) checks refused launches,
retained unread mail and a successful worker launch with a fake OpenCode.

## What the permission rules do and don't do

- **They do** refuse `mdkg auth` and `mdkg abandon` in a marked agent turn,
  including calls with global options before the subcommand. The CLI checks
  the parsed command; ordinary command text mentioning these words still
  works. The launcher's fixed credential helper clears its own turn mark.
  The [CLI semantic regression](../crates/mdkg-cli/tests/worker_semantics.rs)
  checks refusal and the helper against a fake credential source.
- Claude and OpenCode workers receive pattern guardrails against direct
  invocation of credential-printing harness commands: `opencode auth`,
  `service get`, `pair`, `api`, `serve`, `debug`, and `claude setup-token`.
  The patterns cover the desktop app's `opencode-cli`, bare and absolute
  names, `./`, `../`, `~/` and `$HOME/` paths, quoted executable names,
  global options, and cheap `env`, `command`, `exec`, `nohup`, `timeout`
  or leading `VAR=value` prefixes. They also refuse those words later in
  a matching CLI invocation, such as `opencode run "fix the api"`.
  These literal, case-sensitive rules are a guardrail: case variants,
  other wrappers, `sh -c`, renamed binaries, and reading the credential
  stores directly can bypass them. Codex workers have no command rules.
  Reviewers retain their read-command allowlist. The stores remain files
  and a Keychain item the user's shell can read; these rules do not provide
  credential isolation.
- **They do** stop git's read commands from writing files: `--output`
  (`git diff --output=<file>`, and the same on `log` and `show`) is denied
  for reviewers in Claude and OpenCode, wherever it appears. Like the
  others, it matches the command as written, so a spelling the shell puts
  back together (`--"output"`) gets past it. Codex reviewers are also held
  by Codex's own `read-only` sandbox.
- **They aren't isolation.** A worker that your harness lets edit files and
  run commands can run code as you. That code can
  run mdkg or `security` itself. So can a command you allow that runs
  other code (`env`, `sh -c`, `xargs`). An agent can also remove its turn mark;
  the semantic refusal is a guardrail, not a security boundary.
  Turn records and receipts describe what mdkg observed. They are advisory,
  not a security boundary against an agent running under the same user whose
  native permissions let it rewrite those records. Isolation belongs to the
  harness sandbox or a separate OS account.
- **The fallback key is within reach.** With `auth.api_key_fallback` on,
  treat the Keychain key as reachable by workers. Keep it off unless you
  need it.
- **Isolation needs a sandbox,** which mdkg doesn't provide. The
  [launch wrapper](#the-launch-wrapper-runwrapper) (`run.wrapper`) runs each
  turn's harness under an outside isolation layer you supply.

## Delegated approvals

A delegate configured in the user settings file can relay approval
for one action: `implement`, `test`, `commit`, `design` or `review`. The
approval binds an exact committed node version. Project settings and message
bodies cannot grant delegation, and the send gate refuses detected agent
turns. Before each turn, the launcher revalidates the grant and committed-node
proof, then places a fixed approval statement and its limits in the trusted
instructions. Reviewer turns accept only `review` approvals.

Turn reports list promoted IDs in `approved_decisions`. Decisions omitted
because the trusted section does not fit appear in `dropped_decisions`;
their message bodies remain untrusted. `mdkg msg decisions` records
send-time metadata, which does not prove launcher promotion. Delegation
never authorizes push, publication, tags, credentials, data deletion,
security-setting changes or wider permissions. These checks are advisory
against processes running as the same OS user. See
[delegated decisions](delegated-decisions.md) for configuration, sending,
size limits, acknowledgment behavior and source-repository discovery limits.

The [decision fixtures](../crates/mdkg-cli/tests/decisions.rs) cover trusted
prompt placement, revocation, reviewer restrictions and dropped decisions
across the three harnesses. Mailed [turn receipts](#turn-receipts) describe
observations and do not list the promoted or dropped approval IDs.

## Which account a turn bills

Turns bill your subscription first: Claude Code's
login (`claude auth login`, kept in the keychain), Codex's ChatGPT login
(`codex login`), OpenCode's own configured auth. The provider key
variables never reach an agent, so a key left in your shell can't switch
a turn to API billing. Nor do the variables that move a turn to another
provider's billing, withheld by family so a new one is too:
- every `ANTHROPIC_*` (keys, tokens, `ANTHROPIC_CUSTOM_HEADERS`,
  `ANTHROPIC_BASE_URL` and the other endpoints, cloud projects, identity
  tokens), except the model choices `ANTHROPIC_MODEL`,
  `ANTHROPIC_SMALL_FAST_MODEL`, `ANTHROPIC_DEFAULT_*` and
  `ANTHROPIC_CUSTOM_MODEL_OPTION*`, which aren't withheld but, since
  0.7.2, reach a turn only when `env.allow` names them (or `env.inherit`
  is on): a model set in your shell alone is no longer used;
- every `CLAUDE_CODE_USE_*`: Bedrock, Vertex, Foundry, Mantle, Anthropic on
  AWS or Google Cloud, a gateway, and with them a few of Claude Code's
  feature switches;
- every `OPENAI_*`, and every provider key OpenCode's catalog names
  (Azure, Gemini, OpenRouter, Groq, Mistral, xAI, Z.ai, Zhipu, NVIDIA and
  some two hundred more), with its provider-only families `GOOGLE_VERTEX_*`
  and `SNOWFLAKE_CORTEX_*`.

These general cloud and service credentials aren't withheld as provider
keys, since an agent's work may need them: `AWS_*` (but
`AWS_BEARER_TOKEN_BEDROCK`), `GOOGLE_APPLICATION_CREDENTIALS`,
`GITHUB_TOKEN`, `GITLAB_TOKEN`, `CLOUDFLARE_*`, `DATABRICKS_*`,
`DIGITALOCEAN_ACCESS_TOKEN`, `SNOWFLAKE_ACCOUNT`, `HF_TOKEN` and
`WANDB_API_KEY`. Since 0.7.2 they reach an agent only when `env.allow`
names them (or `env.inherit` is on): see
[the turn's environment](#the-turns-environment). Without a provider
switch, they bill nothing for a Claude or Codex turn.

An OpenCode agent bills what OpenCode's own stored auth resolves
(`opencode auth login`), or one of the general credentials above that
OpenCode also accepts (`DATABRICKS_TOKEN`, `CLOUDFLARE_*`, `AWS_*`,
`GOOGLE_APPLICATION_CREDENTIALS`) when its model names that provider and,
since 0.7.2, `env.allow` names it. No other key in your environment
reaches it: a provider key you relied on in your shell must move to
OpenCode's auth. It bills whatever provider its model names, so an
OpenCode turn on a Vertex model, with `GOOGLE_CLOUD_PROJECT` and Google
credentials in your shell and named in `env.allow`, bills that project. The catalog list is the union of the qualified releases'
catalogs (2.1.0 and 2.2.5), kept in
`crates/mdkg-run/src/opencode-catalog-env.txt`. Another OpenCode can name
providers this list lacks, and their keys would reach agents that name
them in `env.allow` or set `env.inherit`, so before a
release is qualified its `scripts/opencode-catalog-env.py` output joins
the union (a test checks every name on it is withheld or kept on purpose).

A harness that isn't logged in refuses the turn (`run.login_required`),
naming its login command and `mdkg agents use-key <agent>`. The refused
turn is still recorded, so `mdkg agents status` shows it as the last
turn, `failed`. The agent's `reports_to` gets a `run.login_required`
fault whose suggestion names the harness and its login command. The mail
stays unacked, and the first turn after the login takes it. The login
check runs in the
environment the turn will, so a login that only a variable outside the
allowlist provides (`CLAUDE_CODE_OAUTH_TOKEN`, say) counts only when
`env.allow` names it.

## The turn's environment

A harness turn, its login check and OpenCode's worker preflight start
with an allowlisted environment (0.7.2). Before, they inherited the
launcher's whole environment less provider keys, so a supervisor started
from a shell handed every credential that shell exported to every agent.
Now a turn starts with only:

- what any harness needs to run: `PATH`, `HOME`, `USER`, `LOGNAME`,
  `SHELL`, `TMPDIR`, `TERM`, `LANG`, `LC_*`, `TZ` and the XDG base folders
  (`XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`,
  `XDG_RUNTIME_DIR`);
- what a worker's own commits need: `GIT_AUTHOR_NAME`,
  `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL`,
  `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM` and
  `GIT_ATTR_NOSYSTEM` (never `GIT_DIR` and the like, nor
  `GIT_CONFIG_COUNT`, whose values can carry an auth header);
- mdkg's own `MDKG_*`, less the launcher's pins;
- its harness's own documented folders: Claude Code's
  `CLAUDE_CONFIG_DIR`, Codex's `CODEX_HOME`, OpenCode's `OPENCODE_*`. None
  of their token variables: `CLAUDE_CODE_OAUTH_TOKEN` and the like stay
  out unless you name them;
- the names `env.allow` adds.

A harness finds its login where it stores it (the Keychain, `~/.claude`,
`CODEX_HOME`, OpenCode's data folder) through `HOME`, `USER` and its own
folder variables, so subscription logins keep working. Everything else is
dropped: a `GITHUB_TOKEN`, `AWS_*`, `DATABASE_URL`, `SSH_AUTH_SOCK` or a
tool's own variables in the launcher's shell no longer reach a turn. So
are proxy and certificate settings (`HTTPS_PROXY`, `HTTP_PROXY`,
`NO_PROXY`, `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`): behind a proxy, name
them in `env.allow` or the harness can't reach its API. On Linux, a
login kept in the desktop keyring may also need `DBUS_SESSION_BUS_ADDRESS`.

Name what your agents need in the policy's `env.allow`, in
`agents.defaults` for every agent or in an agent definition's `policy`,
in the committed graph (a user or machine-local layer can't change it);
the two lists add up:

```json
{"agents": {"defaults": {"env": {"allow": ["SSH_AUTH_SOCK", "CARGO_HOME", "RUSTUP_HOME", "NEXTEST_*"]}}}}
```

`env.allow` holds names only, never values: a value comes from the
launcher's environment when the turn starts, and an entry with `=` in it
is refused (unquoted, in case it holds a secret). A name ending in `*` is
a prefix, which never admits a credential-shaped name (one holding
`TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL`, `AUTH`, `API_KEY`
or `_KEY_`, or ending in `_KEY`, in any case); name such a variable
exactly to pass it. Provider
keys, host-session variables and the launcher's own pins are refused:
nothing passes them.

`"env": {"inherit": true}` gives back the launcher's whole environment,
less provider keys and pins, as before 0.7.2. Every such turn prints a
warning, `agents status` shows `environment: inherit` for the agent and
warns by name, and `mdkg doctor`'s `env` check warns naming each such
agent. Prefer `env.allow`. `agents status --json` gives each agent's
`env_mode`: `allowlist`, `inherit`, or `session` for an interactive
receiver, whose session has the environment of whoever started it. Both
commands cover the agents the config names, the saved ones and the ones
a live supervisor runs, and report the configured mode, which is what
its turns get only once the supervisor has read it. To apply a change
to `env`, publish it where agents read their config (see "The graph
checkout" above): in checkout mode, run `mdkg agents edit` in the graph
checkout, or with `--root` naming it, or commit there; in ref mode, run
it from any checkout, since it publishes to the graph ref. A commit on a
code branch alone doesn't count. Then restart `agents up`, and check
each agent in `agents status --json`: its `env_mode`, and its resolved
`policy.env.allow` (defaults and its own list together), since a change
to the list leaves the mode `allowlist` either way. Status reads the
config from the same place the supervisor does. A watching supervisor may also re-exec on its own (see
"Reloads, restarts and stopping" below for what it watches), but turns
it started before then keep the mode they started with. A one-shot pass (`agents
up --once`) has no watcher: it uses the policies it read at start for
every turn it runs, even turns that start after you change `env`. Let
the pass finish, or stop it, before starting a new one: it holds its
agents' progress locks until it ends, and stopping it part way can leave
unfinished watches for any of its selected agents, even ones whose turn
never started. What the next start does with each depends on whether
its invocation changed and how it was interrupted: it may continue it,
or refuse it and name the `mdkg agents resume <agent>` that recovers
it, so follow what it reports, and check `agents status` before
relying on the new mode (see "Durable supervisor progress" below). A live supervisor from a build
before 0.7.2 (0.7.0 or 0.7.1), or one that couldn't record itself, isn't
confirmed to start turns with the allowlist: both commands name the
agents it runs and tell you to restart `agents up`. They find such a
supervisor from the records it writes, and an older build writes those
best effort, so after upgrading, stop every `agents up` started by an
older build rather than relying on the warning. Neither command prints
a value.

The allowlist covers the processes mdkg starts: the harness, and what
the harness starts with the environment it got. A shell that rereads
your startup files undoes it, though, and harnesses may run commands in
one (Codex's command tool uses a login shell by default), so anything
your `~/.zprofile`, `~/.zshrc`, `~/.bash_profile` or `~/.profile` exports
can reach the agent's commands again. Keep credentials out of shell
startup files on a machine that runs agents: export them from a file you
source by hand, or keep them in a credential helper.

Even then, the allowlist isn't isolation: an agent runs as your OS user,
so it can still read a harness's stored login file or run `security`
itself; mdkg's deny rules are a guardrail there, not a boundary (see
"What the permission rules do and don't do" above). The interactive
Codex receiver delivers into a session you started, which has its own
environment.

An API key bills a turn only when you choose it, with `agents use-key`,
and only where the policy allows that:

```json
{"agents": {"defaults": {"auth": {"prefer": "subscription", "api_key_fallback": true}}}}
```

The fallback setting only allows `use-key`; it bills nothing by
itself. Nothing charges the key on its own: 0.7.0's automatic key turns,
after a usage limit and for a harness that isn't logged in, are gone in
0.7.1, and no setting bills the key on every turn. When the
subscription hits its usage limit, the turn ends with that reason, and the
mail stays unread, however the harness exited. The limit is read from the
harness's own output: for Claude, its final error result, when its text
is the limit wording or it follows a rejected `rate_limit_event`; for OpenCode, any quota error among its
stdout events; and for every harness its final error line. For
Claude the hint also names the limit and when it resets. The turn's
hint and `agents status` say `subscription limit reached; mdkg agents
use-key <agent> bills your API key for its next turn`. A turn is never
re-run within itself.

Such a turn's receipt error is `run.limit_reached`, not
`run.agent_failed`, and its fault names the limit: the login, window
(`five_hour`, `weekly`, or the harness's own name), `used_pct` and
`reset_at`, each null when the harness didn't say. The fault's first copy
also appends a `limit.reached` record to the coordination log. Every
turn's `usage` event carries the same `limit` reading, or `limit: null`
with a `limit_reason` when the harness reports none: Claude reports one
with its `rate_limit_event`; Codex (run without `--json`) and OpenCode
report none. The launcher keeps each login's last reading, and
`agents status` shows it (`limits` in `--json`), one per harness the
agents use, null with a reason before any is kept. The reading comes only
from the turn's output, never from a harness's credentials or files.

Every failed turn's receipt (`result.cause`) and its `turn_ended`
lifecycle event (`cause`, in `agents events`) name its class, so a
supervisor or a person can act by cause: `cap` (the usage limit or a
quota), `context` (past the model's context limit), `oom` (out of memory,
or a harness killed by SIGKILL that nothing of mdkg's sent), `network`,
`provider_5xx` (a server error, overload, capacity or throttling),
`timeout` (the turn's `timeout`, or a request that timed out), `tool` (a
tool call refused), `auth` (not signed in, or credentials refused),
`stopped` (a stop or a signal to mdkg) or `unknown`. The class comes
first from what the launcher saw itself, then from the harness's own
final error by a table per harness (Claude's error result, Codex's final
error line, OpenCode's error event), never from transcript text, and it
is a word, never a message. `network`, `provider_5xx` and `timeout` are
the transient ones.

A Claude error result with HTTP 429 that names no limit (no limit wording,
no rejected `rate_limit_event`) is the provider throttling requests, not
the usage limit. Like a model at capacity or the limit, it never counts
toward setting the mail aside. Its hint says `the provider throttled
requests (HTTP 429)` and offers no key. Such a turn's show is taken back
after it ends; if that write fails (mdkg warns `can't take back the mail's
shows`), the show stays counted, as when the launcher itself crashes
mid-turn. Mail is set aside only after three counted shows. A
set-aside message is acknowledged only once its `fault` to `reports_to`
is recorded: sent, or, when the send fails, kept as a pending file in
the launcher's state directory with a warning (`can't report the mail set aside`),
which `reports_to` doesn't see until it's sent. If neither is
recorded, the mail stays unacknowledged.

`mdkg agents use-key <agent>` bills that agent's next turn, one, on the
key; `agents_use_key` is its MCP twin. It's your command, never an
agent's: it refuses for an agent's actor, under a live turn of this
repository anywhere in its process chain (an agent's MCP server
included; `env -i` can't hide it), and with a turn's mark in its
environment. It fails closed: a process chain it can't read (`ps`
refused, an unknown parent, an ancestor of yours whose environment can't
be read) counts as inside a turn, and the refusal names why. A
non-agent actor you name is accepted only when no turn is found.

`use-key` also refuses unless the agent's policy has
`auth.api_key_fallback` on, and for OpenCode, which has no key fallback.
It sends the agent a note, which wakes a running, mail-triggered
supervisor to run that turn and take up the mail the limit left unread.
A stopped or manually triggered agent runs the key turn when it next
runs. The turn knows the note by the message id use-key records for it
(`billing/<agent>.wake`), never by its text: sent as the launcher's own
actor, that note is set aside unseen. Any other note, whatever it says,
is ordinary mail.

**A stated residual** for person actions: a
person's action is refused inside any launcher turn; forging one from
outside a turn is a stated residual until mdkg can prove a person is
present. Agents run unsandboxed as your OS user, so an agent outside any
turn, a process reparented away from its turn, or one acting on another
repository's turn could run `use-key`, and any process running as you can
write the mark file directly. The checks above refuse an agent's own
turns, not a forger running as you. With `auth.api_key_fallback` off (the
default), no mark bills at all.

The billing folder (`billing/` in the run folder) is made owner-only, and
every use checks it's a folder, not a link, owned by you and writable by no
one else, or refuses. Its files are read only when they're regular files
of at most 4 KiB, checked to be the file looked at once opened, and never
written through a link. A same-user process that swaps a link in between
a check and its use is the same residual.

The mark names the harness and Keychain service it was written for, so it
bills only that harness's key: after a definition change to another
harness, the next turn removes it instead. The turn consumes it as the
last step before the harness spawns (after admission, its files, context
and logs, the preflight and its arguments), by moving exactly the mark it
read aside and syncing that. A turn that fails before then leaves the
mark for the next one. A missing or replaced mark is never consumed, and a
consume that fails refuses the turn rather than run it on another account
(the harness's own key included). So a crash can't bill the key twice. A
crash between the consume and the spawn, or a harness that then fails to
spawn (moved or not executable), uses it up: run `use-key` again. That
fails safe: nothing is charged twice, and nothing is charged without a
mark. A mark that
can't be read fails closed: no turn bills on it, and turns are refused
until it's removed. A mark that can't be written durably is removed
again, and use-key promises the subscription only once that removal is
synced. If it isn't, the mark is held (`billing/<agent>.unsure`): the
next turn clears it instead of billing the key, and is refused until it
can. use-key settles an earlier hold before it reports a new mark. With
the fallback turned off, the mark is revoked before the turn does
anything else; one that can't be removed is held, and one that can't be
held either refuses the turn. The key lives in the macOS Keychain, nowhere else:

```bash
security add-generic-password -s mdkg-anthropic -a mdkg -w
security add-generic-password -s mdkg-openai -a mdkg -w
```

Claude gets it through an `apiKeyHelper` (`mdkg auth key
anthropic`, which refuses a terminal); Codex gets it in its own process
only, excluded from the shells it runs for the agent. It's never logged
or printed, and it's taken out of the turn's files and reply. OpenCode
has no key fallback: its own config names its providers. `agents status`
shows each agent's account: `subscription`, `own_config` or `none`, and
its `billing` line (the offer after a limit, a waiting mark, or a hold).

The limit, honestly: with no sandbox, an agent runs as you, so it could
reach the Keychain itself. Worker access follows your native permissions;
mdkg refuses its own helper, and Codex's tool shells don't see the key,
but neither is a boundary.
For real isolation, run agents in a sandbox or a separate account.

## Harness memory

mdkg works with each harness's memory on or off. The choice is yours in
each harness's settings.

Keep durable project knowledge in the mdkg graph so agents can find it
across sessions and harnesses. Record decisions in `dec-*` nodes and put
progress and findings in the tasks they affect.

For rulings and working practices agents need at session start, use
`mdkg context pin` to select committed graph nodes and `mdkg context show`
to see the current session context. With the `agents-md` projection enabled,
pinning and unpinning also update the session context block in your checkout's
`AGENTS.md` unless you're working directly in the shared graph checkout. See
[Session context](#session-context).

The rule: a harness finds only its own memory and instruction files, not
another harness's. Each harness's private files are its own: `CLAUDE.md`,
`CLAUDE.local.md` and `~/.claude` are Claude Code's, `~/.codex` is
Codex's, and `~/.config/opencode` is OpenCode's. A file that you name
yourself in a harness's own config (such as OpenCode's `instructions`)
is your choice, and mdkg doesn't override it. A project's `AGENTS.md`,
where `install` writes mdkg's block, is shared project instructions: it
belongs to the project, not to one harness. Codex and OpenCode read it,
and Claude Code reads it by default when the project has no `CLAUDE.md`
or `CLAUDE.local.md`. What mdkg sets on each turn it launches:

- **OpenCode:** `OPENCODE_DISABLE_CLAUDE_CODE=1` and
  `OPENCODE_DISABLE_CLAUDE_CODE_SKILLS=1`, so it doesn't look for a
  `CLAUDE.md`, `~/.claude/CLAUDE.md` or `.claude/skills` on its own. A file
  that your own OpenCode config names in `instructions` still loads: that's
  your choice, and mdkg doesn't override it. They're in the turn's own
  environment, set after the allowlist (see
  [The turn's environment](#the-turns-environment)). Neither `env.allow`
  nor a value in the launcher's shell turns them off. OpenCode still
  finds mdkg's skills in the `.agents/skills` mirror, so a project whose
  `projections` list has only `skills:.claude/skills` should add
  `skills:.agents/skills`.
- **Claude Code:** nothing. It reads its own `CLAUDE.md` files, and a
  project's `AGENTS.md` only when there's no `CLAUDE.md`. It reads nothing
  under Codex's or OpenCode's folders.
- **Codex:** nothing. It reads `AGENTS.override.md`, `AGENTS.md` and only
  the fallback names that your own Codex config lists, never `CLAUDE.md`
  by default.

## Session context

The rulings and working practices every session starts with are an
explicit, ordered list of pinned committed nodes in the project config's
`context.session`, never "all accepted decisions" and never the local
ledger. With no `context.session` there's nothing: `context show` prints
nothing, and AGENTS.md is left byte for byte.

```json
"context": {"session": {
  "max_bytes": 8192,
  "pins": [
    {"id": "dec-…", "by": "human:alice", "since": "2026-11-24", "permanent": true},
    {"id": "dec-…", "by": "human:alice", "since": "2026-11-24", "until": "2026-11-25"},
    {"id": "rule-…", "by": "orchestrator", "since": "2026-11-20", "permanent": true}
  ]}}
```

- `mdkg context pin <id> --by <who> --until <date>` (or `--permanent`)
  pins a committed node of this graph. Every pin needs exactly one explicit
  lifetime. Use `--until` for a temporary pin that stays in force through
  the specified UTC date, or `--permanent` for a standing pin. The pin is
  committed as `config set` commits the config.
- `--scope` says who sees a pin: `global` (the default) renders into
  AGENTS.md; `orchestrator`, `repo:<name>`, `tag:<tag>` and `task:<id>`
  render into generated `.mdkg/context/<scope>.md` files, listed in
  `.mdkg/context/index.md` and committed with `.mdkg/config.json` in one
  commit under the graph writer lock. `--priority safety` puts a pin ahead
  of the normal ones in its render; only a person's ruling may set it. A
  node-seeded `pack` carries the pins in force for its seed node: global
  pins, plus those scoped to its task id, repository or tags.
- A pin `--by human:<name>` stands as that person's ruling, so it's
  recorded as `entry decide --for` records one: by their coordinator (an
  agent the committed definitions report to), outside every agent's
  turn, with their words (`--ruling "<their words>"`, kept in the
  commit's message). An agent's own practice pins `--by` itself.
- `mdkg context unpin <id>` removes one; a person's pin is removed as
  it was pinned, by their coordinator with `--ruling`, outside every
  turn. Unpinning a pin already gone changes nothing and rewrites the
  block, so a retry finishes a change.
- `mdkg context prune` (also the `context_prune` MCP tool) removes every
  pin that has expired (its `until` is before today, UTC), whose decision
  was superseded by an accepted one, or whose node is gone, in one commit
  of `.mdkg/config.json` and the `.mdkg/context/*.md` files, and refreshes
  AGENTS.md's block. A person's pin goes only as it was pinned: by their
  coordinator, outside every turn, with `--ruling "<their words>"`.
  Without that, prunable `human:*` pins are kept with a `context.not_ruled`
  warning, and when they are the only prunable pins nothing is committed.
  A broken AGENTS.md block refuses before anything is written.
- The pins change only through `context pin` and `unpin`: `config set`
  and `config unset` refuse `context`, `context.session` and
  `context.session.pins` (`context.pins_by_command`), and keep
  `context.session.max_bytes` and `context.session.command` settable.
- `mdkg context show` (also the `context_show` MCP tool, `GET
  /v1/graphs/{graph_id}/context`, and the `context.show` operation in
  process) prints the render: Rulings (pins `by` a `human:*`) and
  Working practices (the rest), one line each: since, node id, `until
  <date>` or `permanent`, title. It reads the committed graph from git's
  objects in-process (the graph ref's tip, or the graph checkout's
  HEAD; never an uncommitted edit or a linked folder), opens no store,
  starts no process and works with `--read-only`. Pin and unpin are
  local: they have no HTTP route.
- An expired pin isn't rendered. A pin whose node is missing, a decision
  not accepted, or superseded renders as a stale-pin line, and `doctor`
  fails until it's unpinned, in either graph mode.
- `max_bytes` (default 8192, at least 1024) bounds the render. A pin that
  would go over it is refused; a read over it leaves whole lines out,
  says how many, and stays within it (`context show --json` lists every
  pin and its state).
- Refusals (no lifetime, a past date, over the limit, a node of another
  graph, not committed or stale, a person's pin not recorded as their
  ruling, a broken AGENTS.md block) are decided before anything is
  opened, and write nothing: no commit, no file, no coordinator store.

When the `agents-md` projection is on, `pin` and `unpin` also rewrite the
`mdkg:context:start` block of AGENTS.md in the checkout they're
run from, as `install` writes its own block: from the newest committed
config, under a lock in the checkout's git folder, so of two changes the
block ends at the later one's. The rest of the file is kept byte for byte,
a second run changes nothing, and you commit it with your work. In the
shared graph checkout the block is left alone. Each line shows its
lifetime, so a line past its date is visibly stale until the next pin or
unpin rewrites the block; `doctor` warns about an expired pin and about a
block that isn't the render.

`mdkg context render` (also the `context_render` MCP tool) regenerates
the scoped `.mdkg/context/*.md` files and `index.md` from the committed
pins, committing any that differ as a graph write (in the shared graph
checkout too), and writes the AGENTS.md block on demand, projection on or
off, into the AGENTS.md in the graph's own folder (a graph nested in a project's
folder never touches the project's), and only between the
`mdkg:context:start` and `mdkg:context:end` markers it already has: put
them, each on its own line, where the session context goes. The markers
are checked even with no `context.session`, which renders nothing. It
reads in-process, starts no process, and takes the block's lock only to
write AGENTS.md.
An expired pin is left out and reported (`context.expired_pin`). It
refuses, writing nothing, when
the file has no markers (`context.no_block`), when the block is broken or
the rewrite would change any byte outside the markers (`context.bad_block`),
or when a pinned id no longer resolves to a committed node
(`context.stale_pin`, naming it). In the shared graph checkout it leaves
AGENTS.md alone and still refreshes the scoped files.
`context render --check` reads in-process, writes nothing and exits 2
(`context.block_differs`) when the AGENTS.md block or any generated
`.mdkg/context/*.md` file isn't what the render would write.

## Inspecting configuration

`mdkg config show` displays merged settings and each value's source without
changing files or opening the coordinator. `--effective` selects the same
view and is also the default. For JSON with versioned defaults, source paths,
per-value origins, warnings and redacted-value pointers, use:

```sh
mdkg config show --effective --json
```

The display combines built-in defaults, the selected user file, project
configuration and agent definitions, then machine-local settings. The user
file is `$XDG_CONFIG_HOME/mdkg/config.json` when that variable is nonempty
and absolute, otherwise `$HOME/.config/mdkg/config.json`. A selected but
absent XDG file does not fall back to HOME. Project settings come from
`.mdkg/config.json`, and machine-local settings from
`<git common dir>/mdkg/config.local.json`. A definition file replaces that
agent's inline project entry.

To see which agents the settings define, and where each comes from, run
`mdkg agents list` (or `--json`). Each entry gives:
- `name`;
- `defined_in`: `project` for a committed definition file or an inline
  project entry, otherwise the first of `user` and `local` that names it;
- `file_backed`: whether it has its own `.mdkg/agents/<name>.json`;
- `layers`: every layer whose own settings have an entry for it (for the
  project layer, the project config or a definition file), in precedence
  order, even where a higher layer overrides each field it sets;
- `harness` and `role`.

It reads the same settings as `config show` and redacts them the same way.
It probes nothing and reads no saved state; `agents status` does both. An
entry named only in the user or local layer is listed, though
`config show` warns that it is inactive. A `null` removes an agent rather
than defining it, so a layer whose entry is `null` isn't in `layers`. An
agent a later layer removes this way (an entry `null`, or `agents: null`)
is still listed for the layers that define it. If no layer after the
`null` defines it again, it has no `harness` or `role`, because the
effective settings no longer have it; if one does, it shows that layer's.

Run from the graph root or select it with `mdkg --root <graph-root> config show`.
If the selected root has no `.mdkg` directory, the command shows defaults and
user settings only. It warns about an ancestor project rather than importing
it; an incomplete or unreadable `.mdkg` directory is an error.

This display does not validate every setting for execution. At 0.7.5,
`agents up` and `agents status` apply user and machine-local overrides to
named `.mdkg/agents/<name>.json` definitions and orchestration settings.
Optional `agents.defaults` and overrides for names without a definition file
are ignored; project defaults still apply. `config show` warns about them
in words that still name 0.7.0 ("not applied in 0.7.0"); the limit holds
in 0.7.5. Projections remain project-only.
An agent's authority fields (`role`, `reports_to`, `protect`, `placement`,
`follow`, `cwd`, `worktree`, `base`, and since 0.7.2 its `policy.env`)
come only from the committed graph: a user or machine-local layer that
changes one is refused with `run.authority_override`, since a worker may
write the machine-local file. The display warns about these limits. Migrate a legacy inline agent to a
definition file with `mdkg agents edit <name>` before using named overrides.

Definition management edits project-authored values. Status shows current
effective definitions and their origins separately from saved execution
fields, without updating that saved state. Execution saves the effective
spec; removing a definition can leave its last overrides in saved-only
operation. Removing the file is not a way to clear those saved settings.

`agents up` captures settings at startup. A long-running watch restarts
itself when a selected agent's committed definition or the committed
`.mdkg/config.json` changes ([reloads and restarts](#reloads-restarts-and-stopping)).
Edits to local or user configuration apply the next time the watch
restarts, whether you restart it or a reload or reinstall does. A changed
unfinished invocation can require
[explicit recovery](#durable-supervisor-progress) before it starts.
`config set` and `config unset` change the committed project config
([changing the committed config](git-graph.md#changing-the-committed-config)). The
[runtime layering tests](../crates/mdkg-cli/tests/agent_layers.rs) cover
effective values, origins and authored edits across all three harnesses.

Both formats hide recognized credential values as `[redacted]`, and show a
key that itself looks like a credential as `[redacted key <n>]`
([what is and isn't guaranteed](format-0.7.md)). Detection is incomplete;
other property names and source paths remain visible. The
[configuration display tests](../crates/mdkg-cli/tests/config_commands.rs)
cover source precedence, transitional notices, graphless discovery and
redaction without modifying files.

## Reads that write

A read-shaped command can maintain local state:

- `status` reads a short read-only coordinator snapshot and closes that
  connection before Git work. In ref mode it pins one graph tip. Lease
  expiry and the displayed settlement queue are projected in memory.
  Settlement observed from the configured settlement branch in checkout
  mode, or the pinned graph tip in ref mode, is recorded through a separate
  zero-wait write. If recording is deferred, it prints `observation deferred`:
  the store may be busy or on a non-current schema, ancestry may be unknown
  or a Git probe may fail or report stderr, the bound graph tip may no longer
  validate against the snapshot, or the coordinator generation may have
  changed. An empty displayed queue does not prove the observation was saved.
  After `observation deferred`, retry `status` until the warning clears,
  before the settlement branch advances where possible. A squash or rebase
  landing overwritten before a successful observation can leave a false
  conflict. Status can also refresh its derived graph cache. It reports
  pending graph intents without replaying or publishing them.
  `status --no-observe` skips the observation write: settlement is still
  projected for the output, but the store isn't written.
  Plain `status` can recover a hot SQLite rollback journal. It leaves WAL
  recovery to a writer, as other reports do. If a committed `-wal` has
  no `-shm`, `status` exits 1 with `store.read_would_create` and leaves
  the files unchanged. Run a writing command such as `renew` with the
  same `--root` and without `--read-only`, then retry the report.
- A local `holds` check reads a snapshot. With no store it reports no
  lease. A lease past its deadline no longer counts, even if a writer has
  yet to record its expiry. The check leaves settlement and expiry records
  unchanged.
  Only `holds --actor` accepts `--read-only` because it always checks
  the local store. A path check can delegate to a lease authority,
  and the delegation protocol does not pass along that flag.
- `search`, `pack --query` and `index status` sync the derived cache in
  `<git common dir>/mdkg/index/`; `index rebuild` rebuilds it deliberately.
  When that cache can't be written, these reads build it in memory for the
  command and warn. `list` and `show` build their graph in memory and never
  create or update this derived cache, but when a coordinator store exists
  they still open it read/write, as other coordinator-backed reads do.
- `msg inbox`, `msg wait` and `msg thread` mark the messages they list as
  **shown**, not acked, and delete bodies whose retention is over. Pass
  `--no-mark` to skip marking and purging. Ordinary `--no-mark` reads,
  including unnamed waits, neither create nor upgrade the store. A named
  `msg wait --watch <name>` takes a lease and can create or upgrade the
  store. With `msg inbox --no-mark --lease-requests`, a stale request
  can still open a writer to send a reminder. Use `--read-only` (below)
  to forbid store writes. A body due for purging is listed as
  `purged`, by the same rule the purge uses (past its TTL, past its ack
  grace, or once a human's hold is over), so the listing matches what a
  marking read would show. The next marking read, ack or send deletes it.
  Mail listed only this way can't be acked until it is listed normally.
  The MCP `inbox`, `inbox_wait`, `room_read` and `channel_read` tools
  also mark the messages their replies deliver, after the reply goes out,
  and purge as a normal read does. Those tools have no `no-mark` input.

After a crash, SQLite's read-only open can briefly take a WAL-index
recovery lock. This remains a residual: a lock-wait timeout does not bound
how long a connection holding that recovery lock takes to finish.

For a viewer who must not change mail state, use the CLI's `--no-mark` and
don't ack. A person who wants mail across mailboxes (every open fault or
review request, say) reads `msg list --as human:<name> --kind ...`: it
opens the store read-only, so it acks, marks and purges nothing, and it
is refused inside an agent's turn. An agent finds a message it sent (its
own handoff, say) with `msg list --mine --kind handoff`, or the MCP
`mail_sent` tool, newest first and inside its turn. See [mail across
mailboxes](api.md#mail-across-mailboxes-072).

A reader that delivers only some of what it read marks exactly those
messages with `msg inbox --mark-shown <seq>/<digest>/<id>,...` (each as
the `--no-mark` listing showed it), and lists nothing. A digest turn
uses it: it reads every page of its unacked mail with `msg inbox
--no-mark` (`--after <cursor>` from the second page on) and marks only
the messages it delivers, which keeps `ack --through` from acking the
mail it passed. A batch turn reads with `msg inbox --limit <n>`, and
`--after <cursor>` for a later page. No read filters by sender. A batch
turn orders the mail it loaded in memory and picks its one conversation
from it; a digest turn picks none and sends what it read from every page,
grouped, as far as its budget allows (see [mail
order](#waking-agents-agents-up-and-the-turn-policy)).

### Filesystem locking and WAL snapshots

Keep the repository's Git directory on a local disk with known POSIX
locking. On a filesystem not known to be local, the probe refuses a
WAL store with `coord.store_not_local` even when both side files exist.
This blocks writes, the schema 9 to 10 upgrade, ordinary reports such as
`status` and local `holds` checks. Starting a supervisor cannot resolve
the locking issue. A writable open of a rollback-mode store can succeed
with a warning before subsequent opens encounter the WAL header.

Strict non-snapshot reads such as `status --read-only` open the store
read-only without checking locality. Snapshot reads such as
`channel list --read-only` and `msg digest --read-only` still check.
Event and mail waits stop if they encounter `coord.store_not_local`.

### Reading with `--read-only`

The global `--read-only` flag makes a command write nothing to the
coordinator store, for a live view or any reader that must not change it:

```sh
mdkg --read-only status --json
mdkg --read-only show <id> --json
mdkg --read-only search <words> --json
mdkg --read-only goal next <goal> --json
mdkg --read-only context show
mdkg --read-only msg inbox --as <actor> --json
mdkg --read-only msg thread <id> --json
```

- The store is opened read-only: never created, upgraded, recovered from a
  crash or checkpointed, and the blob digest cache beside it is only read.
  It reads a live store, one an mdkg process (a supervisor, `serve` or an
  MCP server) holds open, so its `coord.sqlite-wal` and `coord.sqlite-shm`
  files exist. The read creates no file there; SQLite only updates its
  reader marks in the existing `-shm`, which holds no store content. A
  writer committing at the same time never waits on the read, and each
  read sees whole commits.
- A store no process holds has no side files (the last one to close it
  removes them), and SQLite can't read it without creating them. The read reports
  `store.read_idle_wal` and returns no coordinator snapshot. A wait keeps
  its cursor. Commands that require coordinator state exit 1. If just one
  side file is missing, the read reports `store.read_would_create`. If the
  last holder closes the store between the check and
  the open, the read goes on, leaves the new side files in place and
  reports each as a `store.side_file_created` warning.
- `show`, `list` and `search` are reports: on a store they
  can't read without writing (one no process holds, or one that needs an
  upgrade or crash recovery) they skip the coordinator instead, with a
  `store.read_only` warning that says why ("the coordinator was skipped,
  so leases and states aren't shown: ..."), and still give the graph. Its
  leases and states are then left out, never shown as empty. `goal next`
  hands out work, so it refuses such a store rather than offer work without
  its leases and review holds.
- `status` reads as with `--no-observe`, and skips the shared-lease merge
  check (`git merge-tree` writes git objects), so its JSON has no
  `merge_conflicts`. An absent field there doesn't mean the branches merge
  cleanly. `msg inbox`, `msg wait` and `msg thread` read as with
  `--no-mark`.
- `show`, `list`, `search` and `goal next` read the graph as they always
  do, with leases, states and review holds read from the store
  read-only. They write no derived index: `search` reads the one kept
  under `<git common dir>/mdkg/index/` as it stands, never synced, and
  when it's behind the graph a `store.read_only` warning says by how many
  nodes (added, changed, removed), since the results may miss or misrank
  them; `mdkg index status` without the flag brings it up to date. With
  no index kept, or one a process has open, `search` builds one in memory
  for the read and keeps nothing.
- The [global options](commands.md#mdkg) list the commands that accept
  `--read-only` and their restrictions. Every other command, including
  `mcp` and `serve`, is refused with
  `store.read_only` (exit 1) before it runs, so nothing else can change the
  store, the graph or git under the flag. Run those without `--read-only`.
- A read that finds the store needs an upgrade or crash recovery is refused
  the same way and leaves it as it was. Mail reads in a repository with no
  store yet are refused too, since only a write creates one; `status` there
  shows an empty coordinator.
- It covers the coordinator store only. Other local state is as described
  above, except in ref mode, where a `--read-only` read writes nothing in
  the clone either: the graph cache is read as it is, never refreshed, and
  one behind the graph ref's tip (or holding hand edits or an unfinished
  write) is read as it stands with a `store.read_only` warning saying how
  far behind. With no cache yet, `show`, `list` and `search` read the
  tip's graph from a private temporary folder they remove when done, and
  `goal next` refuses. A pending graph write intent is reported in a
  warning and left for a writer to replay.

For a viewer with no filesystem write access, `config show` does not open
the coordinator, and direct Git or file reads are safe. An MCP server
writes the store when it lists mail (and doesn't run under `--read-only`),
so don't rely on it from the Codex read-only sandbox described above.

## Waiting for mail outside `agents up`

A session or script that has no supervisor can wait for its own actor's mail:

```sh
mdkg msg wait --as <actor> --timeout <seconds>
```

An unnamed marking `msg wait` is level-triggered and urgent-first (`handoff`
and `question` ahead of other kinds): if unacked matching mail already exists,
it returns immediately even when `--after` is at or past it (flooring `cursor`
at `--after`). Ack returned messages before re-arming; when `--limit`, MCP
byte-trimming, or an `--after` floor is in effect on a priority-ordered page,
ack returned message IDs explicitly rather than `msg ack --through <cursor>`.
If no matching mail arrives before the timeout it exits 6 with
`msg.wait_timeout`; `--timeout` defaults to 600 seconds. `--no-mark`,
`--read-only`, and reading another person's mailbox stay strictly edge-triggered
(`seq > --after`, oldest first); a named `--watch` stays edge-triggered from
its resolved position (kept position, or resolved prefix when filters change,
oldest first). Add `--no-mark` when the caller is only
watching for a wake and must leave the messages unshown; use a named `--watch`
when you need an `attempt` token for `msg ack --disposition failed` / parking.
The command works with no `agents up` process running.

A watch that runs in a loop should name itself, so a watch that stopped
and is started again doesn't skip the mail that arrived in between:

```sh
mdkg msg wait --as <actor> --watch <name> --no-mark --json
mdkg msg wait --as <actor> --watch <name> --after <cursor> --no-mark --json
```

A named watch reads one mailbox: your own, or the one `--mailbox` names.
It never adds the roles you hold, so watch a role with its own watch
(`--mailbox role:<name>`), which works only while you hold the role.
The store keeps each named watch's position per actor, name, mailbox and
filters, so watches that select different mail never share a position.
Without `--after`, the wait resumes after the kept position (a new name
starts at the first unacked message), and returns at once with whatever
is pending there. With `--after`, the watcher says how far it got (the
`cursor` of the page it handled), which is kept first. A watch that stops
before saying so sees that page again rather than losing it. MCP's
`inbox_wait` takes the same `watch` argument.

## Waking agents: `agents up` and the turn policy

With no names given, `mdkg agents up` selects the headless agents named in
`.mdkg/agents/*.json` (or deprecated inline config entries); only when none
are configured does it select all saved agents. It also adds interactive receiver registrations that
have no headless spec. A retained registration cannot add a saved worker that
the config left out. Explicit names select only those actors. The
[discovery regression](../crates/mdkg-cli/tests/agents.rs) covers both defaults
and the retired-worker case.

The supervisor wakes selected agents when mail reaches them or their channels.
Codex sessions registered by trusted hooks use the receiver described below;
other sessions you start yourself can wait with `msg wait` through MCP.

A batch turn (the default shape) answers one conversation. It reads the
first page of unacked mail; the page limit defaults to 20 and can be set
by the turn policy or `--limit`. Mail no reply is for (a launcher's note,
the agent's own post) is set aside and acked. If that sets aside the
whole page and more mail is waiting, it reads the first page again, at
most 10 times in all. If what's left has nothing to answer (the loop
guard pauses every thread on it, or in a mail-triggered turn none of it
wakes the agent), it reads the following pages one at a time (at the
page limit in a mail-triggered turn, else 100 messages), setting aside
the same way, until a page holds mail to answer or the mail runs
out; this has no page-count bound, and it keeps at most the page limit
of messages. It orders the mail it kept: the agent's `reports_to`
actor's mail first, then each other sender by its newest message, and
within each sender newest first, so a newer instruction is read before
the one it supersedes. The turn answers the conversation of the first
message in that order (in a mail-triggered turn, the first that wakes
it): `reports_to`'s newest message there, or with none, the newest. It
shows only that conversation's messages, fewer if the harness's prompt
cap needs it; the rest wait for later turns. Mail from `reports_to`
behind a full page of other mail to answer waits too: priority across
the entire inbox is not yet built.

A digest turn (the `digest` shape) doesn't pick a conversation. It
reads the first page (at the page limit), sets aside the same way, then
reads every later page, 100 messages at a time, until the mail runs
out, leaving out threads the loop guard pauses. It delivers mail from
every conversation it read, grouped by node or conversation (faults
first, then the groups holding `reports_to`'s mail), as far as its
budget allows; a message the budget leaves out, or shows only by its
header, stays unacked for a later turn.

```sh
mdkg --root .worktrees/graph agents add coder --harness claude --role worker --model sonnet
mdkg --root .worktrees/graph agents edit coder --instructions "Work on the assigned tasks."
mdkg --root .worktrees/graph agents add reviewer --harness codex --role reviewer
mdkg --root .worktrees/graph agents up
mdkg --root .worktrees/graph agents up reviewer --once --fresh
```

When Git content changes, `agents add`, `edit` and `rm` commit only the
affected definition and record its changeset. In ref mode they publish to
the graph ref, never the code branch. Otherwise they report the
current commit without a new commit. The [definition command tests](../crates/mdkg-cli/tests/agents.rs)
cover clean checkouts, exact commit scope and no-op edits.

An agent's fields (`harness`, `role`, `model`, `effort`, `base`, `cwd`,
`worktree`) live in its [definition file](agent-definitions.md). A worker
with no `cwd` gets its own worktree from the orchestration names; a
relative `cwd` is from the launcher's checkout. Change fields with
`mdkg agents edit <name>`. Startup captures the effective definition; turn
calls apply it to saved runtime settings under the turn lease. `--unset`
removes the authored field, so another configuration layer may supply its
value. Sessions, turn counts and mail cursors stay local.

When creating a worker's branch, the launcher chooses the committed definition's
`base`, then `mainRef`, then the primary checkout's current branch. An invalid
explicit `base` refuses. Starting from a done dependency is not yet built:
0.7.5 does not select dependencies or give dependency merge notes.
If no usable base exists, `run.no_base` explains the problem and suggests a
first code commit or `git config mdkg.mainRef <ref>`. The saved local agent
state records the chosen commit, source and ref as `work_base`. If the
worker's branch already exists, a new worktree attaches to its existing tip,
which may be an older commit; the configured base does not choose that tip.
The launcher may resolve the base while recovering the branch's provenance.

In ref mode, when `mdkg.mainRef` or `$MDKG_MAIN_REF` names a resolvable code
base, before each worker turn the launcher reports when its branch is behind
that base, with a suggested merge command. If neither is configured, the
checkout-branch fallback does not enable follow notes. The launcher never
merges for the worker; `follow: "merge"` is accepted but still gives
notes in 0.7.5, and the note says to merge it yourself.
`agents status --json` includes `code_base` with
the ref and ahead/behind counts when both are available; `work_base` is in
saved agent state, not the status response.

`instructions` are the operator's standing instructions, shown before the
mail on every turn: mail bodies are untrusted data, so an agent acts on
what they ask only as far as its instructions say.

The policy is project `agents.defaults`, then the effective definition's
`policy`, field by field over the built-in defaults:

| Field | Default | Also |
|---|---|---|
| `trigger` | `mail` | `manual`: use `agents up <name> --once` |
| `shape` | `batch`: one run shows the unacked mail of one conversation, up to 20 (`{"kind": "batch", "max": 5}`), and replies once | `digest`: group unacked mail by node or conversation, with a 48 KiB target (`{"kind":"digest","budget":49152}`) |
| `session` | `fresh-per-task`: a turn resumes the agent's session unless it begins on a task that session hasn't worked, which starts a fresh one (below) | `resume`: every turn resumes, across tasks. `agents up --fresh` starts over on each agent's first turn either way |
| `loop_guard` | 10 automatic turns per thread per hour | `{"turns": 4, "window_secs": 1800}`, or `false` |
| `concurrency` | unset: no cap | a number caps the turns `agents up` runs at once (the smallest set) |
| `timeout` | unset | seconds per turn |
| `retry` | `backoff`: a failed turn's mail stays unacked, and by the turn's cause it runs again on a schedule (below) | `{"kind": "backoff", "delays_secs": [60, 300, 900], "every_secs": 1800}`; `none`: the mail waits for the next mail |
| `budget` | unset | |

Every field also takes `{"kind": …}` with settings, so later options
(`schedule`, `until-done`, `fresh-each-turn`, `escalate`, budgets) can be
written now: `agents status` reads them, and `agents up` refuses them
until a release runs them.

With `session: fresh-per-task`, the default, each new task starts in a
fresh harness session, for Claude, Codex and OpenCode alike, so a worker
never carries one task's conversation into the next. A turn begins on the
task nodes (tasks, bugs, spikes, tests and checkpoints) the agent holds
leases on, and those named (`msg send --node`) by the mail it's shown from
its `reports_to`. When one of them isn't among the tasks its current
session has worked, the saved session is set aside and the harness starts
a new one, as on a first turn. The tasks a session has worked are kept
with its id in the agent's local state. A session an older build started
counts as working the tasks the agent holds. A person's `run` always
resumes. To keep one session across tasks, set `"policy": {"session":
"resume"}` in the agent's definition.

Each turn's index line records how its session started (`session_start`),
and `agents status` shows it on the agent's current and last turn:
`resumed`, or a fresh session for `new_task`, `rotation` (`--fresh`),
`capacity` (the recovery below) or `first_turn` (no session to resume).

With `retry: backoff`, the default, a failed turn's mail stays unacked, and
its cause (`result.cause` in its receipt) decides whether the agent runs
again without new mail:

- `network`, `provider_5xx` and `timeout` back off: after 1, 5 and 15
  minutes (`delays_secs`), then every 30 (`every_secs`). A turn that
  succeeds starts the schedule over.
- `cap` waits until the login's limit resets, when its last reading said
  when (`agents status`), else backs off on the same schedule.
- `context` and `oom` run once more, told to narrow the turn's scope. A
  second such failure records `needs_person` and doesn't retry.
- `auth`, `stopped`, `tool` and `unknown` never retry on their own: the
  next mail or a person runs the agent, as with `retry: none`.

Retries for a provider's trouble (`network`, `provider_5xx`, `timeout`,
`cap`) are spaced per login, across supervisors. When one comes due, one
agent on that login probes the provider while the others wait, and once
the probe's turn succeeds the waiting agents start spread over a minute,
each taking the next start time when it next looks, so no two start
together however late they look, and each still within its supervisor's
`concurrency`. A failed probe
lets the next agent that comes due probe instead, and a probe that hasn't
ended in 30 minutes is replaced. Only agents waiting when a probe succeeds
are released by it; an agent whose retry ends another way (newer mail ran
its turn, or its mail was answered) leaves its login's gate, so the next
outage's waiters wait for a new probe. Each login's state is a small file under
`<git common dir>/mdkg/run/retry/`; a waiting agent reads it once a minute.

Each plan is a lifecycle event in `agents events`: `retry_scheduled`, with
the cause, `retry_at_ms` and a `reason` that is the cause or
`narrow_scope`; or `needs_person`. Newer mail still runs the agent at once,
and that turn counts as the retry. A due retry is a deadline on the wait
for mail the supervisor already makes, so an agent with no failed turn
waiting runs nothing extra. The schedule counts from the failure, and a
failed turn also pauses the agent for 30 seconds, doubling to five
minutes, before newer mail can run it, so a retry runs at the later of
the two. A pending retry is kept in a small file per agent under
`<git common dir>/mdkg/run/retry-pending/`, so a supervisor that restarts
(a definition change, `agents up` again) keeps its time, cause and login
gate: a usage limit's retry still waits for the reset. `agents up --once`
doesn't retry.

To set it per machine, override an agent's `policy.retry` in
`<git common dir>/mdkg/config.local.json` (`{"agents": {"<name>":
{"policy": {"retry": "none"}}}}`), which applies to agents with a
definition file. That file's `agents.defaults` isn't read for policy.

Use `agents add <name> --delivery digest` or `agents edit <name> --delivery
digest` to select digest delivery. `--delivery batch` restores the default;
the flag keeps the definition's other policy fields. `msg digest --json`
computes a view of the current mailbox without marking mail as shown; use
`--mailbox` to select a held mailbox and `--budget` for its rendered byte
target. In a digest turn the final reply goes to the agent's `reports_to`;
only messages shown with complete bodies are acknowledged on success.
Header-only messages stay unacknowledged for a later turn.

A thread the loop guard pauses keeps its mail unacked while the agent's
other threads run. It runs again when its oldest counted turn leaves the
window. While the supervisor is running, clear only that pause with
`mdkg agents resume <agent> --thread "<thread>"`; copy the thread from
`agents status`. Plain `mdkg agents resume <agent>` also recovers durable
progress and needs exclusive ownership: stop the agent's supervisor first.
A separate manual `mdkg agents up <agent> --once` also needs that ownership.
`agents status` lists agents, policies and paused threads. With no names,
`agents up --once` runs what automatic discovery finds and stops. Explicit names with
`--once` select one manual pass, which also runs manual-policy agents.
`--prompt`, `--reply-kind` and `--dry-run` require names and `--once`.
`--limit`, `--timeout`, `--keep-logs`, `--fresh` and `--binary` apply to
turn execution. JSON output is one `mdkg.agents.up.v1` event per line;
turn details are under `data.turn`.

A spawn-rate guard stops a supervisor whose agent loop starts child
processes (the mail CLI, git, the harness) without end. The children an
mdkg CLI child starts in turn (its git) count too; the harness's own
processes don't. Each agent's thread may start at most 300 a second and
3000 a minute, measured over at least the window's length, so a turn's
start (about two hundred processes in a few seconds) passes and a loop
that spins (hundreds a second, without end) doesn't. Past either limit the
supervisor writes a line naming the guard to stderr, ends every agent at
its next loop boundary and fails with `run.spawn_guard` (exit 4).
`MDKG_SPAWN_LIMIT=<per_second>/<per_minute>` in the supervisor's
environment sets the limits; `0` turns the guard off, and a malformed value
is refused before any agent starts.

### Durable supervisor progress

`agents up` saves each agent's watch count, mail cursor and admitted work
under `<git common dir>/mdkg/run/progress/`. Restarting the same unfinished
invocation preserves its accounting. `--max-turns` caps each agent's watch
count; `--limit` caps the messages shown in each turn. A finished watch permits
a new watch. Changing an unfinished invocation requires explicit recovery;
after recovery, a changed invocation is intentional new work.

A claimed, non-idle headless call counts toward the watch limit even when
preflight or execution fails. Idle checks and failed turn-lease acquisition
do not count. Ordinary completion is saved before releasing the lease.
Interactive receiver counts represent queue dispatches, not completed model
turns: queued or delivery-unknown attempts count, while proven not-sent
attempts do not.

If a crash or durable-state failure leaves an unfinished turn or receiver
dispatch, automatic execution refuses to replay it. Inspect
`mdkg agents status --json` and stop the actor's supervisor before running
`mdkg agents resume <agent>`. Recovery retains the interruption metadata and
conservatively charges the interrupted work once. That metadata provides
context for later work, not approval. Reopening the same invocation after
recovery preserves the count and cursor. Thread-only resume clears a loop
guard, preserves progress and routing, and cannot recover an unresolved
admission.

Status includes `progress` entries with the record, current store identity
(`<uuid>:<inode>` once `.store-id` exists), archive, problem and repair
guidance. Its `active` flag means the progress lock was held when inspected;
an admission under that lock is not by itself
evidence of a crash. `mdkg doctor` also reports progress needing recovery.
Follow the reported repair guidance for foreign or malformed records; keep
the records and recovery archives intact. The
[durable CLI tests](../crates/mdkg-cli/tests/agents.rs) and
[receiver recovery test](../crates/mdkg-cli/tests/receiver.rs) cover restart,
interruption and thread-only recovery.

### Reloads, restarts and stopping

A long-running `agents up` (without `--once`) checks for three things
before it admits each turn, and on any of them stops starting new turns, lets
every running turn or queue dispatch finish, then re-execs itself with the
same arguments. An idle supervisor doesn't look on a timer: it acts on a
change before it admits its next turn. There is no `agents restart`; to
make an idle supervisor pick up a change now, drain its agents (`agents
stop <agent>… --drain`) and run `agents up` again. A machine that wants an
idle supervisor to notice sooner sets `MDKG_RELOAD_LOOK_MS` (at least 100),
and the supervisor then also looks that often:

- **A committed definition change:** a selected agent's
  `.mdkg/agents/<name>.json`, or `.mdkg/config.json`, changed at the
  checkout's HEAD or the main branch. A change counts once it is in a
  local commit, however it got there (`agents edit`, a merge, a pulled
  squash or rebase). Uncommitted edits never trigger a reload.
- **A replaced binary:** the executable it runs, or the path that started
  it, was replaced, as an install does. It re-execs that path, so the new
  build runs.
- **A moved store:** a newer build upgraded the coordinator store to
  versions this build doesn't use. If the binary was also replaced, it
  re-execs the new one. Otherwise it stops once with `coord.store_failed`
  and the hint to start the newer build, instead of failing every turn.

An idle agent starts no process and takes no timed wake. Its supervisor
waits for mail in its own process, including workers and reviewers waiting
for a request, until mail comes, a stop, or a retry or cooldown it set
comes due. `agents up --wait <seconds>` ends each idle wait after that long
instead (at least 30 under supervision). It looks at the coordinator store
read-only, through a connection it keeps, only when the store's doorbell
rings. A writer that couldn't ring (a sandbox that refuses the send, or a
build too old to ring) is caught when the turn it ran in ends: the
supervisor rings every waiter of the store then. A machine with writers
outside any turn that can't ring sets `MDKG_WAKE_SAFETY_MS`, and every
wait also looks that often. The doorbell rings an agent's wait only for a commit that
delivers mail to that agent or to a role it holds, or may otherwise show
it mail (taking a role, a write the store can't attribute); lease renewals,
other agents' mail, acks and ledger entries don't ring it. `msg wait` rings
the same way for the mailbox it reads; `msg watch` hears every commit. A look
that finds nothing new costs one `PRAGMA data_version`. If the doorbell can't be armed (a sandbox that refuses
the socket, or a writer too old to ring), the wait says so once and looks
once a second instead, still without a process. A look that wakes the agent
marks nothing shown: the turn's own inbox read does that. A loop guard's
cooldown cuts the 30-second minimum short, so a paused thread resumes within
about a second of its cooldown's end, for workers and receivers alike.

The supervisor looks through the mdkg CLI instead (`msg wait --no-mark
--timeout 0`, at most once every 2 seconds) only when `MDKG_RUN_MDKG` names
another mdkg as the mail transport, and for a store this build can't read
in place: one to upgrade, or one with a journal to recover. A store a newer
build moved before this supervisor started gets a CLI look, and the reload
check before it, at most once per safety poll (`MDKG_WAKE_SAFETY_MS`, or
30 seconds without it) for each agent, however often the doorbell rings.
The first such look says so once on the supervisor's log, naming the
store's version and this build's, and `agents status` lists it under the
supervisor's build warnings. A store a newer build moves while it runs
stops the supervisor at once, to re-exec as described above.
The supervisor checks stop and drain locally while it waits and ends the
wait within about one second. A full Git reload read runs only when the
files that choose the graph authority change: the ref (or HEAD) it
follows, resolved from Git's own files, and the repository config and
worktree registration. A commit on an unrelated branch starts no read,
except in a reftable repository, where any ref change does.
Full authority read attempts run at most once per 30 seconds, including
after a failed read. Committed definition changes reload on the next
permitted read. Before admitting each headless turn, the supervisor also
checks all three now, without that spacing. Mail that arrives just after
`agents edit` (a new harness, model or instructions) therefore doesn't
start a turn from the old definition: the supervisor finishes, re-execs,
and the mail starts its turn there. That check reads Git only when local
refs or config changed since the last read. Claude, Codex and OpenCode
share this behavior.

Interactive receivers also keep a long header wait (at least 30 seconds,
600 by default). Local route, pending/observed evidence, saved actor state,
and thread records for the actor or its selected worktree cancel that wait
and refresh dispatch within about one second. Unrelated actors' activity
does not restart an idle receiver's wait. The filesystem snapshot is taken before dispatch so a change
just before waiting is not missed. Identical route writes by an idle dispatch
do not wake it again. These reads only invalidate the wait; existing mode,
lease, routing and evidence checks still decide whether delivery may run.

Missing sign-in and repeated turn failures back off independently of incoming
mail: 30, 60, 120, 240, then 300 seconds between attempts. Successful turns
reset the failure streak. Stop and drain also interrupt these pauses.

For a supervisor already running 0.7.1, a reinstall that upgrades the
store needs no manual restart: the install replaces the binary, and the
supervisor drains and re-execs into the new build. A supervisor still
running 0.7.0 lacks that behavior and must be restarted once after upgrade.
Restart a long-running supervisor to include newly added agents: only its
originally selected definitions and config are watched. In ref mode these
changes must reach the graph ref. Each agent's watch continues across the re-exec with the
same count and cursor, so no mail gets a second turn. A re-exec reads
`.mdkg/config.json` and `.mdkg/agents/*.json` from the commit at HEAD,
never from the worktree, so an uncommitted edit doesn't take effect until
it's committed; the re-exec names it in a warning. The user and
machine-local configuration layers aren't committed, and are read as
usual. A watch the re-exec can't continue (a definition `agents up`
refuses, or an agent no longer selected) is finished, so starting again
needs no `agents resume`. Claude, Codex and OpenCode agents restart the
same way.

A graph writer holds the graph-write lock from its first read to its
last write, and while it commits (another `mdkg` command, or a tool
rewriting agent definitions) it leaves the graph checkout frozen for a
moment: Git's index lock, staged files. A supervisor that starts or
re-execs while the lock is held, or the checkout frozen, waits for the
writer, up to `coordination.agents.sync_lock_wait_s` seconds (a whole
number from 0 to 600; 30 when unset; `config set` doesn't know this key,
so write it into `.mdkg/config.json` by hand and commit it: `validate`
accepts it, and `config show` lists it once it's committed), checking
again each time the writer
lets go of the lock. Once it may go on, it reads the committed definitions
and config again, so it runs what the writer committed. At the bound a
clean checkout goes ahead though the lock is still held, and a frozen one
is refused with exit 4. Nothing waits or polls unless a start found the
lock held or Git's index lock present. Any other freeze (hidden index
flags, a branch other than the graph's, tracked changes with neither
lock, a wrong graph identity) is no writer's, and is refused at once with
its repair diagnostic, before the config is read. The wait is a `sync_waited` lifecycle
event (`reason`: the seconds waited) and the `sync_wait` on the agent's
`supervisor` in `agents status`. A re-exec that reaches the bound records `sync_failed` (`reason`:
the freeze's code) and marks its supervisor record, which `agents status`
then shows as `stale` with `sync_wait.outcome` `failed`; start it again
once the checkout is clean. A first `agents up` that reaches the bound has
no supervisor yet, so its own error says why. Ref mode never waits here:
it has no graph checkout to freeze.

An agent that holds a lease on a graph node (its task) when its supervisor
re-execs resumes its work without waiting for new mail. The new process
decides once per agent, as its watch starts, from one read of the agent's
leases in the coordinator store; a read that fails is tried again at its
next looks at its mail, up to five reads in all, after which it waits for
mail. If the agent's first look at its mail finds none waiting, it runs
one turn whose prompt says why the supervisor restarted and names the
nodes the agent holds; mail that is waiting starts its own turn instead,
and a note or notice that doesn't wake the agent stays out of the resumed
turn. A turn that can't start yet (another holds the agent's turn) keeps
the resume for the next try. The resumed turn's index line and its `turn_started`
lifecycle event carry `resumed_after_restart` (the event as its `reason`),
and `agents status` shows it as `cause` on the agent's current and last
turn (`null` for a turn that mail or a person started), and on the running
turn's line in its text. It resumes the session that worked the task, as
`session_start` shows. An agent with no node lease waits for mail, as before, and an agent that
`agents stop` drained is left out of the re-exec, so it never resumes.
Nothing new runs while an agent is idle.

A supervised turn that ends holding a task it didn't hold when it began
(a worker that finishes one task and claims its next) starts the agent's
next turn at once, with no new mail: the supervisor reads the agent's
leases as the turn begins and ends, one in-process coordinator read each,
and the turn's end is the trigger, so nothing waits or polls. Its prompt
names the claimed tasks, and under the default `fresh-per-task` session
policy it starts in a fresh session. One claim queues one turn: mail that
arrives first starts its own turn instead, and a turn that claims nothing
queues nothing. The turn carries `claimed_task` where a resumed one carries
`resumed_after_restart`: in its index line, its `turn_started` event's
`reason`, and `cause` in `agents status`. A one-pass `agents up --once`
still runs one turn per agent: the next pass, or a watch, starts the task
when mail comes.

For a headless agent with a definition file, each turn prompt names the
commit that last changed it ("last committed in <sha>"), so you can match
a turn to the definition it ran.

A turn the model turns away as at capacity fails with a hint saying so,
and its mail stays unread. Nothing is retried within a turn, for any
reason, so nothing it did runs twice. It counts only when the harness
itself exits (not a timeout or a signal) reporting capacity in its own
error form. Claude and OpenCode run in a structured protocol, so their
JSON error event, the last JSON line of stdout, is read first, whatever
stderr says. Codex runs without `--json`, so its output is text, and only
its `ERROR:` line counts. Then, for every harness, the last line of
stderr (or of stdout when stderr is empty) is read.
Quoted text before those lines doesn't count. A quote that happens to be
that very line would, which only starts the next session early. After two such failures in a row, the
agent's next turn starts in a fresh session. The count is saved in the run
folder, so a re-exec, a restart or a series of `--once` passes keeps it.
The wording matched is Codex's (and an OpenAI model's through OpenCode);
Claude's provider-wide "Overloaded" isn't counted, since a fresh session
wouldn't help.

To stop a long-running watch, send SIGTERM to its process (`kill <pid>`):
it lets running turns finish, finishes each watch and exits 0, so
restarting needs no `agents resume`. A SIGTERM to its whole process group
(`kill -- -<pid>`) also reaches each running turn's guard, which stops
that turn at once; that's the hard stop. Under systemd, whose default
`KillMode=control-group` signals every process in the unit, set
`KillMode=mixed` (or `process`) so that `systemctl stop` drains, and a
`TimeoutStopSec` longer than a turn. A second SIGTERM stops it at once.
SIGTERM also wins over a pending restart. In the moment between a re-exec
and the new process taking over, a SIGTERM stops it at once and leaves the
watch unfinished. Starting it again picks the watch up, unless its
definitions changed; then it needs `agents resume`. Prefer TERM over INT
for supervisors started in the background: a shell without job control
starts background commands with SIGINT ignored, and the supervisor keeps
that, so INT does nothing to them. An explicit `--once` pass keeps the
default SIGTERM action.

To stop one agent, or all of them, without signalling anything, use
`agents stop <agent>… --drain` (or `--all --drain`) from any shell in the
repository. It's the same drain as SIGTERM's, for each agent named: the
request is saved first and then rings the supervisor, which wakes at once
from a wait for mail or a backoff pause (or finds the request at its next
loop boundary), lets a turn in flight run to its end (its own `timeout`
still applies), finishes the agent's watch, gives up its progress lock,
and marks it stopped. SIGTERM's handler only sets its flag and rings in
the same way; the supervisor does the rest. A request whose supervisor
ended before the agent stopped is honoured by the next `agents up`: the
agent drains before any turn (a manual pass, `agents up <agent> --once`,
skips it), and a line on stderr names who asked and when. Run `agents up`
again to start it. If the request can't be taken over (its folder can't
be written, or the supervisor couldn't register), the start is refused
before any turn and the request is kept. The supervisor keeps running its
other agents, and exits 0 once every agent it runs has stopped. A stopped
agent can be started again with `agents up`, without `agents resume`,
even while that supervisor still runs others, and a re-exec for a reload
leaves it stopped.

`agents stop <agent>… --now` interrupts the turn in flight instead of
waiting for it, for a turn that runs long while it holds leases others
need. The supervisor sends the turn's harness SIGINT, and if the harness
still runs 60 seconds later, SIGTERM to its whole process group. The turn
is recorded as `stopped` (code `run.stopped`, cause `stopped`), not as a
failed run, and is never retried. As at the end of every turn, the
agent's path leases with no uncommitted changes are released (except
those claimed in the last 30 minutes), and those with open work are kept;
the turn's line on the supervisor's output names both. Then the agent
drains as above. `--now` upgrades an earlier `--drain` request; give one
mode, never both. Inside an agent's turn `--now` is refused: it would
interrupt the turn that asks.

Inside an agent's turn, `agents stop` may stop only that agent: naming
another, or `--all`, is refused (`run.unsupported`), so a worker can't
drain the other lanes or the orchestrator. The turn is found as for
`use-key`: by its mark in the environment and by a live turn of this
repository anywhere in the process chain, and when that chain can't be
read the stop is refused too. There, `--wait` is refused as well, since
it would wait for the caller's own turn to end; the drain takes effect
when that turn ends. Stop other agents from your own terminal. As with
`use-key`, the rule covers the target repository's turns: a turn of
another repository that strips its environment and passes `--root`
isn't one of them, a stated residual.

`agents stop --json` (`mdkg.agents.stop.v1`) gives each agent's
`supervisor_id`, its `state` (`draining`, `stopped` or `not_running`) and,
while draining, its `in_flight_turn`. Without `--wait` it returns once the
requests are written; with `--wait <secs>` it waits that long for
`stopped`, and exits 6 (`msg.wait_timeout`) if a turn is still running.
Nothing is killed either way. Stopping an agent that has already
stopped, or that no supervisor runs, gives `not_running` and succeeds, so
it's safe to repeat; a name no definition, saved state or supervisor
knows is `run.unknown_agent`.

Each `agents up` names itself with a supervisor id, kept across a
re-exec, in `<git common dir>/mdkg/run/supervisors/` (internal; read it
through `agents status`). The request is
`<git common dir>/mdkg/run/stop/<agent>.json` and names that id. If the
supervisor died before acting on it, the request stays, and the next
`agents up` for the agent takes it over and drains the agent before any
turn, as above; the `agents up` after that starts it.

When an agent's progress is already held, `agents up` and
`agents resume` name the last recorded holder's process ID, and say so
when no such process is running.

### Re-attaching: `agents status --json`

A client that restarts finds its agents still running and picks their
streams back up from `agents status --json`. It gives the
event stream's head, `event_cursor`, read with the snapshot, and for
each agent:

- `state`: `stopped` (no supervisor runs it), `idle`, `running`,
  `draining` (asked to stop, its turn still finishing), or `paused` (idle,
  with threads the loop guard paused); an open set;
- `supervisor`: `{supervisor_id, pid, started_at, build, state}`, where
  `state` is `running`, or `stale` for the last supervisor that ran it
  when that process is gone; null when none ever did. A supervisor whose
  start met a graph writer mid-commit also has `sync_wait`: `{waited_s,
  outcome, code}`, where `outcome` is `waited` (it then started) or
  `failed` (it ended at the bound, with the freeze's `code`);
- `current_turn`: `{turn_id, number, started_at, output_after}`, the turn
  running now, where `output_after` is the latest `seq` in its output
  journal; null when none. A turn runs until it has a receipt, an index end
  line or a journal `turn.ended`, or its launcher is proven gone (its pid
  not running here, or running with another start time): a supervisor
  record that doesn't show the agent running doesn't end it;
- `last_turn`: `{turn_id, number, outcome, ended_at}`, the last turn that
  isn't running; null when none;
- `follow_from`: `<current_turn.turn_id>:<output_after>` while a turn
  runs, else `<last_turn.turn_id>:end`, else `turn:<N>` for its next turn
  (`turn:1` for an agent that has never run).

To re-attach: read `agents status --json`; start
`msg watch --after <event_cursor>`; and for each agent, start
`agents logs <agent> --follow --after <follow_from>`, passing the
position as it is. A position is never "from now", so a turn that starts,
or even finishes, in between is still delivered.

Behind those fields, from 0.7.1 each admitted turn attempt gets a turn
id, a number from the agent's turn index (one more than the highest it
holds, so a retry never reuses one) and an output journal of its own,
written in a fixed order: the index's start line, the journal with
`turn.started`, the admission record, `harness.starting` just before the
spawn; after the harness, `turn.ended`, the receipt, the completion record and
the index's end line. A turn's state is read from that evidence, never
from a missing line: ended once any terminal record exists (the receipt,
the end line or the journal's `turn.ended`), running while the launcher
process that started it is alive, interrupted when the harness may have
started, and otherwise not started. The next turn of the agent writes the
missing end line of any attempt left unfinished, with the outcome its
evidence gives, and never runs it again. Journals are kept for the last 3
turns, and for any turn without a terminal record; the index keeps the
newest 1000 turns once it passes 2000. All of it lives under
`<git common dir>/mdkg/run/<agent>/` and is internal: read it through
`agents status` and `agents logs`.

### Turn output: `agents logs`

`agents logs <agent> [--turn <turn_id>] [--follow] [--after <position>]
[--native] --json` prints a turn's live output, normalized across
harnesses, as NDJSON: one `mdkg.api.turn_output.v1` event per line,
flushed per line. Each event has the turn's path, a `seq` from 1 within
the turn, its `position` (opaque: pass it to `--after` to resume after this
event; absent on `agent.state` and on the `turn.started` sent for a purged
turn; a synthesized `turn.ended`'s resumes with the next turn), a `time`, a
`type` and its `data`:

| `type` | `data` |
|---|---|
| `turn.started` | `{turn_id, number}`, the journal's first event |
| `harness.starting` | `{harness}`, just before the spawn |
| `text` | `{text}`, the agent's own output |
| `tool.started` | `{class, name, call_id, summary}`; `class` is `edit`, `shell`, `read`, `mcp` or `other`; `call_id` is the harness's own id for the call (Claude's `tool_use` id; OpenCode's `callID`, else its tool part's `id`), or null |
| `tool.ended` | `{class, name, call_id, ok}`: within one turn, a non-null `call_id` names the `tool.started` it ends; with a null one the pairing is unknown |
| `usage` | `{input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, total_tokens, cost_usd, session_cost_usd, session_total_tokens, session_id, breakdown, limit, limit_reason}`: this turn's own tokens and cost beside the session's running totals and id (see below) |
| `status` (Claude or OpenCode stderr) | `{text, source, class, kind?, level?, bytes, line}` for each nonblank line |
| Other `status` events and `error` | `{text}`, harness or launcher notices |
| `turn.ended` | `{outcome}`, plus `output_gone: true` when its journal was purged first |
| `agent.state` | `{state}`, on an agent follow only; `turn` and `seq` are null |
| `native` | `{harness, event}`, a native event no mapping covers; only with `--native` |

The set is open: a client skips a type it doesn't know. Claude's
`stream-json` gives text, tools and usage; OpenCode's `--format json`
gives text, tool parts and usage summed over its steps; Codex runs without
`--json`, so its stderr progress comes as `status`, its `tokens used`
footer as `usage`, and its `-o` reply as `text` once the harness exits,
with no tool events. Output text is the agent's, untrusted, and on an
API-key turn the redacted text the launcher wrote.

For Claude and OpenCode stderr, `source` is `stderr` and `text` is a fixed
sentence for the line's `class`. Only the turn's local `.stderr` file
contains the line's words. Use `line` to find them, counting from 1 and
including blank lines. `bytes` counts UTF-8 bytes after lossy decoding
and removal of trailing carriage returns. A `runtime_warning` includes
`kind` only for a recognized Node.js warning name. A `harness_log`
includes its `level` (`DEBUG`, `INFO`, `WARN` or `ERROR`).

A `usage` event's tokens and `cost_usd` are the turn's own. Claude's
`total_cost_usd` and Codex's `tokens used` are their session's running
totals, so `cost_usd` and `total_tokens` are the turn's share: the
difference from the same session's total at the end of the agent's last
turn (kept in the run folder's `usage/<agent>.json`), or a new session's
whole total. The running totals themselves are `session_cost_usd` and
`session_total_tokens`, and `session_id` names the session, so a reader
needs no guess to see a new one. Every part is present; `breakdown` says
for each whether it is `reported`, `derived` (a difference of running
totals), `unreported` (the harness never gives it: null) or `unknown`
(not given this turn, or a resumed session's earlier total wasn't kept:
null). OpenCode's step counts and costs are already the turn's own; Codex
gives only its token total.

- **One turn** (`--turn`): its journal; with `--follow` it closes after
  the turn's `turn.ended`.
- **An agent** (`--follow` alone): its turns in number order, each from
  `turn.started` to `turn.ended`, never closing at a turn's end, with an
  `agent.state` frame when it starts and whenever the state changes. A
  turn whose journal is gone is still sent, as `turn.started` then
  `turn.ended` with `output_gone: true`.
- **Neither**: the current turn, else the last one, and exit.

`--after` takes a position: `<turn_id>:<seq>` resumes after that event,
`<turn_id>:end` starts with the turn after that one, and `turn:<N>` with
turn number N, whether or not it has started (with `--turn`, a plain seq
too). Without it, an agent follow starts with the running turn, or else
the next one. Every reader sees the same events with the same `seq`, in
the order the launcher read them; `--native` changes only which events
appear, never their `seq`. SIGINT or SIGTERM ends a follow with exit 0.

A turn just starting has no journal for a moment, since its index line
comes first: `--follow` waits for it, and without `--follow` nothing is
printed and the exit is 0. A turn whose journal is gone is refused with
`api.output_gone` (exit 3) and `data.receipt`, its receipt's path; a turn
the agent never had, or an attempt that ended before it started, with
`api.unknown_resource`; a position past the index's trim with
`api.cursor_expired` and `data.earliest`; a malformed one with
`api.bad_cursor`; an unknown agent with `run.unknown_agent`. A refusal is
one `mdkg.agents.logs.v1` envelope, and nothing else is printed.

### Turn history: `agents turns`

`agents turns <agent> [--limit <n>] [--before <N>] [--turn <N>] --json`
(`mdkg.agents.turns.v1`) lists the agent's turns from its turn index,
newest first. Each has its `turn_id`, `number`, `started`, `ended` (null
until its evidence records one), `state` (`running`, `ended` or
`interrupted`), `outcome` (as `agents status` derives it; null while it
runs), `receipt`, its retained receipt's path, or null, and `usage`, the
receipt's usage block, or null. A page holds at
most `--limit` turns (default 50, at most 500); `next_before`, passed as
`--before`, names the next, older page, and is null on the last one.
`--turn <N>` gives turn N alone, or `api.unknown_resource` when the index
holds no such turn. An unknown agent is `run.unknown_agent`.

### Turn receipts

After an admitted headless turn ends, the launcher retains an advisory
receipt and attempts to mail it as `mdkg:receipts` to the agent's `reports_to`
actor, which defaults to `orchestrator`. Successful turns and harness failures
can produce receipts; idle polls, dry runs and refusals before admission do
not. This receipt is separate from the agent's ordinary reply.
The recipient must be a valid, non-reserved actor different from the agent;
an agent named `orchestrator` needs a different `reports_to` value.

The receipt combines the result and final summary with Git and coordinator
observations: commits newly reachable between the observed HEADs, including
merged history; the actor's claims and leases still held; versioned native
completion facts; and committed task evidence. Task evidence uses committed
graph configuration and node contents, rather than dirty files or current
local settings. Added or retyped done nodes may already have been done.
Unknown metadata stays unknown, and repository titles remain untrusted.
These observations do not prove authorship, approval or task acceptance.

Once the harness started, the receipt also carries a `usage` block: the
turn's last `usage` event (its parts and `breakdown`, less the limit), plus
`model` and `effort` (`breakdown` says `reported` when the harness's own
output named it, `configured` when it comes from the agent's definition,
or `unknown`), `started_at`, `ended_at` and `duration_ms` of the harness's
run. The field is optional: a reader of the older receipt is unaffected.

Collection has separate time and size limits for its phases. Missing history,
large graphs or spans, malformed content and other collection failures are
reported as unavailable or partial evidence, not empty completion lists.
The full rendered receipt is retained separately from disposable turn logs
under `<git common dir>/mdkg/run/receipts/` before delivery is attempted.

Only the mailed final summary is capped at 8 KiB of escaped JSON. A shortened
summary is marked as truncated, with its original byte count and the local
receipt path; the retained receipt keeps the full summary. Other evidence is
not shortened. Mail can still refuse an oversized body or recognized
credential content. Receipt failures are non-fatal: they do not change the
turn result, rerun the agent or automatically resend mail. Interrupted delivery
can leave an unknown outcome. Retention failure may leave no local receipt
path; inspect the diagnostic and retained turn output.

`agents status --json` exposes the latest `receipt` delivery record, including
`path`, `message_id` and `error`, or `receipt_problem` if it cannot read the
record. These issues produce warnings without making the agent unrunnable.
The [receipt fixtures](../crates/mdkg-cli/tests/receipts.rs) cover all three
harnesses in both roles, failures, local retention and mailed summary previews.

### Turn spans: `telemetry.otlp_file`

With `telemetry.otlp_file` set, `agents up` appends each turn to that
file as OpenTelemetry spans, one line per turn in OTLP/JSON (an
`ExportTraceServiceRequest`, as the OpenTelemetry Collector's file
exporter writes and its file receiver reads). It is off by default. A
relative path is under `<git common dir>/mdkg/run/`, and may not leave it
or pass through a linked folder.

- Your user config (`~/.config/mdkg/config.json`) may name any file, and
  wins.
- The committed `.mdkg/config.json` may name only a relative file. An
  absolute one there makes `agents up` refuse to start, with the reason,
  since every clone would write there.
- The machine-local `config.local.json` is ignored with a warning: a turn
  can write that file, and could otherwise aim the supervisor's appends
  and renames at any file.

```json
{"telemetry": {"otlp_file": "telemetry/turns.jsonl"}}
```

`mdkg config set telemetry.otlp_file '"telemetry/turns.jsonl"'` sets
it too (in the committed config), and refuses a value `agents up` would
refuse or ignore.

- The turn's span, `mdkg.turn`, runs from its journal's `turn.started` to
  `turn.ended`. Its attributes are `mdkg.agent`, `mdkg.role`,
  `mdkg.harness`, `mdkg.turn.id`, `mdkg.turn.number`, `mdkg.turn.outcome`,
  `mdkg.turn.duration_ms` and `mdkg.session.id`. When the receipt has a
  usage block, the span also carries `mdkg.model`, `mdkg.effort` and
  `mdkg.usage.<part>` for each part that has a value. Every
  `mdkg.usage.breakdown.<part>` is present, so a part without a value
  still says why. A turn that failed, or never started its harness, has
  status error.
- Each tool call is a child span, `mdkg.tool <class>`, from `tool.started`
  to `tool.ended`, with `mdkg.tool.class`, `mdkg.tool.name`, `mdkg.tool.ok`
  and `mdkg.tool.duration_ms`. A call that never ended closes at the
  turn's end, with `mdkg.tool.ended` false and no `ok`. Spans carry no
  tool arguments, output, text or paths. Claude and OpenCode turns have
  tool spans; a Codex turn is its turn span alone, since Codex reports no
  tool events.
- The trace id is the turn id's 32 hex digits.
- The file isn't purged with the journals' last 3 turns. Before a line
  would take it past `telemetry.otlp_rotate_bytes` (64 MiB by default), or
  once the file is older than `telemetry.otlp_rotate_days` (7 days), it is
  renamed `<file>.1`, replacing the one before. Appends and rotations
  take turns under a lock on `<file>.lock`, so supervisors can share the
  file, and a line a failed write left unfinished is ended before the next.
  A turn's end waits at most 5 seconds for that lock; after that it skips
  the turn's spans and warns.
- A failed export warns and never changes the turn's result.

### Not yet shipped

`config set` and `config unset` ship (since 0.7.2), and so do ref-based
graph writes and the `mdkg-git` crate; see [Git and the graph
ref](git-graph.md). These are not yet built in 0.7.5: interactive receiver
policy refresh (a running receiver keeps the policy it started with),
bounded mail previews of receipt evidence beyond the final summary,
native Windows builds, macOS notarization, graph visualization (there is
no `mdkg viz`) and derived/CocoIndex search. Networked serve isn't built
either: `serve` listens on a Unix socket and, with `--listen`, on
loopback TCP only.

## Agent hooks: one router, built-in rules, harness adapters

Hooks check mail, leases and git at the harness's lifecycle events,
including sessions you run yourself. Every native entry (Claude's and
Codex's command hooks, OpenCode's plugin, git's own hooks) calls one
router, `mdkg hooks run --harness <claude|codex|opencode|git> --native
<event>`. It reads the harness's hook input, turns it into a canonical
event (`mdkg.hook.event.v1`: the event, the harness, the session, the
actor and its kind, and the tool, classified as `edit`, `shell`, `read`,
`mcp` or `other`, with what a shell command does with git), runs the rules
for that event, and answers in the harness's format. `hook` is an alias of
`hooks`, and 0.7.0's `hook <start|stop|wait|edit> --harness <h>` commands
are aliases of the router, with the same output. They are still there in
0.7.5, and install's `hooks:claude` and `hooks:codex` projections still
write them as their commands; the
[router fixtures](../crates/mdkg-cli/tests/hook.rs) compare the two on all
three harnesses.

| Native event | Claude Code | Codex | OpenCode | Canonical event |
|---|---|---|---|---|
| start, prompt | `SessionStart`, `UserPromptSubmit` | `SessionStart`, `UserPromptSubmit` | `context` | `session.start`, `prompt.submit` |
| before a tool | `PreToolUse` | `PreToolUse` | `tool.execute.before` | `tool.before` |
| stop | `Stop` | `Stop` | `session.execution.succeeded` | `turn.stop` |
| idle wait | `idle` (the async Stop entry) | none | `idle` | `session.idle` |
| git | | | | `pre-commit`, `pre-push`, `post-commit`, `pre-merge-commit`, `reference-transaction` (`--harness git`) |

`hooks:git` installs only `pre-commit`, `pre-push` and `post-commit`; the
router also takes `pre-merge-commit` and `reference-transaction`, but only
if you route those git hooks to it yourself, passing git's arguments and
input through: `mdkg hooks run --harness git --native <hook> -- "$@"`.
`reference-transaction` needs both: its first argument is the
transaction's state, and `git.graph_ref` checks only a `prepared` one,
reading the updated refs from the hook's input, so a call without the
state checks nothing and allows the update.

The built-in rules, and who they apply to:

| Rule | Event | Who | Does |
|---|---|---|---|
| `mail.notice` | start, prompt | agents | names unread mail |
| `mail.stop` | `turn.stop` | agents | blocks once on new wake-worthy mail |
| `mail.wake` | `session.idle` | agents | wakes an idle session on mail |
| `lease.edit` | `tool.before`, an edit | agents | refuses an edit to an unleased file |
| `task.fresh` | `tool.before` (an edit, or a git commit) | agents | refuses an edit to a task's node file, and a commit whose command, or whose `-F` message file, names the task in a `Task:` trailer, when the agent claimed the task in its running turn |
| `lease.audit` | `turn.stop` | agents | blocks once per set of files changed without a lease |
| `lease.done` | `turn.stop` | agents | blocks once while path leases are held after `done` |
| `lease.staged` | `git.pre-commit` | agents; people | refuses an agent's commit of an unleased staged file (a link by its own path); warns a person |
| `lease.committed` | `git.post-commit` | everyone | releases the path leases the commit settled, as `release --committed` does: only the leases of the actor the worktree is named after, with nothing uncommitted and touched by one of the worktree's own commits since the claim. It names what it released. It can't stop a commit, and if it fails, the leases lapse as before |
| `git.protect` | `tool.before` (a git push), `git.pre-push` | agents | refuses a push to a protected branch, and any force push |
| `git.graph_path` | `git.pre-commit`, `git.pre-merge-commit` | agents; people | in ref mode, refuses an agent's commit on a code branch that changes a graph-owned file, or commits a `.mdkg-edit/` copy; warns a person. A merge that keeps the main branch's graph files as they are passes, and so does a design node equal to the graph's |
| `git.graph_ref` | `git.reference-transaction` | agents; people | refuses an agent's direct update of the graph ref (mdkg's own writes run git with hooks off); warns a person |
| `secret.scan` | `tool.before` (a git commit or push), `git.pre-commit`, `git.pre-push` | everyone | refuses a credential-shaped string in what's committed or pushed, naming the commit and path but never the match, and refuses when the scan can't run. It uses the mail filter's detector, and reads every file as text, binary ones included. A file larger than 16 MiB isn't scanned: it passes with a warning that names it |

These examples assume a ref-mode repository with the relevant hooks routed.

- `git.graph_path` refuses an agent's `git commit -qm note` on a code
  branch when a new graph-owned file such as `.mdkg/work/hook-note.md` is
  staged.
- `git.graph_ref` refuses an agent's `git update-ref refs/heads/mdkg-sync HEAD`
  when `refs/heads/mdkg-sync` is the configured graph ref.

Every rule is on by default, and the lease rules stay silent where the
session has no mdkg actor's leases to check. The Claude and Codex
projections call the alias commands, which route through the same
rules; their PreToolUse entries now match the shell tool too (`Bash`), and
OpenCode's plugin routes its shell tool (`bash` in 2.1; `shell` in 2.2,
whose built-in input repair renames a model's `bash` call to `shell`
before any plugin sees it), so `git.protect` sees an
agent's `git push` before it runs. A shell command the plugin can't check
still runs; an edit it can't check is refused.

Where a repository scopes path leases by branch (`git config
mdkg.leaseScope branch`, or `coordination.leases.scope`; see
[concepts](concepts.md)), `lease.edit`, `lease.audit` and `lease.staged`
count a branch-held lease only in a worktree that has its branch checked
out, so a worktree switched to another branch claims its files again.

When several rules answer, the most severe wins (deny, then block, then
context), and their texts join in the order above. A refusal says what to
do next and carries a stable code (`hook.git_protect.denied`). The rule
format (`on`, `match`, `use`, `who`, `mode`, `timeout`, `on_error`) is the
one config will use to tune these rules by id.

Each adapter declares the events its harness delivers. A rule none of
whose events a harness delivers is unsupported there, and `mdkg doctor`'s
hooks check names it (`codex lacks mail.wake (session.idle)`), never
skipping it silently. The [doctor fixture](../crates/mdkg-cli/tests/hook.rs)
checks the list.

**Actors.** A harness hook's actor is an agent. git's hooks see people
too, and decide by the worktree first: a
worktree that maps to an agent (a lane's own, or one the launcher saved)
is that agent whatever the shell's environment says, so `env -i`, `env
-C`, `builtin cd` or a `git` function can't make its push a person's,
and a person working in a lane's worktree is treated as that agent.
Identity records that can't be read, or disagree about the worktree,
refuse the commit or push rather than check another actor's rules.
Identity and rules come from the committed graph, read as git objects,
never from the checkout's files: a worktree whose `.mdkg` is missing
from disk is still read from what its HEAD commits, and in ref mode a
checkout with no `.mdkg` at all is read from the graph ref. A branch or
worktree whose HEAD commits no graph (an orphan `gh-pages` branch, a
release branch from before the graph, a rebase of commits older than
it) reads the graph the main ref commits: `mdkg.mainRef`, else `main`,
as a local branch or else a remote-tracking ref of that name (a clone
with only `origin/main` sets `mdkg.mainRef origin/main`),
so its actors, protected branches and lease checks still apply. Only a
clone with no graph at all, where neither HEAD nor the main ref commits
one, is an absent graph: its commits and pushes go through, with
`git.protect` and `secret.scan` still applied. Graph settings, a graph
or a repository that can't be read refuse every commit and push (a
person can run git with `--no-verify`); where the graph settings are at
fault, the refusal names `mdkg doctor` and `mdkg install`. A push
from a repository with no worktree (a bare one) is refused inside a
live turn.
Second,
a push or commit whose process ancestors include a launcher's live turn
(the turn's mark in an ancestor's environment, with this repository's
record of that turn still held by its launcher) is that turn's agent,
wherever it runs: the harness process keeps its mark when a command runs
under `env -i` in another folder. If the process chain can't be read,
the worktree and the environment decide. Anywhere else, git's hooks
count the shell an agent when one of these is set:
`MDKG_RUN_TURN` (mdkg's launcher), `CLAUDECODE` (Claude Code),
`CODEX_THREAD_ID` (Codex), `OPENCODE` or `OPENCODE_SESSION_ID`
(OpenCode), or `AI_AGENT`; otherwise it's a person, who meets only
`secret.scan` and gets a warning wherever an agent is refused.

**The boundary.** mdkg's hooks guard one trust domain against an
agent's mistakes, not against deliberate evasion. A process that
detaches itself from the process tree and works outside a lane's
worktree, or work done under another user's account, is outside what
they can see. Containing an agent that means to get round them is the
sandbox's job, outside mdkg, with branch protection on the hosting
service as the backstop.

**pre-push is the guarantee; the harness check is advisory.** git's own
`pre-push` hook sees the exact refs a push updates, with no shell to
read, so it's what keeps an agent off a protected branch (with
`hooks:git` installed). Before a shell tool runs, the harness hooks also
read the agent's command for a `git push` and refuse early what they can
see: past `env`, `env -S`, `sudo`, `nice`, `timeout` and the like, one
level into a `sh -c`, `bash -c`, `zsh -c` or `dash -c` string, and every
push in the command. That reading is an allowlist: a push passes it only
when the whole command is read with certainty, and anything else (an
expanded remote or branch, a refspec pattern, an option mdkg doesn't
know, config or a repository set for the command) is refused with the
explicit-refspec hint. It's best effort and won't be extended further;
it can't see `eval`, scripts or aliases, which is why the git hook is the
guarantee. One route skips git's hooks themselves: `--no-verify`. The
harness check refuses it where it can read it; where it can't, GitHub's
branch protection is the backstop.

**Protected branches** are `main`, `master`, the main ref
(`mdkg.mainRef`), the agent definition's `protect` list, and the branches
in GitHub's protection cache when it's there
(`<git common dir>/mdkg/hooks/github-protection.json`). In ref mode the graph
ref (`mdkg.graph.ref`) and its configured remote ref (`graph.remoteRef`) are
protected too. The configured ref names come from the clone's common config,
never `$MDKG_MAIN_REF`; the agent's list comes from committed authority. A
hook never calls the network. Branch names compare
without case. A push naming no branch,
or `HEAD`, is checked against the branch checked out and its push target
(`@{push}`). `--all` or `--mirror` is refused, as is an agent's push that
skips git's hooks (`--no-verify`, or `-c core.hooksPath=...`).

Before a shell tool runs, `git.protect` checks a plain push exactly and
fails closed on the rest: a push whose branches it
can't map with certainty is refused for an agent, with a hint to push an
explicit refspec to a named branch (`git push origin work:work`). That
covers a remote whose own push refspecs (`remote.<name>.push`) decide
where a push naming no destination goes (globs, deletions, a tag's or a
commit's refspec), a mirror remote, a `push.default` other than `simple`,
`current` or `upstream` (`matching`), a push with nothing checked out,
`push.default=upstream` with an upstream that doesn't resolve, push,
remote, branch or url config set for the one command (`git -c
push.default=matching push`; any `-c` or `--config-env` on a push,
`include.path` among them) or assigned in the
command's environment (`GIT_CONFIG_COUNT`, `GIT_CONFIG_PARAMETERS`,
`GIT_DIR`, `HOME` and the like), `--git-dir` or `--work-tree`, a push
option mdkg doesn't know (git also takes abbreviations such as `--rep`),
and a `-C` folder, or a `cd` or `pushd` earlier in the command, that the
shell expands or that isn't in this repository. A mirror is read as git reads
the boolean (`yes`, `on`, `1`). `--repo` counts as the remote, and
`git -C <dir>` is read in that folder. `--prune` is a force push. A `HEAD` the push
names is the branch checked out, by name. git's own `pre-push` hook sees the exact
refs, so it needs no such rule, and GitHub's branch protection stays the
backstop. A force push of any ref is refused: a deletion
(`:branch`, `--delete`), and moving a tag the remote has, even forward.
Pushing a feature branch for a pull request
passes, and so does a person's push of `main`, so nothing here assumes
work lands by a local merge.

The 0.7.0 behaviours, now the mail and lease rules:

- **Turn start** (`mail.notice`): the agent is told its unread mail, as
  "You have mdkg mail: #212 handoff from worker". Hooks show
  number, kind and sender, never a body: what a harness injects is trusted
  more than tool output, so bodies stay behind `msg inbox`.
- **Turn end** (`mail.stop`): unread, wake-worthy mail newer than the session
  has already been told about blocks a stop once. Mail delivered at start
  does not block the same session again just because it remains unacked.
- **Idle wake**: Claude and OpenCode use `wait` after a turn ends; Codex
  needs its separate interactive mail receiver. With no `wake_kinds` in
  the agent definition, direct mail of any kind wakes a session, as does a
  channel's question, handoff, decision, findings, review_request or
  resolution; channel notes don't, and neither does a note replying to the
  agent's own message, in the hooks and in Codex's receiver. (Past 40
  pages of such notes, the receiver wakes on the newest one rather than
  read on, so later mail is never hidden.) A session's reminder record
  prevents a stop and a waiter from delivering the same new mail twice.
  An optional [`wake_kinds`](agent-definitions.md) list selects which kinds
  start a turn instead, in the supervisor, hooks and Codex receiver. Other
  mail remains available to the next turn or digest. An empty list starts
  no mail-triggered turns. An explicit filter never wakes on an excluded
  kind, including past the legacy receiver page cap.
  `notice` is readable in inboxes, threads and digests but never starts a
  turn, even if listed in `wake_kinds`. The launcher uses it for default
  final replies when every delivered message is a resolution, decision,
  note or notice. Mixed actionable mail keeps the ordinary reply kind;
  an explicit operator `--reply-kind` takes precedence. A lease request
  sends its holder a question and its requester's `reports_to` a separate
  notice in the same thread, so only the holder is asked to act.
- **Edit guard** (`lease.edit`): an edit to a file the agent holds no lease on is
  refused, with the claim command to run, as is any edit inside git's own
  folder. A file in another worktree of the repository is checked against
  the repository's lease. Like the permission rules, it's a guardrail, not
  isolation: a worker that runs code can still write anything. It costs
  one `mdkg` process per edit. Legacy commit-message files require leases
  like other files; there is no launcher control-file exemption.
- **A task claimed in this turn** (`task.fresh`, and `coord.claimed_in_turn`
  from `update --status`, `node save` and `done`): a task an agent claims during a
  launcher's turn is worked in its next turn, which the supervisor starts
  at once, in a fresh session, so no session goes on from other work into
  a new task. Until then, an edit to the task's node file (in the
  checkout, or in the store's work folder for `--work local`), a git
  commit whose command or `-F` message file names it in a `Task:`
  trailer, `update --status`, `node save` (which keeps the copy) and
  `done` on it are refused with "claimed in this turn; your next turn
  starts fresh on it". A claim counts as this turn's when it comes after
  the turn lease (`run:<agent>`) that the launcher takes as the turn
  begins; renewing a lease held from an earlier turn keeps it earlier. A
  node the agent makes and claims in one turn waits too, as the next turn
  starts on any task a turn claims. A person's shell has no turn lease,
  so nothing is held back there.
- **Leases after `done`** (`lease.done`): a stop is blocked once per `done` when the
  agent ran `mdkg done` in this session, holds no node's lease (no new
  task underway), and still holds leases on paths. It names how many and
  asks the agent to release what it's finished with (`mdkg status` lists
  them); paths aren't echoed.
- **Turn-end audit** (`lease.audit`): agents write through their shells too
  (Bash, OpenCode's `shell` and `execute`), which no edit hook sees. So at
  each stop, `git status` identifies files changed without a lease of the
  agent's. Feedback reports their count and asks the agent to inspect
  `git status --short`, then claim or revert them. Filenames are not
  injected as instructions. The stop is blocked once per changed-file set.
- **Agent threads**: the start and stop hooks keep a central record of
  each session (actor, harness, session, folder, working or idle, last
  seen) under the git folder, and `agents status` lists them. Records retain
  the producing event and separate first-seen, last-seen and state-change
  times. A failed observation produces a diagnostic; the last stored state
  is not proof that a process is still alive. A valid session/worktree
  binding supplies its actor instead of an inherited daemon environment.

Hooks are projections: their canonical definitions are in `.mdkg/hooks/`,
and `.mdkg/config.json` declares which are enabled. `mdkg init` enables
no projections.

| Projection | Canonical definition | Harness target |
|---|---|---|
| `hooks:claude` | `.mdkg/hooks/claude/settings.json` | `.claude/settings.local.json` |
| `hooks:codex` | `.mdkg/hooks/codex/hooks.json` | `.codex/hooks.json` |
| `hooks:opencode` | `.mdkg/hooks/opencode/mdkg/server.ts` | `.opencode/plugins/mdkg/server.ts` |
| `hooks:git` | none: written by the build | `core.hooksPath` naming `<git common dir>/mdkg/hooks/git/` |

`hooks:git` changes every commit and push in the checkout, so it's its own
step (`mdkg install --enable hooks:git`). Install points `core.hooksPath`
at mdkg's folder in the git common dir, shared by every worktree. Its
`pre-commit`, `pre-push` and `post-commit` run the rules and then the hook of the folder
`core.hooksPath` named before (git's default `hooks/` folder, or husky's),
and every other hook found there gets a shim that runs it, so no hook stops
running and none is moved or replaced. A hook added to the old folder later
needs another `mdkg install`. The folder it chains to is the
`core.hooksPath` git uses, from any config scope and with `~` expanded
(a global `~/.githooks` keeps running); install follows a folder another
tool has set since. A worktree's own config (`config.worktree`) beats the
repository's, so install refuses while any worktree's own config sets
`core.hooksPath` (naming the files), and `mdkg doctor` reports it. Only an
mdkg binary that's missing (moved or uninstalled) warns and lets the
commit through. A file there that can't run (no execute permission)
stops git with a message, and so, once mdkg can run, does every failure:
a refusal (exit 1), no temporary file for git's input, a copy of the input
that fails partway, and mdkg failing or ending any other way, since then
nothing checked the commit or push. `post-commit` can't stop git, so there
a failure warns. An older install's hooks are rewritten by the next
`mdkg install`; until then `mdkg doctor` reports them as differing.
Disabling the projection, or `mdkg install --undo`, puts the
repository's own `core.hooksPath` back as it was; undo does so even when install changed no file. The folder is the
repository's, shared by its worktrees, so only an undo in the worktree
whose install wrote it last removes it. The
[git adapter fixtures](../crates/mdkg-cli/tests/hook.rs) cover an agent's
refused commit and pushes, a person's commit and push of `main`, a feature
branch, an existing hook and husky's folder, and install and undo.

When a canonical definition is absent, install writes the build's default
before projecting it. Defaults ship for all three harnesses. Existing
canonical definitions remain the source of truth, except exact previous
OpenCode defaults shipped by mdkg: `mdkg install --hooks` replaces those
with the current default while retaining their binary path. Customized
plugins are preserved. Doctor reports verified shell routing only for an
exact current default; every customized plugin gets an unverified-routing
warning. Compare its `execute.before` handler with the shipped plugin:
adding `SHELL_TOOLS` alone is insufficient. In ref mode doctor reads the
canonical from the graph tip and compares the checkout's projection.
`--dry-run` previews the projected file as well as any canonical update.
Enable the harnesses you use and inspect the plan first:

```sh
mdkg install --enable hooks:claude,hooks:codex,hooks:opencode --dry-run
mdkg install --enable hooks:claude,hooks:codex,hooks:opencode
mdkg doctor
```

The [fresh-init setup test](../crates/mdkg-cli/tests/setup.rs) checks that
enabling all three writes their canonical definitions and projections.
Install merges mdkg's command entries beside the user's hooks; OpenCode gets
a separate plugin directory. Doctor
checks enabled projections against their canonical definitions. Hook
projections do not implicitly enable MCP, the AGENTS.md block or skill
mirrors; those have their own opt-ins. OpenCode executes project plugins
without a trust prompt, so review the canonical plugin before enabling it.

When a hook matches its session and worktree to a live launcher turn
(`mdkg agents up`), it suppresses duplicate mail notices and waits:
the launcher delivers and acknowledges that turn's mail and schedules the
next turn. An inherited launcher marker alone is insufficient. The edit
guard, stop audit and thread observations still apply. Outside a graph,
the hooks do nothing. The [shared hook tests](../crates/mdkg-cli/src/hook/mod.rs)
and [integration fixtures](../crates/mdkg-cli/tests/hook.rs) cover these rules,
including failed reminder writes, malformed edits and unrelated sessions.

Harness behavior and qualification:

- **Claude Code** gets SessionStart and UserPromptSubmit context, a Stop
  hook that blocks once (Claude's `stop_hook_active`), an async Stop hook
  with `asyncRewake` for the idle wake, and a PreToolUse deny on Edit,
  Write, MultiEdit and NotebookEdit, and on a Bash `git push` that
  `git.protect` refuses. The 2.1.309 spike confirmed a stop
  reason reaching the model, a forced Write denial and a second turn with
  streaming input. In plain `claude -p`, `asyncRewake` ran synchronously as
  a blocking stop; the TUI and desktop Code tab were not tested. Do not
  treat streaming-input evidence as qualification of those surfaces.
  Bare mode (`CLAUDE_CODE_SIMPLE`) skips hooks. Read mail through the mdkg
  MCP inbox tool, or `mdkg msg inbox` when the harness permits it.
- **Codex** 0.164.0 stable confirmed a stop continuation and an
  `apply_patch` denial in the spike with an invocation-only trust bypass.
  The mdkg adapter uses SessionStart/UserPromptSubmit for context, Stop for
  reminders and the audit, and PreToolUse for every file named by
  `apply_patch` and for Bash's git pushes (`apply_patch|Bash`; that Codex
  names its shell tool `Bash` there is still to be checked on a real
  turn). In a session with no binding, only an edit is refused; reads and
  shell commands run. Codex has no idle hook that starts a later turn; a Stop
  hook alone cannot provide idle wake. The spike did not qualify persisted
  per-hook trust. This build includes the default hook definition and
  adapter. Receiver qualification is described [below](#interactive-codex-mail-receiver).
- **OpenCode**'s plugin (2.1.0 and 2.2.5) adds the mail line to each model request's
  context. When a session's run ends (`session.execution.succeeded`), it
  queues a reminder for unread mail, else waits and prompts the idle
  session when mail arrives, which needs a server that outlives the turn
  (`opencode serve` or the TUI; `opencode run` ends at the first idle).
  `execute.before` throws for an unleased edit, including each file an
  `apply_patch` names, and also when it can't run mdkg to check; it also
  routes the shell tool (`bash` or `shell`), throwing for a push
  `git.protect` refuses. The spike
  confirmed plugin loading, a `write` denial and a queued wake on a
  long-lived server. `run --standalone` cut off the queued turn at shutdown.
  OpenCode fell back to its shell after a denial in that probe.

These observations came from isolated harness probes using small test
hooks rather than the installed mdkg workflow.
The [Claude adapter](../crates/mdkg-api/src/hook/native/claude.rs) and
[OpenCode plugin mock check](../scripts/check-opencode-plugin.mjs) cover the
generated adapters; neither substitutes for a real harness turn.

### Codex hook trust

Interactive Codex requires project trust and a review in `/hooks` once for
each unchanged hook definition. A new or changed definition must be reviewed
again; mdkg writes no Codex trust hashes. See the official
[hook-trust documentation](https://learn.chatgpt.com/docs/hooks#review-and-trust-hooks).
mdkg withholds `--dangerously-bypass-hook-trust` for every launch, resume,
retry and preview. A project-file check cannot authorize invocation-wide
trust; verification of every source Codex would load remains unqualified.
Reviewers also receive no bypass. The turn report records the decision.

Ordinary trust applies: unchanged, enabled, trusted hooks can run; non-managed
hooks needing trust are skipped until reviewed in `/hooks`. Untrusted mdkg
hooks therefore supply no mail context, edit guard or stop audit until their
definitions are reviewed and trusted. An untrusted project's configuration,
hooks and rules are skipped, while user and system sources still load; see
[configuration precedence](https://learn.chatgpt.com/docs/config-file/config-basic#configuration-precedence).

### Checking OpenCode hooks on a real model

From a source checkout, build the candidate and canonical-plugin exporter,
then run the offline checks (Python 3.9+, Node 24+):

```sh
cargo build --locked -p mdkg --bin mdkg
cargo build --locked -p mdkg-run --example opencode-hook-plugin
cargo build --locked -p mdkg-run --example opencode-worker-config
python3 -I scripts/check-opencode-hooks.py --self-test
node scripts/check-opencode-safety.mjs --self-test
node scripts/check-opencode-plugin.mjs target/debug/examples/opencode-hook-plugin
```

For the live checks, use a qualified OpenCode (**2.1.0** or **2.2.5**) on
macOS or Linux. The permission check starts no session and calls no
model: it starts a loopback server with this build's worker inline config
and checks that OpenCode's resolved `build` agent denies mdkg's refusals
and the credential commands, taking the last matching rule:

```sh
python3 -I scripts/check-opencode-hooks.py --live-permissions \
  > /tmp/opencode-permissions-result.json
```

For the hook check, use network
access and name an available Zen free model explicitly. Replace the example
model if needed. This creates and commits a temporary Git repository, so run
it only where Git writes and real model calls are permitted:

```sh
python3 -I scripts/check-opencode-hooks.py --live \
  --model opencode/deepseek-v4.1-flash-free > /tmp/opencode-hooks-result.json
```

The [driver](../scripts/check-opencode-hooks.py) starts `opencode serve`,
runs four sessions with `run --server`, and reads their stored messages to
verify start context, an unleased write denial, a stop reminder and an idle
wake. `run` stdout alone cannot prove the queued replies. It uses temporary
HOME/XDG/TMP directories and a throwaway server password, without inherited
provider credentials. Preflight refuses external system, managed or ancestor
configuration. A separate fixture plugin permits only the intended guarded
write; reads, shell fallbacks and other tools are denied before any session.
That fixture restriction is specific to this check, not mdkg's normal guard.
The JSON result records evidence and failures; process groups and temporary
files are cleaned up on completion, error or interruption. Offline passes
are not a live qualification receipt.

### Checking Claude hooks under the normal login

The [Claude check](../scripts/check-claude-hooks.py) targets Claude Code
**2.1.309** and **claude-haiku-5-5**. Its offline checks use no Git, Claude,
mdkg, network or model calls:

```sh
python3 -I scripts/check-claude-hooks.py --self-test
```

For a live run, supply absolute paths to the candidate mdkg build and Claude
executable. `--person-reviewed` permits preparation for a supervised `/hooks`
review; omitting it refuses before fixture setup:

```sh
python3 -I scripts/check-claude-hooks.py --live \
  --mdkg /absolute/path/to/candidate/mdkg \
  --claude /absolute/path/to/claude \
  --model claude-haiku-5-5 --person-reviewed > /tmp/claude-hooks-result.json
```

The script prints a review helper for the generated fixture. It establishes
the same allowlisted environment, repeats preflight and subscription checks,
and opens interactive Claude with project/local sources and strict fixture
MCP. In another terminal, run it, inspect `/hooks`, then exit that review
session. Only then write the one-use confirmation marker with the printed command. The script
checks that the settings stayed unchanged before starting acceptance sessions.
Review times out after 15 minutes (`--review-timeout` changes it), cleaning up
the fixture. The interactive review session is operator-owned: exit it before
confirming or interrupting the check.

For a person-approved inventory instead of interactive review, add
`--review-mode inventory --inventory-sha256 <report-sha256>`; this keeps the
private confirmation barrier, records the report hash and approval attestation,
and permits catalog metadata while refusing
registered plugin entries, nonempty plugin payload caches, plugin manifests,
and hook declarations in skill or legacy command headers.

This supervised check requires the person's normal Claude subscription login,
backed by their macOS Keychain on macOS. The environment sets `USER` and
`LOGNAME` from the current OS account rather than inherited values. By default, every receipt says
**with unverified effects: managed/server policy**; a successful result is
**pass with unverified effects**, never fixture-only qualification. Claude's
[setting-source controls](https://code.claude.com/docs/en/cli-reference) do
not exclude managed policy. Preflight still refuses detectable local managed
configuration and external plugin sources, including links and unreadable
entries. Invocation-scoped settings disable account plugin/skill sync;
the script does not change the person's settings or read authentication files.
Claude's own auth-status command must confirm a first-party subscription
login before review and each model invocation. Saved Console/API credentials
are refused; inherited provider keys are not passed to the fixture.

The optional `--allow-builtin-plugins` accepts only init plugins whose path is
`builtin` and source ends with `@builtin`, records the flag, per-session names
and `claude_sha256`, and expands the scope to **with unverified effects:
managed/server policy and Claude built-in plugins** while still refusing other plugins.

The candidate installs its canonical hooks in a temporary repository. The
check verifies start headers without bodies, denied and allowed writes,
stop mail inserted after the start read plus an unclaimed-change audit, and
a real headless worker's inbox call and delivered reply. The finite check
omits the asynchronous idle-wake entry; it does not qualify idle wake.
Only reading/writing the exact test file or calling the worker inbox tool is
permitted by its fixture guard. Git writes and coordinator operations stay in
the temporary repository and its worktrees.

The JSON receipt includes fixture paths, session IDs, hook-reported transcript
paths, and possible Claude cleanup locations. Claude can write transcripts,
project entries and other state under the normal home; see
[Claude's data directory](https://code.claude.com/docs/en/claude-directory).
The person must inspect and remove only this check's data afterward. The
script drains the candidate MCP server's calls, cleans up its own process
groups and temporary files, and never deletes data from the person's Claude
home. An offline pass is not a live qualification receipt.

## Troubleshooting

- **Hooks do not run:** check `mdkg doctor` and whether the corresponding
  `hooks:<harness>` projection is enabled. Inspect `mdkg install --dry-run`
  before refreshing it. In Codex, check project trust and `/hooks`; installing
  the projection does not itself trust it. In Claude, check for bare mode.
- **An edit is denied:** claim the attempted paths as the session's actor
  (`mdkg claim <path>`, or `--new` for a new file). A malformed edit payload or
  failed check can also deny it; inspect the user-facing hook diagnostics.
  At stop, use `git status --short` to inspect the files counted by the audit.
- **A thread record is stale or mail is quiet:** inspect hook stderr or the
  plugin log for recording failures, verify the session's actor, and inspect
  `mdkg msg inbox`. Start context can repeat unread headers on later prompts
  or model requests until acknowledgment. Stop and wake issue no new mail
  notice without newer wake-worthy mail; a Stop notice may also include
  older unread headers. An unreadable reminder record suppresses new reminders;
  repair the storage/access problem rather than deleting state to force a wake.
- **The OpenCode live check refuses external configuration:** its temporary
  directory may be below a configured project, or system/managed configuration
  may be present. Use a clean test environment with a temporary parent outside
  projects. Do not disable the preflight or remove user configuration to make
  the test pass. An inactive plugin or missing readiness receipt also prevents
  sessions from starting.
- **The live model returns `429 FreeUsageLimitError`:** the Zen free quota
  is exhausted. Retry when it is available; a provider error remains a
  nonzero check result and qualifies none of the uncompleted scenarios.
- **"isn't logged in"** (`run.login_required`) means the harness has no
  login to bill the turn to. Run its login command once: `claude auth login`, `codex login` or
  `opencode auth login`. For Claude or Codex, you can instead bill one
  turn on your API key with `mdkg agents use-key <agent>`, once
  `auth.api_key_fallback` is on in the agent's policy and a key is in the
  Keychain (see "Which account a turn bills"). OpenCode has no key
  fallback.
- **`run.branch_refused`** can mean a worker isn't on its own branch,
  named by `orchestration.branch` (by default, `agent/<agent>`), or on one
  of its side branches (`agent/<agent>-<word>`, for an agent whose name
  needs no encoding under the default pattern, unless another defined
  agent owns that name): "a worker works only on its own branch". If its
  worktree is just on another branch, `git switch <branch>` there puts it
  back. With no worktree of
  its own, `mdkg --root .worktrees/graph agents edit <agent> --worktree` commits the
  updated definition. Then `mdkg --root .worktrees/graph agents up <agent>`
  creates that branch for a new checkout, but reuses an existing worktree without switching its branch.
  If that checkout is on the wrong branch, switch it to the configured
  branch by hand, or point the agent at a correct checkout with
  `agents edit <agent> --cwd <folder>`. If the refusal names the launcher on main, run the
  launcher from the graph worktree as described above.
- **"would overlap the worktree"** means the proposed worker worktree
  would sit inside another worktree or contain one. Change
  `orchestration.worktree` so agents' worktrees sit side by side.
- **"loop guard paused"** means a thread reached its automatic turn
  limit; its mail stays waiting. Inspect it with `mdkg agents status`,
  then use `mdkg agents resume <agent> --thread "<thread>"` (copy the
  whole thread key from status and quote it, since it contains a space),
  or wait for enough counted turns to leave the window, which is one hour
  by default.
- **`run.spawn_guard`** means an agent's loop started child processes
  faster than the spawn-rate guard allows, and the supervisor stopped
  itself. The stderr line before it names the agent and the count; the
  log above it shows what the loop retried. Fix that cause before
  starting the supervisor again.
- **`coord.lease_held` on `run:<agent>`** means another launcher, an
  interactive mail receiver or `install` holds that agent's turn. When
  it's `install`, the hint says "mdkg install is changing this agent's
  worktree". Wait for it to finish before running the agent again; the
  turn lease prevents simultaneous turns or an install changing the
  worktree during a turn. If the hint says this launcher's last turn
  couldn't release its turn lease, `mdkg agents status` shows the
  failure, and the next turn tries the release again.

## Limits

- The Codex receiver's fault bar applies from the hook's first durable write:
  its pending marker. A failure before that marker exists is equivalent to
  the hook never firing for the new session. The old idle route can remain
  eligible, and status can still show it without pending evidence. A reminder
  may then be queued to the previous conversation, which can read and act on
  the mail under its ordinary permissions. The next recorded conflicting
  observation suspends future wakes; it cannot retract a queued reminder.
- The final marker check, after registry and projection reads, is the
  receiver's admission point. A marker arriving later cannot cancel an
  already admitted spawn, so the previous conversation may still receive
  that reminder. Persisted pending evidence blocks subsequent admissions.
  Both this boundary and the pre-marker boundary are accepted limits, unchanged
  in 0.7.5.
- Queue admission is not fenced at the Codex daemon. The receiver verifies
  ownership after executable discovery; its guard checks the same absolute
  lease expiry immediately before starting Codex. A pause before that check
  cannot restart the budget. The local deadline is the earlier of that lease
  expiry and command preparation plus the policy timeout (at most 30 seconds).
  The guard checks every 10 ms while the child runs and kills its process group
  on expiry; OS scheduling, process creation and signal delivery add latency.
  A pause after the guard's last check can still let Codex send after expiry,
  and a request already in transit can be accepted after cancellation. There
  is no hard upper bound on daemon acceptance without daemon support. The
  receiver records expiry after a possible Codex launch, or a late success
  receipt, as **delivery unknown**, consumes the reminder and never retries it
  automatically. A proven refusal before Codex starts is **not sent** (`NotSent`),
  releases the reservation and can be retried. A stale holder
  can still deliver a duplicate or wake the previous conversation during
  this interval. Stable IDs in the reminder identify each mail/thread pair;
  they do not enforce deduplication. This is an accepted limitation,
  unchanged in 0.7.5.
  The [startup-pause and expiry fixtures](../crates/mdkg-cli/tests/receiver.rs)
  measure local cancellation only, not daemon acceptance.
- Abandoned Codex observations remain blocking across restarts, including a
  first registration with no route file; `agents status` reports an incomplete
  observation. Each actor has 64 pending slots, with at most one retained
  witness per slot. If all slots are occupied, another observation leaves an
  overflow latch; completing active hooks does not clear that latch. Full
  `mdkg agents resume <actor>`, after stopping its supervisor, clears abandoned
  evidence and overflow, then waits for a primary prompt with SessionStart
  provenance. The `--thread`
  form only clears the loop guard and cannot recover this state. Reset sends
  nothing and does not retry consumed mail. The [fault/concurrency tests](../crates/mdkg-run/src/receiver/dispatch.rs)
  and [receiver fixtures](../crates/mdkg-cli/tests/receiver.rs) cover these limits.
- Edit-tool hooks do not intercept shell writes. The stop audit is a
  once-per-file-set reminder after the change, not prevention or rollback;
  it can be skipped when the worktree cannot be read. Hooks are guardrails,
  and ordinary agent turns still need your own sandbox for isolation.
- Stop and wake reminders require readable, writable coordinator state.
  Failure to persist a reminder suppresses delivery rather than claiming it
  was delivered; failed thread observations leave the previous record in
  place and emit diagnostics. A listed idle thread is an observation, not a
  guarantee of a live or selected interactive session.
- A process an agent leaves behind can outlive its turn if it drops the
  turn's mark and leaves the process group, or on macOS if it's one of
  Apple's own programs (`sh`, `zsh`, `perl`, `sleep`), which hide their
  environment. If the launcher is killed mid-turn, only the agent's group
  is stopped.
- An `install` stopped with Ctrl-C leaves its leases and marker; the next
  turn or install takes them back once their holder is gone.
- One actor holds at most 32 leases, or the graph's committed
  `coordination.leases.max_per_actor` (1 to 1000). `install` holds one turn
  per agent working in or around its worktree, so it fails with more agents
  than that there.
  This limits simultaneous claims, not the files a worker's own Git commit
  can contain; the launcher performs no commit step.

## Interactive Codex mail receiver

An actor with a saved agent spec, a committed definition or a deprecated
inline entry is headless. An actor with none is interactive. This is the mode-selection
seam; missing, unreadable or busy session evidence never permits a headless
fallback. `agents.defaults` alone does not make an actor headless.

With the project's `hooks:codex` projection enabled and its hooks installed
and trusted, run Codex in the actor's existing
worktree and keep `mdkg agents up <actor>` running beside it. The worktree
must match the repository's configured worktree pattern, including its
prefix/suffix and colon escaping; mdkg refuses ambiguous actor mappings.
The first primary SessionStart registers its conversation. Subagent
SessionStart records do not select a route. An observation from another
primary or unclassified session suspends wakes; a late Stop from the old
session cannot clear that suspension. `agents status` shows the durable
receiver route, its suspension and the last delivery attempt. The default
`agents up` list includes registered actors, but use the explicit actor
argument to wait before its first registration. Registration and each dispatch
check the opt-in; legacy configs and a disabled projection do not enable wakes.

Each receiver observation first creates a pending marker, before route locks
or reads. Any retained evidence blocks admission, even if no route was written.
Successful status and route writes complete the observation; a crashed or
failed observation remains blocking across restarts. An old-format route waits
for a completed fresh observation. Partial route writes are unreadable and
refuse admission. Independent markers are not subject to status pruning; the
receiver also checks the thread registry under its lock. See the failure and
admission boundaries in [Limits](#limits).

The receiver verifies and renews its existing run lease after admission waits
and immediately before queueing. It never reacquires an expired lease to use
an old routing decision. While the queue process runs, it renews every 100 ms;
loss or renewal failure stops that process and leaves delivery uncertain.
The ownership read, renewal and verification share a five-second budget;
after the ownership read, renewal and verification are also bounded by half
the remaining lease time.
They renew only the local turn and never start an external lease authority.
The independent queue guard receives that absolute epoch-millisecond lease
deadline, using the same clock as renewal. It checks again after its own
startup and before starting Codex; renewals never extend this dispatch's cap.
A blocked receiver renewal cannot restart the guard's budget. Expiry stops
the child when the guard is scheduled; the check-to-daemon-acceptance interval
and scheduling limits are described in [Limits](#limits).
Cleanup removes only its own holder record under the lock shared by receiver,
headless launch and install. The [lease-expiry and takeover fixtures](../crates/mdkg-cli/tests/receiver.rs)
cover these checks, including expiry while the registry is locked.

The receiver checks admission under the actor's run lease, reads unread
headers with `msg inbox --no-mark` / `msg wait --no-mark`, and queues only
headers newer than the conversation's shared reminder watermark. It never
acknowledges mail or marks its body shown. Busy sessions do not reserve mail;
the stop hook can remind them. Final generation/route validation and queue-process
creation share the observation lock, which is released before waiting for the
child. Lock-free markers are rechecked after registry and projection reads,
immediately before admission. Evidence present at that check refuses dispatch.
On an idle observation it runs:

```text
codex queue --remote unix:// --thread <registered-session-id> --message <header-reminder>
```

Each reserved mail number has a deterministic `mdkg-…` ID derived from that
number and the thread UUID, independent of attempt or batch. These IDs travel
as reminder text. Codex 0.164.0's installed `queue --help` exposes no client-ID
option; its CLI generates a fresh `clientUserMessageId` for each invocation.
Consequently repeated invocations do not reuse a transport deduplication key.
Whether `thread/queue/add` rejects or coalesces a repeated client ID has not
been qualified; mdkg relies on neither behavior and adds no automatic retry.

There is no sender fast path. The supervisor supplies no prompt to a model
while waiting, and never answers an approval request. A hook's idle state
can become stale between checks; queue submission is used so the reminder
does not steer a person's active turn. A successful CLI exit means queued,
not that the model received or completed it. The queue subprocess has a
30-second deadline from command preparation (a shorter policy timeout or
lease expiry applies to the subprocess, not to the resulting model turn).
A definite refusal before Codex starts or failure to start that subprocess
releases the reservation for another attempt. A timeout, nonzero exit,
crash or interrupted supervisor leaves uncertain delivery consumed; new
mail excludes those older headers. Automatic attempts share the existing
conversation loop guard. A supervisor containing interactive receivers refuses
a model-turn concurrency cap, because a queue receipt cannot enforce it. No raw queue output or transcripts are retained. An independent process-group
guard owns the queue child from birth and checks parent identity and the
absolute deadline independently of the supervisor. It attempts to stop the
process group on parent death or expiry; cancellation cannot retract an
accepted request. Automatic Codex discovery searches only
absolute PATH directories. Empty, dot and relative entries are ignored;
`MDKG_RUN_CODEX` can separately supply an explicit executable path.

The registration outlives the TUI. **A registered conversation may be woken
after its TUI closes.** Codex has no qualified TUI-liveness signal in this
path; stop `agents up` to stop its future attempts. An already queued
submission remains Codex's responsibility. Plain Codex without the running
receiver does not wake on mdkg mail.

Stop the actor's running supervisor before plain `mdkg agents resume <actor>`:
it needs exclusive progress ownership. To clear one loop-guard pause while
the watch stays active, use `--thread codex:<session-id>`. This preserves
durable progress, routing and any suspension; it cannot recover an unfinished
turn or receiver dispatch. Interactive resume also serializes with receiver
activity, so inspect a reported busy state before retrying.

For an interactive actor, plain `mdkg agents resume <actor>` clears its loop
guard and resets routing to wait for a new primary UserPromptSubmit; it sends
nothing itself. A delayed Start/Stop cannot select the replacement. A
session already classified by SessionStart may supply that next prompt;
an unknown session needs SessionStart provenance first. Reset discards old
provenance except for the previous bound primary, so the bounded record can
recover from a full history. Discarded sessions require fresh SessionStart
provenance; an unclassified observation still suspends a selected route. The optional
`--thread codex:<session-id>` clears only that conversation's loop guard
and preserves the route and any suspension. It never retries consumed mail.
A complete resume can recover a malformed regular route file after an interrupted
write: it preserves the damaged bytes privately beside that record and waits for
fresh primary SessionStart provenance followed by a UserPromptSubmit. It does not
repair links, directories, oversized or unreadable evidence. Ordinary hooks and
dispatch never repair malformed authority automatically.
These mode, closed-TUI lifetime and resume semantics are the accepted
behavior, unchanged in 0.7.5.

Qualification: the adapter targets Homebrew Codex 0.164.0 stable; the
0.164.0-alpha.11.1 adapter was also tested earlier. The dedicated-daemon
probe confirmed equal hook session/thread ids and queue-after-completion
behavior. This receiver integration is tested offline with a fake Codex
process. A supervised check on Codex
0.164.0 confirmed the default `unix://` endpoint and normal idle queue delivery
after a completed turn: the queued header started a new turn without another
user prompt, and that turn completed normally. This is one successful trial,
not a reliability guarantee. Interrupted conversations remain paused, and
reminder IDs do not enforce deduplication.

A read-only Codex session can be woken but cannot yet read its mdkg mail.
In that check, the model attempted to read its inbox,
which failed with `coord.store_failed`; the wake succeeded without a successful
mail read. Plugin MCP startup effects were not verified.
Project and individual hook trust must be reviewed in Codex; an untrusted
checkout cannot register through its hooks. mdkg never writes Codex's trust
hashes.

Enable the Codex projection with `mdkg install --enable hooks:codex` (use
`--dry-run` to review the plan first). When the project has no canonical
file, install creates `.mdkg/hooks/codex/hooks.json` using its stable mdkg
binary spelling and merges its four entries into `.codex/hooks.json`.
SessionStart and UserPromptSubmit call `hook start`, Stop calls `hook stop`,
and PreToolUse matches `apply_patch|Bash` (Bash so `git.protect` sees a
git push; an entry matching `apply_patch` alone, as 0.7.0 wrote it, is
still recognised as mdkg's) and calls `hook edit`, all with
`--harness codex`. A path containing spaces or quotes remains one executable
word. Keeping the command spelling stable avoids changing hook trust hashes
merely because a package upgrade moved its versioned executable.

Sync preserves the user's other hooks. Disable removes mdkg's entries and
keeps the canonical file; undo restores the user's previous bytes and removes
a canonical file created by that install. Doctor reports a missing or drifted
projection. These operations never write `config.toml` hook-trust entries.
Review the project and its individual hooks in Codex's `/hooks` interface.

Codex workers follow the [ordinary hook-trust policy](#codex-hook-trust) above:
automatic bypass is unconditionally withheld. The local mdkg-only project
predicate does not grant trust. The [launcher](../crates/mdkg-run/src/profile.rs)
and [launch/retry tests](../crates/mdkg-run/tests/turn.rs) cover that policy.

`agents up` turn reports include `codex_hook_trust` receipts with
an attempt number, typed decision, fixed reason and `preview` flag. Current
decisions are always `required`; `bypassed` is retained only for historical
receipts. Dry-run command arguments and receipts are previews, never
authority for a later launch. Text output labels previews and actual spawn
attempts separately; failure diagnostics retain each attempted launch's fixed
explanation. Hook contents and commands are never copied into these reasons.
Idle turns and other roles/harnesses have no such receipt. Interactive users
still review project and hook trust in Codex; mdkg writes no trust hashes.

Before the first turn, `mdkg agents prepare worker-1` creates or verifies the
worker's managed worktree and prints its canonical path. `--json` returns
`data.agent` and `data.cwd`. It uses the same configured worktree/branch names,
base selection and checks as `agents up`, records `work_base`, and starts no
turn, supervisor, login probe or model call. A later `agents up worker-1`
reuses that directory, including settings files placed there in advance. In
ref mode it reads the graph ref, as `agents up` does, so it runs from a
checkout with no `.mdkg` of its own.

Preparation runs outside agent turns, with one exception: from inside a live
launcher turn, that turn's own actor may prepare another agent whose
`reports_to` it is (the default is `orchestrator`), or any agent while it
holds `role:orchestrator`. An orchestrator can then prepare a worker it just
added, before the worker's first turn. The `mdkg` process must run under
the launcher of the turn its turn mark names, so a copied mark proves
nothing. The caller belongs to the nearest harness on its process ancestry
that the turn gate (below) named in a live-turn record and that is a direct
child of the launcher its turn mark names. That record's actor and mark must
be the caller's, so one `agents up` running several agents' turns tells them
apart. With no such harness on its ancestry (a turn from before the gate), a
launcher running another live turn at the same time can't say which turn the
caller serves, so the prepare is refused. Like the other turn checks, this
is an advisory observation of processes, not authentication. The agent's `env`, `policy.env`, `sandbox`
and `approvals` must be its committed definition's: a user or machine-local
setting that changes them refuses the prepare. The prepared worktree can't
be the calling turn's own (`run.cwd_outside`).
Any other call inside a turn returns `run.turn_active`, naming the rule that
refused it.

Preparation requires a configured worker with
`worktree` enabled, in a file definition or legacy inline settings. Unknown
agents return `run.unknown_agent`; saved-only agents, reviewers and `--cwd`
agents return `run.unsupported`. Existing legacy inline agents keep their
saved execution settings, as `agents up` does. Preparation does not infer
whether a saved-only directory was originally a managed worktree.

A local service that runs commands for its clients passes
`--as-caller-pid <pid>`; the pid is the proof. mdkg finds the live turn that
process runs in from the repository's live-turn records, by its ancestry
(the pid-bound harness of a live turn, or its launcher): that turn's agent
is the actor, its worktree is the folder, and each turn check walks the
client's ancestry, not the service's. A client in no turn is a session with
none, as a desktop session is, and its own working folder (read from the
process, as `/proc/<pid>/cwd` or its macOS equivalent) is the folder.
Nothing is read from the service's environment or the client's, and the
service's own folder is never used. Only `status`, `agents status`,
`holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward`
take the flag
(`usage.invalid_arguments` otherwise), and only from a program listed in
`coordination.trusted_callers` in your user config, or directly in a
folder listed there (`~/.config/mdkg/config.json`; `run.caller_untrusted`
otherwise). A client
that has exited, or whose turn (or, in no turn, working folder) can't be
read, is refused
(`run.caller_unreadable`). A service passes `--root` with the flag, because
a caller's working folder may hold no repository (a client a login service
started may run in `/`). See
[api.md](api.md#seams-for-software-around-mdkg).

Every harness starts through the turn gate, an internal step of the `mdkg`
binary. The launcher first writes the turn's live-turn record under
`.git/mdkg/hooks/turns/`; the gate adds its own pid, process group and start
time, then runs the harness in its place. A gate whose parent isn't the
launcher the record names, or that can't read its start time or write the
record, starts nothing, and the turn ends `not_started`. The checks that tell
whether a process is inside a turn read these records too: a harness whose
supervisor has died still counts as inside its turn while it runs, so a
process it started, even one that left its process group, can't make a
person's decision. Before an agent's next turn, its supervisor removes that
agent's records whose harness is gone. A record whose harness may still run
holds the turn, whether the supervisor took over the run lease or claimed it
fresh after it expired:

- If the harness runs with no launcher (orphaned), or its launcher still
  runs, no turn starts. One `run.harness_orphaned` fault goes to the agent's
  `reports_to`, naming the harness's pid. The supervisor checks again every
  2 seconds without starting a process (signal 0 to the harness, or its
  launcher's lock), and reads the process table every 30 seconds.
- At the turn's deadline (its start plus its timeout), the supervisor stops
  the orphan's process group as the runner would have: TERM, then KILL
  after a grace. It reads the process table before each signal, so it never
  signals a reused pid. A turn with no timeout runs until its harness ends,
  or until you stop it yourself.
- A record whose harness can't be shown running or gone (uncertain: it is
  from another machine, or its pid or group may have been reused) holds the
  turn the same way, with the same fault, and is never signalled. The
  supervisor reads it again every 30 seconds.

Once no record holds the turn, the fault is cleared and the turn starts. It
reads its mail afresh, so mail the orphan answered isn't answered twice.
`agents stop` ends the wait, and no turn starts; the next supervisor clears
the fault once that turn is gone. A one-shot turn (a manual pass, `agents up
<agent> --once`, or `run` outside a supervisor) doesn't wait and sends no
fault: it is refused at once with `run.harness_orphaned`, naming each held
turn's id, state and pid. `agents status --json` lists each such turn under
the agent's `harness_turns`, with its state (`live`, `orphaned` or
`uncertain`), the harness's pid and group, and its deadline. Orphaned and
uncertain turns carry the code and a warning.
