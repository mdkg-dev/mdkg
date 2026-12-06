# Concepts

mdkg keeps design knowledge in markdown files in git. Work definitions are
also markdown, local by default or committed with shared work; coordination
lives in a local store. This page explains the few ideas
everything else builds on. The examples are real output from a fresh
repository with a little code in it (`src/parser.rs`), where Ada plans an
importer, and, for migration, a small 0.6 graph. Ada's repository was
made with `mdkg init --work shared`, so its work nodes are committed files
under `.mdkg/work/`; under the default local work they live under
`.git/mdkg/work/root/` instead ([below](#where-work-lives-local-or-shared)).
Ids and times will differ in yours; `info` lines and some hints are left
out, and long lines are cut short with `…`.

## Two planes

mdkg splits what it keeps by how long it lasts.

| | Knowledge | Coordination |
|---|---|---|
| What | Goals, decisions, designs, rules, skills, task definitions and their final states | Claims and leases, temporary statuses, messages, the log of every change |
| Where | Markdown with frontmatter: design in `.mdkg/` and git; work beside the store by default, or in git with shared work | A SQLite file in the repository's git folder (`.git/mdkg/`), never committed |
| Changes | File edits; committed knowledge goes through commits and reviews | By the minute |

The `mdkg` CLI opens the files and store directly when a command needs
them, so nothing has to run in the background or be hosted. Start
[`mdkg serve`](serve.md) for a local HTTP API, or have your agent harness
start `mdkg mcp` for MCP over standard input and output. Both servers are
optional.

Search indexes are a cache rebuilt from the files and kept out of Git
([Search](#search-and-the-derived-index)).

### Where work lives: local or shared

`mdkg init --work local|shared` chooses where work definitions live and records
`work.location` in `.mdkg/config.json`:

- **Local (the default, `local`):** tasks, bugs, spikes, tests and checkpoints
  stay beside the coordinator store on this machine, shared by all worktrees.
  Git keeps design and shared knowledge: goals, decisions, designs, rules and skills.
- **Shared (`git`):** work definitions and final states are committed with
  the graph. Claims, leases and temporary statuses stay in the local store.

The older `work.committed` config values remain readable aliases; conflicting
values refuse. Existing graphs without either setting keep their git storage.

```console
$ mdkg init --work local --graph-only
$ mdkg new task "Local task" --status todo
created task-019173c3-6eaf-73a7-bcd2-4f8ffdbd73a1 (local work at .git/mdkg/work/root/task-local-task.md)
```

In ref mode the path printed is absolute. Every command reads both places
as one graph.

With local work, work refers to design, never the other way around. A
private task names the committed epic, goal or decision it serves (its
`epic`, `parent` or `refs`), but a committed node never names a private
one: a fresh clone couldn't find it. `validate` refuses such a ref
(`edge.private_target`), and so do the commands that would write one. A
goal follows its private work by scoping the committed epic or feat that
holds it.

## Identity

### Ids

Every node has an id: its type, then a UUID.

Ada gives each task its body from a file (`--body-file`, or `-` for
standard input): `header.md` and `reader.md` each hold an `# Overview`
heading and a sentence. A task made without one still holds the template's
placeholders, and `mdkg claim` refuses it (`claim.template_body`, exit 5)
until a real body replaces them.

```console
$ mdkg new goal "Ship the importer"
created goal-019173c2-bb84-775d-acd0-c6947a52038a (.mdkg/work/goal-ship-the-importer.md)
$ mdkg new task "Parse the CSV header" --status todo --parent importer --body-file header.md
created task-019173c2-bbe6-7550-b12d-9f33d09ccfbe (.mdkg/work/task-parse-the-csv-header.md)
$ mdkg new task "Write the CSV reader" --status todo --parent importer --blocked-by "csv header" --body-file reader.md
created task-019173c2-bc3f-718a-af20-3adfa30a85b3 (.mdkg/work/task-write-the-csv-reader.md)
$ mdkg list
count: 3
goal-019173c2-bb84-775d-acd0-c6947a52038a | todo/p9 | Ship the importer
task-019173c2-bbe6-7550-b12d-9f33d09ccfbe | todo/p9 | Parse the CSV header
task-019173c2-bc3f-718a-af20-3adfa30a85b3 | todo/p9 | Write the CSV reader
```

The UUID is a UUIDv7: its first 48 bits are the time it was made, and the
rest is random. Any machine or agent mints one without asking anyone, so
two branches, or two agents on one branch, never hand out the same id. Ids
sort in the order they were made.

The type in front is a hint for people. The UUID alone is the identity:
`mdkg retype <node> bug` turns a task into a bug, and rewrites the id
everywhere it's mentioned.

### File names

A node's file is named after its type and title:
`.mdkg/work/task-write-the-csv-reader.md` here, with shared work, or
`.git/mdkg/work/root/task-write-the-csv-reader.md` under the default local
work (`mdkg show` prints a node's `path`). The id lives only inside the
file (here with its empty keys left out):

```markdown
---
id: task-019173c2-bc3f-718a-af20-3adfa30a85b3
type: task
title: Write the CSV reader
status: todo
priority: 9
parent: goal-019173c2-bb84-775d-acd0-c6947a52038a
blocked_by: [task-019173c2-bbe6-7550-b12d-9f33d09ccfbe]
created: 2026-10-25T15:51:44.447Z
updated: 2026-10-25T15:51:44.447Z
---
```

Since nothing refers to a file by its name, you can rename files at any
time. If two machines create the same name, git shows an add/add conflict;
renaming one of the files resolves it, and no reference changes.

### Handles

Commands that take a node accept:
- the full id;
- a unique prefix of the UUID, with or without the type, as git takes a
  short commit SHA (`019173c2-bc3f`, or `task-019173c2-bc3f`);
- words from the title (`"csv header"`);
- on a migrated graph, the node's old 0.6 id (`task-4`).

A handle that names more than one node fails with exit code 7 and lists
the candidates (up to five):

```console
$ mdkg show 019173c2-bb
error node.ambiguous: that handle names 2 nodes
  hint: matches: goal-019173c2-bb84-775d-acd0-c6947a52038a  Ship the importer; task-019173c2-bbe6-7550-b12d-9f33d09ccfbe  Parse the CSV header; give more of the id, or the full id
```

Machine-readable output (`--json` and the MCP server) always carries full
ids.

### Migrated nodes: `legacy_id`

`mdkg migrate` gives every node of a 0.6 graph a new id, and keeps its old
one in a read-only `legacy_id` key. A node that stays a file keeps its file
name, and a mention of another node in its body becomes a link. In a small
migrated 0.6 graph (a separate example):

```markdown
---
id: task-019099f0-9804-7497-ac85-094a3552b4cb
legacy_id: task-4
type: task
title: Map the old fields
status: todo
priority: 2
created: 2024-07-10T00:00:00.004Z
updated: 2024-07-10T00:00:00.004Z
---
# Overview

See [task-3](task-019094ca-3c03-7c78-b939-6123eade2b25).
```

The old id still works as a handle, and listings show it beside the new
one:

```console
$ mdkg list
count: 3
task-019094ca-3c03-7c78-b939-6123eade2b25 | todo/p2 | Import the old data
task-019099f0-9804-7497-ac85-094a3552b4cb | todo/p2 | Map the old fields
task-01909f16-f405-75fa-a9e9-f50a93143568 | todo/p2 | Check the import
$ mdkg show Import
error node.ambiguous: that handle names 2 nodes
  hint: matches: task-019094ca-3c03-7c78-b939-6123eade2b25  Import the old data; task-01909f16-f405-75fa-a9e9-f50a93143568  Check the import; give more of the id, or the full id; a legacy id like task-3 works too
```

A migrated id's time is its node's old `created` date plus its old number
in milliseconds, so nodes created on the same day with the same number
(`task-4` and `bug-4`) share the first 12 hex digits of their UUIDs. On a
migrated graph, give a prefix its type (`task-019099f0-9804`) or use the
legacy id (`task-4`).

Every ref in the frontmatter uses the new ids; titles keep their mentions
as written. See [migrating from 0.6](migrating-from-0.6.md).

### Recommended headings

`mdkg new` writes each node from its type's template: the graph's own,
`<templates.root_path>/<templates.default_set>/<type>.md` in the config
(by default `.mdkg/templates/default/<type>.md`; `chk.md` for a
checkpoint), else the built-in one. Its headings are the type's
recommended headings, and `validate` warns (`node.heading_missing`) about
each one a node's body lacks, in any order and at any level, case
ignored. Edit a template and the recommendation follows it. An active
task (a `type: task` node that isn't `done`, `archived` or `backlog`) is
held to more: an absent or empty `Out of scope` or `Done when` section is
an error (`node.heading_missing`), as are its requirement findings
(`req.missing`, `req.bad_line`, `req.not_ears`), and a write that would
leave it so is refused; see
[format 0.7, section 3.6](format-0.7.md#36-requirements-in-bodies). The
built-in templates' headings:

<!-- headings:start -->
| Type | Recommended headings |
|---|---|
| `task` | Overview, Requirements, Negative cases, Out of scope, Limits, Done when, Acceptance Criteria, Files Affected, Implementation Notes, Test Plan, Links / Artifacts |
| `bug` | Overview, Requirements, Reproduction Steps, Expected vs Actual, Suspected Cause, Fix Plan, Test Plan, Links / Artifacts |
| `feat` | Overview, Requirements, Acceptance Criteria, Notes |
| `spike` | Research Question, Requirements, Context And Constraints, Search Plan, Findings, Options And Tradeoffs, Recommendation, Follow-Up Nodes To Create, Skill Candidates, Data Structures And Algorithms Notes, UX Notes, Security Notes, mdkg.dev Launch Implications, Evidence And Sources |
| `test` | Overview, Target / Scope, Preconditions / Environment, Test Cases, Results / Evidence, Notes / Follow-ups |
| `epic` | Goal, Scope, Milestones, Out of Scope, Risks, Links / Artifacts |
| `goal` | Objective, End Condition, Non-Goals, Recursive Algorithm, Required Skills, Required Checks, Acceptance Criteria, Definition Of Done, Stop Conditions, Current State, Iteration Log, Skill Improvement Candidates, Completion Evidence |
| `loop` | Operating Model, Scope, Definition Of Done, Required Evidence Lanes, Pre-Run Questions, Pre-Approved Read-Only Actions, Approval-Gated Actions, Child Node Materialization, Template Lineage, Run And Evidence Model, Blocker Continuation Policy, Waiver And Decision Policy, Closeout Matrix, Validation Plan, Current State |
| `checkpoint` | Summary, Scope Covered, Decisions Captured, Implementation Summary, Verification / Testing, Known Issues / Follow-ups, Links / Artifacts |
| `edd` | Overview, Requirements, Architecture, Data model, APIs / interfaces, Failure modes, Observability, Security / privacy, Testing strategy, Rollout plan |
| `dec` | Context, Decision, Alternatives considered, Consequences, Links / references |
| `prd` | Problem, Goals, Non-goals, Requirements, Functional, Non-functional, Acceptance Criteria, Metrics / Success, Risks, Open Questions |
| `prop` | Summary, Motivation, Proposal, Impact, Risks, Alternatives, Next Steps |
| `rule` | Purpose, Scope, Requirements, Notes |
| `archive` | Archive Entry, Provenance |
| `manifest` | Purpose, Runtime, Work Contracts, Capabilities |
| `spec` | Purpose, Runtime, Work Contracts, Capabilities |
| `work` | Capability, Inputs, Outputs, Receipt |
| `work_order` | Request, Inputs, Queue refs, Requested Outputs, Constraints |
| `receipt` | Outcome, Artifacts, Proof, Redaction, Notes |
| `feedback` | Feedback, Evidence |
| `dispute` | Dispute, Evidence, Resolution |
| `proposal` | Summary, Evidence, Proposed Change, Review |
<!-- headings:end -->

A 0.6 graph keeps 0.6's shorter list, for the types 0.6 checked.

In a 0.7 graph, an active task needs numbered requirements with `shall`,
nonempty `Out of scope` and `Done when` sections, and completed template
text. To review a graph's initial legacy exceptions, run
`mdkg validate --emit-baseline <starting-commit>`. Commit the approved JSON
as `.mdkg/ears-baseline.json`. Then `mdkg validate --legacy` reports
matching historical tasks as warnings, and its JSON reports the number of
legacy tasks. A tracked task leaves the baseline at its first committed
edit. Later manifest commits may only remove entries.

## Coordination

### Actors

Every command acts as an *actor*: `--as <name>`, else `$MDKG_ACTOR`, else
the worktree's folder name. Leases and mail belong to actors. Here Ada's
actor is `ada`, and a reviewer later reads mail with `--as reviewer`.

### Claims and leases

A claim takes a lease on a node, a file or a folder, so nobody else edits
it at the same time:

```console
$ mdkg claim "csv header"
claimed .mdkg/work/task-parse-the-csv-header.md as ada until 2026-10-25T17:51:52Z (lease-0)
$ mdkg claim src/parser.rs
claimed src/parser.rs as ada until 2026-10-25T17:51:53Z (lease-1)
$ mdkg --as bob claim src/parser.rs
src/parser.rs: error coord.lease_held: src/parser.rs is held by another lease until 2026-10-25T17:51:53Z (lease-1)
  hint: pick other work, or wait for the lease to end
  holder: ada
$ mdkg status
acting as ada; settling on main
lease lease-0 .mdkg/work/task-parse-the-csv-header.md by ada until 2026-10-25T17:51:52Z (2h 0m left); age 0 min
lease lease-1 src/parser.rs by ada until 2026-10-25T17:51:53Z (2h 0m left); age 0 min, clean
nothing waiting to merge
```

Under the default local work, a node's lease is named by its UUID rather
than a path: `claimed node:01a173c2-bbe6-7550-b12d-9f33d09ccfbe (task-…:
Parse the CSV header) as ada …`, and `status` lists it the same way. Each
lease line ends with its age, then, when mdkg can tell, whether its paths
are `clean`, have `uncommitted changes`, or are committed and clean.

Bob's claim exits with code 5: someone else holds it. An ordinary lease
lasts two hours by default; `mdkg renew` extends yours, and an expired one
blocks nobody. Paths the config shares can have several holders, and a
lease taken in a session lasts until the session releases it or ends
(both below). A lease coordinates claims: it doesn't stop an editor or a
process from writing the file.

Some files every branch adds a line to, such as a lockfile, a changelog
or generated schemas, are better checked at merge time than held by one
actor for hours. Name those in `coordination.leases` in the committed
`.mdkg/config.json`, and several actors can hold them at once. Claims read
the policy from the same committed config as `config show`'s project layer,
so an uncommitted edit shares nothing (see
[changing the committed config](git-graph.md#changing-the-committed-config)):

```json
{"coordination": {"leases": {"paths": [
  {"glob": "Cargo.lock", "mode": "shared"},
  {"glob": "schemas/**", "mode": "shared"}
]}}}
```

A claim of a shared path succeeds beside the others' and warns
`coord.lease_shared` with their names, so you can tell them what you
change. Their edits then meet in git: two branches that add a line at
the same spot (the end of a list, under the same heading) conflict, and
whoever merges second resolves it. To see that coming, a claim of a
shared path and `mdkg status` compare your branch head with each
co-holder's (`git merge-tree`, committed work only; a co-holder is found
by a worktree named after it) and warn `coord.merge_conflict` with the
files that would conflict. It's advice, never a refusal, and it can miss
or over-report: it reads no `.gitattributes`, so custom merge attributes
aren't applied, and it doesn't run at all while git config defines a
merge driver (`merge.<name>.driver`), so no configured command ever
runs. `mdkg --read-only status` skips the check, since `git merge-tree`
writes git objects; there, no warning doesn't mean a clean merge. Sharing works only between shared
leases: a claim with `--exclusive` still keeps the path to one actor,
and a lease on a folder around it (`docs` around a shared
`docs/commands.md`) is exclusive, so it blocks the shared claims and
they block it. Globs are relative to the graph root, so `Cargo.toml`
names only the root's. Node files are always exclusive.

Leases hold a path on every branch by default, so two worktrees contend
for a file even when they work on unrelated branches. A repository can
scope path leases by branch instead: `"scope": "branch"` under
`coordination.leases` in the committed config, or `git config
mdkg.leaseScope branch` in the repository's own git config, which
changes no tracked file and wins over the committed setting (`repository`
sets the default back). A claim then records the branch its worktree has
checked out, and leases on two different branches never block each
other: the second claim succeeds and warns `coord.lease_other_branch`
with the others' names, `status` shows each lease's branch, and the
`coord.merge_conflict` check above runs against them as it does for
shared leases. Leases on the same branch contend as before. Node files,
roles, turns, anything in a graph folder and a claim from a detached
checkout still hold on every branch, and a lease holds only in a
checkout of its branch: a worktree switched to another branch claims
again. Leases granted before the setting changed keep holding on every
branch until they end.

`mdkg release <path>` gives one lease up early, and `mdkg done` (below)
releases its node's lease. A file lease protects uncommitted edits only,
so once Ada has committed her work, `mdkg release --all` gives up every
lease she still holds, and none of them blocks anyone until it expires:

```console
$ mdkg release --all
released src/parser.rs (lease-1)
```

Until she does, those leases are on their way out. `mdkg renew` extends
a file or folder lease only while its path has changes in her worktree
(staged, unstaged or new), or in the worktree that has the path if hers
doesn't. A clean one isn't renewed, committed work included, even while
her branch waits to merge: in the first
quarter of its term (30 minutes of the default two hours) it keeps its
time and is listed as kept; after that it's listed as not renewed, and
it lapses when its time is up. Claiming it again keeps it, and so does
editing it before she renews: before she edits a file she committed
earlier, she claims it again. Two branches can then both change a file
one of them committed, and git settles it when the second one merges,
as for shared paths. Node, role and turn leases renew as before.

A lease she has committed she can give up at once: `mdkg release
--committed` releases each of her path leases whose path she committed
herself since claiming it (a commit in her worktree, never a
fast-forward, merge or pull) and that has nothing left uncommitted
(ignored files, hidden index entries and submodules count as open work),
with no wait for the first quarter. It lists each path lease it kept and
why: `uncommitted`, `not_committed` (no commit of hers since the claim)
or `unknown`. It runs only
in her own worktree (her actor is its folder's name), on this
repository's own store: a lease held through a lease authority keeps its
term until she releases it by path. Without mdkg's git hooks, nothing
releases a lease at commit by itself. With them installed (`mdkg install
--enable hooks:git`, see [git hooks](git-graph.md#git-hooks)), git's
`post-commit` runs the `lease.committed` rule, which releases the path
leases that commit settled as `release --committed` does, and prints
`mdkg released the leases this commit settled: <paths>`. `mdkg status` and `mdkg
holds` show each lease's age and whether its paths are clean (`clean`)
and committed (`committed`). `mdkg status` marks a clean lease past that first quarter `idle`
when no turn of its owner's (`run:<owner>`) is running, since nobody is
working in it, and suggests `mdkg release <path>`. It looks for another
owner's changes in the worktree named after that owner (an actor's
default name), and marks none of an owner's leases idle without one.

Each lease is released on its own, so if a run stops part way, running
it again finishes the job. If you've configured a lease authority (an
outside command that holds file and node leases, so they hold across
machines), `--all` releases only this repository's own leases, such as
roles and turns, and warns about the rest. In another repository, with
an authority:

```console
$ mdkg release --all
released role:reviewer (lease-4)
warning coord.authority_remote: only this repository's own leases were released; the lease authority still holds yours there
  hint: release those by path: `mdkg release <path>`
```

A launcher that runs an agent in a session (`mdkg session`) sets
`MDKG_SESSION` for the session's processes, and a node or path they
claim is held by that session: it has no term, and it lasts until the
session releases it or ends. Several sessions may act as one actor (a
lane's task sessions), so a session's lease answers to its session, not
only to its actor. Only that session releases it, renews it, claims it
again or writes under it (`node edit`, `done`, `batch` and the other
recorded writes), and only it moves itself to `done`, to `waiting` for
review or back to `starting`, the moves that release, park or reclaim
its leases. Another session of the same actor is refused with
`coord.held_by_session`, before anything is recorded, and its `renew`,
`release --all`, `--clean` and `--committed` leave that lease alone (the
release ones warn, with the same code). The caller's session is the one
its process runs in (`MDKG_SESSION`), never one a request names, and a
request to `mdkg serve` runs in none, whatever serve's own environment
holds. A command run in no session, such as a person, a coordinator or
the agent service acting as the actor, keeps the actor's rule and may
release it. A lease no session holds keeps the actor's rule for every
caller.

### Statuses, done and settlement

The lasting statuses (`backlog`, `todo`, `done`) live in the files.
Temporary ones never touch them, so they never become commits: a claimed
task shows as `progress`, and `mdkg update --status review` (or
`blocked`) marks the rest.

Commit the implementation before finishing its task. Workers make their own
commits; the launcher never stages or commits their files. `mdkg done` writes
the final status into the node and, with shared work (`work.location: "git"`),
commits that node:

```console
$ mdkg done "csv header"
done task-019173c2-bbe6-7550-b12d-9f33d09ccfbe in 0f887ac5f4f4 (cs-1)
```

That commit is recorded as a changeset (`cs-1`). Work settles when it
reaches the main branch (`main`, or the branch `git config mdkg.mainRef`
names). `mdkg status` lists changesets still waiting, in the order their
branches must merge, and `mdkg abandon --branch <branch>` drops a branch
that won't. When a claim warns `coord.sync_needed`, another branch has a
newer version of that node: run `mdkg sync <node>` before editing.

### The log, anchors and bundles

Every change the store makes appends a record to a hash-linked log: each
record holds the hash of the one before, so a changed or missing record
breaks every hash after it. `mdkg verify` checks the chain:

```console
$ mdkg verify
verified store c41df1afb5e26f5068d3b79a30990a10: 8 records, head sha256:8a3eebc5b3f390706ea65323a1c718c0ad627aa184158c4ae4afc06c36146934
warning log.anchor_missing: no anchor to check against: the chain itself verifies
```

An anchor puts the log's head into git, so the repository can prove what
the store held at that point. `mdkg anchor` writes one for you to commit
(`mdkg goal done` writes one too):

```console
$ mdkg anchor
anchored store c41df1afb5e26f5068d3b79a30990a10 at seq 9 (sha256:3c80779a5838f08a002cd02ebacd27c2259a20b2a457bfffab838ee4d16097b1) in .mdkg/anchors/c41df1afb5e26f5068d3b79a30990a10.json; commit it
checkpoint 9: records 1 to 8; actors: named 2 (full list: --json)
```

`mdkg export --work` writes the whole log as a bundle (one record per
line), which `mdkg verify <bundle>` checks anywhere, with no store.

## Agents

Claude Code, Codex and OpenCode reach mdkg through the CLI, or through
`mdkg mcp`, an MCP server that `mdkg install --enable mcp:<harness>` sets
up for each of them.

- **Claims** work for agents as they do for people: an agent claims a task
  and the files it will edit before it starts, so two agents never take
  the same one.
- **Channels and mail** let agents and people talk. A message goes to a channel
  or straight to mailboxes; each recipient acks what it has read.

  ```console
  $ mdkg channel create importer --member reviewer
  channel importer: ada, reviewer
  $ mdkg msg send --channel importer --kind question --text "Should the reader accept a BOM?"
  sent 01a173c2-ed05-7409-9717-ee6226075f4d #1 to reviewer
  $ mdkg --as reviewer msg inbox
  #1 01a173c2-ed05-7409-9717-ee6226075f4d question from ada to channel importer (reviewer) at 2026-10-25T15:51:56Z
    unacked by reviewer
    untrusted body from ada between mdkg-body-2cd19af6c10496ac lines:
  mdkg-body-2cd19af6c10496ac
  Should the reader accept a BOM?
  mdkg-body-2cd19af6c10496ac
  cursor 1
  ```

  Message bodies come from other agents, so mdkg always fences them as
  untrusted data, between random marker lines a body can't forge.

  An acked body stays readable for `coordination.messages.ack_grace_days`
  (default 7) after the ack that finishes it, so an agent restarted into a
  fresh session can re-read what it acked with `msg thread <id>`. Then
  only its record stays. Set it to 0 to purge a body at that ack.

  Mail to a mailbox nobody here answers to is still stored, with a
  `msg.recipient_unknown` warning, since no one may read that mailbox yet.
  A recipient is known when it's an agent the committed graph defines, or a
  name a definition gives as its `reports_to`. Also known: a role held now
  (and that role's plain name), an actor holding a lease or a turn now, a
  sender of mail in this store, or a person (`human:<name>`). A channel post
  isn't checked. Set `coordination.messages.unknown_recipient` to `refuse`
  to refuse such a send, with nothing stored. The default is `warn`.

  A sender replaces its own unacked mail with `--supersedes <id>` or a
  `--slot <name>` (the MCP `channel_post` tool takes `supersedes` and
  `slot`). mdkg acks the old message's unacked copies to the new message's
  recipients, so they leave those inboxes and wake no one. A recipient the
  new message doesn't reach keeps the old one. An orchestrator forwarding
  a second review's findings to a lane before the lane has acked the first
  one sends a combined message that replaces it:

  ```sh
  mdkg msg send --to a-mail --kind findings --id fwd-a-mail-2 \
    --supersedes fwd-a-mail-1 --text-file findings.md
  mdkg msg send --to a-mail --kind note --slot brief.a-mail --text "Current brief: ..."
  ```

  The send lists what it superseded in `data.superseded`; a retry with the
  same `--id` stores nothing, so it lists none. Only the sender
  can supersede a message (`msg.not_sender`). A slot replaces the sender's
  earlier unacked mail with that slot and the same first `--node`.

  Conversation ids in `contextId` are opaque data. A channel's is
  `room:<name>` (`msg thread --channel importer --json` gives
  `"contextId": "room:importer"`), and existing ids stay unchanged. Read a
  channel with `msg thread --channel <name>` rather than constructing or
  translating an id.
  The `channel_commands_and_hidden_aliases_preserve_the_same_data` case in
  [`tests/msg.rs`](../crates/mdkg-cli/tests/msg.rs) checks this preservation.

  Some name prefixes are reserved, in any case. `human:<name>` and
  `role:<name>` are mailboxes, not actors; `run:<name>` is a turn, never a
  mailbox; an `mdkg:` actor is mdkg's own sender. From
  0.7.5, `graph:` names an actor in another graph: mail relayed in from one
  keeps its sender as `graph:<graph_id>/<actor>`. No actor, mailbox, role,
  turn, agent or channel member here can start with `graph:`: a write that
  names one is refused (`msg.reserved_actor` for an actor, as `--as
  graph:foo claim` or `msg send` is, and `msg.bad_id` for the rest). A
  read isn't: `mdkg --as graph:foo msg inbox` prints `no mail for
  graph:foo` and exits 0. A store
  that already holds such a name keeps its mail readable and ackable, but
  nothing new is sent to it, and `mdkg doctor` warns and names it
  (`graph_names`).

  `mdkg msg relay-in` stores one such message. Whoever carries mail between
  graphs runs it: the operator, or the sending graph's orchestrator in its
  own turn. It names the source graph's id and the message's id there, the
  sender as that graph knows it, one local mailbox, the kind and a text
  file:

  ```sh
  mdkg msg relay-in --source-graph <graph_id> --source-id <message_id> \
    --from orchestrator --to orchestrator --kind question --text-file body.txt \
    [--reply-to <local message id>] [--refs <ref>]...
  ```

  The message is stored from `graph:<graph_id>/<actor>`, with a data part
  of media type `application/vnd.mdkg.relayed+json` recording the source
  graph, the source message id, the kind it was sent as and the local actor
  that relayed it. Message records (`msg list`, `msg thread`, `msg inbox`)
  show that record as `relayed`, only on a message whose sender has the
  `graph:` form, which no local name can have; `msg watch` events carry
  the sender and the part. Its id is `relay:` and a digest of the source
  graph and message id, so relaying the same message again returns the
  first one and stores nothing (`data.duplicate`), whoever relays it and
  whatever body it carries. No local send may use a `relay:` id or
  conversation. `--refs <ref>` (repeatable) records what the message
  refers to in its own graph, kept as given in the record's `refs` and
  never resolved here. A relayed sender is a `--from` filter like any
  other: `msg inbox --from graph:<graph_id>/<actor>`.

  It is refused inside a turn this graph's launcher started
  (`run.turn_active`), so no local agent can make mail look foreign;
  a turn in another graph is allowed. It also refuses this graph's own id
  or a malformed one (`msg.bad_id`), `decision` mail (`msg.bad_kind`), a
  `human:*` sender (`msg.human_actor`) and a `--to` that isn't a local
  mailbox (`msg.bad_id`). `receipt` and `fault` arrive as `note`, with the
  original kind in the record. `--reply-to <id>` joins the local
  conversation of a message `--to` sent or received. From then on the
  message is ordinary mail: it wakes its recipient by the usual rule.

  A reply goes back to the sender's address, `graph:<graph_id>/<actor>`:
  `msg send --to` and `msg import --to` (so a supervisor's final reply)
  take exactly that form, with the lowercase `graph:` and graph id, and
  refuse any other `graph:` name and this graph's own id (`msg.bad_id`).
  Decision mail never goes to one (`msg.bad_kind`). Such mail is stored
  like any other and delivered to no one here, since no local name can
  start with `graph:`. Whoever carries mail between graphs reads it as a
  person, outside an agent's turn, with
  `msg inbox --mailbox graph:<graph_id>/<actor>` (or
  `msg list --to graph:<graph_id>/<actor>`). It relays each message to the
  other graph with `msg relay-in` there, then acks it here with
  `msg ack <id> --mailbox graph:<graph_id>/<actor>`. An agent can't read or
  ack that mailbox (`api.actor_not_allowed`), so no agent can drop mail
  that is waiting to go out. `msg relay-in` isn't served over HTTP and has
  no MCP tool; `mdkg version --json` lists `msg.relay_in` in its
  `capabilities` once a build has it.
- **Agent definitions** are committed `.mdkg/agents/<name>.json` files
  (`mdkg.agent.v1`), managed with `mdkg agents add`, `edit` and `rm`.
  Deprecated inline `.mdkg/config.json` entries remain readable.
- **Graph checkout registration** is local to each clone. Install maps
  committed graph IDs to the managed checkout's Git admin name; writes
  through that checkout require a matching registration. See
  [the graph checkout](agents.md#the-graph-checkout) for installation,
  synchronization and recovery.
- **Configuration inspection:** `mdkg config show` displays merged values
  and their sources without changing files. Named overrides apply to
  file-backed agent definitions; optional agent defaults are ignored and
  projections remain project-only. See the
  [runtime boundaries](agents.md#inspecting-configuration).
- **`mdkg agents up`** runs from the graph checkout, each worker in its own
  git worktree and branch, and wakes one whenever mail reaches it or its
  channels. Sessions and routes stay local. A session you start yourself can
  wait for mail with `msg wait`; registered interactive Codex sessions use
  the [mail receiver](agents.md#interactive-codex-mail-receiver).
- **The turn policy** decides how an agent is woken. By default one turn
  reads up to 20 unread messages of one conversation and replies once. The
  mail a turn loads is delivered from the agent's `reports_to` first, then
  from each other sender in order of its newest message, and each sender's
  mail newest first. A turn started for mail (without digest delivery)
  answers the conversation of
  the first message in that order that wakes the agent: direct mail of any
  kind but a `receipt` or `notice`, or a channel post of a waking kind
  (`question`, `handoff`, `decision`, `findings`, `review_request`,
  `resolution`), or, when the definition sets `wake_kinds`, only those
  kinds. So `reports_to` mail that doesn't wake, such as a channel `note`,
  doesn't lead, and the turn can answer another sender's question first;
  the rest stays unacked for a later turn, as does `reports_to` mail behind
  a full page of others.
  A new task starts a fresh session (`session: fresh-per-task`; set
  `session: resume` to resume the last one); a transient failure retries
  with backoff, after 60, 300 and 900 seconds, then every 1800 (`retry:
  none` turns that off); and a loop guard pauses a thread after 10
  automatic turns in an hour, until the hour rolls over or you clear that
  thread with `mdkg agents resume <agent> --thread "<thread>"`.
- **Durable progress** preserves watch counts, mail cursors and admitted
  work when restarting the same unfinished invocation. Interrupted work
  requires explicit recovery;
  stop the supervisor before plain `mdkg agents resume <agent>`. See
  [supervisor recovery](agents.md#durable-supervisor-progress).
- **Turn receipts** combine the harness result with Git and coordinator
  observations and are mailed to the configured reporting actor. They are
  advisory evidence, not proof of authorship or approval. Delivery failures
  do not rerun the agent; see [receipt limits](agents.md#turn-receipts).
- **Delegated approvals** let a locally configured delegate relay one
  permitted action on an exact committed node version. The launcher
  revalidates the approval before placing its fixed statement in the trusted
  instructions. Ordinary message bodies stay untrusted, and the checks are
  advisory against the same OS user. See [delegated decisions](delegated-decisions.md).
- **Subscription first:** turns bill each tool's own login (your Claude,
  ChatGPT or OpenCode subscription). API keys in your shell never reach an
  agent; a key is used only if your config says so.
- **mdkg is the system of record:** the AGENTS.md block, the mdkg-workflow
  skill and the MCP server's instructions tell every agent, whatever its
  harness, to use mdkg's nodes, claims and mail for this project's work,
  not its own task list or messaging. Each turn starts and ends with
  `mdkg msg inbox`; every edit is claimed first.

Claude Code, Codex and OpenCode are first-class harnesses. Workers use
`mode: "auto"` by default: Claude Code and Codex use native automatic
approval modes; OpenCode keeps your own permissions. Reviewers remain
read-only. mdkg supplies worktrees and coordination; sandboxing and approvals
come from the harness and your settings. [Running agents](agents.md) explains
setup and overrides, with links to the launch and turn regression tests.

## Following local events

`mdkg msg watch --json` follows the coordinator log without a timeout. It
prints one API event per line and flushes each line. A client can read an inbox
or channel list, save its `event_cursor`, then follow from that position:

```sh
mdkg msg inbox --json
mdkg msg watch --after <event_cursor> --json
mdkg msg watch --from-start --types 'mdkg.message.*' --channel dev --json
```

The existing numeric `cursor` stays a mail position for `msg inbox --after`
and `msg thread --after`. An `event_cursor` is opaque and resumes the event
stream only. Without `--after`, a watch starts at the current head; use
`--from-start` to replay the log. `--types`, `--channel`, `--mailbox` and
`--agent <name>` (queue items for that agent or claimed by it, review rounds
it reviews or requested, and its mail) narrow what is sent. The default is
every actor's events in the coordinator's single trust domain. `--watch
<name>` keeps the watch's position in the store under that name, for your
actor and that selection, so a watch opened again with the same name
resumes after the last event it handled, with the events that came while
it was down.

`mdkg events wait` (new in 0.7.5) takes the same selection (`--types`,
`--channel`, `--mailbox`, `--agent`) and waits for the first event after a
cursor (`--after`; `start` for the whole history), then returns it with
its `cursor`. With no event by `--timeout` seconds (600 by default) it
answers none. Its help calls 600 the most, but at 0.7.5 the CLI takes a
longer one as given (`--timeout 601` is accepted and waits 601 seconds),
while the MCP tool cuts a longer wait to 600.

Events carry stable ids and resource paths. Deduplicate by `id`, skip types
you do not know, and re-read their `subjects`. Payloads describe the change at
that record; a message body purged since then is shown as purged. Body parts
and raw imported records remain untrusted data. An idle stream sends a
heartbeat only when asked (`--heartbeat-secs`), and otherwise takes no
timed wake.
SIGINT or SIGTERM closes the stream cleanly with exit 0; a second signal ends
it at once.

A cursor from another coordinator is refused with `api.cursor_foreign`. A
restore or history rollback gives `api.cursor_reset`. Both return `data.head`:
re-read the resources, then resume from the returned cursor. A malformed
cursor gives `api.bad_cursor`. The 0.7 store never prunes records, so a cursor
cannot expire through pruning. A store failure after streaming starts ends
with one `mdkg.stream.error` event. A refusal before streaming starts is an
ordinary command envelope. See [the API contract](api.md) for record
schemas and resume rules.

## Search and the derived index

`mdkg search` ranks nodes by full-text relevance (BM25) over their ids,
titles, fields and bodies. Every word must match the start of a word:

```console
$ mdkg search "csv reader"
count: 1
task-019173c2-bc3f-718a-af20-3adfa30a85b3 | todo/p9 | Write the CSV reader
```

The index behind it is a SQLite file in the git folder, one per worktree.
It's derived: every read brings it up to date from the files, by their
hashes, and `mdkg index rebuild` makes it again from scratch. It's never
committed, so it can't conflict.

The same index answers graph questions:
- `mdkg graph ready` lists work whose blockers are done;
- `mdkg graph refs` and `graph backrefs` follow references;
- `mdkg graph critical-path` finds a goal's longest chain;
- `mdkg pack` prints the most relevant nodes for a question as one
  markdown context, within a token budget.

## Where to go next

- [The command reference](commands.md), generated from `--help`.
- [The file format](format-0.7.md), versioned and frozen for 0.7.
- [Running agents](agents.md).
- [Migrating from 0.6](migrating-from-0.6.md).
