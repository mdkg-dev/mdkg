Agents: this graph started without the skills init ships. Add the
workflow skill first with `mdkg skills add mdkg-workflow`, then read
`mdkg skills show mdkg-workflow` before any task (in a launcher turn,
`"$MDKG_BIN" skills show mdkg-workflow`). Never run `mdkg init` in an
existing clone: it would start a second graph.

`mdkg init --graph-only` started this graph with explicit settings in
`config.json` and this guide, without the two skills init ships. Add
them with the commands below, which publish them on the graph ref; once
a skill mirror is enabled (`mdkg install --enable skills:.agents/skills`),
`mdkg install` mirrors them:

```sh
mdkg skills add mdkg-workflow
mdkg skills add mdkg-capability-advisor
```
