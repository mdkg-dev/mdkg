# Command reference

Every command's `--help`, generated from the CLI itself by
`scripts/commands-doc.sh`; a test fails when this file is stale.
[Concepts](concepts.md) explains the ideas behind them.

Commands that support `--json` usually return one JSON envelope.
`msg watch --json` streams one bare API event per line, and
`agents up --json` streams one envelope per event line. `mcp`, the
`hooks` subcommands, `auth key`, `git-serve`, and `schema` have their
own output and take no `--json` flag.

Run `mdkg schema` to list the available schema names. Subcommands
use dotted names, for example `mdkg schema msg.send`.

## `mdkg`

```text
Shared memory and traffic control for coding agents

Usage: mdkg [OPTIONS] <COMMAND>

Commands:
  list       List nodes
  show       Show one node
  search     Search ids, titles, fields and bodies, best match first
  index      Rebuild the derived index, or show its state
  graph      Query the graph: refs, backrefs, the ready set, a goal's critical path
  scratch    Locate local scratch shared by the repository's worktrees
  main       Ask whether code main has commits or tasks, from its observation, and record the waves main took
  session    The graph's agent sessions and their turns
  queue      The graph's work queue: items the agent service's rules act on
  events     The graph's event log: wait for the first event for an agent, mailbox or channel after a cursor
  work       Change where work definitions live
  node       Edit and save node bodies in checkout and graph-ref mode
  config     Inspect configuration layers and their sources
  context    Show, pin and unpin the session context: the rulings and working practices in force
  pack       Build a markdown context pack around a node or a query, in a token budget
  handover   Publish checkpoints and mail the next orchestrator a dated start pack
  orient     Read the handover pack, or render current context and work
  refs       List the graph's refs into other graphs and, given a map of graph ids to repositories, check that each names a node there
  validate   Validate the graph
  new        Create a node
  done       Finish a work item: record its version and write `status: done`
  batch      Create and edit nodes from a batch (JSON), checked whole before anything is written, and recorded as one commit
  update     Set a temporary status (review or blocked), or clear it
  next       Show the next work item to pick up (the full record)
  goal       Show and change goals: current, next, activate, pause, done
  format     Report files whose frontmatter isn't canonical; `--write` fixes them
  retype     Change a node's type: its id and every ref to it (format 0.7)
  claim      Claim a node, file, folder, role or turn
  holds      Check whether you hold a lease covering a scope
  lease      Ask about leases others hold: request
  renew      Renew every active lease you hold
  release    Give up your lease without finishing; a lease that already ended is fine
  status     Show leases, the settlement queue and your unacked mail
  sync       Stack this worktree on unmerged versions it lacks
  abandon    Drop a changeset whose branch won't merge, and work built on it
  mcp        Serve the graph and leases to coding agents over stdio MCP
  entry      The ledger: entries on a node (findings, questions, decisions, issues, reviews, requirements) and its gate
  req        The requirements in a node's body, with their ledger states
  review     Review rounds: how many a node has, as the round cap counts them
  msg        Send and read messages: send, inbox, wait, ack, thread, import
  channel    Manage channels: create, join, leave, list
  agents     Manage definitions and run agents: add, edit, rm, up, status, resume
  auth       The API key fallback's helper: `auth key <provider>`
  hooks      What an agent harness's hooks run: one router (`hooks run`) for the mail notice, the stop reminders, the idle wake and the lease guards
  install    Set up Claude Code, Codex and OpenCode for this project
  store      List or restore copies of the coordinator store
  anchor     Write the record chain's head hash to an anchor file
  export     Export work state as a bundle anyone can verify
  verify     Verify a work bundle, or this repository's store, against an anchor
  guard      Check the repository's architecture rules against its baselines
  migrate    Bring a 0.6 graph onto format 0.7
  version    Show which build this is: version, commit, dirty tree, build date
  init       Start a graph here: config, setup README and the shipped skills
  doctor     Check this setup: build, PATH, git, config, graph, store, mirrors, MCP, agents, hooks
  skills     List, show, validate, add and sync skills in .mdkg/skills
  source     Pin sources and check the nodes that point at them
  schema     Print the JSON Schema of a command's output
  serve      Serve this graph over a Unix socket and optional loopback TCP
  machine    This machine: its harnesses and whether each is signed in (`machine show`). Enrolment commands aren't built yet
  git-serve  The receiving side of git between machines: the ssh forced command `authorized_keys` names for a machine's key, run by sshd as the repository owner
  help       Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

  -V, --version
          Print version

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

### `mdkg list`

```text
List nodes

Usage: mdkg list [OPTIONS]

Options:
      --ws <WS>
          Workspace alias (`all` means every workspace)

      --type <NODE_TYPE>
          Comma-separated node types; nodes of any of them match

      --status <STATUS>
          Comma-separated statuses; nodes with any of them match

      --tags <TAGS>
          Comma-separated tags

      --tags-mode <TAGS_MODE>
          Whether nodes need any or all of the tags

          [possible values: any, all]

      --fields <FIELDS>
          Comma-separated node fields, or `all` (default: id, type, title, status, priority, path)

      --json
          Print JSON

      --epic <EPIC>
          Only nodes in this epic (an id, id prefix or title fragment)

      --priority <PRIORITY>
          Only nodes with this priority

      --blocked
          Only blocked nodes

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg list --type task --status todo
  mdkg list --blocked --json
```

### `mdkg show`

```text
Show one node

Usage: mdkg show [OPTIONS] <ID>

Arguments:
  <ID>
          The node: a full id, a unique id prefix or a title fragment

Options:
      --ws <WS>
          Workspace hint

      --meta
          Omit the body

      --fields <FIELDS>
          Comma-separated node fields, or `all` (the default)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg show <id>
  mdkg show <id> --meta --json
```

### `mdkg search`

```text
Search ids, titles, fields and bodies, best match first

Usage: mdkg search [OPTIONS] <QUERY>...

Arguments:
  <QUERY>...
          Words; every word must match. Unquoted words are joined

Options:
      --ws <WS>
          Workspace alias (`all` means every workspace)

      --type <NODE_TYPE>
          Comma-separated node types; nodes of any of them match

      --status <STATUS>
          Comma-separated statuses; nodes with any of them match

      --tags <TAGS>
          Comma-separated tags

      --tags-mode <TAGS_MODE>
          Whether nodes need any or all of the tags

          [possible values: any, all]

      --fields <FIELDS>
          Comma-separated node fields, or `all` (default: id, type, title, status, priority, path)

      --json
          Print JSON

      --owners <OWNERS>
          Comma-separated owners; nodes with any of them match

      --limit <LIMIT>
          Maximum results (default 50)

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg search lease renew
  mdkg search lease renew --limit 10 --json
```

### `mdkg index`

```text
Rebuild the derived index, or show its state

Usage: mdkg index [OPTIONS] <COMMAND>

Commands:
  rebuild  Drop the derived index and build it again from the graph
  status   Bring the index up to date and say where it is and what it holds
  help     Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg index status
  mdkg index rebuild
```

#### `mdkg index rebuild`

```text
Drop the derived index and build it again from the graph

Usage: mdkg index rebuild [OPTIONS]

Options:
      --json
          Print JSON

      --verbose
          Also print how long it took, on stderr

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg index rebuild
  mdkg index rebuild --verbose
```

#### `mdkg index status`

```text
Bring the index up to date and say where it is and what it holds

Usage: mdkg index status [OPTIONS]

Options:
      --json
          Print JSON

      --verbose
          Also print how long it took, on stderr

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg index status
  mdkg index status --json
```

### `mdkg graph`

```text
Query the graph: refs, backrefs, the ready set, a goal's critical path

Usage: mdkg graph [OPTIONS] <COMMAND>

Commands:
  refs           List the nodes a node points at (its edge fields and refs)
  backrefs       List the nodes that point at a node
  ready          List work items ready to start: a ready status and nothing open blocking them, in the order `next` picks
  remote         Approve graph.remote's destination for graph pushes (a person, outside any agent turn)
  sync           Pull the graph ref from graph.remote and, once the destination is approved, push it: one explicit refspec for remoteRef, never a code branch. Unapproved, it neither pulls nor pushes, and says how to approve (`graph remote approve`). A person runs it, outside any agent turn; `agents up` pulls and pushes on its own timers
  conflicts      List the paths a graph sync merge took the remote's version of
  resolve        Settle sync conflicts: publish the local or the remote version of each path on the graph ref, in one commit, and clear their entries
  commit         Commit exactly the named graph files of the graph checkout, under the graph writer's lock (checkout mode). The checkout may hold tracked changes only to those files; untracked files are left alone. A file that's gone is committed as deleted
  sync-checkout  Keep main and the graph checkout's branch on one line of history (checkout mode): fast-forward whichever is behind. When they've diverged and no file changed on both sides, merge main into the graph branch and fast-forward main to the merge. Never forces; a file changed on both sides refuses and changes nothing
  migrate-ref    Migrate the local graph branch ref (default: `refs/heads/mdkg-sync`) with a durable crash-replay journal. Never mutates remotes
  critical-path  Show the longest chain of unfinished work a goal waits on
  changed-paths  List the paths a commit range changes, as `git diff --name-only --no-renames <base> <head>` does, sorted, read with no git process. Each commit is a full id or a full ref name (refs/...); anything else is refused. A repository with replace refs or grafts, or a shallow clone, is refused too
  help           Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph ready --limit 5
  mdkg graph backrefs <id>
  mdkg graph critical-path <goal-id>
```

#### `mdkg graph refs`

```text
List the nodes a node points at (its edge fields and refs)

Usage: mdkg graph refs [OPTIONS] <NODE>

Arguments:
  <NODE>
          A full id, a unique id prefix or a title fragment

Options:
      --ws <WS>
          Workspace hint

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph refs <id>
  mdkg graph refs <id> --json
```

#### `mdkg graph backrefs`

```text
List the nodes that point at a node

Usage: mdkg graph backrefs [OPTIONS] <NODE>

Arguments:
  <NODE>
          A full id, a unique id prefix or a title fragment

Options:
      --ws <WS>
          Workspace hint

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph backrefs <id>
```

#### `mdkg graph ready`

```text
List work items ready to start: a ready status and nothing open blocking them, in the order `next` picks

Usage: mdkg graph ready [OPTIONS]

Options:
      --limit <LIMIT>
          At most this many (default: all)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph ready
  mdkg graph ready --limit 5 --json
```

#### `mdkg graph remote`

```text
Approve graph.remote's destination for graph pushes (a person, outside any agent turn)

Usage: mdkg graph remote [OPTIONS] <COMMAND>

Commands:
  approve  Approve graph.remote's destination, so graph pushes may go there. Shows the remote, its remoteRef and its effective fetch and push destinations, and pins them in <git common dir>/mdkg/graph/remote.json. Only a person runs it, outside any agent turn; configuration alone never pushes. Run it again after changing the remote's URL or remoteRef
  help     Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg graph remote approve`

```text
Approve graph.remote's destination, so graph pushes may go there. Shows the remote, its remoteRef and its effective fetch and push destinations, and pins them in <git common dir>/mdkg/graph/remote.json. Only a person runs it, outside any agent turn; configuration alone never pushes. Run it again after changing the remote's URL or remoteRef

Usage: mdkg graph remote approve [OPTIONS]

Options:
      --dry-run
          Show what would be pinned; pin nothing

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph remote approve
  mdkg graph remote approve --dry-run --json
```

#### `mdkg graph sync`

```text
Pull the graph ref from graph.remote and, once the destination is approved, push it: one explicit refspec for remoteRef, never a code branch. Unapproved, it neither pulls nor pushes, and says how to approve (`graph remote approve`). A person runs it, outside any agent turn; `agents up` pulls and pushes on its own timers

Usage: mdkg graph sync [OPTIONS]

Options:
      --no-push
          Pull only

      --accept-rewrite
          Accept a remote graph ref that was rewritten (it no longer descends from the tip this clone last accepted)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph sync
  mdkg graph sync --no-push --json
  mdkg graph sync --accept-rewrite
```

#### `mdkg graph conflicts`

```text
List the paths a graph sync merge took the remote's version of

Usage: mdkg graph conflicts [OPTIONS]

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph conflicts
  mdkg graph conflicts --json
```

#### `mdkg graph resolve`

```text
Settle sync conflicts: publish the local or the remote version of each path on the graph ref, in one commit, and clear their entries

Usage: mdkg graph resolve [OPTIONS] --take <TAKE> <PATHS>...

Arguments:
  <PATHS>...
          The conflicted paths, as `graph conflicts` lists them. Paths of one change (a rename's old and new path) settle together

Options:
      --take <TAKE>
          Which version to keep

          [possible values: local, remote]

      --merge <MERGE>
          The merge commit whose conflicts to settle (at least 7 hex digits), as `graph conflicts` lists it. Needed when a path has more than one open conflict

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph resolve .mdkg/work/fix-login.md --take local
  mdkg graph resolve .mdkg/work/old.md .mdkg/work/new.md --take local
```

#### `mdkg graph commit`

```text
Commit exactly the named graph files of the graph checkout, under the graph writer's lock (checkout mode). The checkout may hold tracked changes only to those files; untracked files are left alone. A file that's gone is committed as deleted

Usage: mdkg graph commit [OPTIONS] --message <MESSAGE> <PATHS>...

Arguments:
  <PATHS>...
          The files, relative to the graph checkout, each under `.mdkg/`

Options:
  -m, --message <MESSAGE>
          The commit message

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph commit .mdkg/work/fix-login.md -m "graph: fix-login notes"
  mdkg graph commit .mdkg/agents/reviewer.json .mdkg/work/old.md -m "graph: tidy" --json
```

#### `mdkg graph sync-checkout`

```text
Keep main and the graph checkout's branch on one line of history (checkout mode): fast-forward whichever is behind. When they've diverged and no file changed on both sides, merge main into the graph branch and fast-forward main to the merge. Never forces; a file changed on both sides refuses and changes nothing

Usage: mdkg graph sync-checkout [OPTIONS]

Options:
      --only-mdkg
          Move main only by files under `.mdkg/`: when main would gain any other file, refuse, naming them, and change nothing

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph sync-checkout
  mdkg graph sync-checkout --only-mdkg --json
```

#### `mdkg graph migrate-ref`

```text
Migrate the local graph branch ref (default: `refs/heads/mdkg-sync`) with a durable crash-replay journal. Never mutates remotes

Usage: mdkg graph migrate-ref [OPTIONS]

Options:
      --to <TO>
          Target full branch ref under `refs/heads/` (default: `refs/heads/mdkg-sync`)

      --dry-run
          Show the migration plan without creating files or changing Git refs/config

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph migrate-ref --dry-run
  mdkg graph migrate-ref
  mdkg graph migrate-ref --to refs/heads/mdkg-sync --json
```

#### `mdkg graph critical-path`

```text
Show the longest chain of unfinished work a goal waits on

Usage: mdkg graph critical-path [OPTIONS] [GOAL]

Arguments:
  [GOAL]
          The goal (default: the active goal)

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph critical-path
  mdkg graph critical-path <goal-id>
```

#### `mdkg graph changed-paths`

```text
List the paths a commit range changes, as `git diff --name-only --no-renames <base> <head>` does, sorted, read with no git process. Each commit is a full id or a full ref name (refs/...); anything else is refused. A repository with replace refs or grafts, or a shallow clone, is refused too

Usage: mdkg graph changed-paths [OPTIONS] <BASE> <HEAD>

Arguments:
  <BASE>
          The range's start: a full commit id or a full ref name

  <HEAD>
          The range's end: a full commit id or a full ref name

Options:
      --three-dot
          Compare head with the merge base of the two (`base...head`)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg graph changed-paths refs/heads/main refs/heads/topic --three-dot
  mdkg graph changed-paths <full-commit-id> <full-commit-id> --json
```

### `mdkg scratch`

```text
Locate local scratch shared by the repository's worktrees

Usage: mdkg scratch [OPTIONS] <COMMAND>

Commands:
  path  Print the actor's local scratch path, without creating it
  help  Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg scratch path
  mdkg scratch path --shared
```

#### `mdkg scratch path`

```text
Print the actor's local scratch path, without creating it

Usage: mdkg scratch path [OPTIONS]

Options:
      --shared
          The repository-wide shared folder instead of the actor's folder

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg scratch path
  mdkg scratch path --shared --json
```

### `mdkg main`

```text
Ask whether code main has commits or tasks, from its observation, and record the waves main took

Usage: mdkg main [OPTIONS] <COMMAND>

Commands:
  observe   Record where the code base ref is now: its new commits and the nodes their `Task:` trailers name
  contains  Whether code main has these commits, or commits whose `Task:` trailers name these nodes, from its last observation
  wave      Record a wave's receipt, as a coordinator: the main commit it started from and the head main took. The close gate covers a commit naming a wave only when its receipt holds it
  receipt   Read a wave's receipt back by its name, writing nothing: its base, head, listed commits and record, or that none is recorded
  help      Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg main observe
  mdkg main contains --commit <full-sha>
  mdkg main wave <wave> --base <full-sha> --head <full-sha>
```

#### `mdkg main observe`

```text
Record where the code base ref is now: its new commits and the nodes their `Task:` trailers name

Usage: mdkg main observe [OPTIONS]

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg main observe
  mdkg main observe --json
```

#### `mdkg main contains`

```text
Whether code main has these commits, or commits whose `Task:` trailers name these nodes, from its last observation

Usage: mdkg main contains [OPTIONS]

Options:
      --commit <SHA>
          A full commit id (repeatable)

      --task <ID>
          A node id named by `Task:` trailers (repeatable)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg main contains --commit <full-sha>
  mdkg main contains --task task-<uuid> --json
```

#### `mdkg main wave`

```text
Record a wave's receipt, as a coordinator: the main commit it started from and the head main took. The close gate covers a commit naming a wave only when its receipt holds it

Usage: mdkg main wave [OPTIONS] --base <SHA> --head <SHA> <WAVE>

Arguments:
  <WAVE>
          The wave's name (`integrate/wave-<name>`, its `Wave:` lines)

Options:
      --base <SHA>
          The main commit the wave started from

      --head <SHA>
          The head main took from the wave

      --commit <SHA>
          A commit the wave made off its head's first-parent line, such as a fix on a lane branch (repeatable)

      --dry-run
          Report the proposed receipt or refusal without writing

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg main wave 076b65 --base <full-sha> --head <full-sha> --as orchestrator
  mdkg main wave 076b65 --base <full-sha> --head <full-sha> --commit <full-sha> --json
```

#### `mdkg main receipt`

```text
Read a wave's receipt back by its name, writing nothing: its base, head, listed commits and record, or that none is recorded

Usage: mdkg main receipt [OPTIONS] <WAVE>

Arguments:
  <WAVE>
          The wave's name, exactly as its receipt was recorded

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg main receipt 076b65
  mdkg main receipt 076b65 --read-only --json
```

### `mdkg session`

```text
The graph's agent sessions and their turns

Usage: mdkg session [OPTIONS] <COMMAND>

Commands:
  list                    List the graph's agent sessions
  show                    Show one session and every turn it ran
  turns                   One page of a session's turns, oldest first, and the cursor to read on from. Each turn is as the read found it: one paged while running doesn't come again when it ends (`session events` gives its end; `session show` reads it whole)
  events                  One page of a session's transitions, oldest first, as the event stream names them, and the cursor to read on from
  boot                    Start a new service incarnation: the agent service's first write. Managed sessions older incarnations left with a process are interrupted; external ones are left alone
  clear-boot-disposition  Clear a session's pending durable boot disposition under the current incarnation
  open                    Open a session in `planned` (the same key opens the same session)
  transition              Move a session, as the transition table allows
  touch                   Note that a running turn gave output (written at most once a minute), and renew the leases of the queue claims its session holds. An external session that isn't running only renews, with no --turn
  help                    Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg session list --live
  mdkg session show <session-id>
```

#### `mdkg session list`

```text
List the graph's agent sessions

Usage: mdkg session list [OPTIONS]

Options:
      --state <STATE>
          Only sessions in these states (comma-separated)

      --live
          Only sessions not done or closed

      --task <ID>
          Only sessions assigned this node

      --type <TYPE>
          Only sessions of this type

      --boot-dispositions
          Only sessions with a pending durable boot disposition

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg session list
  mdkg session list --live --json
  mdkg session list --state running,starting --task task-<uuid>
```

#### `mdkg session show`

```text
Show one session and every turn it ran

Usage: mdkg session show [OPTIONS] <SESSION>

Arguments:
  <SESSION>
          The session's id

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg session show <session-id> --json
```

#### `mdkg session turns`

```text
One page of a session's turns, oldest first, and the cursor to read on from. Each turn is as the read found it: one paged while running doesn't come again when it ends (`session events` gives its end; `session show` reads it whole)

Usage: mdkg session turns [OPTIONS] <SESSION>

Arguments:
  <SESSION>
          The session's id

Options:
      --after <CURSOR>
          Read on just after this cursor: the last page's `cursor`

      --limit <N>
          At most this many (1 to 1000; 100 by default)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg session turns <session-id> --json
  mdkg session turns <session-id> --after <cursor> --limit 50 --json
```

#### `mdkg session events`

```text
One page of a session's transitions, oldest first, as the event stream names them, and the cursor to read on from

Usage: mdkg session events [OPTIONS] <SESSION>

Arguments:
  <SESSION>
          The session's id

Options:
      --after <CURSOR>
          Read on just after this cursor: the last page's `cursor`

      --limit <N>
          At most this many (1 to 1000; 100 by default)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg session events <session-id> --json
  mdkg session events <session-id> --after <cursor> --limit 50 --json
```

#### `mdkg session boot`

```text
Start a new service incarnation: the agent service's first write. Managed sessions older incarnations left with a process are interrupted; external ones are left alone

Usage: mdkg session boot [OPTIONS] --boot-id <ID>

Options:
      --boot-id <ID>
          The machine's boot id

      --pid <PID>
          The service's process id

      --dispositions-file <PATH>
          Path to a JSON array of boot dispositions (`-` for stdin), persisted atomically in this boot transaction

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg session boot --boot-id <id> --pid 4242 --json
```

#### `mdkg session clear-boot-disposition`

```text
Clear a session's pending durable boot disposition under the current incarnation

Usage: mdkg session clear-boot-disposition [OPTIONS] <SESSION>

Arguments:
  <SESSION>
          The session's id

Options:
      --incarnation <N>
          The incarnation `session boot` returned

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg session clear-boot-disposition <session-id> --incarnation 3 --json
```

#### `mdkg session open`

```text
Open a session in `planned` (the same key opens the same session)

Usage: mdkg session open [OPTIONS] --key <KEY> --type <TYPE>

Options:
      --incarnation <N>
          The incarnation `session boot` returned (managed sessions only)

      --key <KEY>
          The caller's idempotency key

      --type <TYPE>
          The session's type

      --owner <OWNER>
          Who runs its processes: managed (the default) or external (an attached session, left alone by `session boot`)

      --flow <FLOW>


      --task <ID>
          The node the session is assigned

      --reports-to <SESSION>
          The session this one reports to

      --harness <HARNESS>


      --model <MODEL>


      --effort <EFFORT>


      --harness-session <ID>


      --cwd <PATH>


      --branch <BRANCH>


      --head <SHA>


      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg session open --incarnation 3 --key <key> --type worker --task task-<uuid> --json
  mdkg session open --owner external --key <key> --type worker --harness claude --json
```

#### `mdkg session transition`

```text
Move a session, as the transition table allows

Usage: mdkg session transition [OPTIONS] --to <STATE> <SESSION>

Arguments:
  <SESSION>
          The session's id

Options:
      --to <STATE>
          The state to move to

      --incarnation <N>
          The incarnation `session boot` returned (managed sessions only)

      --reason <REASON>


      --wait-on <TEXT>
          What a waiting session waits on

      --key <KEY>
          The launch key, for `starting`

      --turn <N>
          The open turn, for `running`

      --pid <PID>


      --pid-start <TIME>


      --boot-id <ID>


      --exit <EXIT>
          How the open turn ended, for a move that ends it

      --harness-session <ID>


      --harness-session-reason <REASON>
          Why the harness session was replaced or cleared

      --clear-harness-session
          Clear the harness session, with --harness-session-reason; leaving --harness-session out keeps the old one

      --cwd <PATH>


      --branch <BRANCH>


      --head <SHA>


      --clear-boot-disposition
          Clear any pending durable boot disposition in the same transaction

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg session transition <session-id> --to starting --key <launch-key> --incarnation 3
  mdkg session transition <session-id> --to running --turn 1 --pid 4242 --pid-start <t> --boot-id <id> --incarnation 3
  mdkg session transition <session-id> --to waiting --reason review --exit handoff --incarnation 3
```

#### `mdkg session touch`

```text
Note that a running turn gave output (written at most once a minute), and renew the leases of the queue claims its session holds. An external session that isn't running only renews, with no --turn

Usage: mdkg session touch [OPTIONS] <SESSION>

Arguments:
  <SESSION>
          The session's id

Options:
      --turn <N>


      --incarnation <N>


      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg session touch <session-id> --turn 2 --incarnation 3
  mdkg session touch <session-id>
```

### `mdkg queue`

```text
The graph's work queue: items the agent service's rules act on

Usage: mdkg queue [OPTIONS] <COMMAND>

Commands:
  list      List the graph's queue items
  show      Show one queue item
  summary   Each agent's claimable and in-flight work
  due       Earliest-due claimable item matching optional handlers and deadline window
  enqueue   Enqueue an item (the same key names the same item)
  claim     Claim open items, highest first
  complete  Complete a claimed item: only its holder may
  cancel    Cancel an open or claimed item: a claimed one by its holder, a person or the service that booted the newest incarnation
  help      Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg queue summary
  mdkg queue list --pending
```

#### `mdkg queue list`

```text
List the graph's queue items

Usage: mdkg queue list [OPTIONS]

Options:
      --state <STATE>
          Only items in these states (comma-separated): open, claimed, done, cancelled

      --pending
          Only open or claimed items

      --agent <AGENT>
          Only items for this agent

      --class <CLASS>


      --handler <HANDLER>


      --kind <KIND>


      --subject <SUBJECT>
          Only items about this subject

      --limit <N>
          How many at most (1 to 1000; 100 by default)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg queue list --pending
  mdkg queue list --state open --agent <agent> --json
  mdkg queue list --subject task-<uuid> --limit 20
```

#### `mdkg queue show`

```text
Show one queue item

Usage: mdkg queue show [OPTIONS] <ITEM>

Arguments:
  <ITEM>
          The item's id

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg queue show <item-id> --json
```

#### `mdkg queue summary`

```text
Each agent's claimable and in-flight work

Usage: mdkg queue summary [OPTIONS]

Options:
      --agent <AGENT>
          Only this agent

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg queue summary
  mdkg queue summary --agent <agent> --json
```

#### `mdkg queue due`

```text
Earliest-due claimable item matching optional handlers and deadline window

Usage: mdkg queue due [OPTIONS]

Options:
      --handler <HANDLER>
          Only items handled by these handlers (comma-separated)

      --due <STATE>
          Deadline window relative to now: any (default), ready (<= now), or future (> now)

      --after-ms <MS>
          Only items with deadline_ms > MS

      --until-ms <MS>
          Only items with deadline_ms <= MS

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg queue due --json
  mdkg queue due --handler turn-resume --due future --json
```

#### `mdkg queue enqueue`

```text
Enqueue an item (the same key names the same item)

Usage: mdkg queue enqueue [OPTIONS] --key <KEY> --kind <KIND> --class <CLASS> --subject <SUBJECT> --handler <HANDLER>

Options:
      --incarnation <N>
          The incarnation `session boot` returned

      --key <KEY>
          The caller's idempotency key

      --kind <KIND>
          What happened, a token the caller's rules name

      --class <CLASS>
          The class the caller orders and coalesces by

      --priority <N>
          0 (highest) to 9; 2 by default

      --subject <SUBJECT>
          What the item is about: a node, session or message id

      --handler <HANDLER>
          What acts on it, a token the caller names

      --agent <AGENT>
          The agent whose pending work it is

      --deadline-ms <MS>
          When it is due, in milliseconds since the epoch

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg queue enqueue --incarnation 3 --key <key> --kind review_requested --class review --subject task-<uuid> --handler rule --agent <agent>
```

#### `mdkg queue claim`

```text
Claim open items, highest first

Usage: mdkg queue claim [OPTIONS] --by <BY>

Options:
      --incarnation <N>
          The incarnation `session boot` returned (not for an external session's claim)

      --by <BY>
          Who claims: the claim's holder when it names no session

      --session <ID>
          The session the claim is for, and so its holder

      --lease-ms <MS>
          An external session's lease, in milliseconds; the graph's lease time by default. `session touch` renews it

      --item <ID>
          One item by id

      --agent <AGENT>


      --class <CLASS>


      --handler <HANDLER>


      --kind <KIND>


      --limit <N>
          How many at most (1 to 100; 1 by default)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg queue claim --incarnation 3 --by <holder> --limit 10 --json
  mdkg queue claim --incarnation 3 --by <holder> --item <item-id>
  mdkg queue claim --session <session-id> --by <agent> --lease-ms 600000 --json
```

#### `mdkg queue complete`

```text
Complete a claimed item: only its holder may

Usage: mdkg queue complete [OPTIONS] <ITEM>

Arguments:
  <ITEM>
          The item's id

Options:
      --incarnation <N>
          The incarnation `session boot` returned (not for an external session)

      --by <BY>
          Who completes it: a claim made for no session is its `by`'s (the actor by default)

      --session <ID>
          The session completing it: a session's claim is its own

      --reason <REASON>
          A short lowercase token saying why

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg queue complete <item-id> --incarnation 3 --by <holder> --reason routed
  mdkg queue complete <item-id> --session <session-id>
```

#### `mdkg queue cancel`

```text
Cancel an open or claimed item: a claimed one by its holder, a person or the service that booted the newest incarnation

Usage: mdkg queue cancel [OPTIONS] <ITEM>

Arguments:
  <ITEM>
          The item's id

Options:
      --incarnation <N>
          The incarnation `session boot` returned (not for an external session)

      --by <BY>
          Who cancels it: a claim made for no session is its `by`'s (the actor by default)

      --session <ID>
          The session cancelling it: a session's claim is its own

      --reason <REASON>
          A short lowercase token saying why

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg queue cancel <item-id> --incarnation 3 --reason superseded
  mdkg queue cancel <item-id> --session <session-id>
```

### `mdkg events`

```text
The graph's event log: wait for the first event for an agent, mailbox or channel after a cursor

Usage: mdkg events [OPTIONS] <COMMAND>

Commands:
  wait  Wait for the first event after a cursor that the selection takes (queue items, mail, review rounds); none at the timeout
  help  Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg events wait --agent <agent> --after <cursor>
```

#### `mdkg events wait`

```text
Wait for the first event after a cursor that the selection takes (queue items, mail, review rounds); none at the timeout

Usage: mdkg events wait [OPTIONS]

Options:
      --after <CURSOR>
          Wait just after this opaque event cursor (an answer's `cursor`; `start` for the whole history). Without it, only events written after the wait opens count

      --types <TYPES>
          Event types, repeated or comma-separated; a trailing `*` matches a prefix

      --channel <NAME>
          Events of these channels, including messages posted to them (repeatable)

      --mailbox <NAME>
          Events for messages delivered to this mailbox

      --agent <NAME>
          Events for this agent: queue items for it or claimed by it, review rounds it reviews or requested, and its mail

      --queue
          Select only changes to this graph's work queue

      --timeout <SECONDS>
          Give up after this many seconds and answer no event (600 by default, and at most)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg events wait --agent <agent> --after <cursor> --json
  mdkg events wait --agent <agent> --types 'mdkg.queue.*' --timeout 60
  mdkg events wait --mailbox <mailbox> --types mdkg.message.sent --json
```

### `mdkg work`

```text
Change where work definitions live

Usage: mdkg work [OPTIONS] <COMMAND>

Commands:
  localize  Move work definitions beside the store, preserving their ids
  help      Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg work localize`

```text
Move work definitions beside the store, preserving their ids

Usage: mdkg work localize [OPTIONS] <--dry-run|--apply <PLAN_HASH>>

Options:
      --dry-run
          Check references and print the conversion plan without writing

      --apply <PLAN_HASH>
          Apply the exact plan from --dry-run; repeat to finish an interruption

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg work localize --dry-run
  mdkg work localize --apply sha256:<plan-hash>
```

### `mdkg node`

```text
Edit and save node bodies in checkout and graph-ref mode

Usage: mdkg node [OPTIONS] <COMMAND>

Commands:
  edit  Take the node's lease and write an editable copy outside `.git`: `--dir`, else `<worktree>/.mdkg-edit/<graph path>`. An unsaved copy is kept, never overwritten
  save  Publish the edited copy under the node's lease (on a graph kept as the checkout's files, replace the node's file); refused as stale when the graph changed the node since `node edit`
  help  Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg node edit <id>
  mdkg node save <id>
```

#### `mdkg node edit`

```text
Take the node's lease and write an editable copy outside `.git`: `--dir`, else `<worktree>/.mdkg-edit/<graph path>`. An unsaved copy is kept, never overwritten

Usage: mdkg node edit [OPTIONS] <ID>

Arguments:
  <ID>
          The node: an id, a legacy id, a unique prefix or a title

Options:
      --dir <FOLDER>
          The folder to put the copy under. A missing one inside the checkout is made; one anywhere else must exist already

      --discard
          Start over from the graph's bytes, replacing an unsaved copy

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg node save`

```text
Publish the edited copy under the node's lease (on a graph kept as the checkout's files, replace the node's file); refused as stale when the graph changed the node since `node edit`

Usage: mdkg node save [OPTIONS] <ID>

Arguments:
  <ID>
          The node: an id, a legacy id, a unique prefix or a title

Options:
      --dir <FOLDER>
          The folder `node edit --dir` put the copy under

      --stdin
          Read the node's new content from stdin instead of the copy

      --preimage <BLOB>
          With `--stdin`: the graph blob the content was based on (as `node edit` printed it); else the record of your `node edit`

      --request-id <ID>
          A retry passes the same id and gets the original receipt (one is minted otherwise, and printed)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

### `mdkg config`

```text
Inspect configuration layers and their sources

Usage: mdkg config [OPTIONS] <COMMAND>

Commands:
  show      Show merged settings and each value's source, without changing files
  metadata  Show what the settings describe, never their values: the graph id, format version, workspace and subgraph aliases, agent names with the layers that define them, and where each layer was read from
  set       Change one key of the committed project config: in ref mode a commit on the graph ref, in checkout mode a commit of `.mdkg/config.json` where the committed config is read
  unset     Remove one key from the committed project config, so its default applies; committed as `config set` commits
  help      Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg config show`

```text
Show merged settings and each value's source, without changing files

Usage: mdkg config show [OPTIONS]

Options:
      --effective
          Show the effective view (also the default without this flag)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg config show
  mdkg config show --effective --json
```

#### `mdkg config metadata`

```text
Show what the settings describe, never their values: the graph id, format version, workspace and subgraph aliases, agent names with the layers that define them, and where each layer was read from.

Reads what `config show` reads, without changing files or opening the coordinator for writing. A name that looks like a credential is shown as `[redacted key <n>]`.

Usage: mdkg config metadata [OPTIONS]

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg config metadata
  mdkg config metadata --json
```

#### `mdkg config set`

```text
Change one key of the committed project config: in ref mode a commit on the graph ref, in checkout mode a commit of `.mdkg/config.json` where the committed config is read.

The value is JSON (a bare word is taken as a string). The key must be one this build knows, and the changed config must pass the rules `doctor` and `validate` apply, or nothing changes.

Usage: mdkg config set [OPTIONS] <KEY> <VALUE>

Arguments:
  <KEY>
          A dotted path (`coordination.messages.ack_grace_days`) or a JSON pointer (`/coordination/messages/ack_grace_days`)

  <VALUE>
          The new value, as JSON (a negative number is a value, not a flag)

Options:
      --dry-run
          Show the change, without claiming, writing or committing

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg config set coordination.messages.ack_grace_days 0
  mdkg config set coordination.leases.default '"shared"' --dry-run
  mdkg config set /coordination/messages/retention '"durable"' --json
```

#### `mdkg config unset`

```text
Remove one key from the committed project config, so its default applies; committed as `config set` commits

Usage: mdkg config unset [OPTIONS] <KEY>

Arguments:
  <KEY>
          A dotted path or a JSON pointer

Options:
      --dry-run
          Show the change, without claiming, writing or committing

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg config unset coordination.messages.ack_grace_days
  mdkg config unset coordination.messages.ack_grace_days --dry-run --json
```

### `mdkg context`

```text
Show, pin and unpin the session context: the rulings and working practices in force

Usage: mdkg context [OPTIONS] <COMMAND>

Commands:
  show    Show the session context: the rulings and working practices in force, as AGENTS.md's session-context block holds them
  pin     Pin a committed node of this graph into the session context, with exactly one lifetime
  unpin   Remove a pin from the session context, and rewrite AGENTS.md's block
  prune   Remove expired, accepted-superseded, and missing pins and refresh context files
  render  Render global pins in AGENTS.md and commit scoped files in .mdkg/context
  help    Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg context show
  mdkg context pin <id> --by human:alice --permanent
```

#### `mdkg context show`

```text
Show the session context: the rulings and working practices in force, as AGENTS.md's session-context block holds them.

The pins are the project config's `context.session`, in order; a config without it shows nothing. Reads the graph's files only.

Usage: mdkg context show [OPTIONS]

Options:
      --scope <SCOPE>
          Include global pins and pins matching these scopes (repeatable or comma-separated)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg context show
  mdkg context show --read-only --json
```

#### `mdkg context pin`

```text
Pin a committed node of this graph into the session context, with exactly one lifetime.

Committed as `config set` commits the config; AGENTS.md's session-context block is rewritten. A pin by a person stands as their ruling: their coordinator records it, outside every agent's turn, with their words (--ruling). A pin with no lifetime, a past --until, a node of another graph or not committed, a stale node, or one that takes the render over its size limit is refused, and nothing is written.

Usage: mdkg context pin [OPTIONS] --by <BY> <ID>

Arguments:
  <ID>
          The node's id (or a unique id prefix)

Options:
      --scope <SCOPE>
          Visibility: global (default), orchestrator, repo:<name>, tag:<tag>, or task:<id>

      --priority <PRIORITY>
          Render safety pins before normal pins (safety requires human ruling authority)

          [possible values: safety, normal]

      --by <BY>
          Who pins it: a person (`human:<name>`) or an agent

      --until <UNTIL>
          The last day it's in force (YYYY-MM-DD, UTC)

      --permanent
          In force until it's unpinned

      --ruling <RULING>
          With --by human:<name>: their words, as they gave them

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg context pin <id> --by human:alice --permanent --ruling "<their words>"
  mdkg context pin <id> --by orchestrator --until 2026-11-25
```

#### `mdkg context unpin`

```text
Remove a pin from the session context, and rewrite AGENTS.md's block.

A pin by a person is their ruling: their coordinator removes it, outside every agent's turn, with their words (--ruling).

Usage: mdkg context unpin [OPTIONS] <ID>

Arguments:
  <ID>
          The pinned node's id (or a prefix only one pin's id has)

Options:
      --ruling <RULING>
          For a pin by a person: their words, as they gave them

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg context unpin <id>
  mdkg context unpin <id> --ruling "<their words>"
```

#### `mdkg context prune`

```text
Remove expired, accepted-superseded, and missing pins and refresh context files.

Honors ruling authority on `human:*` pins: without `--ruling` from a coordinator outside turns, prunable `human:*` pins are skipped with a `context.not_ruled` warning.

Usage: mdkg context prune [OPTIONS]

Options:
      --ruling <RULING>
          For pruning `human:*` ruling pins: their words, recorded by a coordinator outside turns

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg context prune
  mdkg context prune --ruling "<their words>"
```

#### `mdkg context render`

```text
Render global pins in AGENTS.md and commit scoped files in .mdkg/context.

Writes only between the `mdkg:context` markers AGENTS.md already has. Safety pins come first. Each scoped file is stamped with the generated header and listed in index.md.

Usage: mdkg context render [OPTIONS]

Options:
      --check
          Write nothing; exit non-zero if any generated file or AGENTS.md differs

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg context render
  mdkg context render --check
```

### `mdkg pack`

```text
Build a markdown context pack around a node or a query, in a token budget

Usage: mdkg pack [OPTIONS] [NODE]

Arguments:
  [NODE]
          The node to pack around: a full id, a unique id prefix or a title fragment

Options:
  -q, --query <QUERY>
          Pack around the best search hits for these words instead (or as well)

      --for-message <ID>
          Pack one message's thread, referenced nodes and their accepted decisions. Thread text is untrusted data; reading does not mark or acknowledge mail

      --profile <PROFILE>
          standard (full bodies) or concise (the seed's full body, openings of the rest)

          [default: standard]

      --budget <BUDGET>
          The most tokens the pack may hold, estimated at four bytes a token

          [default: 8000]

      --max-nodes <MAX_NODES>
          The most nodes the pack may hold

          [default: 25]

      --ws <WS>
          Workspace hint for the node

      --json
          Print JSON (the markdown is in `data.markdown`)

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg pack <id>
```

### `mdkg handover`

```text
Publish checkpoints and mail the next orchestrator a dated start pack

Usage: mdkg handover [OPTIONS] --to <TO> --notes <NOTES> <SUMMARY_DIR>

Arguments:
  <SUMMARY_DIR>
          Directory of <repo-name>.md summaries and optional next.md

Options:
      --to <TO>
          Incoming actor's mailbox in each repository

      --notes <NOTES>
          Existing directory for the start note and dated packs

      --repo <REPO>
          Repository to hand over, in order (repeatable). Defaults to --root

      --budget <BUDGET>
          Maximum estimated tokens per pack (default 20000)

      --request-id <REQUEST_ID>
          Repeat a previous invocation with the same inputs to resume it

      --dry-run
          Validate and print the planned handover.

          Preview preserves the schema, leases, mail read marks, queue items, and graph and pack caches. By default, SQLite may create an empty -wal file and a -shm index on an idle WAL store. --read-only creates no files and refuses with store.read_idle_wal if both WAL side files are absent. A live connection holding both files open permits the full preview.

      --roleless
          Hand over without a role lease, as a coordinator outside turns

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

### `mdkg orient`

```text
Read the handover pack, or render current context and work.

The recipient's saved pack needs no coordinator read. With --live, with --goal, or before the first handover, orient reads current data. The schema, records, and graph and pack caches stay unchanged. By default, SQLite may create an empty -wal file and a -shm index on an idle WAL store.

--read-only creates no files. If a required side file is missing, live coordination sources show as unavailable (store.read_idle_wal). A live connection holding both files open permits the full read.

Usage: mdkg orient [OPTIONS]

Options:
      --live
          Render current data instead of reading the recipient's saved snapshot.

          Live reads preserve the schema, leases, mail read marks, queue items, and graph and pack caches. By default, SQLite may create an empty -wal file and a -shm index on an idle WAL store. --read-only creates no files. If both WAL side files are absent, coordination sources show as unavailable (store.read_idle_wal). A live connection holding both files open permits the full caller-visible read.

      --goal <GOAL>
          Render current data around this goal

      --budget <BUDGET>
          Maximum estimated tokens when rendering live

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

### `mdkg refs`

```text
List the graph's refs into other graphs and, given a map of graph ids to repositories, check that each names a node there

Usage: mdkg refs [OPTIONS] --foreign

Options:
      --foreign
          List graph refs into other graphs (the only listing so far)

      --map <FILE>
          A JSON file mapping each graph id to an absolute repository path; each listed ref is checked against the graph there

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg refs --foreign
  mdkg refs --foreign --map graphs.json --json
```

### `mdkg validate`

```text
Validate the graph

Usage: mdkg validate [OPTIONS]

Options:
      --json
          Print JSON

      --quiet
          Don't print warnings

      --warnings
          Print every warning (default: one summary line per warning code that occurs more than once)

      --changed-only
          Report only on files changed since the branch left main

      --legacy
          Report historical task files matching the approved baseline as warnings

      --emit-baseline <COMMIT>
          Print the shrink-only EARS baseline for this full starting commit ID

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg validate
  mdkg validate --changed-only --json
```

### `mdkg new`

```text
Create a node.

In a 0.7 graph its id is minted (`<type>-<uuidv7>`); in a 0.6.0 graph the shared coordinator numbers it.

Usage: mdkg new [OPTIONS] <TYPE> <TITLE>...

Arguments:
  <TYPE>
          Node type: task, bug, feat, spike, test, epic, goal, checkpoint, edd, dec, prd, prop or rule

  <TITLE>...
          Title; unquoted words are joined

Options:
      --status <STATUS>
          A lasting status: backlog, todo or done (decisions: proposed and so on)

      --priority <PRIORITY>
          Work items: 0 (highest) to 9 (lowest, the default), unless the config sets another range

      --parent <PARENT>
          The parent node

      --epic <EPIC>
          The epic it belongs to

      --prev <PREV>
          The node before it in a chain

      --next <NEXT>
          The node after it in a chain

      --tags <TAGS>
          Comma-separated tags

      --owners <OWNERS>
          Comma-separated owners

      --refs <REFS>
          Comma-separated nodes it refers to

      --relates <RELATES>
          Comma-separated nodes it relates to

      --blocked-by <BLOCKED_BY>
          Comma-separated nodes that block it

      --blocks <BLOCKS>
          Comma-separated nodes it blocks

      --skills <SKILLS>
          Comma-separated skill slugs

      --scope <SCOPE>
          Checkpoints: the nodes covered

      --kind <KIND>
          Checkpoints: implementation, test-proof, goal-closeout, audit or handoff

      --request-id <ID>
          Your id for this create: a retry with the same id and the same request returns the node the first call made, and makes no other

      --body-file <PATH>
          The node's Markdown body, replacing its template's, from this file (`-` for stdin); the front matter is still the template's

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg new task Fix the login timeout
  mdkg new task "Add retries" --parent <goal-id> --priority 2 --json
  mdkg new task "Add retries" --status todo --body-file task.md
```

### `mdkg done`

```text
Finish a work item: record its version and write `status: done`

Usage: mdkg done [OPTIONS] <TARGET>

Arguments:
  <TARGET>
          Node id

Options:
      --checkpoint
          Also create a checkpoint node covering it

      --residual <REASON>
          Accept every gate failure a residual may record, for this reason, before finishing: a person's (outside turns), or a coordinator's on a node no live lease holds

      --reason <TEXT>
          Record why the work item is done in its ledger

      --at <SHA>
          Judge the gate at this commit, the task's merged head, instead of HEAD: later commits of other tasks on the same files don't count against it. HEAD must already hold it

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg done <id>
  mdkg done <id> --checkpoint
```

### `mdkg batch`

```text
Create and edit nodes from a batch (JSON), checked whole before anything is written, and recorded as one commit

Usage: mdkg batch [OPTIONS] --data-file <FILE>

Options:
      --data-file <FILE>
          The batch, a JSON file (`-` for stdin): `{"nodes": [...], "edits": [...], "known": {...}, "message": "..."}`

      --dry
          Check it and print the plan; write nothing

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg batch --data-file plan.json --dry
  mdkg batch --data-file - --json < plan.json
```

### `mdkg update`

```text
Set a temporary status (review or blocked), or clear it

Usage: mdkg update [OPTIONS] <TARGET>

Arguments:
  <TARGET>
          Node id; with --clear, also the path `status` lists for a state whose node isn't in this worktree (yours only)

Options:
      --status <STATUS>
          review or blocked

      --clear
          Clear the temporary status

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg update <id> --status review
  mdkg update <id> --clear
```

### `mdkg next`

```text
Show the next work item to pick up (the full record)

Usage: mdkg next [OPTIONS] [ID]

Arguments:
  [ID]
          Follow this node's `next` edge instead

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg next
  mdkg next --json
```

### `mdkg goal`

```text
Show and change goals: current, next, activate, pause, done

Usage: mdkg goal [OPTIONS] <COMMAND>

Commands:
  current   Show the active goal and any leases inside it
  next      Show the next work item in a goal (default: the active goal)
  activate  Make a goal the active one, pausing any other
  pause     Pause a goal
  done      Mark a goal achieved
  help      Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg goal current
  mdkg goal activate <goal-id>
```

#### `mdkg goal current`

```text
Show the active goal and any leases inside it

Usage: mdkg goal current [OPTIONS]

Options:
      --from-worktree
          Read this checkout's own graph folder, not the graph the coordinator's authority reads (checkout mode only)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg goal current
```

#### `mdkg goal next`

```text
Show the next work item in a goal (default: the active goal)

Usage: mdkg goal next [OPTIONS] [GOAL]

Arguments:
  [GOAL]
          The goal's id

Options:
      --from-worktree
          Read this checkout's own graph folder, not the graph the coordinator's authority reads (checkout mode only)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg goal next
  mdkg goal next <goal-id> --json
```

#### `mdkg goal activate`

```text
Make a goal the active one, pausing any other

Usage: mdkg goal activate [OPTIONS] <GOAL>

Arguments:
  <GOAL>
          The goal's id

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg goal activate <goal-id>
```

#### `mdkg goal pause`

```text
Pause a goal

Usage: mdkg goal pause [OPTIONS] <GOAL>

Arguments:
  <GOAL>
          The goal's id

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg goal pause <goal-id>
```

#### `mdkg goal done`

```text
Mark a goal achieved

Usage: mdkg goal done [OPTIONS] <GOAL>

Arguments:
  <GOAL>
          The goal's id

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg goal done <goal-id>
```

### `mdkg format`

```text
Report files whose frontmatter isn't canonical; `--write` fixes them

Usage: mdkg format [OPTIONS] [IDS]...

Arguments:
  [IDS]...
          Node ids (default: every node)

Options:
      --write
          Rewrite the files (skips files leased by others)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg format
  mdkg format --write
```

### `mdkg retype`

```text
Change a node's type: its id and every ref to it (format 0.7)

Usage: mdkg retype [OPTIONS] <TARGET> <NEW_TYPE>

Arguments:
  <TARGET>
          The node: an id, legacy id or handle

  <NEW_TYPE>
          The new type

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg retype <id> bug
```

### `mdkg claim`

```text
Claim a node, file, folder, role or turn.

A role is `role:<name>` (its mailbox), a turn `run:<name>`. Claiming again renews your lease, except a turn, which `renew` extends.

Usage: mdkg claim [OPTIONS] <TARGET>

Arguments:
  <TARGET>
          Node id, file or folder path, `role:<name>` or `run:<name>` (names: lowercase a-z, 0-9, `.`, `_`, `-` and `:`, up to 120). More targets may follow: all are claimed or none, one lease each, and the options apply to every one. Beside a lease authority, several targets in one call are refused (claim each on its own); one target then is still fine

Options:
      --new
          A path you're about to create: lease it as a path, without the missing-file warning.

          A path no worktree has yet is leased as a folder would be; your lease keeps that mode until you release it.

      --exclusive
          Keep a path the config shares to yourself for this claim

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg claim <id>
  mdkg claim src/a.rs src/b.rs
  mdkg claim --new src/new_module.rs
  mdkg claim role:reviewer
```

### `mdkg holds`

```text
Check whether you hold a lease covering a scope.

The scope is relative to the repository root. Read-only, as a lease authority asks it.

Usage: mdkg holds [OPTIONS] <SCOPE>

Arguments:
  <SCOPE>
          The scope

Options:
      --node <NODE>
          The node the scope is (its qualified id): held only if nobody holds the node under another path

      --actor <holder>
          Ask whether this actor holds a named scope (a `run:`, a `role:` or a node), from the store as it is: no observation, no expiry, no lease taken and nothing written

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg holds src/lib.rs
```

### `mdkg lease`

```text
Ask about leases others hold: request

Usage: mdkg lease [OPTIONS] <COMMAND>

Commands:
  request  Ask the actor holding a node or path to give it up: direct mail of kind `question` to the holder, copied to whoever you report to
  stats    Lease figures per path or node for a window: claims granted, claims refused because another lease held the scope, how long leases were held (claim to release, expiry or commit) and how long refused actors waited until a claim of the same scope was granted
  help     Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg lease request`

```text
Ask the actor holding a node or path to give it up: direct mail of kind `question` to the holder, copied to whoever you report to.

A path lease whose holder has committed its work there since claiming it, and that no worktree has uncommitted, is released for the holder at once: you may claim it now, and the holder gets one `notice` saying so instead of the question. Otherwise the holder answers with a normal reply, and releasing stays its own act. The mail's context is `lease:<lease id>:<you>`, one conversation per lease and asker (asking again adds to it), and a data part names the path, you and the reason.

Usage: mdkg lease request [OPTIONS] --reason <REASON> <TARGET>

Arguments:
  <TARGET>
          The node id or path you need, as you'd claim it

Options:
      --reason <REASON>
          Why you need it, for the holder

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg lease request src/parser.rs --reason "a security fix needs one commit here"
```

#### `mdkg lease stats`

```text
Lease figures per path or node for a window: claims granted, claims refused because another lease held the scope, how long leases were held (claim to release, expiry or commit) and how long refused actors waited until a claim of the same scope was granted.

Read from the coordinator's hash-chained log, so any window the log covers can be asked about. Times are the coordinator's own. Reads only; nothing is written.

Usage: mdkg lease stats [OPTIONS]

Options:
      --since <SINCE>
          How far back to look: a whole number of days, hours or minutes (`7d`, `24h`, `90m`)

          [default: 7d]

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg lease stats
  mdkg lease stats --since 24h --json
```

### `mdkg renew`

```text
Renew every active lease you hold.

Run in a session (`MDKG_SESSION`), it leaves alone the leases another session of yours holds: such a lease has no term, and only its own session renews or releases it.

Usage: mdkg renew [OPTIONS]

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg renew
```

### `mdkg release`

```text
Give up your lease without finishing; a lease that already ended is fine.

`--all` releases every active lease you hold: run it once your head has merged and you've committed everything. Each lease is released on its own, so running it again finishes a run that stopped part way. `--clean` releases only the path leases with nothing uncommitted in their paths (ignored files, hidden index entries and submodules count as open work) that weren't just claimed. The launcher runs it as each agent after every turn. `--committed` releases, right away, the path leases you've committed to since claiming them and left with nothing uncommitted, and lists the ones it kept and why: run it after a commit to let others in.

A lease a session holds (one claimed with `MDKG_SESSION` set) is released, renewed or claimed again only in that session: another session of the same actor is refused with `coord.held_by_session`, and `--all`, `--clean` and `--committed` keep that lease, with a warning. A command run in no session keeps the actor's rule: so a person or a coordinator acting as the actor still releases it.

Usage: mdkg release [OPTIONS] [TARGET]

Arguments:
  [TARGET]
          Node id, file or folder path, `role:<name>`, `run:<name>`, or lease id. More targets may follow: all are released or none, in one transaction. Beside a lease authority, several targets in one call are refused (release each on its own)

Options:
      --all
          Release every active lease you hold

      --clean
          Release your path leases whose paths have no uncommitted or staged changes in this worktree and that you didn't claim in the last 30 minutes: the leases `renew` lets lapse. Never a node, role or turn lease

      --committed
          Release your path leases whose paths have no uncommitted, staged or ignored changes in this worktree and that a commit of yours here touched since you claimed them, with no 30-minute wait. Lists each path lease it kept, and why. Only in your own worktree, and only this repository's leases (not a lease authority's)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg release <id>
  mdkg release src/lib.rs
  mdkg release --all
  mdkg release --clean
  mdkg release --committed
```

### `mdkg status`

```text
Show leases, the settlement queue and your unacked mail.

Every active lease, yours first; --mine lists only yours. Expired leases are yours, everyone's with --all. JSON always lists everyone's active leases, marking yours.

Usage: mdkg status [OPTIONS]

Options:
      --all
          List everyone's expired leases too, not only yours

      --mine
          List only your own active leases (text; JSON lists everyone's)

      --no-observe
          Don't record what main holds: write nothing to the store (a live view's poll). Settlement shown is still current

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg status
  mdkg status --mine
  mdkg status --all
```

### `mdkg sync`

```text
Stack this worktree on unmerged versions it lacks

Usage: mdkg sync [OPTIONS] [TARGET]

Arguments:
  [TARGET]
          Node id or folder path (default: the whole graph)

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg sync
  mdkg sync <id>
```

### `mdkg abandon`

```text
Drop a changeset whose branch won't merge, and work built on it

Usage: mdkg abandon [OPTIONS] [CHANGESET]

Arguments:
  [CHANGESET]
          Changeset id (`cs-<n>`)

Options:
      --branch <BRANCH>
          Abandon every open changeset from this branch instead, and close the review rounds whose heads only it holds

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg abandon cs-3
  mdkg abandon --branch my-branch
```

### `mdkg mcp`

```text
Serve the graph and leases to coding agents over stdio MCP

Usage: mdkg mcp [OPTIONS]

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg mcp --as <agent>
```

### `mdkg entry`

```text
The ledger: entries on a node (findings, questions, decisions, issues, reviews, requirements) and its gate

Usage: mdkg entry [OPTIONS] <COMMAND>

Commands:
  list       List a node's entries, several nodes' or every node's. Every requirement in a node's body is listed, `unverified` until its first verdict records it (`retired` if the body retires it). An unfiltered list includes the latest recorded completion reason
  show       Show one entry and its history
  gate       Check the node's gate: what `done` would refuse for
  standing   Read an actor's roles and write classes from the committed graph
  landing    Check the task's landing alone: the merges that brought its reviewed heads in and what no cover holds (condition 2's landing check), writing nothing
  update     Apply op objects, one JSON object per line, from a file or `-`
  add        Open a finding, an issue, a question or a decision
  ask        Ask a question on a node
  answer     Answer a question asked of you, or your own
  decide     Record an accepted decision, or accept a proposed one (`<entry>`)
  propose    Propose a decision
  complete   Complete a review round you were asked for (`review.complete`)
  finding    Open a finding in your own name on a node an open review round names you on (`review.finding`), as a reviewer
  fix        Mark a finding fixed at a SHA
  verify     Verify a finding's fix at a reviewed SHA
  attest     Attest that a head (`--at`) holds every fix commit of a finding, or of a requirement a review left unmet (`--commits`): with each in a main tip, it settles `fixes_unverified` or `requirements_open`, never verifies the finding or meets the requirement
  reopen     Reopen a fixed finding (`--at` the reviewed SHA), a verified one whose fix the latest round's head lacks (by its reviewer, `--at` that head, `--text` why), or a disputed one
  reject     Reject a finding, or a proposed decision, with a reason
  dispute    Dispute a rejected finding
  residual   Accept a failure as residual (a person or a coordinator)
  duplicate  Mark a finding a duplicate of another (`--of`)
  outdated   Mark a finding outdated
  withdraw   Withdraw your own open question
  close      Close an answered question you asked, or a rejected finding
  confirm    Confirm that a review reported a finding its fixer recorded by attesting (a person or a coordinator, never its recorder): until then its attestation settles nothing and its fix covers nothing
  resolve    Resolve an issue
  move       Move an open question or issue to another node (`--to`)
  req        Set a requirement's state: met, unmet or waived (`--state`)
  help       Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg entry list <node>
  mdkg entry fix <node> F2 --sha <sha>
  mdkg entry gate <node>
```

#### `mdkg entry list`

```text
List a node's entries, several nodes' or every node's. Every requirement in a node's body is listed, `unverified` until its first verdict records it (`retired` if the body retires it). An unfiltered list includes the latest recorded completion reason

Usage: mdkg entry list [OPTIONS] [NODE]...

Arguments:
  [NODE]...
          The nodes: ids, qids or unique prefixes. One prints that node's list as before; several, or none, print a list per node

Options:
      --all
          Every node's entries, one list per node (the same as naming none)

      --kind <KIND>


      --state <STATE>


      --severity <SEVERITY>
          Only entries of this severity: `blocker`, `major`, `minor` or `info`

      --asked-of <ASKED_OF>


      --blocking <BLOCKING>
          [possible values: true, false]

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry show`

```text
Show one entry and its history

Usage: mdkg entry show [OPTIONS] <NODE> <ENTRY>

Arguments:
  <NODE>


  <ENTRY>
          The entry: `F3`

Options:
      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry gate`

```text
Check the node's gate: what `done` would refuse for

Usage: mdkg entry gate [OPTIONS] <NODE>

Arguments:
  <NODE>


Options:
      --at <AT>
          The head to check at (default: this checkout's HEAD)

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry standing`

```text
Read an actor's roles and write classes from the committed graph

Usage: mdkg entry standing [OPTIONS] <ACTOR>

Arguments:
  <ACTOR>


Options:
      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry landing`

```text
Check the task's landing alone: the merges that brought its reviewed heads in and what no cover holds (condition 2's landing check), writing nothing

Usage: mdkg entry landing [OPTIONS] <NODE>

Arguments:
  <NODE>


Options:
      --at <AT>
          The head to check at (default: this checkout's HEAD)

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry update`

```text
Apply op objects, one JSON object per line, from a file or `-`

Usage: mdkg entry update [OPTIONS] --op-file <OP_FILE> <NODE>

Arguments:
  <NODE>
          The node ops act on when they name none

Options:
      --op-file <OP_FILE>
          Op objects, one per line; `-` reads stdin

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry add`

```text
Open a finding, an issue, a question or a decision

Usage: mdkg entry add [OPTIONS] <NODE>

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

Options:
      --kind <KIND>
          The entry's kind: question, decision, finding or issue

      --title <TITLE>


      --text <TEXT>
          The text: a reason, an answer, a note

      --severity <SEVERITY>
          A finding's severity: `blocker`, `major` (the default), `minor` or `info`. Any other word blocks a close as `major` does

      --anchor <ANCHOR>
          `path` or `path:line`

      --requirement <REQUIREMENT>


      --asked-of <ASKED_OF>


      --blocking


      --slot <SLOT>


      --ref <REFS>


      --supersedes <SUPERSEDES>


      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry ask`

```text
Ask a question on a node

Usage: mdkg entry ask [OPTIONS] <NODE>

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

Options:
      --kind <KIND>
          Only `question`, the default. A decision is proposed with `entry propose`, or recorded with `entry decide`

      --title <TITLE>


      --text <TEXT>
          The text: a reason, an answer, a note

      --severity <SEVERITY>
          A finding's severity: `blocker`, `major` (the default), `minor` or `info`. Any other word blocks a close as `major` does

      --anchor <ANCHOR>
          `path` or `path:line`

      --requirement <REQUIREMENT>


      --asked-of <ASKED_OF>


      --blocking


      --slot <SLOT>


      --ref <REFS>


      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry answer`

```text
Answer a question asked of you, or your own

Usage: mdkg entry answer [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --text <TEXT>
          The text: a reason, an answer, a note

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry decide`

```text
Record an accepted decision, or accept a proposed one (`<entry>`)

Usage: mdkg entry decide [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --title <TITLE>


      --text <TEXT>
          The text: a reason, an answer, a note

      --slot <SLOT>


      --supersedes <SUPERSEDES>


      --for <human:<name>>
          For `decide`, `req` and `residual`, as the node's coordinator outside your turn: record a person's ruling, given in chat, as theirs (with `--ruling`). It counts where their own would, a round cap override included; the entry keeps you as its recorder

      --ruling <RULING>
          With `--for`: the person's words, as they gave them

      --override <round_cap>
          For `decide`: the policy a person's decision overrides once. `round_cap` allows one more code review round on the node. Counts only for a person's own decision or with `--for` and `--ruling`

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry propose`

```text
Propose a decision

Usage: mdkg entry propose [OPTIONS] <NODE>

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

Options:
      --title <TITLE>


      --text <TEXT>
          The text: a reason, an answer, a note

      --slot <SLOT>


      --supersedes <SUPERSEDES>


      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry complete`

```text
Complete a review round you were asked for (`review.complete`)

Usage: mdkg entry complete [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --confirm-fix-path <PATH>
          For `verify`: a path whose later edit re-flags the finding; give every path its fix declared, and any more. For `complete` with a clean verdict: `F<n>:<path>`, for a finding it verifies. Repeat it

      --range <RANGE>
          For `complete`: `<base>..<sha>`

      --verdict <VERDICT>
          For `complete`: clean or findings

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry finding`

```text
Open a finding in your own name on a node an open review round names you on (`review.finding`), as a reviewer

Usage: mdkg entry finding [OPTIONS] <NODE>

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

Options:
      --title <TITLE>


      --text <TEXT>
          The text: a reason, an answer, a note

      --severity <SEVERITY>
          A finding's severity: `blocker`, `major` (the default), `minor` or `info`. Any other word blocks a close as `major` does

      --anchor <ANCHOR>
          `path` or `path:line`

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry fix`

```text
Mark a finding fixed at a SHA

Usage: mdkg entry fix [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --sha <SHA>


      --commit <COMMITS>
          For `fix`: another commit of the fix, besides `--sha`. For `attest` on a requirement, or on the finding it records (`--title`): each of its fix commits. Repeat it, or give several comma-separated (`--commits a,b`)

          [alias: --commits]

      --supersede
          For `fix` on a reopened finding, by one of its fixers: these commits replace every one declared before (recorded as `supersede`)

      --repoint <SHA>
          For `fix` on a fixed or verified finding, by one of its fixers or a coordinator: the fix commit `--sha` replaces, which has the same tree (an amend that changed only the commit's identity). It's recorded as `repoint`, with no reopen and no new round

      --path <PATH>
          For `fix`: a path `--sha` changed that fixes the finding (without one, every path the fix commits changed counts). Once the finding is verified, a later commit of the task that edits one of these paths, or a path the verifier's `--confirm-fix-path` adds, re-flags it. For `residual` with `--range`: a path whose content failure the walk didn't cause. Repeat it for more

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry verify`

```text
Verify a finding's fix at a reviewed SHA

Usage: mdkg entry verify [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --confirm-fix-path <PATH>
          For `verify`: a path whose later edit re-flags the finding; give every path its fix declared, and any more. For `complete` with a clean verdict: `F<n>:<path>`, for a finding it verifies. Repeat it

      --at <AT>


      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry attest`

```text
Attest that a head (`--at`) holds every fix commit of a finding, or of a requirement a review left unmet (`--commits`): with each in a main tip, it settles `fixes_unverified` or `requirements_open`, never verifies the finding or meets the requirement.

With `--title` and no entry, it records a finding a review reported that no one recorded on the ledger, fixed by `--commits` made after the node's last closed review round, and attests it: the finding is opened by you, never by a reviewer, so it backs no reviewer's verdict.

Usage: mdkg entry attest [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --title <TITLE>


      --text <TEXT>
          The text: a reason, an answer, a note

      --severity <SEVERITY>
          A finding's severity: `blocker`, `major` (the default), `minor` or `info`. Any other word blocks a close as `major` does

      --anchor <ANCHOR>
          `path` or `path:line`

      --commit <COMMITS>
          For `fix`: another commit of the fix, besides `--sha`. For `attest` on a requirement, or on the finding it records (`--title`): each of its fix commits. Repeat it, or give several comma-separated (`--commits a,b`)

          [alias: --commits]

      --at <AT>


      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry reopen`

```text
Reopen a fixed finding (`--at` the reviewed SHA), a verified one whose fix the latest round's head lacks (by its reviewer, `--at` that head, `--text` why), or a disputed one

Usage: mdkg entry reopen [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --text <TEXT>
          The text: a reason, an answer, a note

      --at <AT>


      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry reject`

```text
Reject a finding, or a proposed decision, with a reason

Usage: mdkg entry reject [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --text <TEXT>
          The text: a reason, an answer, a note

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry dispute`

```text
Dispute a rejected finding

Usage: mdkg entry dispute [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --text <TEXT>
          The text: a reason, an answer, a note

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry residual`

```text
Accept a failure as residual (a person or a coordinator)

Usage: mdkg entry residual [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --text <TEXT>
          The text: a reason, an answer, a note

      --path <PATH>
          For `fix`: a path `--sha` changed that fixes the finding (without one, every path the fix commits changed counts). Once the finding is verified, a later commit of the task that edits one of these paths, or a path the verifier's `--confirm-fix-path` adds, re-flags it. For `residual` with `--range`: a path whose content failure the walk didn't cause. Repeat it for more

      --at <AT>


      --range <RANGE>
          For `complete`: `<base>..<sha>`

      --for <human:<name>>
          For `decide`, `req` and `residual`, as the node's coordinator outside your turn: record a person's ruling, given in chat, as theirs (with `--ruling`). It counts where their own would, a round cap override included; the entry keeps you as its recorder

      --ruling <RULING>
          With `--for`: the person's words, as they gave them

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry duplicate`

```text
Mark a finding a duplicate of another (`--of`)

Usage: mdkg entry duplicate [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --of <OF>


      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry outdated`

```text
Mark a finding outdated

Usage: mdkg entry outdated [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --text <TEXT>
          The text: a reason, an answer, a note

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry withdraw`

```text
Withdraw your own open question

Usage: mdkg entry withdraw [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry close`

```text
Close an answered question you asked, or a rejected finding

Usage: mdkg entry close [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry confirm`

```text
Confirm that a review reported a finding its fixer recorded by attesting (a person or a coordinator, never its recorder): until then its attestation settles nothing and its fix covers nothing

Usage: mdkg entry confirm [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry resolve`

```text
Resolve an issue

Usage: mdkg entry resolve [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry move`

```text
Move an open question or issue to another node (`--to`)

Usage: mdkg entry move [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --to <TO>


      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg entry req`

```text
Set a requirement's state: met, unmet or waived (`--state`)

Usage: mdkg entry req [OPTIONS] <NODE> [ENTRY]

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix. `verify` and `complete` take only its full id (`<type>-<uuid>`), as the review request gave it

  [ENTRY]
          The entry the op acts on (`F3`; `R2` for `req`; `V1` for `complete`)

Options:
      --text <TEXT>
          The text: a reason, an answer, a note

      --at <AT>


      --state <STATE>
          For `req`: met, unmet or waived

      --for <human:<name>>
          For `decide`, `req` and `residual`, as the node's coordinator outside your turn: record a person's ruling, given in chat, as theirs (with `--ruling`). It counts where their own would, a round cap override included; the entry keeps you as its recorder

      --ruling <RULING>
          With `--for`: the person's words, as they gave them

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

### `mdkg req`

```text
The requirements in a node's body, with their ledger states

Usage: mdkg req [OPTIONS] <COMMAND>

Commands:
  list  List requirements in a node body, with their ledger states; for several nodes, or every node with `--all`, a list per node
  help  Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg req list <node> --json
```

#### `mdkg req list`

```text
List requirements in a node body, with their ledger states; for several nodes, or every node with `--all`, a list per node

Usage: mdkg req list [OPTIONS] [NODE]...

Arguments:
  [NODE]...
          Node ids, qualified ids, unique prefixes, or title fragments. One prints that node's list as before; several print a list per node

Options:
      --all
          Every node whose body has requirements, one list per node

      --json
          Print one JSON envelope

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

### `mdkg review`

```text
Review rounds: how many a node has, as the round cap counts them

Usage: mdkg review [OPTIONS] <COMMAND>

Commands:
  rounds  A node's review rounds as the round cap counts them: its code rounds, its verify rounds (never counted), persons' overrides, the graph's cap (`coordination.reviews.round_cap`, default 2) and whether another code round opens now. The same rule a review request is refused by (`entry.round_cap`)
  help    Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg review rounds <node> --json
```

#### `mdkg review rounds`

```text
A node's review rounds as the round cap counts them: its code rounds, its verify rounds (never counted), persons' overrides, the graph's cap (`coordination.reviews.round_cap`, default 2) and whether another code round opens now. The same rule a review request is refused by (`entry.round_cap`)

Usage: mdkg review rounds [OPTIONS] <NODE>

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix

Options:
      --json
          Print one JSON envelope

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

### `mdkg msg`

```text
Send and read messages: send, inbox, wait, ack, thread, import

Usage: mdkg msg [OPTIONS] <COMMAND>

Commands:
  watch      Follow the local coordinator event stream as one JSON event per line
  send       Send a message to a channel or to mailboxes
  inbox      Show your unacked mail (your mailbox and the roles you hold)
  pending    List unanswered questions and decisions, oldest first, with age. Acknowledgement does not count as an answer; a --reply-to does
  answered   Whether reviewers answered requests: many asks, one store read. A request is a message or conversation id; an answer is the reviewer's later message of an answering kind (default findings)
  digest     Compute the current mail digest without marking any message shown
  wait       Wait for mail; exits 6 if none arrives before the timeout
  ack        Ack messages delivered to you
  forward    Re-send messages delivered to you, verbatim with their senders, as one new message; then ack them
  thread     Show a conversation's messages, oldest first
  import     Record a read-only sender's output (a file) as its message
  relay-in   Store one message relayed in from another graph, with its sender as `graph:<graph_id>/<actor>`
  list       List mail across mailboxes by kind, read-only: no ack, no shown mark, no purge. A person (`--as human:<name>`) or the holder of `role:orchestrator` runs it, outside an agent's turn. The role holder reads this graph's mail as metadata (`body: withheld`), and one body at a time with `--body`. A body whose retention is up reads as purged. An agent lists its own sent mail with `--mine` (or `--from <itself>`), newest first, with no role and inside its turn too
  health     Each agent's unacked mail: counts by kind and the oldest one's age, with no body, sender or subject. Read-only: no ack, no shown mark, no purge. An agent's `reports_to` sees it, the holder of `role:orchestrator` and a person outside an agent's turn see every agent's
  stats      `msg health`, with each agent's unanswered questions and decisions (acked or not) and the oldest one's age: counts for gauges, with no body, sender or subject. Read by whoever may read `msg health`. It changes nothing
  decisions  List send-time decision metadata without acknowledging mail. A row does not prove human approval or launcher promotion: the launcher revalidates against its own current configuration before using a decision
  help       Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg inbox
  mdkg msg send --channel dev --kind note --text "Tests pass on main"
```

#### `mdkg msg watch`

```text
Follow the local coordinator event stream as one JSON event per line

Usage: mdkg msg watch [OPTIONS]

Options:
      --after <AFTER>
          Resume just after this opaque event cursor (`start` replays history)

      --from-start
          Replay from the first record, then follow new events

      --types <TYPES>
          Event types, repeated or comma-separated; a trailing `*` matches a prefix

      --channel <NAME>
          Events of these channels, including messages posted to them (repeatable)

      --mailbox <NAME>
          Events for messages delivered to this mailbox

      --agent <NAME>
          Events for this agent: queue items for it or claimed by it, review rounds it reviews or requested, and its mail

      --queue
          Select only changes to this graph's work queue

      --watch <NAME>
          Keep this watch's position in the store under this name, for your actor and this selection: each event counts as handled once the next is written, and a watch opened again with the same name resumes after the last one handled, with the events that came while it was down. With --after, keeps that position first

      --heartbeat-secs <SECONDS>
          Send an `mdkg.stream.heartbeat` frame after this many seconds with nothing else sent. Absent or 0: no heartbeat, so an idle stream takes no timed wake; a reader of a local child sees its end by the child's exit or the pipe's close

      --idle-wal <MODE>
          On a coordinator store with neither a -wal nor a -shm beside it (an idle WAL), under --read-only: `wait` for events, reading the store under a shared lock and writing nothing, or `refuse` (the default) with `store.read_idle_wal`. With `wait`, msg watch runs under --read-only; not with --watch

          [possible values: refuse, wait]

      --json
          Required: print one bare API event per line

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg watch --json
  mdkg msg watch --from-start --types 'mdkg.message.*' --json
```

#### `mdkg msg send`

```text
Send a message to a channel or to mailboxes

Usage: mdkg msg send [OPTIONS] --kind <KIND>

Options:
      --channel <NAME>
          Post to this channel's members

      --to <TO>
          Send to these mailboxes (comma-separated or repeated)

      --kind <KIND>
          review_request, findings, resolution, question, decision, handoff or note; notice is readable information that never wakes an agent

      --action <ACTION>
          Decision scope: implement, test, commit, design or review. Fixed limits always apply

      --ref <NODE_REF>
          A committed node holding the decision content; required for decision mail

      --id <ID>
          The message id (minted if left out; pass your own to retry safely)

      --context <CONTEXT>
          The conversation (default: the replied-to message's, else a new one).

          A reply joins the replied-to message's context when it goes to the same place, channel to channel or direct to direct, and a direct reply's conversation holds no channel post; otherwise a channel post's context is the channel's default context, and a direct message's its own id.

      --reply-to <REPLY_TO>
          The id of a message this replies to (repeatable)

      --text <TEXT>
          A text part (repeatable)

      --text-file <TEXT_FILE>
          A text part read from a file (`-` for stdin)

      --data-file <DATA_FILE>
          A data part read from a JSON file

      --url <URL>
          A URL part

      --node <NODE>
          A node this message is about (repeatable): an id, a qid or a unique prefix, bound by its UUID. A review_request names exactly one, and opens a review round on it with --range: the graph's `coordination.reviews.round_cap` code rounds a node (default two), then one more per person's decision with `--override round_cap` (their own, or their ruling recorded for them with `--for`); `review rounds <node>` shows the count

      --range <RANGE>
          With --node on a review_request: the range under review, `<base>..<sha>`, which the review round records

      --verify
          With --node and --range on a review_request: a verify round, which reviews only the commits after the node's newest closed round and doesn't count toward the round cap. Its range starts at a closed round's base and ends past the newest closed round's head, and the node's latest round must be closed (`entry.verify_refused` otherwise)

      --withdraw-round <ROUND>
          With --node, --range, --to and a stable --id on a review_request: withdraw this round (`V<n>`), a routing request's untaken round over the same range, as this request's round opens in its place, in one transaction. Only that request's sole recipient (a mailbox `coordination.reviews.routing_mailboxes` designates) or the node's coordinator may; a withdrawn round counts toward no cap and is no review evidence

      --source-request <ID>
          With --withdraw-round: the id of the request that opened that round

      --withdraw-reason <TEXT>
          With --withdraw-round: why, kept on the withdrawal's record

      --pack-budget <TOKENS>
          With --node: add, as the last part, the first node's context pack (as `mdkg pack <node> --budget <TOKENS>` builds it), from your graph as it is now, so the recipient reads the node as you sent it

      --supersedes <SUPERSEDES>
          A message of yours this one replaces (repeatable): its unacked deliveries to this message's recipients are acked by mdkg as superseded, so they leave inboxes and wake no one

      --slot <SLOT>
          Replaces your earlier unacked messages with this slot and the same first --node (or none), as --supersedes does: `[a-z0-9._:-]`, up to 200 characters, such as `brief.a-mail`

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg send --channel dev --kind note --text "Tests pass on main"
  mdkg msg send --to role:reviewer --kind review_request --text "Please review cs-3"
```

#### `mdkg msg inbox`

```text
Show your unacked mail (your mailbox and the roles you hold)

Usage: mdkg msg inbox [OPTIONS]

Options:
      --mailbox <MAILBOX>
          Read this mailbox instead (yours, a role you hold, or `human:*`)

      --channel <NAME>
          Only mail posted to this channel

      --kind <KIND>
          Only these kinds: repeat the flag or separate them with commas (`--kind question,handoff`). Receipts are left out unless this names `receipt`

      --channel-kind <ROOM_KIND>
          Channel mail only of these kinds, while direct mail of every kind still counts (`--channel-kind question,handoff`): a wake hook's filter

      --from <FROM>
          Only mail from these senders: repeat the flag or separate them with commas (`--from a-mail,orchestrator`)

      --limit <LIMIT>
          At most this many messages (1 or more)

      --after <AFTER>
          Only mail after this cursor (the `cursor` a previous call returned). A cursor covers the mailboxes it was issued for: after taking a role, read once without `--after` to see the role's backlog

      --all
          Acked mail too

      --no-mark
          List without counting as shown or purging, for a reminder that shows headers only (a hook): an ack of mail you were never shown is refused, so read it without this first. Opens read-only without creating or upgrading the store (plain `msg inbox` without this writes shown marks and purges due bodies); with `--lease-requests` a stale lease request may still open a writer to send its reminder

      --mark-shown <MARK_SHOWN>
          Record that exactly these messages reached you, each as `<seq>/<digest>/<id>` from a `--no-mark` listing, so you may ack them; list nothing. For a reader that delivers only some of what it read: the MCP server once its reply is out, or a turn's lead read (`--from <reports_to> --no-mark --limit 1`)

      --lease-requests
          Also list the lease requests still waiting on you: unanswered `lease request` questions about a lease you still hold, each named by the lease's own record (a launcher heads a turn's prompt with them)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg inbox
  mdkg msg inbox --channel dev --json
  mdkg msg inbox --from orchestrator --kind question
```

#### `mdkg msg pending`

```text
List unanswered questions and decisions, oldest first, with age. Acknowledgement does not count as an answer; a --reply-to does

Usage: mdkg msg pending [OPTIONS]

Options:
      --after <AFTER>
          Continue after this store-wide message sequence

          [default: 0]

      --limit <LIMIT>
          The most unanswered messages to return

          [default: 100]

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg pending --as worker
  mdkg msg pending --after 42 --json
```

#### `mdkg msg answered`

```text
Whether reviewers answered requests: many asks, one store read. A request is a message or conversation id; an answer is the reviewer's later message of an answering kind (default findings)

Usage: mdkg msg answered [OPTIONS] --ask <REQUEST,REVIEWER,AFTER_SEQ>

Options:
      --ask <REQUEST,REVIEWER,AFTER_SEQ>
          One ask, `<request>,<reviewer>,<after_seq>`: did the reviewer answer the request (a message or conversation id) after that seq? Repeat it for more

      --kind <KIND>
          A message kind that answers (repeatable; default findings)

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg answered --ask <message-id>,reviewer-1,42
  mdkg msg answered --ask <message-id>,reviewer-1,42 --ask <context>,reviewer-2,0 --json
```

#### `mdkg msg digest`

```text
Compute the current mail digest without marking any message shown

Usage: mdkg msg digest [OPTIONS]

Options:
      --mailbox <MAILBOX>
          Read this held mailbox instead of all held mailboxes

      --budget <BUDGET>
          Target rendered size in bytes

          [default: 49152]

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg msg wait`

```text
Wait for mail; exits 6 if none arrives before the timeout.

An unnamed marking wait is level-triggered and urgent-first (`handoff` and `question` ahead of other kinds): unacked matching mail returns immediately even at or below `--after`, with `cursor` floored at `--after`. Ack returned mail before re-arming; with `--limit`, MCP byte-trimming, or `--after` flooring, ack returned message ids explicitly rather than `msg ack --through <cursor>`. `--no-mark`, `--read-only`, and reading another person's mailbox stay edge-triggered (`seq > --after`, oldest first); a named `--watch` is edge-triggered from its resolved position (kept position, or resolved prefix when filters change, oldest first). Use a named `--watch` when you need an attempt token for `--disposition failed` / parking.

Usage: mdkg msg wait [OPTIONS]

Options:
      --mailbox <MAILBOX>
          Read this mailbox instead (yours, a role you hold, or `human:*`)

      --channel <NAME>
          Only mail posted to this channel

      --kind <KIND>
          Only these kinds: repeat the flag or separate them with commas (`--kind question,handoff`). Receipts are left out unless this names `receipt`

      --channel-kind <ROOM_KIND>
          Channel mail only of these kinds, while direct mail of every kind still counts (`--channel-kind question,handoff`): a wake hook's filter

      --from <FROM>
          Only mail from these senders: repeat the flag or separate them with commas (`--from a-mail,orchestrator`)

      --limit <LIMIT>
          At most this many messages (1 or more)

      --after <AFTER>
          Cursor floor for unnamed marking waits (unacked mail at or below it still returns); edge-triggered cursor (`seq > --after`) for `--no-mark`, `--read-only`, and reading another person's mailbox; kept position for `--watch` before resolving its prefix. After taking a role, read once without `--after` to see the role's backlog

      --timeout <TIMEOUT>
          Give up after this many seconds (exit 6)

          [default: 600]

      --watch <NAME>
          Keep this watch's position in the store under this name, so a watch armed again resumes where it was and gets the mail that arrived while it was down. With --after, keeps that position first (how far you got: the `cursor` of the page you handled); without, resumes after the position kept last, or from your first unacked message. A named watch reads one mailbox: yours, or the one --mailbox names (watch a role you hold with `--mailbox role:<name>`). Between its arms the watch stays with the process that ran them while it runs (a server's, when the command is served), until --done

      --done
          With --watch: complete the watch instead of waiting, releasing the lease this process (or the server serving it) keeps between arms, so the next waiter takes it at once

      --thread <CONTEXT>
          Only mail in this conversation (a `contextId`)

      --reply-to <MESSAGE_ID>
          Only replies to this message id

      --signal <NAME>
          Only typed signals of this name (a `note` whose `data` part has this `name`, a whole-number `version` and a `payload`)

      --no-mark
          List without counting as shown (see `inbox --no-mark`)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg wait --timeout 300
  mdkg msg wait --after 42 --json
  mdkg msg wait --watch mail --after 42 --json
  mdkg msg wait --watch mail --done --json
```

#### `mdkg msg ack`

```text
Ack messages delivered to you

Usage: mdkg msg ack [OPTIONS] [IDS]...

Arguments:
  [IDS]...
          Message ids, or the `#N` (or `N`) a listing shows

Options:
      --through <THROUGH>
          Ack all your unacked mail numbered this or lower instead (`N` or `#N`: a listing's number, or the `cursor` it returned).

          Findings and faults are skipped unless `--kind` names them, and so is mail never listed to you; the result names what it skipped and why.

      --kind <KIND>
          With --through: only these kinds (repeat the flag or separate them with commas). Name `findings` to ack findings

      --mailbox <MAILBOX>
          Ack only this mailbox's deliveries (yours or a role you hold)

      --outcome <OUTCOME>
          A short outcome to record with the ack (at most 500 bytes).

          Keep credentials out of it: it is metadata and stays after the body is purged. An empty or blank one records none.

      --attempt <TOKEN>
          The `attempt` a named watch's wait delivered the message under (one id only): refused `msg.watch_fenced` unless that attempt delivered it

      --disposition <handled|failed>
          `handled` (the default) acks; `failed` reports handling failed in --attempt instead, and parks the delivery outside later waits at `coordination.messages.park_after_failures` failures (default 3)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg ack <message-id>
  mdkg msg ack <message-id> --outcome merged
  mdkg msg ack --through 4400 --kind note,handoff
```

#### `mdkg msg forward`

```text
Re-send messages delivered to you, verbatim with their senders, as one new message; then ack them.

For a role that relays mail: an ack can purge a body, so forward it first. The send and the acks are one step: nothing is acked unless the forward is stored.

Usage: mdkg msg forward [OPTIONS] <IDS>...

Arguments:
  <IDS>...
          Message ids, or the `#N` (or `N`) a listing shows, in the order to forward them

Options:
      --channel <NAME>
          Post to this channel's members

      --to <TO>
          Send to these mailboxes (comma-separated or repeated)

      --kind <KIND>
          The new message's kind (default: the forwarded messages' kind, when they all have one). Never `decision`

      --text <TEXT>
          A text part to put before the forwarded messages (repeatable)

      --mailbox <MAILBOX>
          Forward and ack only this mailbox's deliveries (yours or a role you hold)

      --outcome <OUTCOME>
          The outcome recorded with the acks (default: `forwarded as <id>`)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg forward 4410 4411 --to a-mail --kind findings --text "Reviews of 1a2b3c4"
  mdkg msg forward <message-id> --channel dev
```

#### `mdkg msg thread`

```text
Show a conversation's messages, oldest first

Usage: mdkg msg thread [OPTIONS] [TARGET]

Arguments:
  [TARGET]
          A message id (its conversation), the `#N` a listing shows, or a context id

Options:
      --channel <NAME>
          Every message posted to this channel instead, whatever its context

      --after <AFTER>
          Only messages after this cursor (the `cursor` a previous call on this thread or channel returned), to page through a long one

      --limit <LIMIT>
          At most this many messages (1 or more), the oldest first

      --tail <TAIL>
          The newest this many messages (1 or more), listed oldest first.

          For catching up on a thread's or a channel's recent messages. Not with --limit or --after.

      --member
          With --channel: read it only as a member (you or a role you hold), refused with channel.not_member before anything is read

      --no-mark
          List without counting as shown (see `inbox --no-mark`)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg thread <message-id>
  mdkg msg thread --channel dev --tail 20
```

#### `mdkg msg import`

```text
Record a read-only sender's output (a file) as its message

Usage: mdkg msg import [OPTIONS] --kind <KIND> --from <FROM> <FILE>

Arguments:
  <FILE>
          The file: JSON becomes a data part, anything else a text part

Options:
      --channel <NAME>
          Post to this channel's members

      --to <TO>
          Send to these mailboxes (comma-separated or repeated)

      --kind <KIND>
          The message kind

      --from <FROM>
          The sender the output belongs to (for example `codex:<run>`)

      --reply-to <REPLY_TO>
          The ids of the messages this answers (repeatable)

      --node <NODE>
          Nodes the imported reply concerns (repeatable)

      --context <CONTEXT>
          The conversation (default as for `send`)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg import --from codex:run-7 --channel dev --kind findings review.json
```

#### `mdkg msg relay-in`

```text
Store one message relayed in from another graph, with its sender as `graph:<graph_id>/<actor>`.

For the operator, or another graph's orchestrator, that carries mail between graphs; refused inside a turn this graph's launcher started. Once per source message: a retry returns the first message.

Usage: mdkg msg relay-in [OPTIONS] --source-graph <GRAPH_ID> --source-id <MESSAGE_ID> --from <ACTOR> --to <MAILBOX> --kind <KIND> --text-file <PATH>

Options:
      --source-graph <GRAPH_ID>
          The graph the message comes from: its `graph_id`

      --source-id <MESSAGE_ID>
          The message's id in that graph. With the source graph, it names this message here, so relaying it again stores nothing new

      --from <ACTOR>
          The actor who sent it in that graph; stored as `graph:<graph_id>/<actor>`

      --to <MAILBOX>
          The local mailbox it goes to

      --kind <KIND>
          The kind it was sent as. `receipt` and `fault` arrive as `note`, with the original kind recorded; `decision` is refused

      --text-file <PATH>
          The body, as text (`-`: stdin)

      --reply-to <MESSAGE_ID>
          Local messages this answers (repeatable): `--to` must have taken part in each, and the message joins its conversation

      --refs <REF>
          What the message refers to in its own graph (repeatable): a node id or any other reference there. Kept as given in the `relayed` part, never resolved here, since it names the other graph's things

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg relay-in --source-graph <graph-id> --source-id <message-id> --from orchestrator --to orchestrator --kind question --text-file body.txt
```

#### `mdkg msg list`

```text
List mail across mailboxes by kind, read-only: no ack, no shown mark, no purge. A person (`--as human:<name>`) or the holder of `role:orchestrator` runs it, outside an agent's turn. The role holder reads this graph's mail as metadata (`body: withheld`), and one body at a time with `--body`. A body whose retention is up reads as purged. An agent lists its own sent mail with `--mine` (or `--from <itself>`), newest first, with no role and inside its turn too

Usage: mdkg msg list [OPTIONS]

Options:
      --kind <KIND>
          Only these kinds: repeat the flag or separate them with commas (`--kind fault,review_request`). Receipts are left out unless this names `receipt`

      --channel <NAME>
          Mail delivered to this channel's current members, and the posts to it (repeatable). With neither this nor `--to`, every mailbox

      --to <TO>
          Mail delivered to these mailboxes: repeat the flag or separate them with commas

      --from <FROM>
          Only mail from these senders: repeat the flag or separate them with commas. An agent naming only itself lists its own sent mail, as `--mine` does

      --mine
          Your own sent mail, bodies included, newest first: an agent needs no role for it, and may read it inside its turn. Read the next page with `--before <cursor>`

      --state <STATE>
          `unacked` (a delivery in scope is still unacked), `acked` (every delivery in scope is acked) or `any`. Default: `unacked`, or `any` for your own sent mail

      --after <AFTER>
          Only mail after this cursor (the `cursor` a previous call returned)

      --before <BEFORE>
          Only mail before this cursor: the next page of your own sent mail, newest first (the `cursor` a previous call returned)

      --limit <LIMIT>
          At most this many messages: 1 to 200 (default 50). A page also stops before bodies past 1 MiB

      --body <MESSAGE_ID>
          For the holder of `role:orchestrator`, whose list shows metadata only: this one message, whole, with its body (a message id). The state filter still applies: add `--state any` for an acked message

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg list --as human:alice --kind fault,review_request --json
  mdkg msg list --as human:alice --channel dev --kind question --state any
  mdkg msg list --mine --kind handoff --limit 5
```

#### `mdkg msg health`

```text
Each agent's unacked mail: counts by kind and the oldest one's age, with no body, sender or subject. Read-only: no ack, no shown mark, no purge. An agent's `reports_to` sees it, the holder of `role:orchestrator` and a person outside an agent's turn see every agent's

Usage: mdkg msg health [OPTIONS]

Options:
      --agent <AGENT>
          Only these agents (repeat the flag or separate them with commas); each must be one you may see

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg health --json
  mdkg msg health --agent worker-a
```

#### `mdkg msg stats`

```text
`msg health`, with each agent's unanswered questions and decisions (acked or not) and the oldest one's age: counts for gauges, with no body, sender or subject. Read by whoever may read `msg health`. It changes nothing

Usage: mdkg msg stats [OPTIONS]

Options:
      --agent <AGENT>
          Only these agents (repeat the flag or separate them with commas); each must be one you may see

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg msg stats --json
  mdkg msg stats --agent worker-a
```

#### `mdkg msg decisions`

```text
List send-time decision metadata without acknowledging mail. A row does not prove human approval or launcher promotion: the launcher revalidates against its own current configuration before using a decision

Usage: mdkg msg decisions [OPTIONS]

Options:
      --after <AFTER>
          [default: 0]

      --limit <LIMIT>
          [default: 100]

      --message <MESSAGE>
          Only these message IDs (repeatable)

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

### `mdkg channel`

```text
Manage channels: create, join, leave, list

Usage: mdkg channel [OPTIONS] <COMMAND>

Commands:
  create  Create a channel, with you as a member
  join    Add you (or the given mailboxes) to a channel
  leave   Remove you (or the given mailboxes) from a channel
  list    List every channel, with its members and your unacked counts
  help    Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg channel list
  mdkg channel join dev
```

#### `mdkg channel create`

```text
Create a channel, with you as a member

Usage: mdkg channel create [OPTIONS] <NAME>

Arguments:
  <NAME>
          The channel's name: lowercase letters, digits, `.`, `_` and `-`

Options:
      --member <MEMBER>
          Mailboxes to add or remove instead of (for create: besides) you

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg channel create dev
```

#### `mdkg channel join`

```text
Add you (or the given mailboxes) to a channel

Usage: mdkg channel join [OPTIONS] <NAME>

Arguments:
  <NAME>
          The channel's name: lowercase letters, digits, `.`, `_` and `-`

Options:
      --member <MEMBER>
          Mailboxes to add or remove instead of (for create: besides) you

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg channel join dev
```

#### `mdkg channel leave`

```text
Remove you (or the given mailboxes) from a channel

Usage: mdkg channel leave [OPTIONS] <NAME>

Arguments:
  <NAME>
          The channel's name: lowercase letters, digits, `.`, `_` and `-`

Options:
      --member <MEMBER>
          Mailboxes to add or remove instead of (for create: besides) you

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg channel leave dev
```

#### `mdkg channel list`

```text
List every channel, with its members and your unacked counts

Usage: mdkg channel list [OPTIONS]

Options:
      --mine
          Only channels you're a member of

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg channel list
  mdkg channel list --mine --json
```

### `mdkg agents`

```text
Manage definitions and run agents: add, edit, rm, up, status, resume

Usage: mdkg agents [OPTIONS] <COMMAND>

Commands:
  add      Create a committed agent definition in .mdkg/agents/
  edit     Update an agent definition; fields not given stay as they are
  rm       Remove a committed definition, keeping local sessions and history
  up       Wake agents on their mail and run their turns under their policies, until stopped
  prepare  Create or verify a worker's worktree without running a turn. Only outside an agent turn; prints the canonical working directory
  stop     Stop agents: with --drain a turn in flight finishes, then each agent's supervisor admits no more of its turns, and nothing is killed; with --now the supervisor interrupts the turn in flight first. Inside an agent's turn it may drain only that agent
  logs     Show a turn's output, normalized across harnesses, or follow an agent's turns as they run
  turns    List an agent's turns, newest first: each one's id, number, times, outcome and receipt, a page at a time
  events   Replay the supervisors' lifecycle events from a cursor: started, idle, turn started and ended, refused, faulted, draining, exited, stopped, and vanished (killed or crashed). Reads only. `--wait` long-polls for the next events, and `--follow` prints them as they land; both wake when an event is appended, without polling
  status   Show the agents, their policies, and the threads the loop guard paused
  list     List the agents the settings define, each with the layer that defines it and every layer with an entry for it. Reads settings only: nothing is probed and no saved state is read
  use-key  Bill an agent's next turn, one, on your API key, after its subscription hit its usage limit. Nothing charges the key on its own; the agent's policy must allow this (`auth.api_key_fallback`). Refused inside an agent's turn, and for an agent's own actor: a person runs it from their own terminal
  resume   Let a thread the loop guard paused run again, or all of an agent's
  help     Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg agents status
  mdkg agents up --once
```

#### `mdkg agents add`

```text
Create a committed agent definition in .mdkg/agents/

Usage: mdkg agents add [OPTIONS] <AGENT>

Arguments:
  <AGENT>
          The actor name and definition filename, without .json

Options:
      --file <FILE>
          Read a complete definition from this JSON file before applying flags

      --harness <HARNESS>
          [possible values: claude, codex, opencode]

      --role <ROLE>
          [possible values: worker, reviewer]

      --cwd <CWD>


      --worktree
          Give a worker its own worktree (the default without --cwd)

      --model <MODEL>


      --effort <EFFORT>


      --base <BASE>


      --instructions <INSTRUCTIONS>


      --policy <POLICY>
          Per-agent turn policy, as a JSON object

      --delivery <DELIVERY>
          Mail delivery shape (batch by default)

          [possible values: batch, digest]

      --reports-to <REPORTS_TO>
          The actor receiving turn receipts and faults: turn errors and refused replies (default: orchestrator)

      --goal <GOAL>
          The goal node this agent pursues: its `goal next` without an id takes this goal

      --wake-kinds [<WAKE_KINDS>]
          Mail kinds that start a turn (comma-separated or repeated). With no values, disable mail-triggered wakes; --unset wake_kinds restores defaults

      --extends <EXTENDS>
          Reserved remote definition reference; this release does not run it

      --mode <MODE>
          Cross-harness preset (auto; other values are reserved)

      --sandbox <SANDBOX>
          Harness-native sandbox override

      --approvals <APPROVALS>
          Harness-native approvals override

      --unset <UNSET>
          Remove an optional field; repeat for several fields

          [possible values: extends, cwd, worktree, model, effort, base, instructions, policy, allow, protect, reports_to, goal, wake_kinds, mode, sandbox, approvals, follow]

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg agents edit`

```text
Update an agent definition; fields not given stay as they are

Usage: mdkg agents edit [OPTIONS] <AGENT>

Arguments:
  <AGENT>
          The actor name and definition filename, without .json

Options:
      --file <FILE>
          Read a complete definition from this JSON file before applying flags

      --harness <HARNESS>
          [possible values: claude, codex, opencode]

      --role <ROLE>
          [possible values: worker, reviewer]

      --cwd <CWD>


      --worktree
          Give a worker its own worktree (the default without --cwd)

      --model <MODEL>


      --effort <EFFORT>


      --base <BASE>


      --instructions <INSTRUCTIONS>


      --policy <POLICY>
          Per-agent turn policy, as a JSON object

      --delivery <DELIVERY>
          Mail delivery shape (batch by default)

          [possible values: batch, digest]

      --reports-to <REPORTS_TO>
          The actor receiving turn receipts and faults: turn errors and refused replies (default: orchestrator)

      --goal <GOAL>
          The goal node this agent pursues: its `goal next` without an id takes this goal

      --wake-kinds [<WAKE_KINDS>]
          Mail kinds that start a turn (comma-separated or repeated). With no values, disable mail-triggered wakes; --unset wake_kinds restores defaults

      --extends <EXTENDS>
          Reserved remote definition reference; this release does not run it

      --mode <MODE>
          Cross-harness preset (auto; other values are reserved)

      --sandbox <SANDBOX>
          Harness-native sandbox override

      --approvals <APPROVALS>
          Harness-native approvals override

      --unset <UNSET>
          Remove an optional field; repeat for several fields

          [possible values: extends, cwd, worktree, model, effort, base, instructions, policy, allow, protect, reports_to, goal, wake_kinds, mode, sandbox, approvals, follow]

      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg agents rm`

```text
Remove a committed definition, keeping local sessions and history

Usage: mdkg agents rm [OPTIONS] <AGENT>

Arguments:
  <AGENT>


Options:
      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg agents up`

```text
Wake agents on their mail and run their turns under their policies, until stopped

Usage: mdkg agents up [OPTIONS] [AGENTS]...

Arguments:
  [AGENTS]...
          The agents to run (default: configured agents, else saved agents, plus interactive registrations without a headless spec)

Options:
      --once
          Run what's waiting now, then stop

      --max-turns <MAX_TURNS>
          Stop each agent after this many turns

      --wait <WAIT>
          End each idle wait after this many seconds and wait again (at least 30 under a supervisor). Without it an idle wait has no deadline: it ends for mail, a stop, or a retry or cooldown that comes due

      --fresh
          Each agent's first turn starts a new session

      --prompt <PROMPT>
          Instructions for a manual pass. Requires names and --once

      --reply-kind <REPLY_KIND>
          The reply kind for a manual pass

      --limit <LIMIT>
          Override the most messages shown in each turn

      --timeout <TIMEOUT>
          Override the turn timeout in seconds

      --keep-logs
          Keep each turn's logs after importing its reply

      --dry-run
          Print the planned command and prompt. Requires names and --once

      --binary <BINARY>
          The mdkg binary the agents' MCP servers run (default: this one, by its bare name when `PATH` finds this same file, else by its path as invoked)

      --allow-zen
          OpenCode only: allow its Zen models (throwaway smoke turns)

      --json
          Print one JSON envelope per event, a line each

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg agents up
  mdkg agents up --once
  mdkg agents up worker-1 --max-turns 3
```

#### `mdkg agents prepare`

```text
Create or verify a worker's worktree without running a turn. Only outside an agent turn; prints the canonical working directory

Usage: mdkg agents prepare [OPTIONS] <AGENT>

Arguments:
  <AGENT>


Options:
      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg agents prepare worker-1
  mdkg agents prepare worker-1 --json
```

#### `mdkg agents stop`

```text
Stop agents: with --drain a turn in flight finishes, then each agent's supervisor admits no more of its turns, and nothing is killed; with --now the supervisor interrupts the turn in flight first. Inside an agent's turn it may drain only that agent

Usage: mdkg agents stop [OPTIONS] [AGENTS]...

Arguments:
  [AGENTS]...
          The agents to stop

Options:
      --all
          Every agent a running supervisor runs

      --drain
          Let a turn in flight finish, then admit no more

      --now
          Interrupt the turn in flight: SIGINT to its harness, then SIGTERM to the harness's process group after 60 s. The turn is recorded as stopped, the agent's clean path leases are released and those with uncommitted changes kept and named, then the agent stops

      --wait <WAIT>
          Wait up to this many seconds for each agent to stop; exits 6 if a turn is still running then

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg agents stop worker-1 --drain
  mdkg agents stop --all --drain --wait 600
  mdkg agents stop worker-1 --now --wait 120
```

#### `mdkg agents logs`

```text
Show a turn's output, normalized across harnesses, or follow an agent's turns as they run

Usage: mdkg agents logs [OPTIONS] <AGENT>

Arguments:
  <AGENT>
          The agent's name

Options:
      --turn <TURN>
          Only this turn (its turn id)

      --follow
          Keep following: a turn until it ends, or the agent's turns for good

      --after <AFTER>
          Start after this position: `<turn_id>:<seq>`, `<turn_id>:end` or `turn:<N>` (with --turn, a plain seq too)

      --native
          Also show native events no mapping covers

      --json
          Print NDJSON, one turn output event per line

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg agents logs worker-1
  mdkg agents logs worker-1 --follow --json
  mdkg agents logs worker-1 --follow --after turn:1 --json
```

#### `mdkg agents turns`

```text
List an agent's turns, newest first: each one's id, number, times, outcome and receipt, a page at a time

Usage: mdkg agents turns [OPTIONS] <AGENT>

Arguments:
  <AGENT>
          The agent's name

Options:
      --limit <LIMIT>
          At most this many turns, newest first (default 50, at most 500)

      --before <BEFORE>
          Only turns numbered below N: pass the last page's `next_before`

      --turn <TURN>
          Only turn number N

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg agents turns worker-1 --json
  mdkg agents turns worker-1 --limit 20 --before 41 --json
  mdkg agents turns worker-1 --turn 7 --json
```

#### `mdkg agents events`

```text
Replay the supervisors' lifecycle events from a cursor: started, idle, turn started and ended, refused, faulted, draining, exited, stopped, and vanished (killed or crashed). Reads only. `--wait` long-polls for the next events, and `--follow` prints them as they land; both wake when an event is appended, without polling

Usage: mdkg agents events [OPTIONS]

Options:
      --after <AFTER>
          Only events after this cursor: pass the last page's `cursor`

      --limit <LIMIT>
          At most this many events, oldest first (default 200, at most 1000)

      --wait <SECS>
          When nothing follows the cursor, wait up to this many seconds (at most 600) for an event, then answer the page: a long poll. A reset, or an open supervisor found gone, also answers it

      --follow
          Keep reading: print a page each time events land, until stopped. With --json, each page is one envelope on one line

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg agents events --json
  mdkg agents events --after <cursor> --json
  mdkg agents events --after <cursor> --wait 60 --json
  mdkg agents events --follow --json
```

#### `mdkg agents status`

```text
Show the agents, their policies, and the threads the loop guard paused

Usage: mdkg agents status [OPTIONS]

Options:
      --no-probe
          Run no probe: no harness login check, Keychain listing or billing read, so it's cheap to poll. `auth` and `billing` are left out

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg agents status
  mdkg agents status --json
  mdkg agents status --no-probe --json
```

#### `mdkg agents list`

```text
List the agents the settings define, each with the layer that defines it and every layer with an entry for it. Reads settings only: nothing is probed and no saved state is read

Usage: mdkg agents list [OPTIONS]

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg agents list
  mdkg agents list --json
```

#### `mdkg agents use-key`

```text
Bill an agent's next turn, one, on your API key, after its subscription hit its usage limit. Nothing charges the key on its own; the agent's policy must allow this (`auth.api_key_fallback`). Refused inside an agent's turn, and for an agent's own actor: a person runs it from their own terminal

Usage: mdkg agents use-key [OPTIONS] <AGENT>

Arguments:
  <AGENT>
          The agent's name (its actor id)

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg agents use-key worker-1
```

#### `mdkg agents resume`

```text
Let a thread the loop guard paused run again, or all of an agent's

Usage: mdkg agents resume [OPTIONS] <AGENT>

Arguments:
  <AGENT>
          The agent's name (its actor id)

Options:
      --thread <THREAD>
          Clear only this loop-guard thread. Without it, an interactive receiver also waits for a new primary prompt to select its route

      --store <STORE>
          Confirm the current physical store when retaining a foreign record

      --archive-context
          Preserve full recovery context in an immutable archive

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg agents resume worker-1
  mdkg agents resume worker-1 --thread <thread>
```

### `mdkg auth`

```text
The API key fallback's helper: `auth key <provider>`

Usage: mdkg auth [OPTIONS] <COMMAND>

Commands:
  key   Print the API key the fallback bills, for a harness's key helper (`anthropic` or `openai`); refuses a terminal
  help  Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg auth key anthropic
```

#### `mdkg auth key`

```text
Print the API key the fallback bills, for a harness's key helper (`anthropic` or `openai`); refuses a terminal

Usage: mdkg auth key [OPTIONS] <PROVIDER>

Arguments:
  <PROVIDER>
          `anthropic` (Claude) or `openai` (Codex)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg auth key anthropic
```

### `mdkg hooks`

```text
What an agent harness's hooks run: one router (`hooks run`) for the mail notice, the stop reminders, the idle wake and the lease guards.

Reads the harness's hook input on stdin and prints its output. Says nothing outside a graph; never shows a message's body. `hook` is an alias, and `start|stop|wait|edit` are 0.7.0's commands, kept for one release.

Usage: mdkg hooks [OPTIONS] <COMMAND>

Commands:
  run    The router each native hook entry calls: reads the harness's hook input on stdin, runs the rules for its event, prints the harness's output
  start  Turn or session start, and each prompt (alias of `run`, for one release)
  stop   Before the agent stops (alias of `run`, for one release)
  wait   An idle session's wait for mail (alias of `run`, for one release)
  edit   Before a tool call (alias of `run`, for one release)
  help   Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg hooks run --harness claude --native PreToolUse
  mdkg hooks run --harness opencode --native context
  mdkg hook start --harness claude
```

#### `mdkg hooks run`

```text
The router each native hook entry calls: reads the harness's hook input on stdin, runs the rules for its event, prints the harness's output

Usage: mdkg hooks run [OPTIONS] --harness <HARNESS> --native <NATIVE> [-- <ARGS>...]

Arguments:
  [ARGS]...
          git only: the hook's own arguments (pre-push's remote and URL)

Options:
      --harness <HARNESS>
          The adapter calling: claude, codex, opencode, or git (its own `pre-commit` and `pre-push` hooks)

          [possible values: claude, codex, opencode, git]

      --native <NATIVE>
          The harness's own name for the event: Claude's and Codex's `SessionStart`, `UserPromptSubmit`, `PreToolUse` and `Stop`, OpenCode's `context`, `tool.execute.before` and `session.execution.succeeded`, and `idle` for an idle session's wait

      --timeout <TIMEOUT>
          The idle wait only: how long to wait for mail, in seconds

          [default: 3000]

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg hooks start`

```text
Turn or session start, and each prompt (alias of `run`, for one release)

Usage: mdkg hooks start [OPTIONS] --harness <HARNESS>

Options:
      --harness <HARNESS>
          The harness calling: claude, codex or opencode

          [possible values: claude, codex, opencode]

      --timeout <TIMEOUT>
          `wait` only: how long to wait for mail, in seconds

          [default: 3000]

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg hooks stop`

```text
Before the agent stops (alias of `run`, for one release)

Usage: mdkg hooks stop [OPTIONS] --harness <HARNESS>

Options:
      --harness <HARNESS>
          The harness calling: claude, codex or opencode

          [possible values: claude, codex, opencode]

      --timeout <TIMEOUT>
          `wait` only: how long to wait for mail, in seconds

          [default: 3000]

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg hooks wait`

```text
An idle session's wait for mail (alias of `run`, for one release)

Usage: mdkg hooks wait [OPTIONS] --harness <HARNESS>

Options:
      --harness <HARNESS>
          The harness calling: claude, codex or opencode

          [possible values: claude, codex, opencode]

      --timeout <TIMEOUT>
          `wait` only: how long to wait for mail, in seconds

          [default: 3000]

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg hooks edit`

```text
Before a tool call (alias of `run`, for one release)

Usage: mdkg hooks edit [OPTIONS] --harness <HARNESS>

Options:
      --harness <HARNESS>
          The harness calling: claude, codex or opencode

          [possible values: claude, codex, opencode]

      --timeout <TIMEOUT>
          `wait` only: how long to wait for mail, in seconds

          [default: 3000]

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

### `mdkg install`

```text
Set up Claude Code, Codex and OpenCode for this project.

Writes exactly the projections .mdkg/config.json lists: MCP configs, the AGENTS.md block, skill mirrors and, with --hooks, hooks. --enable and --disable change the list, then sync. --setup moves the clone to the graph ref (personal, professional or local); --checkout-mode moves it back.

Usage: mdkg install [OPTIONS]

Options:
      --dry-run
          Show what would change and write nothing

      --undo
          Put back everything install changed here, exactly as it was; refuses where a file was edited since

      --binary <BINARY>
          The mdkg binary the MCP configs run (default: this one, by its bare name when `PATH` finds this same file, else by its path as invoked)

      --enable <LIST>
          Projections to add to the config's list, comma-separated: agents-md, mcp:claude, mcp:codex, mcp:opencode, skills:.agents/skills, skills:.claude/skills, hooks:claude, hooks:codex, hooks:opencode, hooks:git

      --disable <LIST>
          Projections to take off the list, comma-separated; mdkg's part of their files is removed, the rest kept

      --setup <SETUP>
          Move this clone to the graph ref, or set its setup again: `personal` (the graph syncs with origin), `professional` (with --graph-remote, a private repository of your own, so the company remote is never touched) or `local` (no remote). Nothing is pushed until a person approves the remote

          Possible values:
          - personal:     `graph.remote = origin`: the graph syncs with the code's own remote
          - professional: `graph.remote` is a private repository of your own, so the company remote is never touched
          - local:        No remote

      --graph-remote <REMOTE>
          The professional setup's graph remote: an existing remote that shares no URL with another

      --publish-design
          Allow publishing design to the code base for a professional or local setup (personal allows it already)

      --view
          Create or refresh .worktrees/graph, a detached, read-only view of the graph ref

      --hooks
          Install the hook projections the config lists (hooks:git, hooks:claude, hooks:codex, hooks:opencode). Hooks are opt-in: without this, install skips any not already installed in this checkout, and `--enable hooks:<name>` asks for that one. The shared hook files install writes are ignored: in .git/info/exclude for the professional setup, in .gitignore otherwise. Claude's per-user .claude/settings.local.json goes in .git/info/exclude when install creates it

      --checkout-mode
          Go back to checkout mode (0.7.0's layout) in this build: unsets mdkg.graph.ref and keeps the graph ref

      --mcp-actor <ACTOR>
          The actor the MCP servers it registers start as: install sets MDKG_ACTOR to it in each mcp:* entry's environment, keeping the entry's other variables. Everyone who starts a server from a committed config acts as this name

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg install --enable agents-md,mcp:claude,skills:.claude/skills --dry-run
  mdkg install
  mdkg install --disable mcp:opencode
  mdkg install --setup local --dry-run
  mdkg install --setup professional --graph-remote mine
  mdkg install --hooks
```

### `mdkg store`

```text
List or restore copies of the coordinator store

Usage: mdkg store [OPTIONS] <COMMAND>

Commands:
  snapshot   Capture a standalone coordinator snapshot into a new local file
  verify     Verify the integrity and recorded log head of a closed snapshot
  snapshots  List the copies of the coordinator store taken before upgrades and restores
  restore    Put a store copy back
  help       Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg store snapshots
```

#### `mdkg store snapshot`

```text
Capture a standalone coordinator snapshot into a new local file

Usage: mdkg store snapshot [OPTIONS] <DESTINATION>

Arguments:
  <DESTINATION>


Options:
      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg store verify`

```text
Verify the integrity and recorded log head of a closed snapshot

Usage: mdkg store verify [OPTIONS] <SNAPSHOT>

Arguments:
  <SNAPSHOT>


Options:
      --json


  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg store snapshots`

```text
List the copies of the coordinator store taken before upgrades and restores

Usage: mdkg store snapshots [OPTIONS]

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg store snapshots
  mdkg store snapshots --json
```

#### `mdkg store restore`

```text
Put a store copy back.

Stop every process using the repository's store first: commands, the MCP server and the launcher.

Usage: mdkg store restore [OPTIONS] <SNAPSHOT>

Arguments:
  <SNAPSHOT>
          The copy: a path, or a file name beside the store

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg store restore <copy>
```

### `mdkg anchor`

```text
Write the record chain's head hash to an anchor file.

The file is .mdkg/anchors/<store-id>.json, for you to commit.

Usage: mdkg anchor [OPTIONS]

Options:
      --force
          Replace an anchor the chain no longer holds (after a restore)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg anchor
```

### `mdkg export`

```text
Export work state as a bundle anyone can verify.

`--work` writes the coordinator's record chain.

Usage: mdkg export [OPTIONS]

Options:
      --work
          The coordinator's record chain

      --out <OUT>
          Where to write it (default: mdkg-work-<store>-<seq>.jsonl here)

      --force
          Replace the file if it exists

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg export --work
  mdkg export --work --out work.jsonl
```

### `mdkg verify`

```text
Verify a work bundle, or this repository's store, against an anchor.

Verifying a bundle needs no repository.

Usage: mdkg verify [OPTIONS] [BUNDLE]

Arguments:
  [BUNDLE]
          The bundle; without one, the repository's store

Options:
      --anchor <ANCHOR>
          The anchor to check against (default for the store: the graph's own)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg verify work.jsonl
  mdkg verify
```

### `mdkg guard`

```text
Check the repository's architecture rules against its baselines.

guard.toml at the repository root names the checks and the folder of their baselines: spawn-allowlist, one-spawner, timer-allowlist, cli-op-modules, not-moved, process-table, git-spawn-budgets, layers, file-size, script-files, clippy-lints, negative-kill, test-hygiene, interim, clippy-expect and deny-exceptions. Exit codes: 0 no violations; 2 a violation (guard.violation); 3 no guard.toml (guard.config_missing); 1 invalid configuration or input; 4 the sources can't be read.

Usage: mdkg guard [OPTIONS]

Options:
      --measured <MEASURED>
          A measurement for git-spawn-budgets: a JSON object of each command's git process count. Without one, only that check's baseline is read

      --cargo-metadata <FILE>
          Current workspace JSON from cargo metadata --no-deps --format-version 1. Without this file, only the layer policy is checked

      --base <REF>
          Reject baseline growth since REF unless the branch's own commits (those neither REF nor the main ref reaches) have a DECISION: line naming its kind: owner, expiry, split, count or script-files. Growth main already has isn't the branch's. Use the branch's cut point or the main it last merged: over a range crossing other tasks' landings, approvals apply across the range

      --clippy <FILE>
          Output of cargo clippy --workspace --all-targets --message-format=json for clippy-lints, run with -W for each lint it lists, whose counts it reports. Without this file, only that check's baseline is read

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg guard
  mdkg guard --base main
  mdkg guard --measured spawns.json --json
```

### `mdkg migrate`

```text
Bring a 0.6 graph onto format 0.7.

Plan with --dry-run, then --apply <hash>; --status shows how far it got, and --rollback reverts it.

Usage: mdkg migrate [OPTIONS] <--dry-run|--apply <HASH>|--rollback|--status>

Options:
      --dry-run
          Print the plan and its hash; write nothing unless --plan-out is given

      --plan-out <DIR>
          With --dry-run: export plan.json and any rewrite-refs.patch into a fresh or empty directory outside the checkout for review; default writes nothing

      --apply <HASH>
          Apply the plan with this hash (from --dry-run) in one commit, or finish one that stopped part way

      --rollback
          Revert the migration: the old graph, commit and store come back

      --status
          Show how far the last migration got

      --rewrite-refs
          With --apply: also apply the planned patch to AGENTS.md, CLAUDE.md, skills and scripts (exportable for review via `--dry-run --plan-out`)

      --force
          With --rollback: restore the store even though it changed since the migration (the changes since are lost)

      --work-history <WHERE>
          With --dry-run or --apply: where the work history goes. `git` keeps checkpoints, finished tests, event logs and progress sections in git; `store` moves them to the coordinator store's log, as 0.7.0 did. Default: `git` when the graph commits its work (its config's `work.location`, which is `git` for every 0.6 graph)

          [possible values: git, store]

      --restore-history
          With --dry-run or --apply: on a graph already migrated, bring back into git, in one commit, the checkpoints, finished tests and event logs the migration moved to the store, read from the migration commit's parent

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg migrate --dry-run
  mdkg migrate --apply <hash>
  mdkg migrate --status
```

### `mdkg version`

```text
Show which build this is: version, commit, dirty tree, build date

Usage: mdkg version [OPTIONS]

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg version --json
```

### `mdkg init`

```text
Start a graph here: config, setup README and the shipped skills.

Also registers the `mdkg-node` merge driver in the local Git config when run in a Git repository. Enable integrations with `install --enable`. See .mdkg/README.md for setup.

Usage: mdkg init [OPTIONS]

Options:
      --work <WORK>
          Where work lives: local beside the store (default), or shared in git. Asked for when run in a terminal

          Possible values:
          - local:  Work stays on this machine, beside the coordinator store (default)
          - shared: Work definitions are shared through git

      --prompt-for-work
          Without --work, refuse with init.work_needed (after init's checks, before it writes) instead of starting local work, so the caller can ask where work lives and run again with --work. A terminal asks without it

      --branch-pattern <PATTERN>
          The branch each agent works on; must hold `{agent}` (default `agent/{agent}`)

      --worktree-pattern <PATTERN>
          Each agent's worktree, relative to the main checkout; must hold `{agent}` (default `.worktrees/{agent}`)

      --graph-only
          Write the config and setup README, without the shipped skills. Integrations stay opt-in (`install --enable`)

      --dry-run
          Show what would change and write nothing

      --in-checkout
          In ref mode (`mdkg.graph.ref` set), write `.mdkg/` into this checkout as 0.7.0 did, instead of creating the graph ref

      --new-graph
          Start a new graph even though a fetched ref (any `refs/remotes/...` whose tip has a committed `.mdkg/config.json`) may hold this repository's graph, or git couldn't check. Without it, init refuses; for a graph it found, it names both ways to get it: merge the team's default branch (checkout mode) or `install` (ref mode)

      --setup <SETUP>
          Start the graph straight on the graph ref (refs/heads/mdkg-sync) in this setup, as `install --setup` names them: `personal` (the graph syncs with origin), `professional` (with --graph-remote) or `local` (no remote). No branch gets a commit and the checkout is unchanged; nothing is pushed. Refused, before anything is written, when the clone already has a graph: at the checkout's root (`install --setup` moves it), staged but missing, nested below the root, in any other worktree of the clone, on the graph ref, or `mdkg.graph.ref` set already; and when a fetched branch sits at the setup's own graph destination

          Possible values:
          - personal:     `graph.remote = origin`: the graph syncs with the code's own remote
          - professional: `graph.remote` is a private repository of your own, so the company remote is never touched
          - local:        No remote

      --graph-remote <REMOTE>
          With --setup professional: the graph remote, an existing remote that shares no URL with another

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg init
  mdkg init --dry-run
```

### `mdkg doctor`

```text
Check this setup: build, PATH, git, config, graph, store, mirrors, MCP, agents, hooks.

Changes nothing, except --repair adds missing clone-local graph identity records.

Usage: mdkg doctor [OPTIONS]

Options:
      --repair
          Add missing clone-local graph identity records only; never sync projections

      --strict
          Fail on warnings too

      --only <ONLY>
          Run one check only. `store` reads the coordinator store's schema and mail schema versions, and whether this build would upgrade it, read-only, without upgrading it or reading any other file (no config, projection or harness file), so it's cheap to poll

          Possible values:
          - store: The coordinator store's versions

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg doctor
  mdkg doctor --json
```

### `mdkg skills`

```text
List, show, validate, add and sync skills in .mdkg/skills

Usage: mdkg skills [OPTIONS] <COMMAND>

Commands:
  list      List the skills
  show      Show one skill: its frontmatter and its SKILL.md body
  validate  Check every skill (or one) and that the mirrors match it
  add       Add a skill the binary ships (`mdkg-workflow` or `mdkg-capability-advisor`) to `.mdkg/skills/`, and mirror it. In ref mode it's published on the graph ref, and `install` mirrors it
  sync      Copy `.mdkg/skills/` into the mirror folders agents read
  help      Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg skills list
  mdkg skills show <slug>
```

#### `mdkg skills list`

```text
List the skills

Usage: mdkg skills list [OPTIONS]

Options:
      --tags <TAGS>
          Comma-separated tags (such as `stage:plan`)

      --tags-mode <TAGS_MODE>
          Whether skills need any or all of the tags (default any)

          [possible values: any, all]

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg skills list
  mdkg skills list --tags stage:plan --json
```

#### `mdkg skills show`

```text
Show one skill: its frontmatter and its SKILL.md body

Usage: mdkg skills show [OPTIONS] <SLUG>

Arguments:
  <SLUG>
          The skill's slug (its folder name)

Options:
      --meta
          Omit the body

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg skills show mdkg-workflow
  mdkg skills show mdkg-workflow --meta
```

#### `mdkg skills validate`

```text
Check every skill (or one) and that the mirrors match it

Usage: mdkg skills validate [OPTIONS] [SLUG]

Arguments:
  [SLUG]
          Only this skill

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg skills validate
  mdkg skills validate mdkg-workflow --json
```

#### `mdkg skills add`

```text
Add a skill the binary ships (`mdkg-workflow` or `mdkg-capability-advisor`) to `.mdkg/skills/`, and mirror it. In ref mode it's published on the graph ref, and `install` mirrors it

Usage: mdkg skills add [OPTIONS] <SLUG>

Arguments:
  <SLUG>
          The shipped skill's slug

Options:
      --replace
          Replace a copy that differs from what the binary ships (an older version, or the project's own changes) with the shipped one

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg skills add mdkg-workflow
  mdkg skills add mdkg-capability-advisor
  mdkg skills add mdkg-workflow --replace
```

#### `mdkg skills sync`

```text
Copy `.mdkg/skills/` into the mirror folders agents read

Usage: mdkg skills sync [OPTIONS]

Options:
      --dry-run
          Show what would change and write nothing

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg skills sync --dry-run
  mdkg skills sync
```

### `mdkg source`

```text
Pin sources and check the nodes that point at them

Usage: mdkg source [OPTIONS] <COMMAND>

Commands:
  add       Pin a repository as a source in .mdkg/sources.json
  status    List the sources and each node that points at one, with its state
  diff      Show what changed in a node's source since it recorded its digest
  fetch     Fetch each source's locked commit, so it reads with no network
  outdated  Ask each source's remote where its branch or tag is now
  update    Move a source to a newer commit, and list the nodes that drift
  help      Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg source status
  mdkg source diff <node>
```

#### `mdkg source add`

```text
Pin a repository as a source in .mdkg/sources.json.

Pins --commit, or a local repository's HEAD. Writes only the lock, for you to commit, with no network: a remote one (git+https://, git+ssh://, a GitHub URL or user@host:path) needs --commit, and `source fetch` checks it.

Usage: mdkg source add [OPTIONS] <NAME> <URL>

Arguments:
  <NAME>
          The source's name: a-z, 0-9, `.`, `_` and `-`

  <URL>
          A git+file:// URL or an absolute path; git+https://, git+ssh://, a GitHub URL or user@host:path

Options:
      --commit <COMMIT>
          The full commit to pin (needed for a remote; default for a local repository: its HEAD)

      --ref <ref>
          A remote's branch or tag to follow (default: its HEAD)

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg source add guides git+file:///srv/guides
  mdkg source add guides /srv/guides --commit <full commit>
  mdkg source add guides https://github.com/example/guides --ref main --commit <full commit>
```

#### `mdkg source status`

```text
List the sources and each node that points at one, with its state.

Reads only this repository's files and the source cache, never the network.

Usage: mdkg source status [OPTIONS] [NAME]

Arguments:
  [NAME]
          Only this source (`.` for this repository)

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg source status
  mdkg source status guides --json
```

#### `mdkg source diff`

```text
Show what changed in a node's source since it recorded its digest

Usage: mdkg source diff [OPTIONS] <NODE>

Arguments:
  <NODE>
          The node: an id, a qid or a unique prefix

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg source diff <node>
```

#### `mdkg source fetch`

```text
Fetch each source's locked commit, so it reads with no network.

Into this machine's source cache, shared by every worktree. A commit the cache already has isn't fetched again. Writes no graph file.

Usage: mdkg source fetch [OPTIONS] [NAME]

Arguments:
  [NAME]
          Only this source (default: every one)

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg source fetch
  mdkg source fetch guides --json
```

#### `mdkg source outdated`

```text
Ask each source's remote where its branch or tag is now.

Fetches nothing and writes no file.

Usage: mdkg source outdated [OPTIONS] [NAME]

Arguments:
  [NAME]
          Only this source (default: every one)

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg source outdated
  mdkg source outdated guides --json
```

#### `mdkg source update`

```text
Move a source to a newer commit, and list the nodes that drift.

Fetches --to (default: the source's ref, else the remote's HEAD), pins the lock row to its commit, and reports each node pointing at the source whose target bytes changed. Writes only the lock, for you to commit; the nodes' digests are left as they are.

Usage: mdkg source update [OPTIONS] <NAME>

Arguments:
  <NAME>
          The source to move

Options:
      --to <TO>
          A full commit, or a branch or tag

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg source update guides
  mdkg source update guides --to v2.0
  mdkg source update guides --to <full commit> --json
```

### `mdkg schema`

```text
Print the JSON Schema of a command's output.

Run mdkg schema without a name to list schema IDs such as mdkg.msg.send.v1. To print one schema, supply the command name, joining subcommands with dots (msg.send for msg send).

The listed room.* schemas belong to the deprecated room alias. Use channel and its channel.* schemas instead.

Usage: mdkg schema [OPTIONS] [COMMAND]

Arguments:
  [COMMAND]
          Command name in dotted form for subcommands (default: list schema IDs)

Options:
      --out <OUT>
          Write every schema into this folder instead

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg schema msg.send
  mdkg schema agents.status
```

### `mdkg serve`

```text
Serve this graph over a Unix socket and optional loopback TCP.

The network API is still a draft. Use `serve status` to check whether the local API is running.

Usage: mdkg serve [OPTIONS]
       mdkg serve <COMMAND>

Commands:
  status  Whether this repository's serve is running, from serve.json
  help    Print this message or the help of the given subcommand(s)

Options:
      --listen <ADDR:PORT>
          Also listen on loopback TCP, 127.0.0.1:<port> or [::1]:<port>, with a bearer token (overrides `serve.listen`)

      --json
          Print the start as one JSON envelope

      --peer <NAME>
          Restrict stdio to this enrolled peer

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg serve status`

```text
Whether this repository's serve is running, from serve.json

Usage: mdkg serve status [OPTIONS]

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

### `mdkg machine`

```text
This machine: its harnesses and whether each is signed in (`machine show`). Enrolment commands aren't built yet

Usage: mdkg machine [OPTIONS] [COMMAND]

Commands:
  show  This machine's harnesses: whether each is installed, its version, whether it is signed in (true, false, or null when that can't be told), and the command that signs it in
  join  Route this checkout to its graph's store on the machine that owns it: every command and MCP tool then runs there, over the transport, and this checkout's own store is never opened
  help  Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

#### `mdkg machine show`

```text
This machine's harnesses: whether each is installed, its version, whether it is signed in (true, false, or null when that can't be told), and the command that signs it in.

Each harness is asked with its own check (`claude auth status`, `codex login status`); OpenCode keeps its own config, so it is null. No account, login method or key is shown, and no Keychain entry is read or listed.

Usage: mdkg machine show [OPTIONS]

Options:
      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg machine show
  mdkg machine show --json
```

#### `mdkg machine join`

```text
Route this checkout to its graph's store on the machine that owns it: every command and MCP tool then runs there, over the transport, and this checkout's own store is never opened.

Runs `status` over the transport, which the far side answers only for GRAPH_ID; then writes `machine.id` and `reach.<GRAPH_ID>` to the machine-local config (<git common dir>/mdkg/config.local.json) only. A failed check writes nothing.

Usage: mdkg machine join [OPTIONS] --machine <ID> --host <ID> --host-root <PATH> --transport <ARGV>... <GRAPH_ID>

Arguments:
  <GRAPH_ID>
          The graph's id, as its `.mdkg/config.json` names it

Options:
      --machine <ID>
          This machine's name (`machine.id`)

      --host <ID>
          The machine that owns the graph's store

      --host-root <PATH>
          The graph's root on that machine: the far side's `--root`

      --peer <NAME>
          Enrolled hub peer. Place before --transport

      --transport <ARGV>...
          The program and arguments that reach that machine's mdkg (the far mdkg's absolute path last); `--root <PATH> serve --stdio` follows them. Everything after it is the transport

      --json
          Print JSON

  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).

Examples:
  mdkg machine join 0192f3a4-0000-7000-8000-000000000001 --machine mac --host build-box --host-root /srv/repo/.worktrees/graph --transport ssh build-box /usr/local/bin/mdkg
```

### `mdkg git-serve`

```text
The receiving side of git between machines: the ssh forced command `authorized_keys` names for a machine's key, run by sshd as the repository owner

Usage: mdkg git-serve [OPTIONS] <MACHINE_ID>

Arguments:
  <MACHINE_ID>
          The machine whose key this is, as approved for the graph

Options:
  -h, --help
          Print help (see a summary with '-h')

Global options:
  -r, --root <ROOT>
          Run against this repository root (default: the current directory)

      --as <ACTOR>
          Act as this actor in coordination commands.

          The CLI defaults to $MDKG_ACTOR, then the worktree's folder name. Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent whose saved location or committed definition is its folder, then the worktree pattern's name, else none: it has no folder-name fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR for MCP tools that need an actor.

      --allow-store-upgrade
          Let this command upgrade a managed coordinator store.

          The store is copied first. Any build upgrades an unmanaged store unasked; one whose machine-local config (<git common dir>/mdkg/ config.local.json) sets coordination.store.managed is upgraded only by its host's activation or with this. With MDKG_REFUSE_STORE_UPGRADE set to anything but empty or `0`, this process (a command, `mdkg mcp` or `mdkg serve`) upgrades no store, with this or without it. The variable doesn't bind a host that links mdkg in process: its graph opens upgrade only under the host's own activation.

      --read-only
          Never write the coordinator store.

          The store is never created, upgraded, recovered or checkpointed. Eligible commands are `status`, `agents status`, `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, `orient`, `handover --dry-run`, `store verify`, `main contains`, `main receipt`, `main wave --dry-run`, `session turns`, `session events`, `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`, `msg thread` and `events wait`. Other commands are refused with `store.read_only` (exit 1).

          Status observations, graph index updates and mail read marks are skipped.

          A strict read of an idle WAL coordinator with neither `-wal` nor `-shm` returns no snapshot with `store.read_idle_wal`. A wait returns an empty observation. Commands that require a snapshot exit 1. In that case `show`, `list` and `search` skip the coordinator with a `store.read_only` warning and omit leases and states.

      --traceparent <TRACEPARENT>
          Carry this W3C traceparent in every coordination record the command writes (default: $TRACEPARENT).

          Leases, changesets, status marks and sent mail note it in their log records, never in a node. An invalid value is refused here and ignored in $TRACEPARENT. A long-running `serve`, `agents up` or `msg watch` reads only the flag; `mcp` passes its trace to its tool calls, and `serve` never passes its own to a request.

      --as-caller-pid <PID>
          Judge this command by the process with this pid, not by itself.

          For a local service that runs commands for its clients: the pid is the proof. The live turn that process runs in is found from the repository's live-turn records by its ancestry; that turn's agent is the actor and its worktree the folder, and the turn checks walk that process's ancestry instead of this one's, by the same rules. A process in no turn is a session with none, in its own working folder (read from the process). Nothing is read from the environment. Only `status`, `agents status`, `holds`, `msg send`, `msg inbox`, `msg thread`, `msg ack` and `msg forward` take it, and only when this command's parent is a program `coordination.trusted_callers` in the user config names, or one directly in a folder it names (`run.caller_untrusted`); a process that has exited, or whose turn (or, in no turn, folder) can't be read, is refused (`run.caller_unreadable`).
```

## Anchor output

`mdkg anchor` prints the anchor path to commit. When there are new
records to checkpoint, it adds a line counting distinct actors by
kind (launcher, named and system). For example:

~~~text
anchored store <store> at seq 42 (<hash>) in .mdkg/anchors/<store>.json; commit it
checkpoint 42: records 1 to 41; actors: launcher 35, named 2 (full list: --json)
~~~

When `mdkg anchor --json` records a checkpoint, `data.checkpoint.actors`
includes the complete sorted actor list. A successful repeat with no new
records prints only the path line and omits `data.checkpoint` in JSON.
Verified by anchor_text_counts_actors_and_json_keeps_the_complete_list
in crates/mdkg-cli/tests/work.rs.

## Doctor build warnings

Doctor prints one builds row with the stale process count, current and
observed builds, and PIDs grouped by build and process kind. For example:

~~~text
warn builds   mixed mdkg builds: 2 stale launcher/MCP process(es); current 0.7.5 at <new> (clean, built <date>); 0.7.5 at <old> (clean, built <date>): launcher pids [123, 456]
  hint: restart stale launcher and MCP processes after upgrading mdkg
~~~

JSON retains the builds check and its coded diagnostic. The same grouped
warnings appear in agents status and frozen-checkout diagnostics, for
Claude, Codex and OpenCode supervisors alike. Verified by
mixed_live_builds_warn_in_doctor_and_status_text_and_json in
crates/mdkg-cli/tests/process_builds.rs and
warnings_group_pids_by_full_build_and_preserve_independent_problems in
crates/mdkg-run/src/builds.rs.

## Graph identity repair

Plain doctor previews the exact clone-local Git identity records that
are missing for an existing, validated graph checkout. For example:

~~~text
warn graph_identity identity repair would write: git config --local --add mdkg.graph.<graph-id>.worktree graph
~~~

Run mdkg doctor --repair to add those records. Repeating it is a no-op.
It keeps conflicting records and refuses dirty graph checkouts, never
advances the checkout or syncs Claude, Codex or OpenCode projections.
This works from the primary, graph or ordinary sibling checkout.
A subgraph source_path under a Git submodule belongs to that separate
repository: parent install and repair skip its identity. Repair or install
the submodule's own graph checkout from that repository instead. A workspace
under a gitlink is still refused because workspaces belong to the parent.
Correct it to a subgraph declaration on the configured main ref, then rerun
install: its guarded fast-forward precedes identity validation. A preview
checks the pinned target tree when that update can proceed. If install
advances the checkout before refusing identity publication, its error names
the updated commit. Doctor never advances the checkout. Repair uses the
shared clone-local graph coordination lock, which may create its lock file.
Verified by doctor_identity_repair_previews_only_identity_writes_and_is_idempotent,
doctor_identity_repair_preserves_conflicts_and_dirty_checkouts,
doctor_identity_repair_adds_only_missing_declared_ids_without_advancing_head,
doctor_identity_repair_finds_moved_graph_from_an_ordinary_sibling,
concurrent_doctor_identity_repairs_do_not_duplicate_records,
doctor_identity_repair_explains_declared_submodule_workspace_boundary,
install_skips_submodule_subgraphs_and_records_only_the_parent,
install_heals_a_refused_gitlink_workspace_after_correction_on_main,
subgraph_symlink_and_blob_parents_refuse_and_preserve_identity_records and
install_identity_refusal_reports_an_already_completed_fast_forward in
crates/mdkg-cli/tests/install_worktree.rs.

## Exit codes

These are the standard CLI exit codes. In a JSON envelope,
`diagnostics` carry the stable code for the result.

`hooks run` can use exit 2 to signal a block or wake to the harness.
`git-serve` passes through Git's exit status and uses exit 1 for its
own refusals. Shells can report signal termination as 128 plus the
signal number. `events wait` exits 0 on timeout and returns
`event: null` in JSON.

| Exit | Means |
|---|---|
| 0 | Success, warnings included |
| 1 | Bad arguments: an unknown command or flag, a missing or bad value |
| 2 | A check found errors: `validate`, `verify`, `doctor`, `skills validate`, `entry gate` or `export`'s anchor check, or a write refused because the graph it would leave doesn't validate |
| 3 | A lookup reported no match, such as `agents logs` for an unknown agent or `goal next` with no active goal. The status depends on the command: `agents stop` exits 1 for an unknown agent, and `goal current` exits 0 with no active goal. |
| 4 | The graph, store or Keychain can't be read or written, or another failure |
| 5 | A conflict or refusal based on current state, such as a lease someone else holds, a claim blocked by task template placeholders, or `migrate --dry-run` on an already migrated graph. Read the diagnostic before retrying. |
| 6 | `msg wait` or `agents stop --wait` ran out of time |
| 7 | A handle names several nodes; the diagnostic lists them |
| 69 | The graph's store is on another machine (a reach entry in the machine-local config), and its transport couldn't be started or exited without an answer. Nothing ran locally. |
