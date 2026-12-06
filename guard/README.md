# Guard exception owners

For a dated exception, the `owner` field names the task responsible for
addressing the exception. Look up its ID below to see what that task covers.
The IDs are stable placeholders: the tasks themselves live in the
maintainers' own graph, which isn't published.

| Owner ID | Work |
| --- | --- |
| `task-0192f3a4-0000-7000-8000-00000000a001` | Make leases and node writes available through every interface and remove the lease-authority subprocess. |
| `task-0192f3a4-0000-7000-8000-00000000a002` | Move the remaining CLI commands into `mdkg-api` and remove the subprocess backend. |
| `task-0192f3a4-0000-7000-8000-00000000a003` | Read active path leases in process through `mdkg-git` and check spawn and latency budgets at scale. |
| `task-0192f3a4-0000-7000-8000-00000000a004` | Remove the `mdkg-run` supervisor and harness call path once the replacement owns turns, including its typed environment and directory allowances (through 2026-12-31). |
| `task-0192f3a4-0000-7000-8000-00000000a005` | Replace idle server timers with events and watch for binary replacement. |
| `task-0192f3a4-0000-7000-8000-00000000a006` | Write checkout-mode record commits through gix without starting Git. |
| `task-0192f3a4-0000-7000-8000-00000000a007` | Move kernel Git reads and writes in process, with documented fallbacks for rare repository layouts. |
| `task-0192f3a4-0000-7000-8000-00000000a008` | Decide which Git subprocesses to keep or move to gix for network and Git server operations. |
| `task-0192f3a4-0000-7000-8000-00000000a009` | Remove or permanently document the Git, Go, and Cargo subprocesses used by `mdkg-affected`. |
| `task-0192f3a4-0000-7000-8000-00000000a00a` | Split source files that exceed the size limit. |
| `task-0192f3a4-0000-7000-8000-00000000a00b` | Move or document the remaining Git subprocess call sites in `mdkg-api`. |
| `task-0192f3a4-0000-7000-8000-00000000a00c` | Replace lock-retry sleeps with one timed lock helper. |
| `task-0192f3a4-0000-7000-8000-00000000a00d` | Wait for socket writability when writing codec output. |
| `task-0192f3a4-0000-7000-8000-00000000a00e` | Notify log followers on journal appends and wake graph sync on local changes or at its next due time. |
| `task-0192f3a4-0000-7000-8000-00000000a00f` | Reject a zero MCP progress interval to keep the long-poll timer from spinning. |
| `task-0192f3a4-0000-7000-8000-00000000a010` | This task owns 56 directory-read rows (92 calls) through 2027-02-28. Move calls to the descriptor walker or a named, bounded read. |
| `task-0192f3a4-0000-7000-8000-00000000a011` | This task owns 20 library environment-read rows (44 reads) through 2027-03-31. Move reads to configuration entry points. |
| `task-0192f3a4-0000-7000-8000-00000000a012` | Move CLI server implementation loops and timers out of `mdkg-cli` into `mdkg-serve` / `mdkg-api`. |
| `task-0192f3a4-0000-7000-8000-00000000a013` | Port or remove the remaining non-Rust scripts. |
| `task-0192f3a4-0000-7000-8000-00000000a014` | Move the remaining merge and history reads that run Git into in-process `mdkg-git`. |
