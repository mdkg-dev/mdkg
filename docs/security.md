# Security and limits

mdkg is Pre-1.0. It serves one trust domain: one person, or a small team
who trust each other ([the model](api.md#the-model-in-one-paragraph)),
with coordination on one machine. It has guard rails, not a sandbox. To
report a vulnerability, see [SECURITY.md](../SECURITY.md).

**Local by default.** The graph is Markdown in your
repository, and claims, statuses and mail live in a SQLite store in the
repository's git folder, never committed ([two planes](concepts.md#two-planes)).
`mdkg serve` is optional and listens on a Unix socket only your user can
open, or, if you ask, on loopback with a bearer token. It has no remote
listener and no TLS ([the local API](serve.md#the-socket)). The networked
API is a draft ([API v1](api.md)).

**Credentials.** Each harness uses its own stored login. Provider key
variables in your environment never reach an agent's turn, except as you
approve: with `auth.api_key_fallback` on, `mdkg agents use-key` bills one
turn on a key you keep in the macOS Keychain. Claude Code reads it through
mdkg's key helper; the Codex process gets it itself and keeps it out of
the agent's tool shells. An agent running as you could reach the Keychain
itself ([billing](agents.md#which-account-a-turn-bills)). With
the `hooks:git` projection, a scanner refuses a commit or push that adds a
credential it recognizes: known token shapes, private keys, JWTs, URLs
with a password, and long `password` or `token` values. Other secrets get
through, and a file over 16 MiB isn't scanned, only warned about
([git hooks](git-graph.md#git-hooks)). Loopback `serve`'s bearer token is
a 0600 file any process of yours can read ([loopback](serve.md#loopback-tcp-optional)).

**What an agent can do.** An agent runs as you, with your harness's
permissions. mdkg refuses a few commands in an agent's turn and fences
mail bodies as untrusted data ([agents](concepts.md#agents)), but a
worker that can run commands can run code as you. Isolation needs a
harness sandbox or a separate OS account
([what the rules don't do](agents.md#what-the-permission-rules-do-and-dont-do)).
OpenCode runs project plugins without a trust prompt, so review hooks
before enabling them ([projections](connect.md#projections)).

**Leases coordinate; they don't lock.** An ordinary claim refuses
another actor's claim of the same path. Paths the config shares, and with
branch scoping paths on different branches, take several holders
([claims and leases](concepts.md#claims-and-leases)). The optional
harness hooks can refuse a listed edit tool's write to a file the session
holds no lease on, or to git's own folder; they don't stop a shell command
that writes a file. The exact rules are in
[the edit guard](agents.md#agent-hooks-one-router-built-in-rules-harness-adapters).
