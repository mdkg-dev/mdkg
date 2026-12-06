# mdkg-launcher-traces

Test support for the launcher migration. The trace corpus is a migration
oracle: frozen, owned by one task, with an expiry.

- **What it records:** the frozen launcher (mdkg-run, run as `mdkg agents
  up`) in eight scenarios, against `mdkg-fake-harness`: a worker turn, a
  reviewer turn (read-only, shell refused), an orchestrator woken by mail,
  rate-limit retry by cause, the loop guard, a crash and restart, a drain,
  and a resume.
- **Who must reproduce it:** the replacement launcher.
- **Owner and expiry:** the task named in `oracle.owner`, until 2027-03-01.
  The replay test fails from that day on. The corpus is deleted with
  mdkg-run at the cutover, or at the expiry, whichever comes first.
- **Pinned:** every trace names the commit its `mdkg` binary was built
  from (`oracle.recorded_from`). The recorder refused a dirty build.

No test runs mdkg-run against the corpus. The replay test
(`tests/replay.rs`) applies each trace's kernel calls to a scratch store
through the store's own writes. It asks each recorded read again of the
store as it stands at that point, and fails if the answer differs. It
checks that the replay reaches the recorded state.

## A trace

`traces/<scenario>.json` (`mdkg.launcher-trace.v1`, the `Trace` type):

- `oracle`: owner, expiry, pinned commit, what it records and what
  replaces it.
- `setup`: the agents config, the store's lease TTL, and the graph's mail
  settings each mail call was given.
- `steps`: the commands the scenario ran, in order, with their exit codes
  and output.
- `harness_calls`: each harness invocation as the fake recorded it.
  - argv, environment and stdin;
  - the environment kept only for the allowlisted names, never a
    credential-shaped one;
  - paths as placeholders: `${cwd}` (the agent's folder), `${home}`,
    `${tmp}`, `${scratch}` (the scenario's folder), `${mdkg}`, `${fake}`,
    `${workspace}`, and `${host}` for the machine's host name.
- `kernel_calls`: every kernel call in order.
  - A write is a record of the store's chain. Each record has its actor,
    kind, subjects and body, and a coordinator command's body carries its
    outcome.
  - A write also has the inputs its record leaves out. A send's input is
    the whole `Outgoing` the store was given: its parts, the sender's
    mailboxes, the context it named and its time. An ack has its outcome
    and time.
  - `effect: true` marks a record that another call writes, such as a
    send's `msg.answered`.
  - `read: true` marks a mail read (`mail.inbox`). It is any of the store's
    inbox reads: a supervisor's wake look, `msg wait`, `msg inbox`, or a
    pending or receipt read. It holds its selection, clock and answer, and
    its `seq` is the last record it saw.
- `final_state`: the store after the scenario.
  - The record chain, without times and hash links.
  - Every other table but `meta`.
- `launcher_state`: the launcher's own run folder: agent state, loop
  guard, retries, progress, receipts and turn journals. This isn't kernel
  state, so the replay doesn't read it.
- `gaps`: what the fake harness couldn't drive, each with its `DECISION:`
  note.

A trace names each kernel call and its result, never a CLI command line.
The frozen launcher makes some of its reads as `mdkg` CLI children and
some in process. The replacement launcher makes the same calls in process.

At recording time, the reads and the send inputs came from a debug-build
call journal in `mdkg-coord-sqlite`. With `MDKG_TEST_CALL_JOURNAL`
naming a file, every process appended each mail read and what it
answered, and each send's input.

Every scenario was recorded in `/private/tmp/mdkg-launcher-traces/<scenario>`,
a fixed folder that names no user. The store's own data names that folder:
a fault's body, for example, names the agent's worktree, and the fault's
digest covers it. A trace writes the folder as `${scratch}`, and the
replay puts it back exactly.

## Use

- `mdkg_launcher_traces::corpus()`: every trace, built into the crate (`CORPUS`), so a caller needs no path.
- `replay(trace, store)`: applies its kernel calls to a new store, checks
  each read's answer, and returns the state reached.
- `answer(inbox, mailboxes)`: a read's answer in a trace's form, for
  comparing a later launcher's reads.
- `state_of(store)` and `placehold(state, scenario)`: read any store's
  state in the same form, so a later launcher's run of a scenario can be
  compared with `final_state`.

## Recording (done once; the recorder is deleted)

The corpus was recorded once, from a clean `mdkg` built at the pinned
commit (`oracle.recorded_from`, 5b19170b9bb7d1364f508cefc189e9601c4b5436),
and then the recorder was deleted. An oracle has no product caller,
so the following stay only in that commit's history:

- `examples/record.rs`;
- the call journal hook in `mdkg-coord-sqlite`;
- the fake harness's `pid_file`.

To record again, check out that commit and run:

```text
cargo build -p mdkg -p mdkg-fake-harness
cargo run -p mdkg-launcher-traces --example record -- \
    --mdkg target/debug/mdkg --fake target/debug/mdkg-fake-harness [scenario ...]
```

How each scenario was recorded:

- It ran with `env_clear()` and a made-up environment: a scratch HOME and
  TMPDIR, no git config, no credentials, and
  `MDKG_RUN_SECURITY=/usr/bin/false`.
- The recorder refused a trace that named the workspace, the binaries, the
  real HOME, the user or the host.

`tests/no_secrets.rs` still fails on anything credential-shaped in any
trace file:

- keys, tokens and PEM blocks;
- long key-like runs in a harness call's env, argv or stdin;
- raw home or `/private/` paths;
- the host name;
- a placeholder running into a path.
