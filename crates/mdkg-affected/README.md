# mdkg-affected

Internal to mdkg, no stable API.

The affected planner: the tests a change between two commits needs. Its
one caller is the repository's check runner (`cargo run -p mdkg-xtask --
check --affected <base>`), which plans in process. mdkg has no
`affected` command since 0.7.5. See [docs/affected.md](../../docs/affected.md).
