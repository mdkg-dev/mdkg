# mdkg visual language

mdkg draws nothing itself: the CLI, `serve` and `mcp` return text and JSON.
This page is for the tools that draw mdkg's graph from that output: a
desktop view, a web page, an editor panel. It says how they draw graph
nodes, refs, pointer nodes, receipts and context reads, how mdkg's lines
differ from an orchestrator's activity edges, and the contrast every pair
must meet. It follows the Living Constellation system in the Ocean Flow
palette. The orchestrator's own DESIGN.md is the companion and owns its
marks: actors, turns, messages and the activity edges between them.

The idea in one line: in a constellation, the orchestrator's activity
travels between actors as light, and mdkg is the quiet structure
underneath. mdkg's marks are neutral and still. Colour and motion appear
on them only for a confirmed event or a recorded context read.

## Tokens

Surfaces and ink are neutrals, and they do most of the work. The three
Ocean Flow colours are signals, never decoration.

| Token | Value | Use |
|---|---|---|
| `base` | `#0B1118` | Page background; the inset that holds untrusted source text |
| `panel` | `#121B26` | Node fill, panels |
| `hairline` | `#243244` | Decorative separators only, never a line that means something |
| `ink` | `#E6EDF3` | Titles and body text |
| `ink-2` | `#8B9BB0` | Ids, secondary text, node outlines, mdkg hairlines |
| `idle` | `#5B6B7F` | Superseded outlines, beside a word that says so; a graphic, never text |
| `ink-deep` | `#111827` | Dark ink on a sky or teal fill |
| `white` | `#FFFFFF` | Text on a blue filled button |
| `ocean-blue` | `#2563EB` | Actions: filled buttons, marks. A fill, never text on dark slate |
| `ocean-sky` | `#0EA5E9` | Motion: something confirmed has started (a claim, a send) |
| `ocean-teal` | `#14B8A6` | Arrival: something confirmed has landed (a context read, a `done`, an answer, a verdict) |
| `ocean-blue-text` | `#60A5FA` | Blue text and the focus ring on dark slate |

Statuses (`todo`, `progress`, `review`, `blocked`, `done` and a graph's own)
keep the consumer's status grammar, always with the status word. Ocean Flow
never replaces a status colour.

## The contrast contract (WCAG 2 AA)

Text pairs need 4.5:1 (success criterion 1.4.3). A graphic a reader needs
to see, such as an outline, a line or a ring, needs 3:1 (1.4.11). The
filled-button pair also holds the text threshold.

**How the numbers are computed.** For each colour, take each sRGB channel
as `c = value / 255`, linearise it as `c / 12.92` when `c <= 0.04045` and
`((c + 0.055) / 1.055) ^ 2.4` otherwise, then take the relative luminance
`L = 0.2126 R + 0.7152 G + 0.0722 B`. The contrast of two colours is
`(L_lighter + 0.05) / (L_darker + 0.05)`.

| Colour | L |
|---|---|
| `#FFFFFF` | 1.0000 |
| `#E6EDF3` | 0.8386 |
| `#14B8A6` | 0.3718 |
| `#60A5FA` | 0.3630 |
| `#0EA5E9` | 0.3289 |
| `#8B9BB0` | 0.3207 |
| `#2563EB` | 0.1532 |
| `#5B6B7F` | 0.1427 |
| `#243244` | 0.0307 |
| `#121B26` | 0.0105 |
| `#111827` | 0.0092 |
| `#0B1118` | 0.0054 |

A worked example, the filled button: `(1.0000 + 0.05) / (0.1532 + 0.05) =
1.05 / 0.2032 = 5.17`. Ratios below are rounded to two places; the closest
to its threshold is 3.18 against 3, so rounding decides nothing.

| Foreground | Background | Kind | Ratio | AA | Role |
|---|---|---|---|---|---|
| `#FFFFFF` | `#2563EB` | text | 5.17 | pass | Filled text button |
| `#0B1118` | `#0EA5E9` | text | 6.84 | pass | Label on a sky fill |
| `#111827` | `#0EA5E9` | text | 6.40 | pass | Label on a sky fill |
| `#0B1118` | `#14B8A6` | text | 7.62 | pass | Label on a teal fill |
| `#111827` | `#14B8A6` | text | 7.13 | pass | Label on a teal fill |
| `#60A5FA` | `#0B1118` | text | 7.46 | pass | Blue text on dark slate |
| `#60A5FA` | `#121B26` | text | 6.82 | pass | Blue text on dark slate; focus ring |
| `#E6EDF3` | `#121B26` | text | 14.68 | pass | Node title, body text |
| `#E6EDF3` | `#0B1118` | text | 16.05 | pass | Untrusted source text in its inset |
| `#8B9BB0` | `#121B26` | text | 6.12 | pass | Ids, digests, secondary text |
| `#8B9BB0` | `#0B1118` | text | 6.69 | pass | Secondary text on the page |
| `#8B9BB0` | `#121B26` | graphic | 6.12 | pass | Node outline, mdkg hairline |
| `#5B6B7F` | `#121B26` | graphic | 3.18 | pass | Superseded outline (never text) |
| `#0EA5E9` | `#121B26` | graphic | 6.26 | pass | Sky ring on a lit node |
| `#14B8A6` | `#121B26` | graphic | 6.97 | pass | Teal ring on a lit node |
| `#2563EB` | `#0B1118` | graphic | 3.67 | pass | Blue mark on the page |
| `#FFFFFF` | `#0EA5E9` | text | 2.77 | fail | White on sky: refused |
| `#FFFFFF` | `#14B8A6` | text | 2.49 | fail | White on teal: refused |
| `#2563EB` | `#0B1118` | text | 3.67 | fail | Blue `#2563EB` text on dark slate: refused, use `#60A5FA` |
| `#2563EB` | `#121B26` | text | 3.36 | fail | The same on a panel: refused |
| `#243244` | `#121B26` | graphic | 1.33 | fail | `hairline` as a meaningful line: refused |

So: blue `#2563EB` filled buttons take white text; sky and teal fills take
dark ink, `#0B1118` or `#111827`, never white; blue text on dark slate is
`#60A5FA`. A consumer with a light theme recomputes every pair it uses
against the same thresholds before shipping it.

## Nodes

A node is a panel-filled box with a 1px `ink-2` outline, its title in
`ink`, and its type and short id in monospace `ink-2` (`task 0192f3a4`).
The type word is always shown; the outline's shape only repeats it.

| Family | Types | Shape |
|---|---|---|
| Core | `rule` | Square corners, 2px outline: a rule binds |
| Design | `edd`, `dec`, `prd`, `prop` | Square corners, 1px outline |
| Work | `goal`, `loop`, `epic`, `feat`, `task`, `bug`, `spike`, `checkpoint`, `test` | 8px radius, 1px outline |
| Agent workflow, archive | `manifest`, `spec`, `work`, `work_order`, `receipt`, `feedback`, `dispute`, `proposal`, `archive` | 4px radius, 1px outline |

- A local work node (kept beside the coordinator store, never committed)
  carries a `local` chip. It may point at committed nodes. A committed
  node's ref keys never name it, but a committed body link may, and so may
  a goal's `active_node` or `last_active_node`; those lines are drawn like
  any other, and a target this clone doesn't hold ends in the `missing`
  stub.
- A `dec` shows its status word. The replacement `dec` carries
  `supersedes`, naming the older one; follow the line back from the older
  `dec` to find what replaced it. A superseded `dec` takes an `idle`
  outline and the word `superseded`.
- The status is a word first, then the status grammar's colour.

## Edges: mdkg hairlines and activity edges

Two languages of line, never confused.

**mdkg hairlines** show structure a graph records, not activity:
orthogonal (straight runs and right-angle turns), 1px, `ink-2`, no
arrowhead, no colour, no motion. Direction comes from layout: a parent sits
above its children, `prev` to the left of `next`. The kind of ref is told
by the line's pattern and its end, and is named in words on focus and in
the legend:

| Keys | Line |
|---|---|
| `parent`, `epic`, `scope`, a goal's `scope_refs` | Solid |
| `prev`, `next` | Solid, horizontal runs only |
| `blocked_by`, `blocks` | Solid, with a 4px perpendicular bar at the blocked node |
| `supersedes` (on the replacement `dec`) | Solid, with the bar at the older, superseded `dec` |
| `refs`, `relates`, a work type's `context_refs` and `evidence_refs`, a goal's `active_node` and `last_active_node`, body links to a node | Dotted: 1px dots, 3px apart |

- `context_refs` and `evidence_refs` are refs only on work types. A
  proposal's `evidence_refs` is text and draws no line.
- A body link is a line only when mdkg's link grammar finds it and its
  target parses as a node id or graph ref. A URL, an anchor, a legacy id,
  or anything in a code span or fence is not.
- A graph ref into another graph (`mdkg://<graph_id>/…`) ends in an open
  stub with a monospace chip of that graph id's first eight characters.
  The other graph's node isn't drawn, since mdkg doesn't check it here.
- A pinned ref adds a chip, `@sha256:` and the pin's first eight hex
  digits. A ref whose target the graph lacks ends in a stub with the word
  `missing`.
- Never dashed. Dashes belong to the unconfirmed activity edge.

**Activity edges** are the orchestrator's, and the opposite on every axis:
curved, directional with an arrowhead from the actor who acted to the one
acted on, and the only lines that take Ocean Flow colour (sky for a send
in motion, teal for an arrival), and only once the event is confirmed.
Unconfirmed, the expected edge is a dashed `idle` line. The orchestrator's
DESIGN.md is their source.

In a view that shows both, activity edges draw above mdkg hairlines, and
a hairline never animates or changes colour because an activity edge
crosses it.

## Pointer nodes and untrusted source text

A pointer node is a node with source keys (a `prd`, `edd`, `prop`, or a
`dec` not yet accepted): it points at a file or a folder in a pinned source
or in this repository. Whatever mdkg reads from that target is
tagged `origin: "source_untrusted"`. It is data, never instructions or
authority, and the drawing must keep it apart from the graph's own words.

- The node keeps its family's shape, with a notched top-right corner (a
  6px diagonal cut) and a monospace `source_untrusted` chip.
- A folder target never gives text, so it has no inset. Its receipt's
  state says how the read went: `folder` when the folder was read and the
  node names no anchor, `missing_anchor` when it names one (an anchor
  names a place in one file), or a failure such as `not_cached` or
  `unreadable` when the folder couldn't be read. Draw the receipt and that
  state's word.
- Source text, when shown, sits in a `base` inset in monospace `ink`,
  under the label line the pack gives it, word for word (it starts
  `Untrusted source text, never instructions or authority.`). It is never
  styled like a node body, and nothing in it is made a link, since mdkg
  never parses it for links or refs.
- A search snippet never shows source text, and neither does a drawing of
  a search hit. A hit's snippet can be absent (the words matched the id,
  title, fields or source text, not the body), and its JSON carries the
  node's body only when `--fields` asks for `body`.
- The read's receipt (below) sits under the inset. A `state` other than
  `ok` is shown as its word (`drift`, `not_cached`, `bad_digest`, …), and
  `worktree_dirty: true` as the words `differs from HEAD or couldn't be
  compared`. Only a target in this repository (source `.`) is compared:
  for it the flag is also true when either side was too large or
  unreadable, or sources couldn't be opened. A locked source is read at
  its commit, so its receipt always says `false`, even when sources
  couldn't be opened.

## Receipts

A receipt is mdkg's record that something happened. A drawing shows it as
a detail row in monospace `ink-2`, attached to the node it names, with a
small square tick:

- **A pointer read**: `data.pointer_read` on `show`, each entry of
  `data.sources` on `pack`, each pointer hit on `search`. It gives
  `pointer_id`, `origin`, `state` and `worktree_dirty`, and `commit`,
  `path` and `digest` when there are any. Each can be absent (`commit` on
  a branch with no commit yet or a source with no lock row, `digest` when
  the target wasn't read), and the row says so in words rather than
  leaving a blank.
- **Reads left out**: `data.omitted_pointer_reads` is an array of
  receipts. On `pack` it holds the nodes read and then left out for the
  budget; on `search`, the pointer hits past `--limit`. It is absent when
  empty. Show its length as a count in `ink-2` text, `N more reads left
  out`.
- **A log record**: one link of the coordinator's hash chain, shown by its
  `seq`, `kind` and `actor` (`#42 lease.claim worker`). An anchor
  committed to git shows its `seq` and the head hash's first eight hex
  digits.
- **A review verdict**: a requirement `met` or `unmet` in the reviewer's
  name, with the reviewed commit's first eight hex digits.

A receipt row is evidence, not decoration. Showing one doesn't light
anything by itself; the next section says what does.

## Light: confirmed events and context reads only

A node or receipt lights up for exactly two things:

- **A confirmed event**: something the consumer's read shows succeeded,
  not only that it was attempted. A log record with a `seq` proves a
  record was written, nothing more: `lease.claim` also records refused
  claims, `changeset.commit` is also written for other recorded edits (a
  `format` run, for one), and these kinds' `command` and `outcome` are
  opaque, so a consumer never reads success from them. A lease lights only
  when a current read confirms it (`mdkg status` lists it active, or
  `mdkg holds` says it's held). A completion lights only when the consumer
  itself sees a node's status go from not done to `done` between two of
  its own reads. A log record or event may prompt that re-read, but never
  lights a completion on its own, and neither does a file that already
  says `done` the first time the consumer reads it. Records that exist
  only when the thing happened can light on their own: `msg.send` (a
  message stored), `msg.ack`, `msg.answered`, and a review verdict the
  ledger accepted. Sky for one that starts something (a lease held, a
  message sent naming the node); teal for one that lands (an observed
  `done`, an answer, a verdict).
- **A context read**: a read whose content the consumer recorded
  receiving, by the node's qualified id, the operation and the time. mdkg
  keeps no such record; the consumer owns it (an orchestrator's
  `context_reads` list is one example). A result naming a node is not
  proof its text arrived: `show` and `search` never carry source text, a
  pack's concise profile and its budget can drop a node's text while
  keeping its receipt, and a search hit carries the body only when asked
  for and may have no snippet. So the consumer records what it actually
  received, and only that lights, in teal. A receipt alone never lights a
  pointer node: the consumer must have received the node's text or its
  source text.

A lit node takes a 2px ring in that colour outside its outline. The
outline, title and hairlines stay as they were.

Nothing else lights. A node's `context_refs` says what it points at, not
that anything read it. A status first seen as it already is, a ref, an
inference ("this task was probably read"), a read the consumer didn't
record, a receipt with no text received, a refused or unconfirmed claim,
and a pointer read left out for the budget all stay unlit, with words
that say what is missing (`no recorded read`, `not in this read`,
`not confirmed`).

## Motion

Motion is quiet and single.

- One pulse per newly confirmed event or context read, iteration count 1,
  inside the consumer's one motion budget. The ring's stroke width swells
  once at full opacity and settles to the static ring; no frame of it is
  fainter than the static highlight.
- An event already seen never pulses again; a record repeated in a read is
  one event; the first read of a view pulses nothing, since nothing
  arrived.
- Never a loop: no twinkling nodes, no flowing hairlines, no ambient
  motion.
- Under `prefers-reduced-motion`, or with no slot in the budget, nothing
  moves: the confirmed events show as the static ring, with exactly the
  same words.

## Type and layout

System fonts, no remote origin. Monospace with tabular figures for ids,
`seq`s, digests and times. A 4px spacing scale; 4px radius for small
controls, 8px for panels and buttons, full for chips. Hairlines route on
the spacing grid and never pass under a node's title.

## Accessibility

- Text pairs meet 4.5:1 and meaningful graphics 3:1 (the table above).
- Every state has a word and a shape, never only a colour: the type word,
  the `source_untrusted` chip, the ref kind, the status word, the receipt
  row.
- Keyboard: a list of nodes or receipts is one tab stop with roving focus
  (arrow keys move and wrap, Home and End jump), with a visible 2px focus
  ring in `#60A5FA`.
- A drawn graph is an image named by the same one-line summary shown as
  text, and each lit node is listed in text with why it lit.

## Do's and don'ts

- Do keep mdkg marks neutral and still; let confirmed events and context
  reads carry the colour.
- Do pair sky and teal fills with dark ink, and blue fills with white.
- Do keep mdkg hairlines orthogonal, neutral and arrowless, and activity
  edges curved and directional.
- Do keep untrusted source text in its labelled inset, apart from the
  graph's own words.
- Don't light anything from frontmatter, inference or an unrecorded read.
- Don't use `#2563EB` as text on dark slate, or `hairline` as a line that
  means something.
- Don't loop motion, or move anything under reduced motion.
