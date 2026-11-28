# Security policy

## Reporting a vulnerability

Report it privately through GitHub's private vulnerability reporting on
[mdkg-dev/mdkg](https://github.com/mdkg-dev/mdkg): the repository's
**Security** tab, then **Report a vulnerability**
(<https://github.com/mdkg-dev/mdkg/security/advisories/new>). Please
don't open a public issue, pull request or discussion for it.

Say which version you ran (`mdkg --version` prints it, with its commit),
on which platform and install channel, the steps that show the problem,
and what an attacker gains. mdkg is Pre-1.0, so report against the latest
release.

## What mdkg protects

mdkg is built for one trust domain: one person, or a small team who trust
each other, with coordination kept on one machine. Agents run as you, so
its rules for agents are guard rails, not a sandbox.
[Security and limits](docs/security.md) says what it keeps where and what
it doesn't protect.

## In scope

- Another OS user reaching `mdkg serve`'s socket, or a request reaching
  its loopback listener without the bearer token, or from a browser page.
- A credential that mdkg itself prints, logs, stores or lets through a
  commit or push its `hooks:git` scanner should refuse.
- A mail body that escapes its untrusted-data fence, or a node, mail or
  merge that makes mdkg write outside the repository or its own state
  folders.
- A release archive, installer or package that doesn't match its
  published checksum, or runs something it shouldn't.

## Out of scope

- What an agent, or any program, running as your own OS user can do: read
  your files and stored logins, rewrite mdkg's records, or remove its
  turn marks. That needs a sandbox or a separate account.
- A socket you forwarded off the machine, or a loopback token you shared.
- Bugs in Claude Code, Codex, OpenCode, Git or your OS: report those to
  their own projects.
