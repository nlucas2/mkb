---
title: "README: Roadmap"
tags: [doc/readme]
updated: 2026-12-20T21:00:00Z
---

## Roadmap

- **Phase 0 — Scaffold** *(done)*: workspace, crates, governance docs.
- **Phase 1 — Core SSOT (no AI)** *(done)*: Markdown parser, block model (incl. code-fence
  `lang`), eager block-id assignment, transclusion/reference resolver, `#tag` + frontmatter
  extraction, CLI render.
- **Phase 2 — Index + watcher** *(done)*: SQLite (FTS5) index, keyword + tag/lang-filtered
  search, `SyncEngine` reconcile. *(Live `notify` event loop lands with the daemon.)*
- **Phase 3 — Semantic search** *(done)*: local embeddings (`mkb-embed`: offline hash +
  optional `fastembed` ONNX), vector storage, hybrid keyword+vector ranking.
- **Phase 4 — Daemon + API** *(done)*: shared `Service` API + `RequestContext`, JSON wire
  protocol, `mkbd` with a local-socket server and `notify` file watcher.
- **Phase 5 — MCP server** *(done)*: `mkb-mcp` exposes search / get / render / upsert /
  link / stats as MCP tools over stdio; thin client of the daemon.
- **Phase 6 — Frontends** *(done)*: shared `mkb-view` (Markdown→HTML) and a `app/mkb-tauri`
  desktop shell over that view layer.
- **Phase 7 — Sync UX & packaging** *(done)*: cloud-sync conflict detection (surfaced, not
  indexed), index `rebuild`, token-gated TCP transport for cluster deploy, Dockerfile + k8s
  manifest + example MCP config (`deploy/`).

### Follow-ups / known gaps

- **Windows desktop app — observability** *(planned)*: the Tauri shell runs in the Windows
  `windows` subsystem (no console), and its diagnostics are best-effort stderr writes that go
  nowhere in a GUI launch. `tauri::Builder::run()` still ends in `.expect(...)`, so a genuine
  WebView2 init failure would panic **silently and undiagnosably**. Add structured logging to
  a rolling file in the app-data dir (`tracing` + `tracing-subscriber` + `tracing-appender`),
  install a panic hook that records to the same log, and replace the `.expect` with a logged
  graceful exit.
  - *Investigation note:* a "window flashes then disappears" symptom on Windows was reproduced
    only by a pathological harness (force-killing the app + daemon + webview every ~2s, which
    races the shared WebView2 profile lock at `%LOCALAPPDATA%\dev.mkb.desktop\EBWebView`).
    Normal launches, and relaunch-after-crash, were reliable in testing. The file log above is
    what would let us confirm/deny this in the wild rather than theorize.
- **Knowledge graph — distinguish transclusions from references** *(planned)*: the graph
  currently collapses `[[refs]]` and `![[transclusions]]` into one undifferentiated edge type.
  Tag each edge with its kind in `mkb-core` (`link_graph`) so the two are distinguishable in
  the data, then render them differently in the UI (e.g. solid edges for `![[transclusions]]`,
  dashed for `[[refs]]`) so a reused/embedded block reads visibly different from a plain link.
- **Desktop app — light theme** *(planned)*: the app currently ships a single dark theme. Add a
  light theme and a theme toggle (follow the OS appearance by default), so the editor, graph, and
  block cards read well on a light background. Until then, the README screenshots are dark-only.
- **Limited inline HTML rendering** *(planned)*: `mkb-view` currently neutralises **all** raw HTML
  in a block (re-emitting it as escaped text) to close the stored-XSS vector — safe, but it means
  hand-written layout (image grids, captions, `<details>`) shows as literal markup. Move to a
  GitHub-style **sanitize-by-allowlist** model: parse the HTML and keep a vetted set of tags and
  attributes (`table`/`tr`/`td`, `img`, `sub`/`sup`, `details`/`summary`, `a[href]`…) while
  stripping `script`/`style`/`on*=`/`javascript:` — e.g. via the `ammonia` crate. Since blocks are
  AI-writable, the allowlist must stay tight and is a deliberate security-posture change to record
  in `docs/SPEC.md`. Relative `<img src>` in raw HTML would need the same vault-relative→asset
  resolution (and external `<img>` the same inert-placeholder treatment) the Markdown image path
  already applies.
- **Search match provenance** *(planned)*: hybrid search fuses a keyword/phrase (bm25) list and a
  vector (semantic) list via reciprocal-rank fusion, but `reciprocal_rank_fusion` discards *which*
  list each hit came from — only the fused `score` survives on `SearchHit`. Preserve that signal:
  have fusion report per-result membership (keyword-only / vector-only / both) and add it to
  `SearchHit` (e.g. a `MatchSource` flag), then surface it in the clients — so a `"quoted phrase"`
  search visibly distinguishes an exact phrase/keyword hit from a result that only the semantic
  side returned. Useful for trusting precision queries and for debugging ranking.
- **Block-display view — CLI `mkb show`** *(core + MCP done; CLI planned)*: the
  page-as-a-human-sees-it read — breadcrumb lineage upward, rendered children downward, backlinks,
  and metadata in one call — now exists in core as `Service::page_view` and is exactly what the MCP
  `get_block` returns (it absorbed the old separate render / backlinks / links tools). The CLI still
  lacks a single equivalent (it has separate `get` / `render` / `backlinks` / `links`); add `mkb
  show` over the same `page_view` so the human CLI gets the same one-call page read.
- **Partial-edit primitives** *(mostly done)*: `replace_in_block` (exact string swap),
  `append_to_block` (add to the end), and a line-range source view (`get_block_source_range`,
  CLI `get --lines`) have all shipped across core/CLI/MCP. Remaining gap: a line-targeted `insert`
  edit (insert at a given line without an anchor) — lower priority now that replace + append cover
  most edits.
- **Opt-in root-biased search** *(planned)*: `--roots-only` and `--root-bias <w>` as post-fusion
  knobs in the service (never the default, never inside RRF), for navigational queries that want
  the page rather than its embedded fragments.
- **`mkb daemon restart` / `stop` (CLI)** *(planned)*: only the desktop app can currently
  restart the local daemon (Settings -> Restart daemon); from the CLI there is no way to replace a
  running detached daemon, so after rebuilding `mkbd` a stale daemon (e.g. the one bundled in the
  installed app, which owns the vault socket) keeps serving the old binary and new requests fail
  with "unknown variant". Add a `mkb daemon restart`/`stop` command (shut down + let the next
  client respawn) to fix the dev loop without the GUI.

- **Concurrent-edit safety — the app's full-overwrite write is a lost-update vector** *(shipped)*:
  the desktop app reads a block into its editor and saves with a **whole-body overwrite**
  (`save_block`), with no check that the block is unchanged since it was read. If an AI client (or
  the CLI) edits that block via MCP between the app opening it and the human saving, the app's save
  silently **clobbers** the external edits — the classic lost-update problem, made likely by mkb's
  whole premise of a human and an AI co-editing one vault. The rendered body is *not* itself stale
  (the app re-fetches on navigation/reload) and the daemon remains the single writer, so this is a
  *concerning surface, not an active bug*. Close it with **optimistic concurrency**: stamp each read
  with the block's `updated` time (or a content hash) and have the daemon reject a write whose base
  no longer matches, surfacing the clash the way cloud-sync conflicts already are — and/or push
  change events from the daemon's `notify` watcher so clients invalidate their in-memory caches
  (sidebar list, graph, link previews) and
  reflect co-edits live.
  - *Update — live-refresh shipped (Phase 1):* the daemon now advances a monotonic content
    **generation** on every change (a daemon-applied write, or a watcher-reconciled external edit),
    and the desktop app reads it on its existing lease heartbeat; when it moves, the app invalidates
    its caches and re-opens the current block, so an edit from the CLI, an MCP client, or another
    editor shows within a heartbeat.
  - *Update — lost-update prevention shipped (Phase 2):* each block now carries an opaque content
    **version** token; the editor captures it on open and `update_block` rejects a whole-body save
    whose base no longer matches, returning the current state so the app can reconcile. The desktop
    app surfaces this as a side-by-side resolver (keep mine / keep current / a confirm-before-save
    3-way **merge** preview), and live refresh is edit-aware (the sidebar updates mid-edit without
    discarding the draft).
  - *Update — daemon-pushed change events shipped (Phase 3):* the generation now carries a wait
    primitive (a condvar), and clients long-poll `WaitForChange{since}` — parked server-side until
    the vault changes, then woken sub-second, so a co-edit reflects in the app almost immediately
    instead of within the old 10s heartbeat. A restart resets the counter; clients compare with
    `!=` and reconnect on the dropped wait, so it reads as a change and refreshes. Old daemons
    reject the op, so the app falls back to the heartbeat poll. Concurrent-edit safety is complete.

- **Windows-native `justfile`** *(done)*: `just` runs recipe lines with `sh`, which Windows lacks,
  and several recipes used bash-only constructs (`uname`/`case`/`osascript`) and Unix coreutils
  (`mkdir -p`/`cp`). The justfile now sets `windows-shell` to PowerShell for the plain `cargo` recipes
  and ships `[windows]` variants of `install` / `app` / `icons` / `app-dev` (the macOS/Linux recipes
  are unchanged). Exercised on a Windows host: `just install` builds the bundles, the staged
  `bin\{mkbd,mkb-mcp,mkb}.exe` (real command names — no `mkb-cli` rename) are bundled whole-dir via
  `resources: ["bin/"]`, and the plain recipes run under `powershell.exe`.

- **Installer owns CLI-on-PATH — one artifact, `mkb` just works** *(done; Linux pending a hardware
  check)*: installing the desktop app is the whole product — it puts `mkb`/`mkb-mcp` on PATH with no
  separate step. The old `install-cli` / `cargo install` path that shadowed copies into `~/.cargo/bin`
  is gone (a `just clean-cargo-installs` recipe clears a stale one, guarding MCP configs that hardcode
  the cargo-bin path first). On **Windows** an NSIS installer hook prepends the bundled CLI directory
  (`$INSTDIR\bin`, where Tauri's `resources: ["bin/"]` actually lands — not `resources\bin`) to the
  user PATH, so a fresh terminal's `mkb` is the app's copy ahead of a stale `cargo install` one —
  **validated on a real Windows host** (the app's Settings → Command-line tools check reports
  on-PATH / from-this-app / version-match all green). On **macOS/Linux** the app symlinks the bundled
  binaries into `/usr/local/bin` from a first-run prompt (macOS validated; Linux code shipped, pending
  a hardware check) — the daemon resolves `mkbd` as a sibling of the symlink target, so no 67 MB copy
  is duplicated onto PATH.
- **Desktop/web UI — surface vault stats** *(planned)*: `Service::stats` (blocks / roots / embedded)
  is exposed on the CLI (`mkb stats`) but nowhere in the app — there is no vault-total block count in
  the UI (only per-group subtree counts in the sidebar and the conflict count). Plumb `stats` through
  `mkb-app-core` → a Tauri command → a small readout (e.g. a status-bar "N blocks" or a Settings stats
  line), so the human sees vault size at a glance. Cheap; blocked only on deciding placement.
- **Desktop/web UI — find in page (Cmd/Ctrl+F)** *(planned)*: the app has no in-page text find; the
  browser's native find only reaches the rendered DOM (and is shadowed under Tauri). Add an in-app
  find bar bound to Cmd/Ctrl+F that searches the current block's rendered content (and ideally the
  editor textarea), with next/prev match and highlight — distinct from vault-wide `search`, this is
  the within-the-open-page find users expect. Shared in the one UI so desktop and `mkb-web` both get
  it.
- **Approximate-nearest-neighbour (ANN) vector search** *(planned)*: semantic matching is currently
  an exact brute-force cosine scan over every stored embedding (`mkb-index`) — exact, dependency-free,
  and comfortably fast for everything mkb has been used for so far. At large scale the linear scan (and
  reading every embedding per query) will eventually dominate. The `Index` trait already isolates the
  vector engine, so an ANN path can be added behind it without touching callers. The open design choice
  is *how*: (a) an **adaptive** switch that keeps the exact scan below a block-count threshold and
  engages an ANN index above it — brute force staying the correctness oracle — versus (b) a
  config-selectable ANN backend; and *which* engine — an in-memory Rust index (e.g. a quantized/SIMD
  crate such as `turbovec`, rebuilt from the stored vectors and owned by the long-lived daemon) versus a
  persisted `sqlite-vec` (`vec0`) table in the same file. Decide when a real vault actually approaches the
  crossover, not before.
- **Web frontend over the shared app-core** *(done)*: shipped as **`mkb-web`** — a small axum server
  that serves the *same* UI in a browser as another thin client over `mkb-app-core` + `mkb-view`, so the
  desktop and web front-ends share one source and cannot diverge. Launch `mkb-web`, open
  `http://127.0.0.1:8787`, and it is the app in a browser tab (per-tab vault selection, live refresh via
  SSE, editor draft persistence for mobile). The UI is compiled into the binary (like the Tauri app's
  own frontend and the daemon's model), so it is self-contained and ships as a fourth binary in the one
  installer alongside the daemon, CLI, and MCP server — no separate install. (Bundling it into the
  container image is the remaining, deliberately-deferred piece.)
- **Change tracking / audit + restore — git-aware, not git-owning** *(planned)*: mkb's founding promise
  is *auditable, refactorable* memory, but a **standalone** vault (a bare `blocks/` dir — e.g. a
  cluster/NFS vault or `~/mkb-vault`) keeps **no history**: a whole-body write overwrites the file and
  the prior content is gone. (A vault that lives *inside* a git repo — like this repo's own `vault/` —
  already gets history for free from that repo; the gap is standalone vaults.) Guiding principle:
  **mkb never *owns* git.** It must not auto-`git init` or auto-commit — that would nest into / pollute
  an already-in-a-repo vault and fight the user's own commit workflow, and committing on the write path
  would tax the snappy single-writer hot path. Instead:
  - **Commits are owned by whoever owns the repo.** An embedded vault is committed by the user's existing
    workflow; a standalone vault opts into a lightweight external committer (timer/hook) — or, an open
    sub-decision, an mkb-provided **async, best-effort, off-by-default** auto-commit that never blocks a
    write.
  - **mkb is git-*aware* for reads.** Where the vault is a git repo, expose `history` / `diff` as
    **CLI + app diagnostics** — the same tier as `graph`/`stats`/`conflicts`/`rebuild`, deliberately
    **not** in the lean default MCP surface, so an agent's per-turn tool budget stays small. Where the
    vault isn't git-backed, these report "no history."
  - **`restore <block-id> [--from <ref>]` is a per-block forward-write.** Read that one block's file at a
    chosen commit (`git show <ref>:blocks/<id>.md`, a pure read) and write it **forward** as the new
    current state via the normal single-writer path — same ULID, history preserved (**not** a git
    reset/revert), and only that block re-embeds. It also **undeletes** a block whose file was removed.
    File-per-block makes single-block restore the natural granularity; whole-vault rollback stays
    raw-git territory for the human. Restore is a **human surface (CLI + app), kept out of the default
    MCP tools** — the thing writing your memory shouldn't be able to silently rewind it (same spirit as
    human-only locked blocks).
  - **UI: initialize history from the app.** A one-click "enable history for this vault" (git init + an
    initial commit) offered **only when the vault isn't already a git repo**, so a non-git user gets
    audit/restore without a terminal; an already-embedded vault is left untouched.
  - Open sub-decisions: whole-file restore (frontmatter + body as of that version) vs body-only; and
    whether standalone vaults get the opt-in async auto-commit, or mkb stays strictly read-only toward
    git.
- **Duplicate discovery & reconcile-on-write** *(partly shipped; the rest planned)*: mkb's promise is
  "each fact in exactly one block," but nothing helps an agent *find* that a fact is already stated —
  or scattered across several blocks — so duplication accumulates at scale (the existing `mkb-dedup`
  skill names the case but hands the agent no instrument beyond re-querying). The clarifying insight
  (validated against three independent model reviews) is that there are **three distinct operations**,
  not one, split by whether the input is a *query* or the *corpus*:
  - **Lookup** (query → block, read-time): "find X." Lean snippet search is correct here. *(shipped:
    match-snippet search.)*
  - **Write-time absence check** (query → block): "does this fact already exist before I create it?"
    Still search, but the cost of a miss is a *new duplicate*, so it wants an absolute sameness
    signal, not a query-relative rank. *(shipped: `search` surfaces `semantic_similarity` (the raw
    cosine, recovered before RRF fusion discards it) and `keyword_match` per hit, so an agent has
    both provenance and an absolute closeness read, then `get_block`s the top candidates to compare
    before writing.)* Remaining: a documented write-preflight workflow/skill ("search 2–3 phrasings
    of the proposed fact; if the close hits look like the same fact, `get_block` and reconcile
    instead of forking").
  - **Background audit** (corpus → corpus): "where does the vault duplicate *itself*?" There is no
    query, so no search change reaches it — this is the genuinely separate capability. *(planned.)*
    It bifurcates by granularity, which matters because whole-block embeddings can't see a small
    shared passage:
    - **Whole-block near-dupes** — two blocks that are mostly the same fact written twice. Cheap:
      top-k cosine over the vectors that already exist. A `similar_blocks`/dedup surface.
    - **Scattered-passage duplication** — the same paragraph (e.g. a "be DRY" principle) restated
      inside otherwise-different blocks (a C#, a Rust, a C++ guide…). Whole-block cosine **fails** here
      (each vector is dominated by its language-specific bulk; the shared passage washes out). Detect
      it at **passage granularity** — shingling / MinHash over spans (best cost/value; catches
      near-verbatim copy-paste), or passage/chunk embeddings (heavier; catches paraphrase). The precise
      target is **text spans that recur across blocks that are NOT already a shared `![[embed]]`** —
      recurrence that isn't reuse — which maps directly onto mkb's native remedy: carve the span into
      one block and embed it back everywhere.

      **Validated design (2026-12-20):** both approaches remain the consensus techniques (confirmed
      against 2025–2026 PAN/CLEF dedup literature, RAG chunking research). The plan:

      1. **Passage splitting** — split each block body at `\n\n` (paragraph breaks) and heading
         boundaries into passages of ~200–500 tokens. Each passage is indexed with its parent block
         id and byte offset, so it can be traced back to source.
      2. **Passage vectors** — embed each passage independently (same `fastembed` ONNX backend).
         Store in sqlite-vec alongside the existing whole-block vectors (a second table / namespace).
         This also unlocks **passage-ranked search snippets**: `search` returns the highest-scoring
         *passage* as the snippet instead of a dumb prefix truncation, so the default snippet is
         semantically relevant — a free UX win from the same indexing work.
      3. **MinHash for near-verbatim dedup** — shingling (character n-grams) + MinHash signatures
         per passage; LSH bands for fast candidate-pair retrieval. Catches copy-paste across blocks.
         Rust crates: `gaoya` (MinHash+LSH, maintained), `txtfp` (MinHash/SimHash/TLSH).
      4. **Passage cosine for paraphrase dedup** — top-k cosine over passage vectors for candidate
         pairs that MinHash misses (rewording, not verbatim). Heavier, so run on MinHash candidates
         or as a scheduled sweep, not on every write.
      5. **Hybrid pipeline** — MinHash as the cheap first pass (near-verbatim), passage embeddings
         as the second pass on remaining candidates (paraphrase). Surface pairs to the human for
         reconciliation (not auto-merged).

      Late chunking and contextual retrieval (2024-era techniques that add document-level context
      to chunk vectors) were evaluated and ruled out as overkill for mkb's dedup case — standard
      passage embeddings suffice, and blocks are short enough that passage context is adequate.
  - Reconciliation stays **human-approved** (candidates surfaced, not auto-merged): some repetition is
    legitimately contextual, and over-eager merging into tiny generic blocks harms human browsing.
    Note: `search` returns snippet-truncated bodies by default (whole bodies via a per-call
    `detail:"full"` argument, or `MKB_MCP_SEARCH_SNIPPET=0` as the deployment default), so a
    corpus audit sweep must ask for full bodies.

- **`create_block` — accept optional tags** *(shipped)*: creating a tagged block used to take two
  round-trips (`create_block` then `set_tags`), because the create path hardcoded an empty tag set.
  A block can now be **born classified**: `create_block_with_tags` runs through the one shared path
  (`SyncEngine` → `Service` → `Request::CreateBlock { tags }` → the MCP `tags` argument and the CLI's
  repeatable `--tag`), closing the window in which the block existed and was indexed untagged. The
  field is additive on the wire (`#[serde(default)]`), so a client that omits it creates an untagged
  block exactly as before — covered by a round-trip test and verified against a live daemon. Tag
  normalization (trim, drop empties, case-insensitive dedup) was hoisted out of `set_tags` into
  `write_block` as `normalize_tags`, so every writer now shares one definition of a clean tag set.
- **Write tools — reject unknown parameters instead of ignoring them** *(shipped)*: `build_request`
  in `mkb-mcp` maps arguments by hand-rolled `args.get("…")` lookups, so any key it didn't explicitly
  read was silently discarded — a misspelled or hallucinated parameter returned a cheerful success
  having done something other than what was asked, and on a write tool that was a *data* outcome
  (`create_block` with a `tag` typo created an untagged block and said "ok"). Every tool call is now
  validated against that tool's own declared JSON-Schema `properties` — the contract already
  advertised to clients, so the check cannot drift from the schema — and an undeclared argument is
  refused with the accepted names and a "did you mean `tags`?" hint. Applied to reads as well as
  writes: a silently-ignored filter is a wrong answer too. A companion test builds every tool from
  exactly its declared parameters, so the validator can never reject a documented argument.
- **Desktop app — back button for block navigation** *(shipped)*: `openBlock(id)` only assigned
  `active = id`, with no history stack anywhere in the UI, so following an embed, a backlink or a
  search hit was a one-way trip. The sidebar now carries back/forward chevrons over a per-session
  history of *destinations* — `{v:"block",id}`, `{v:"search",q}`, `{v:"graph"}`, `{v:"settings"}` —
  so a step back crosses views, not just blocks, and `⌘[`/`⌘]`, `Alt+←`/`Alt+→` and the mouse's
  back/forward buttons drive the same pair. `edit` is deliberately not a destination (a draft must
  never be resurrected by a back step) and the gestures are suppressed while editing or typing;
  re-rendering the same place doesn't create an entry, consecutive searches coalesce so typing a
  query doesn't bury the history, and a deleted block is purged from both stacks.
- **Desktop app — filter the graph view by search results** *(shipped)*: the graph's only filters were
  the static legend toggles, so it always drew the whole vault — unreadable as a vault grows — and the
  search box was mutually exclusive with it (`runSearch` replaced the main pane, so searching *left*
  the graph). A search now **scopes** the graph in place, off the same result ids the sidebar uses, so
  "show me how these results connect" is answerable. An **Include neighbours** legend toggle (off by
  default — the default answer should be the results, not a halo around them) adds each match's
  immediate neighbours, expanded against the matched set rather than the growing one so it stays
  exactly one hop and can't cascade; neighbours are only pulled in if the legend's own visibility
  toggles would show them anyway. A banner reports the count and restores the full graph.
- **Desktop app — filter the pages list by search results** *(shipped)*: `renderNav` always rendered
  the full index while the search box merely took over the main pane, so a user searching to *locate*
  a page lost the sidebar's structure at the moment they wanted it. `mkb_app_core::search` now returns
  the matching ids alongside the rendered HTML — one query, one execution, no scraping ids back out of
  markup — and the sidebar narrows to that set in all three modes (flat, hierarchy, group). Ancestors
  of a match are retained so the tree stays navigable, shown dimmed so context never reads as a hit;
  matching branches auto-expand, and because the persisted expansion state is read but never written,
  clearing the search restores exactly the tree the user had open. A banner reports the match count
  and clears the filter.
