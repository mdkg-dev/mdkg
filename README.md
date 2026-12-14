# mdkg

Shared memory and traffic control for coding agents.

mdkg keeps your project's goals and decisions as Markdown in Git, and
lets Claude Code, Codex, OpenCode, Antigravity (`agy`) and the people
beside them see who is working on what, so two of them don't take the
same work.

Pre-1.0 · macOS and Linux · MIT

## What it keeps

| | Holds | Lives in |
|---|---|---|
| Knowledge | Goals, decisions, designs, rules, skills, task definitions and their final states | Markdown in `.mdkg/`, committed with your code. Tasks and other work stay on this machine by default; shared work commits them too |
| Coordination | Claims and leases, temporary statuses, mail, and a hash-linked log of every change | A SQLite store in the repository's git folder, never committed |

Nothing has to run in the background or be hosted: the `mdkg` CLI opens
the files and the store when a command needs them. `mdkg mcp` (an MCP
server your agent's harness starts) and `mdkg serve` (a local HTTP API)
are optional.

A claim takes a lease on a task, a file or a folder. Here Ada holds a
file, and Bob is refused:

```console
$ mdkg --as ada claim src/parser.rs
claimed src/parser.rs as ada until 2026-10-25T17:51:53Z (lease-1)
$ mdkg --as bob claim src/parser.rs
src/parser.rs: error coord.lease_held: src/parser.rs is held by another lease until 2026-10-25T17:51:53Z (lease-1)
  hint: pick other work, or wait for the lease to end
  holder: ada
```

Bob's claim exits with code 5. An ordinary lease lasts two hours by
default, and `mdkg renew` extends it. Paths the config shares can have
several holders, and a lease taken in an agent's session lasts until the
session releases it or ends. See
[claims and leases](docs/concepts.md#claims-and-leases).

## Install

```sh
brew install mdkg-dev/tap/mdkg
```

Or `npm install --global mdkg`, `cargo install mdkg --locked`,
`pipx install mdkg`, or the shell installer: [Install](docs/install.md)
lists them all, the platforms, checksums and FIDO2 keys on Linux. mdkg
needs Git 2.41 or later. Windows isn't supported yet; use WSL.

## Quick start

Start on the branch where completed work should land. If that branch is
named something other than `main`, set `git config mdkg.mainRef <branch-name>`.
In a Git repository with at least one commit and no `.mdkg/` yet, start
the graph once:

```sh
mdkg init --work local
git add -- .mdkg/
git commit -m "Start the mdkg graph" -- .mdkg/
```

Then make a task, claim it, do it and finish it. These lines are safe to
run again: `--request-id` makes a rerun find the same task.

```sh
printf '# Overview\n\nRun git --version.\n' |
  mdkg new task "Check the Git version" --status backlog --body-file - --request-id check-git
mdkg claim "Check the Git version"
git --version
mdkg done "Check the Git version"
mdkg show "Check the Git version"
```

In the working tree, `init` writes only inside `.mdkg/`, and `mdkg doctor`
checks the setup. `--body-file` gives the task its body (`-` reads it from
stdin); `claim` refuses a task whose body is still the template's
placeholders. The task stays on this machine, beside the store; `mdkg init
--work shared` commits work with the graph instead ([where work
lives](docs/concepts.md#where-work-lives-local-or-shared)). Commands take
an id, a unique prefix of one, or words from the title. The last command
shows the task `done`.

Prefer keeping the graph off your code branch? Set your name and email
in Git config (`committer.*` or `user.*`). In ref mode, `mdkg init --setup`,
`node save` and `skills add` use that identity for graph commits and ignore
inherited committer overrides. `new` and `done` need it only when they make
a graph commit. With `work.location: local` (the default for new graphs),
creating and finishing a task leaves the graph ref unchanged.

Graph commits by `context pin`, `context unpin`, `context prune`,
`context render` and a handover's checkpoint take `GIT_COMMITTER_NAME`
and `GIT_COMMITTER_EMAIL` first, each independently. Each unset field falls back to
`committer.*`, then `user.*`. `GIT_AUTHOR_*` and `EMAIL` don't select the
identity. If either field is still missing, mdkg refuses the commit
(`graph.identity_unset`).

In ref mode, `mdkg config set` uses the graph record writer. It requires
`committer.*` or `user.*` in Git config and ignores inherited identity
overrides.

In checkout mode, `mdkg config set` runs `git commit`, which needs a name
and email for both the author and the committer. Set `user.name` and
`user.email` in Git config for both, or supply `GIT_AUTHOR_NAME`,
`GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME` and `GIT_COMMITTER_EMAIL`.
The committer variables alone leave Git to find an author. Git may use
`EMAIL` or guess a missing address, but `user.useConfigOnly=true` disables
both fallbacks.

Start in ref mode with `mdkg init --setup personal|professional|local` (with
`--graph-remote <name>` for `professional`), or move an existing
checkout-mode graph with `mdkg install --setup personal|professional|local`
(a plain `mdkg install` keeps checkout mode). New graphs default to
`refs/heads/mdkg-sync`; existing `refs/heads/mdkg-graph` repositories
and explicit `mdkg.graph.ref` configurations remain supported
indefinitely; `mdkg graph migrate-ref` moves a graph from `mdkg-graph` to
`mdkg-sync`. In a fresh clone, `mdkg install --setup
local|personal|professional` adopts a local `mdkg-sync` first, otherwise
the one graph branch present (local branches, plus branches fetched from
the graph remote for `personal` and `professional`), and stops when a
local `mdkg-graph` sits beside an `mdkg-sync`; see
[Git and the graph ref](docs/git-graph.md#installing-a-setup).

`--json` on a command with a schema prints one envelope with stable
diagnostic codes (`mdkg schema` lists those commands); one that keeps
following, such as `agents events --follow`, prints one per page.

## Connect an agent

Claude Code, Codex and OpenCode are equals, with built-in MCP, hook and
skill projections; Antigravity (`agy`) connects through `AGENTS.md`, the
shared `.agents/skills` mirror, and the CLI or a hand-registered
`mdkg mcp` server. Enable the files your harness reads, one line per
harness:

```sh
mdkg install --enable agents-md,mcp:claude,skills:.claude/skills
mdkg install --enable agents-md,mcp:codex,skills:.agents/skills
mdkg install --enable agents-md,mcp:opencode,skills:.agents/skills
mdkg install --enable agents-md,skills:.agents/skills   # Antigravity (agy)
```

To set an explicit MCP actor identity, pass `--mcp-actor <name>` to
`mdkg install` to write `MDKG_ACTOR` into generated `mcp:claude`,
`mcp:codex` and `mcp:opencode` entries. For a hand-registered `mdkg mcp`
server (such as Antigravity `agy`), set `MDKG_ACTOR` in the server
environment or run `mdkg --as <name> mcp`.

`mdkg mcp` serves the graph, leases and mail. Its core tools include
`show`, `search`, `next`, `lease_claim`, `lease_release`, `inbox` and
`ack`; `tools/list` names the full set. Mail bodies come from other
agents, so mdkg labels them as untrusted data.
[Connecting an agent](docs/connect.md) has the by-hand configs, hooks and
skills, and `mdkg agents up` runs agents in their own worktrees, waking
them on mail ([running agents](docs/agents.md)).

## Common commands

| Area | Commands |
|---|---|
| Setup | `init`, `doctor`, `install` (`--setup`, `--mcp-actor`), `migrate`, `config show` |
| Read | `show`, `list`, `search`, `next`, `pack`, `orient`, `validate` (`--emit-baseline`) |
| Write | `new`, `update`, `done`, `goal`, `handover` |
| Coordinate | `claim`, `release`, `renew`, `holds`, `status` |
| Talk | `msg send`, `msg inbox`, `msg ack`, `channel` |
| Store & Peers | `store snapshot`, `store verify`, `store restore`, `machine join` |
| Agents | `mcp`, `agents add`, `agents up`, `agents status` |

`mdkg <command> --help` describes each one, and the
[command reference](docs/commands.md) has them all.

## Documentation

- [Concepts](docs/concepts.md): the two planes, ids and handles,
  coordination, agents and search.
- [Install](docs/install.md) and [connecting an agent](docs/connect.md).
- [Git and the graph ref](docs/git-graph.md): checkout mode, ref mode and
  setups.
- [Running agents](docs/agents.md).
- [Security and limits](docs/security.md), and [SECURITY.md](SECURITY.md)
  to report a vulnerability.
- [The file format](docs/format-0.7.md), frozen for 0.7.
- [Visual language](docs/DESIGN.md): how tools draw the graph, and its WCAG AA contrast contract.
- [Command reference](docs/commands.md), generated from `--help`.
- [Rust library](crates/mdkg-api/README.md) for calling the kernel in process.
- [Migrating from 0.6](docs/migrating-from-0.6.md): 0.7 replaces the
  TypeScript mdkg 0.6.x, and `mdkg migrate` moves a 0.6 graph to 0.7
  (the guide says which graphs can).
- [Changelog](CHANGELOG.md).

## Developing

```sh
cargo test --workspace
cargo run --quiet --locked -p mdkg-xtask -- check   # every gate CI runs
```

See [CONTRIBUTING.md](CONTRIBUTING.md). Releases are cut by
[docs/releasing.md](docs/releasing.md).

## License

MIT. See [LICENSE](LICENSE).
