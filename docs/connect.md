# Connecting an agent

Claude Code, Codex and OpenCode are equal, first-class harnesses. Each
reaches mdkg through the CLI, or through `mdkg mcp`, a stdio MCP server
the harness starts.

## Projections

In the working tree, `mdkg init` writes only inside `.mdkg/` and enables
no projections. The `projections` list in `.mdkg/config.json` tells
`mdkg install` which integrations to write.

- `agents-md`: a short block in `AGENTS.md`;
- `mcp:claude`, `mcp:codex`, `mcp:opencode`: each one's MCP config;
- `skills:.agents/skills`, `skills:.claude/skills`: a mirror of
  `.mdkg/skills/`;
- `hooks:claude`, `hooks:codex`, `hooks:opencode`, `hooks:git`: the hooks
  canonical in `.mdkg/hooks/`, in each harness's own file. Hooks need
  `--hooks` or `--enable hooks:<name>` on their first install in each
  checkout.

From 0.7.5 through 0.7.7, a config missing `projections` still gets the legacy
defaults (every projection except hooks), and install warns with
`install.legacy_projections`. To keep the projections you use in future
releases, set the list explicitly with
`mdkg config set projections '["agents-md","mcp:claude"]'`, using your
own list. In checkout mode, once install has registered the graph
checkout (usually `.worktrees/graph`), run `config set` there or point
`--root` at it. After the graph commit settles on the main branch,
bring that commit into each existing linked checkout you want to refresh,
then rerun `mdkg install` there. In ref mode, run `config set` from the
code checkout to update the graph ref, then run `mdkg install` in the
checkout you want to refresh.

```sh
mdkg install --enable agents-md,mcp:claude,skills:.claude/skills
mdkg install --disable mcp:claude    # removes only mdkg's part
```

`mdkg install --undo` puts back every file install changed in this
checkout. In checkout mode that includes the projection list; in ref mode
the list lives on the graph ref, which other checkouts and later edits
share, so undo leaves it as it is and names the entries it left. A graph
migrated from 0.6 lists what it already had. The
[format](format-0.7.md#2-the-graph-and-its-config) lists what each
projection writes, and [running agents](agents.md) covers install's
binary choice, undo and its refusals.

Review hooks before enabling them: Claude Code and Codex have their own
trust controls; OpenCode executes project plugins without a trust prompt.

## By hand

Each harness starts `mdkg mcp` as a stdio server. Pass `--as <name>` in
the server command or set `MDKG_ACTOR` in its environment to give it an
explicit actor. You can also register that environment value with
`mdkg install --mcp-actor <name>`.

Without an explicit name, mdkg looks for a saved agent location, a
committed agent definition, or a worktree pattern that maps the server's
checkout to an actor. In an ordinary checkout with no such mapping, the
server has no actor. Tools such as `show`, `list`, `search` and `pack`
still answer. `next`, lease tools and mail tools such as `inbox` need an
actor. The server's `tools/list` gives the full tool list.

Message bodies are written by other agents, so mdkg labels them as
untrusted data in every result. For manual configs for all three
harnesses and the actor resolution order, see [MCP and actors](mcp-and-actors.md).

## Running agents with `agents up`

`mdkg agents up` starts Claude Code, Codex and OpenCode agents in their own
worktrees and in your own environment, waking them on mail. Workers own
their commits; the launcher never stages or commits their work. The
default mode is `auto`: Claude Code and Codex use their native automatic
approval modes, and OpenCode keeps your own permissions. Reviewers read
only, except for their own verdicts, findings and round completion in the
[review ledger](review-receipts.md). See the
[native settings and their tests](agents.md#native-execution-settings).

In checkout mode, commit the graph and enabled integrations through your
normal Git workflow first. From the main checkout, create the graph
worktree with `mdkg install`, then define the agents in that graph
checkout. Choose the harnesses you use:

```sh
mdkg install
mdkg --root .worktrees/graph agents add claude-worker --harness claude --role worker
mdkg --root .worktrees/graph agents add codex-worker --harness codex --role worker
mdkg --root .worktrees/graph agents add opencode-worker --harness opencode --role worker
mdkg --root .worktrees/graph agents up
```

If you selected ref mode with `install --setup` (see
[setups](git-graph.md#installing-a-setup)), run these commands from the
code checkout; no `.worktrees/graph` view is needed:

```sh
mdkg install
mdkg agents add claude-worker --harness claude --role worker
mdkg agents add codex-worker --harness codex --role worker
mdkg agents add opencode-worker --harness opencode --role worker
mdkg agents up
```

Definitions are committed `.mdkg/agents/<name>.json` files. `agents add`,
`agents edit` and `agents rm` commit their changes to the graph ref in ref
mode, or in the graph checkout in checkout mode, and report the commit.
Each command commits only the affected definition. Sessions and mail stay
local. The launcher reads definitions from committed graph authority. Keep
a checkout-mode graph current using the
[graph checkout guidance](agents.md#the-graph-checkout).
`mdkg init --branch-pattern` and `--worktree-pattern` set the
branch and worktree each agent gets (default `agent/{agent}` in
`.worktrees/{agent}`). Making the first worktree keeps `.worktrees/` out
of git: in checkout mode through the main checkout's `.gitignore`, in ref
mode through the clone's `.git/info/exclude`. Inspect layered settings
with `mdkg config show` and effective agent settings with
`mdkg agents status`. Named overrides apply to file-backed definitions; projections
remain project-only.

Supervisors retain progress when restarting the same unfinished invocation
and require explicit recovery for interrupted work. Headless turns produce
advisory receipts for the configured `reports_to` actor. See
[running agents](agents.md) for recovery, receipt limits and
configuration precedence, and [agent definitions](agent-definitions.md)
for the definition's fields. After upgrading mdkg, restart running
supervisors to load the new binary.

## Skills

`mdkg init` seeds two skills unless you pass `--graph-only`.
`mdkg-capability-advisor` matches your goal to built-in mdkg commands.
`mdkg-workflow` and the block that the `agents-md` projection adds to
AGENTS.md describe the steps every agent follows. mdkg is the system of
record, so each turn starts with `mdkg msg inbox` and `mdkg status`, every
edit is claimed first, questions and handoffs go through mdkg mail, and
work closes with `mdkg done`, not a harness's own task list or messaging.
A project's rules add to these steps. Use `mdkg skills add mdkg-workflow`
or `mdkg skills add mdkg-capability-advisor` to add a missing skill.
`mdkg doctor` says when the workflow skill or the block is out of date.

A skill is a folder in `.mdkg/skills/` holding a `SKILL.md`. Its
frontmatter needs a `name` and a `description`. mdkg also reads the
optional keys `tags`, `version`, `authors`, `links`, `invocation` and
`scripts`. Use `x-claude.<field>` for Claude Code's `.claude/skills`
mirror and `x-codex.<field>` or `x-opencode.<field>` for the shared
`.agents/skills` mirror. Mirrors write the field without the prefix,
turning underscores in the field name into hyphens.

mdkg translates hyphenated Agent Skills keys such as `my-team-key` and
reports `skill.key_translated`. It reads that example as
`x-claude.my_team_key`. With separate mirrors, it writes `my-team-key`
only in `.claude/skills`.

For other unrecognized ordinary keys such as `my_team_key`, mdkg warns
with `skill.key_ignored` and mirrors carry the keys as written. A
harness key with extra dots after its prefix also warns and is omitted
from the mirrors. Other `x-` extension keys are preserved as written
without that warning.

`mdkg skills validate` checks every skill and checks that the enabled
mirrors (`skills:.agents/skills` and `skills:.claude/skills`) match.
Edit the source in the graph's `.mdkg/skills/` folder. Refreshing
overwrites the mirrors.

- In **ref mode**, run `mdkg install` in each checkout to refresh its
  enabled mirrors from the graph ref. `mdkg skills sync` exits with
  `skill.ref_mode`.
- In **checkout mode**, run `mdkg skills sync` to refresh the mirrors.
  The primary checkout uses its own files on any branch, including
  uncommitted edits. In a linked worktree with the graph at its root,
  `skills sync`, `skills list` and `skills show` read the committed skills
  from the settlement branch (`mdkg.mainRef`, or `main`) only when the
  worktree has a commit, is off that branch and the branch contains
  `.mdkg/skills/`. Otherwise they use the worktree's own files.
  `skills validate` still checks the worktree's own files.

The [format](format-0.7.md#2-the-graph-and-its-config) describes how
mdkg generates a mirror from a skill.
