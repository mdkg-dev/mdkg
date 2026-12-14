# MCP and actors

`mdkg mcp` serves a graph over stdio. It picks its actor at startup and
reports the actor and how it was picked in the MCP `initialize`
instructions. Restart the server after changing its actor settings.

Starting in 0.7.6, `mdkg install --mcp-actor` writes `MDKG_ACTOR` into
generated MCP configs, and `mdkg mcp` returns `mcp.no_actor` in place of
the older `mcp.cli_failed` when a repository opens but no actor maps to
the checkout. 0.7.5 and later support `--as` and `MDKG_ACTOR`.

## How the server picks its actor

1. A nonblank name supplied as `mdkg --as alice mcp`.
2. A nonblank `MDKG_ACTOR` in the server process's environment, as in
   `MDKG_ACTOR=alice mdkg mcp`, when `--as` is omitted.
3. A location that the launcher saved for a defined agent, or a
   committed agent definition whose `cwd` or worktree maps to this
   checkout. A saved location takes precedence over that agent's
   definition. When two explicit mappings name the same checkout,
   tools that require an actor refuse with `run.unknown_agent` and
   name the conflicting actors.
4. The configured worktree pattern, normally `.worktrees/{agent}`,
   when there is no explicit mapping to the checkout and the name
   has no definition or saved state. For example, an otherwise unmapped
   linked worktree at `.worktrees/alice` can supply `alice`. The
   default pattern can also supply `graph` from `.worktrees/graph`
   under the same conditions.

An empty or whitespace-only `MDKG_ACTOR` supplies no name. An empty or
whitespace-only `--as` suppresses `MDKG_ACTOR` and supplies no name of
its own. In both cases, the server continues with the checkout mappings.

Explicit names work in the main checkout, the graph checkout and off-pattern
worktrees. To map an ordinary checkout by definition instead, use an
absolute `cwd`. For example, from the main checkout after `mdkg install`
has created the checkout-mode graph worktree, run the following. A server
started in that main checkout without an explicit name can then resolve
`frank` from the committed definition.

```sh
mdkg --root .worktrees/graph agents add frank --harness claude --role worker --cwd "$PWD"
```

The graph root and the actor's checkout are selected separately. Without
`--root`, in checkout mode the server looks in its startup directory and
then upward for a graph config. In ref mode it uses the repository
top and the configured graph ref. An explicit `--root` selects the graph
while actor mapping still uses the server's actual working directory.

## Session abandonment

Starting the server with `mdkg --as human:alice mcp` or
`MDKG_ACTOR=human:alice mdkg mcp` exposes only `session_transition`.
The person must be outside agent turns and can only request
`done/abandoned` on a local graph. Mail and all other tools are unavailable.
The install option `--mcp-actor` still takes an agent name.

For the current coordinator, run outside agent turns and set `MDKG_ACTOR`
to the actor that booted the latest incarnation. An explicit `--as` override
or an inferred actor cannot authorize abandonment. Use a local graph.
Routed calls cannot verify the caller's ancestry and refuse abandonment.

## Calls without a named actor

In an ordinary checkout, with neither an explicit name nor an applicable
mapping, the server has no actor. The CLI's folder-name fallback is
specific to CLI commands. In a valid graph, `show`, `list`, `search` and
`pack` can answer without an actor. `next`, `inbox`, `lease_claim`
and `lease_release` require one. When no mapping applies, the server
returns `isError: true` with `ok: false`, diagnostic `mcp.no_actor`, and
a hint to pass `--as` or set `MDKG_ACTOR` and restart the server.

## Registering a server

For a server registered by hand, set `MDKG_ACTOR` in its environment
as shown below. You can also put `--as alice` before `mcp` in the server
arguments. When several people use a committed server config with a
fixed actor, they all start the server as that actor.

Claude Code uses `.mcp.json`.

```json
{
  "mcpServers": {
    "mdkg": {
      "type": "stdio",
      "command": "mdkg",
      "args": ["mcp"],
      "env": {"MDKG_ACTOR": "alice"}
    }
  }
}
```

Codex uses `.codex/config.toml` in a trusted project.

```toml
[mcp_servers.mdkg]
command = "mdkg"
args = ["mcp"]
env = { MDKG_ACTOR = "alice" }
```

OpenCode uses `opencode.json`.

```json
{
  "mcp": {
    "mdkg": {
      "type": "local",
      "command": ["mdkg", "mcp"],
      "enabled": true,
      "environment": {"MDKG_ACTOR": "alice"}
    }
  }
}
```

## What install registers

For each enabled `mcp:claude`, `mcp:codex` or `mcp:opencode`
projection, install writes a local entry named `mdkg` in the
corresponding file above. It sets the command and arguments to run the
selected binary with the single argument `mcp`. It uses `--binary` as
given or defaults to the running binary. When `PATH` resolves to that
binary (including through its npm launcher), install can use the bare
name. Otherwise it uses the binary's absolute path.

To enable one projection and give its server a fixed actor, run:

```sh
mdkg install --enable mcp:claude --mcp-actor alice
```

`--mcp-actor` sets `MDKG_ACTOR` in each enabled MCP entry, under `env`
for Claude Code and Codex or `environment` for OpenCode. It preserves
other variables there. Without the flag, a fresh entry has no actor
setting of its own, and a later install preserves an existing
`MDKG_ACTOR` in the entry's environment. The server still checks its
actual process environment and checkout mappings at startup.

Install refreshes the command and arguments, so a hand-edited
`--as` in the arguments is replaced. To keep an actor across installs,
use the environment field. For enabling and undoing other projections,
see [Connecting an agent](connect.md#projections).
