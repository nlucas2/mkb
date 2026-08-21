---
title: "Usage: browsing & organizing"
tags: [doc/usage]
updated: 2026-08-21T02:00:46Z
---

## Browsing & organizing

Blocks are a flat pool of files; you impose structure by **viewing** them different ways rather
than by moving files around, so the same block can appear under several groupings at once.

You can use this UI two ways: the **desktop app**, or the **same UI in a browser** — either start it
from the app's **Settings → Web UI** (a Launch/Stop button, no terminal needed) or run `mkb-web`
yourself, then open `http://127.0.0.1:8787`. It is the app as a web page — handy for reaching your
vault from a phone (the layout adapts to a small screen) or another machine on your network. (If
you run `mkb-web` to reach it from another machine, bind it to all interfaces:
`mkb-web --bind 0.0.0.0:8787`, but be aware this exposes the UI to your local network without
authentication.)

Unlike the CLI, `mkb-web` does not take a `--vault` flag. It reads the vaults you configured in the desktop app, and vault selection happens dynamically in the browser tab.

Following an embed, a backlink or a search hit is a journey, so the sidebar has **back** and
**forward** chevrons (‹ ›) above the block list that step through where you have been — blocks,
searches, the graph and settings alike, not just block-to-block. `⌘[` / `⌘]` (or `Alt+←` / `Alt+→`)
and the mouse's dedicated back/forward buttons do the same. They are ignored while you are editing,
so a step back can never discard a draft, and a block you delete is dropped from the history rather
than left behind as a dead end.

In either UI, the sidebar's *Group by* selector re-shapes the block list:

- **Hierarchy** (default) — the composition tree: root blocks at the top, each expanding into the
  blocks it embeds or links, in authored order.
- **Flat** — every block, ungrouped.
- **Tags** — a `/`-nested tree of your tags.
- **Path** (or any property) — grouped by a property value, also `/`-nested.

From the **CLI**, the same two engines are:

- `mkb hierarchy` — the composition tree (roots → embeds/links) as an indented outline.
- `mkb group-by tags`, `mkb group-by path`, or `mkb group-by <property>` — a `/`-nested tree by tag
  or by any property key.

`/`-**nesting** is a convention, not a separate feature: a tag or property value that contains
slashes — `ops/networking/dns`, or `path: docs/skills/mkb-cli` — nests in these trees, so a flat
namespace reads like folders. Blocks that don't carry the grouping value collect under an
**Unfiled** node you can still open and browse.

In the app, any parent node with children in a `/`-nested group tree (the **Tags**, **Path**, or a
property grouping — at any depth) carries a small **≡** button — click it to *flatten* that subtree
into one de-duped list of every block under it, without expanding each child in turn; click again to
return to the nested view.

Searching while **Graph** view is open no longer swaps the graph out for a results list: the query
**scopes the graph** to the matching blocks, so you can ask *how do these results connect?* on a
vault too large to read whole. The legend gains an **Include neighbours** toggle (off by default)
that adds each match's immediate neighbours — exactly one hop — for context, and a banner with a
**Clear** button. Clearing the search restores the whole graph.

In **Graph** view, the force layout settles and then stops redrawing automatically. Larger visible
graphs also enter **Freeze** after settling. Freeze pins the layout without turning it into a static
image: you can still pan, zoom, open blocks, and drag individual nodes to new pinned positions.
**Resume** releases every node and reheats the layout; if the visible graph is still large enough,
it auto-freezes again after settling.

Expand the legend's **Experimental** section for two optional controls. **Hover effects** (on by default) emphasizes
the hovered node, its immediate neighbors and their connecting edges, and reveals those labels.
**Uncollide labels** (off by default) keeps each label attached to its node and adds a weak, capped
spacing nudge for visible labels. It loosens local overlaps while links, charge and gravity remain
dominant; toggling it reheats the graph so the spacing can settle.


Expand the legend's **Export** section to preserve the current visible filters and settled node positions. Choose **Current view** to preserve the current pan/zoom framing or **Whole graph** for a fitted overview; choose a themed or transparent background, then export **PNG** (an exact raster snapshot of the live canvas) or **SVG** (a standalone vector rendering produced by the shared core renderer). The browser downloads the file directly; the desktop app opens a native save dialog.
