## Start agents

Workers need a first code commit on the current branch. Alternatively,
use `git config mdkg.mainRef <ref>` to name a ref that resolves to a code
commit in this clone. With only the graph commit, `mdkg agents up` refuses
with `run.no_base`.

Review staged files first. Git includes them in the initial commit.
If `mdkg.mainRef` already resolves to a code commit, skip the `if` block.
For a single pass, replace the last command with the handoff and `--once`
commands below.

Keep `mdkg` and your chosen harness on PATH. This graph lives on its graph
ref, not in a checkout: there is no `.mdkg` folder to commit and no graph
checkout to create. Run install to project the enabled integrations into
the code checkout: review and commit shared integration files through your
normal Git workflow, while generated per-user hook files (such as a newly
created `.claude/settings.local.json`) stay local and ignored via
`.git/info/exclude`. Then create the agent with `agents add`, which publishes its
definition to the graph ref, and launch it from the code checkout. For
example, using Claude:

```sh
if ! git rev-parse --verify --quiet HEAD >/dev/null; then
    git commit --allow-empty -m "Initial code commit"
fi
mdkg install
mdkg agents add worker --harness claude --role worker
mdkg agents up worker
```

The definition is on the graph ref as soon as `agents add` returns: nothing
needs merging into `main`, and code branches merge however the project
merges them (merge commit, squash or rebase). In another clone, fetch the
graph ref, then adopt it with `mdkg install --setup personal` (or
`--setup professional --graph-remote <remote>` for a graph kept in a
repository of its own), not with `mdkg init`, which would start a second
graph. Read this guide there with `git show refs/heads/mdkg-sync:.mdkg/README.md`
(or the ref `git config mdkg.graph.ref` names).

`mdkg agents up` starts all configured agents. The default policy waits for
new mail; send the agent its task through mdkg mail. For a manual pass that
exits afterward, send and launch as two different actors (both default to
this checkout's folder name):

```sh
mdkg msg send --as lead --to worker --kind handoff --text "Start on the next task"
mdkg agents up worker --once --as launcher
```

`mdkg agents status` shows configured agents and their state.

```mermaid
flowchart TD
    Init[mdkg init commits the graph to the graph ref] --> Review[Review config and choose projections]
    Review --> Install[mdkg install --enable selected projections]
    Install --> Commit[Commit shared integrations; keep local hooks excluded]
    Commit --> Define[mdkg agents add publishes the definition to the graph ref]
    Define --> Up[mdkg agents up from the code checkout]
    Up --> Mail[Work starts from eligible mail]
```
