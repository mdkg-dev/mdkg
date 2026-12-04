# Guard exception owners

For a dated exception, the `owner` field names the task responsible for
addressing the exception. Look up its ID below to see what that task covers.

| Owner ID | Work |
| --- | --- |
| `task-01a1d2a6-2116-7625-a326-1ba9cba48972` | Make leases and node writes available through every interface and remove the lease-authority subprocess. |
| `task-01a1d2a6-50db-7350-943e-5d9433912ca1` | Move the remaining CLI commands into `mdkg-api` and remove the subprocess backend. |
| `task-01a1da6c-3c67-74ed-b2d1-4d6fbcd57766` | Read active path leases in process through `mdkg-git` and check spawn and latency budgets at scale. |
| `task-01a1e576-4087-7187-aac0-ca880d61fc79` | Remove the `mdkg-run` supervisor and harness call path once the replacement owns turns, including its typed environment and directory allowances (2026-12-31 under T1R2). |
| `task-01a1e836-76ee-7740-9e05-1d932ab05595` | Replace idle server timers with events and watch for binary replacement. |
| `task-01a1e948-233e-7353-81c6-c948767a9924` | Write checkout-mode record commits through gix without starting Git. |
| `task-01a1fce8-e237-700e-8fd0-6f9d99d3243e` | Move kernel Git reads and writes in process, with documented fallbacks for rare repository layouts. |
| `task-01a1fce8-e461-730d-b768-34cdc5da0ca8` | Decide which Git subprocesses to keep or move to gix for network and Git server operations. |
| `task-01a1fce8-e66e-7766-adf6-43a465ba3759` | Remove or permanently document the Git, Go, and Cargo subprocesses used by `mdkg-affected`. |
| `task-01a1fce8-ec4f-7516-89e0-10240b35001f` | Split source files that exceed the size limit. |
| `task-01a20b91-7cff-760d-b9ef-fc585af73d8a` | Move or document the remaining Git subprocess call sites in `mdkg-api`. |
| `task-01a20e78-af56-76fb-af36-baec04248bb5` | Replace lock-retry sleeps with one timed lock helper. |
| `task-01a20e78-af56-76fb-af36-baee59901cc5` | Wait for socket writability when writing codec output. |
| `task-01a20e78-af56-76fb-af36-baef6482084b` | Notify log followers on journal appends and wake graph sync on local changes or at its next due time. |
| `task-01a20e79-dfb0-75aa-9261-07e99d7d481f` | Reject a zero MCP progress interval to keep the long-poll timer from spinning. |
| `task-01a21684-253c-77ed-8ce0-0e627ea23e91` | This task owns 56 directory-read rows (92 calls) through 2027-02-28. Move calls to the descriptor walker or a named, bounded read. |
| `task-01a21684-2972-7335-bcf8-4aef824acb09` | This task owns 20 library environment-read rows (44 reads) through 2027-03-31. Move reads to configuration entry points. |
| `task-01a23830-a02e-77cf-8404-71f6e421f82b` | SERVE-MOVE: move CLI server implementation loops and timers out of `mdkg-cli` into `mdkg-serve` / `mdkg-api`. |
