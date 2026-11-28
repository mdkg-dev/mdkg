# mdkg-fake-harness

Test support, never published or shipped: a fake Claude Code, Codex or
OpenCode that plays a scripted turn from a fixture file. New tests use it
instead of the shell fakes in `crates/mdkg-run/tests/fixtures/fake-*.sh`.

The binary reads its script from the file `$MDKG_FAKE_HARNESS_SCRIPT`
names (relative to its working folder), else `fake-harness.json` in its
working folder, so a launcher can start it with any argv. A script is a
list of runs; the first whose `when` the argv starts with plays:

```json
{
  "record": "calls.jsonl",
  "runs": [
    {"when": ["auth"], "read_stdin": false,
     "steps": [{"stdout": "{\"loggedIn\": true}"}]},
    {"steps": [
      {"stdout": "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"${after:--session-id|--resume}\"}"},
      {"usage_limit": {"harness": "claude", "window": "seven_day"}},
      {"exit": 1}
    ]}
  ]
}
```

- Steps: `stdout` and `stderr` (one line each), `usage_limit` (the
  harness's own message: `claude`, `codex` or `opencode`), `write_file`
  (`{"path", "text"}`, as an agent's edit), `exit` (a code), `"abort"`
  (dies by SIGABRT) and `"hang"` (blocks until it is killed). A run with
  no `exit` exits 0.
- `record` appends one JSON line per invocation: its argv, environment
  and stdin. It never holds a credential or a raw path of the machine:
  - only the environment names an allowlist admits: `RECORDED_ENV`
    (`MDKG_*`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `OPENCODE_*`, `HOME`,
    `TMPDIR`), or the script's own `record_env`; a credential-shaped name
    (`KEY`, `TOKEN`, `SECRET`, `PASS`, `AUTH` and the like) is dropped
    whatever the list says;
  - the working folder, `$HOME` and `$TMPDIR` are written as `${cwd}`,
    `${home}` and `${tmp}` (`Redaction`).
- Text may name `${after:FLAG|FLAG}`, the argument after the first of
  those flags, and `${cwd}`.
- The fake's own failure (no script, an invalid one, no run for the argv)
  exits 97 with the reason on stderr.

The library holds the script types (`Script::write` writes one) and
depends on one mdkg crate, `mdkg-session`, for the harness ids. A test in this workspace that drives a harness
lives in this crate's `tests/`, where Cargo gives it the binary's path
(`CARGO_BIN_EXE_mdkg-fake-harness`); another workspace builds it with
`cargo build -p mdkg-fake-harness`.
