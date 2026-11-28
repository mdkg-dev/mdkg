# mdkg-session

Agent session identities: the registry of built-in agent harness ids
(`harness_registry!` and the `Harness` enum) and the `Role` a session runs
as, the launcher's error (`RunError`, with its stable dotted codes) and a
failed turn's class (`cause::Cause`), the launcher's per-agent folder
with its file names, plain records and the reader of an agent's saved
state (`state`), the supervisor's progress records and their reader
(`progress`), a process's build (`builds::Build`), a turn's mail with its
prompt and digest (`mail`, `digest`, `digest_view`), this machine's host
name and boot id and a process's start time (`host`), a turn attempt's
output journal (`journal`), the seam's process table, live-turn records
and their classes (`seam`), the hooks' contract with the launcher
(`hooks`), a decision's provenance, the operator's delegations and the
outside-turn checks (`approval`), the trusted callers and a caller's
folder (`caller`), the orchestration settings, graph authority readers
and agent definitions (`orchestration`), the projections and telemetry
config (`projection`, `otlp`), the launcher's hardened git runner and
the bounded output it runs through (`launcher_git`, `bounded`), the
protected branches and a planned worker branch's checks (`branch`), and
what the installer shares with the kernel: folders opened by handle,
SKILL.md projection, the merge driver, the graph checkout and its write
lock, journal and sync, and the installer's plan, apply, undo record and
skill mirrors, which `skills add` and `skills sync` run (`install`). Each harness's behaviour stays with
the launcher's adapters.

Internal to mdkg, no stable API; depend on the mdkg binary.

This crate is published only so that the `mdkg` crate can be. Its API
changes with mdkg's needs, in any release. Install mdkg with
`cargo install mdkg --locked`, or see https://github.com/mdkg-dev/mdkg.
