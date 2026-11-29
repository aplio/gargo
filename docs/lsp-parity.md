# LSP parity audit and implementation plan

This document tracks Gargo's native terminal LSP client against Helix
`master` commit
[`079a789e8cb08ead67f19e1971a1b7438b37354b`](https://github.com/helix-editor/helix/tree/079a789e8cb08ead67f19e1971a1b7438b37354b)
(2026-07-23). The audit was performed on 2026-08-13. Pinning the comparison
commit keeps this inventory reproducible as Helix continues to change.

For this plan, parity means that a feature is usable from the editor, is sent
only to a server that advertises it, has correct document/process lifecycle,
rejects stale results, and has an integration-level test. Parsing a response,
advertising a client capability, or building a UI component alone is not
counted as end-to-end support.

Status terms used below:

- **Implemented**: the task's acceptance criteria are met end to end.
- **Core landed**: tested protocol, data-model, language, or UI infrastructure
  exists, but runtime plugin wiring is not complete.
- **Partial**: a user-visible implementation exists, but it does not yet meet
  the Helix-level acceptance criteria.
- **Not implemented**: no usable implementation exists yet.

## Baseline before this work

Gargo supported full-text `didOpen`/`didChange`, `didSave`, `didClose`, push
diagnostics, hover, goto definition, and references. Java, JavaScript,
TypeScript, and TSX already had tree-sitter syntax support, but the default LSP
catalog contained only Marksman and rust-analyzer. There was no LSP completion.
Tree-sitter did not provide an Insert-mode completion source: it powered syntax
highlighting, the local symbol picker/index, and goto-definition fallback. The
only pre-existing cursor candidate list was Markdown link-path completion.

The audit also found these correctness gaps:

- JSX/TSX used display-name-derived wire IDs instead of
  `javascriptreact`/`typescriptreact`.
- Every server was started at the editor's Git/project root; language-specific
  root markers were not used.
- A document was assigned one server chosen through unordered map iteration,
  so multiple-server routing and merging were absent.
- Initialize capabilities were discarded and requests were not routed by
  server capability.
- Server-to-client requests were ignored.
- Restart did not reopen documents, Save As did not close the old URI, process
  death was not reconciled, and stale interactive responses were not rejected.
- Synchronization sent the entire document on every change.
- The browser/WASM editor had no LSP transport.

## Current JavaScript and Java language definitions

The language registry, default configuration, and runtime routing now use the
intended IDs, markers, and external server commands. Internal IDs select a
server; the distinct wire ID is sent in `didOpen`.

| Language | Extensions | Gargo ID | LSP `languageId` | Root markers | Default server |
|---|---|---|---|---|---|
| Java | `.java`, `.jav`, `.pde` | `java` | `java` | `pom.xml`, `build.gradle`, `build.gradle.kts` | `jdtls` |
| JavaScript | `.js`, `.mjs`, `.cjs` | `javascript` | `javascript` | `package.json`, `jsconfig.json` | `typescript-language-server --stdio` |
| JSX | `.jsx` | `jsx` | `javascriptreact` | `package.json`, `jsconfig.json` | `typescript-language-server --stdio` |
| TypeScript | `.ts`, `.mts`, `.cts` | `typescript` | `typescript` | `package.json`, `tsconfig.json` | `typescript-language-server --stdio` |
| TSX | `.tsx` | `tsx` | `typescriptreact` | `package.json`, `tsconfig.json` | `typescript-language-server --stdio` |

This built-in recipe work is deliberately scoped to the requested Java and
JavaScript families, in addition to Gargo's existing Rust and Markdown
recipes. The generalized catalog can route any statically linked language to
a user-configured server, but Gargo does not yet ship Helix's complete default
server catalog for every supported syntax language. LSP also remains a native
terminal-editor feature; the browser/WASM editor has no LSP transport.

## Feature inventory and tasks

| ID | Helix-visible feature or prerequisite | Baseline | Current status | Depends on | Remaining acceptance work |
|---|---|---|---|---|---|
| LANG-01 | Stable language IDs and an ordered language/server catalog | Missing | Partial, usable | — | Runtime routing, the user-only catalog, and structured server feature filters work; add validation/error UI for unknown static grammar/server IDs |
| LANG-02 | Java, JavaScript, JSX, TypeScript, and TSX defaults | Syntax only | Partial, usable | LANG-01 | Source files, IDs, roots, and default commands are wired and opt-in smoke tests pass against TypeScript Language Server 5.3.0/TypeScript 6.0.3 and JDT LS 1.60.0/Java 21. JDT LS virtual class-file navigation remains additional Java UX work |
| ROOT-03 | Per-document LSP root selection | Missing | Implemented | LANG-01 | Optional future support for additional workspace-root overrides |
| PROTO-04 | Initialize negotiation and server requests | Minimal | Partial | — | Add a distinct per-server runtime `settings` store and section lookup before advertising `workspace.configuration`; unsupported registrations are compatibility-acknowledged and ignored, matching Helix's workaround for servers that register despite a false capability. Implement dynamic watched-file registrations separately, and accept server-initiated `workspace/applyEdit` only after its trust/version policy is complete |
| ROUTE-05 | Ordered multiple language servers and capability routing | Missing | Implemented | LANG-01, ROOT-03, PROTO-04 | Ordered binding, capability routing, deterministic merge/first-server rules, duplicate suppression, post-initialize fallback, and Helix-compatible per-server feature filters work. Aggregate references/symbols/inlay-highlight-color/code-action requests track only providers whose command was sent; results, request failures, stops, errors, and restarts release that exact provider without stranding other results or reacting to unrelated servers |
| LIFE-06 | Open/change/save/close/restart/crash lifecycle | Partial | Partial | ROOT-03, PROTO-04, ROUTE-05 | Outstanding multi-server aggregates now finalize safely when a requested provider stops, errors, or restarts. Current code also reopens/rebinds/retries, clears per-instance display state, and bounds the protocol-correct `shutdown` response → `exit` sequence; add real-process crash/restart coverage before marking the full lifecycle task implemented |
| SYNC-07 | Negotiated sync, debounce, cancellation, stale-result rejection | Full sync only | Partial | LIFE-06 | Send `$/cancelRequest` for superseded work; current code negotiates none/full/incremental sync, debounces interactive requests, times out requests, and drops stale results |
| COMP-08 | Automatic/manual completion and completion resolve | Missing | Partial, usable | PROTO-04, LIFE-06, ROUTE-05, SYNC-07 | Popup, trigger-character requests, binding-order-deterministic multi-server merge/dedup, selection/accept-time `completionItem/resolve`, multi-server `isIncomplete` retriggering, edits, and numbered snippet sessions work. LSP and Markdown path candidates use one exclusive cursor surface, snippet tabstops take Tab priority, and modal tree-sitter symbol pickers discard stale Insert-mode completion; add interactive choices plus variable/transform evaluation |
| SIG-09 | Automatic signature help | Missing | Partial, usable | PROTO-04, LIFE-06, ROUTE-05, SYNC-07 | Add nested-call/retrigger refinements; the active popup survives ordinary argument edits, closes at call boundaries, and supports manual/server-triggered requests with active-parameter rendering |
| NAV-10 | Definition/declaration/type definition/implementation/references | Definition and references only | Partial, usable | PROTO-04, ROUTE-05, SYNC-07 | Capability routing, `LocationLink`, stale filtering, and multi-result pickers work for file URIs; add non-file virtual-document handling (including JDT LS class files) |
| HOVER-11 | Hover documentation popup | First status-line line only | Partial, usable | PROTO-04, ROUTE-05, SYNC-07 | Merge/switch multiple servers and render richer markdown; full wrapped, scrollable content works |
| DIAG-12 | Diagnostic rendering, navigation, document/workspace picker | Gutter severity only | Partial, usable | ROUTE-05, LIFE-06 | Rich push diagnostics and LSP 3.17 document pull diagnostics now merge/clear independently per server. Pull supports capability/identifier negotiation, full/unchanged reports, `resultId` reuse, refresh requests, edit debounce, and stale-generation rejection. Add `workspace/diagnostic` reports and related-document ingestion for complete pull coverage |
| EDIT-13 | Rename, code actions, workspace edits, execute command | Missing | Partial, usable | PROTO-04, ROUTE-05, LIFE-06 | `prepareRename`/rename input, merged code-action picker/resolve, advertised execute-command routing, and transactional edits work. Wire versions are mapped to editor generations and revalidated atomically. Add resource operations and a consent/trust policy before accepting server-initiated `workspace/applyEdit` |
| FORMAT-14 | Document/range formatting and format-on-save | Missing | Partial, usable | EDIT-13 | Document/range commands and opt-in format-before-save with URI/generation validation, timeout/error fallback, duplicate suppression, and one disk write work. Add Save As interception and ordered code-actions-on-save |
| SYMBOL-15 | Document/workspace symbols | Tree-sitter local picker only | Partial, usable | PROTO-04, ROUTE-05 | Flat/hierarchical document symbols, workspace symbols, UTF-16 navigation, fuzzy picker, stale gating, and multi-server merge work; add query-as-you-type and `workspaceSymbol/resolve` |
| HINT-16 | Inlay hints | Missing | Partial, usable | PROTO-04, ROUTE-05, SYNC-07 | Active scroll-anchored range requests, edit/scroll refresh, stale gating, multi-server merge, inline rendering, and toggle work; add exact pane-height ranges, server refresh, `inlayHint/resolve`, and tooltip interaction |
| SEM-17 | Semantic tokens | Missing in both audited editors | Post-parity | — | Optional work only; audited Helix uses tree-sitter highlighting rather than LSP semantic tokens |
| HIER-18 | Document highlights and hierarchy | Missing; hierarchy has no complete Helix UI | Document highlights implemented | PROTO-04, ROUTE-05 | Automatic/manual cursor-scoped document highlights merge capable servers, retain text/read/write kinds, reject stale URI/generation/position responses, render UTF-16 ranges, and clear on edits/path/close/toggle. Call/type hierarchy UI remains optional post-parity work |
| COLOR-22 | Document colors | Missing | Implemented | PROTO-04, ROUTE-05, SYNC-07 | `textDocument/documentColor` is capability/filter gated, refreshed after activation and edits, merged deterministically across capable servers, generation gated, and rendered as passive RGB range decoration. Color-presentation edits are intentionally not exposed without a dedicated preview/consent flow |
| LINK-23 | Document links and link resolve | Missing | Implemented | PROTO-04, ROUTE-05, SYNC-07 | `textDocument/documentLink` is routed to the first ordered capable server with post-initialize fallback. The explicit picker preserves tooltip/target and source server, resolves unresolved links only after selection when advertised, rejects stale responses, and opens only validated `http`, `https`, or `mailto` targets |
| WORK-19 | Workspace commands, progress, dynamic registration, watched files | Missing | Core landed (messages/progress protocol only) | EDIT-13, LIFE-06, ROUTE-05 | Advertise and persist dynamic `didChangeWatchedFiles` registration/unregistration, emit filtered filesystem notifications, show cancellable progress, and expose commands safely |
| HEALTH-20 | `lsp.health`, executable guidance, logs, timeouts | Rust-specific executable check only | Implemented | ROOT-03, ROUTE-05, LIFE-06 | Optional dedicated health view; the palette command reports language/wire ID, server, root, state, capabilities, and install guidance |
| TEST-21 | Fake stdio-server integration suite | Missing | Partial | All applicable tasks | The stdio/framing suite covers initialize/configuration, JSX/TSX IDs, diagnostics, completion, signature, and shutdown-response ordering. Opt-in tests exercise the same Gargo client against pinned TypeScript Language Server and Eclipse JDT LS installations, including real completion/hover/diagnostics/cross-file definition; add crash/restart and multi-root real-server cases |

The native terminal client added in this work can now:

- queue document operations until initialization completes;
- send initialization options and configured environment variables at the
  process layer;
- parse a server capability summary;
- request and parse hover, definitions/declarations/type definitions/
  implementations (including `LocationLink`), references, completion,
  signature help, document/workspace symbols, visible-range inlay hints,
  cursor-scoped document highlights, document colors, document links/resolve,
  document/range formatting,
  prepare/rename, code actions/resolve, and
  advertised workspace commands with request context;
- parse and version-gate rich push diagnostics plus full/unchanged document
  pull reports, reuse pull result IDs, respond to diagnostic refresh requests,
  merge and clear both streams per server, render range/gutter/message details,
  and expose navigation and document/workspace pickers;
- answer workspace-folder and progress-creation requests, compatibility-ack
  unsupported registration/unregistration requests, and return null settings
  for a server that sends `workspace/configuration` despite the client
  capability being false; unknown methods are rejected with JSON-RPC `-32601`
  and unsolicited workspace edits are explicitly refused;
- detect and retry an unexpectedly exited language-server process;
- create file URIs for new file-backed buffers whose final path does not exist
  yet.

The completion path can display label/detail rows, select with
`Ctrl-n`/`Ctrl-p`, arrow keys, `Tab`/`Shift-Tab`, accept with `Enter`, and close
with `Esc`. Its application layer supports UTF-16 ranges, insert/replace edits,
additional text edits, and basic snippet tabstops/defaults. `Ctrl-Space`
requests it manually in Insert mode; identifier and advertised trigger
characters schedule it automatically. Responses are discarded after a buffer,
version, or cursor-position change. Candidates retain their producing server and
an editor-local identity: the initially selected candidate and later selection
changes are resolved only through that server, while an immediate `Enter`
defers application until the matching resolve response returns. If one or more
servers return `isIncomplete`, the next input change re-requests those servers
with completion trigger kind 3 and refreshes the remaining capable servers
normally so their merged contribution is retained. Dismissing the popup,
moving the cursor without an edit, leaving Insert mode, or restarting a server
clears that completion-session state.
Duplicate winners follow the document's configured language-server order rather
than response arrival order. Candidates whose effective text edits, additional
edits, snippet format, or resolve data differ remain separate choices.
Markdown path candidates remain the fallback when no LSP list is present; a
non-empty LSP list replaces that cursor-anchored surface rather than drawing a
second list. Opening a modal palette, including the tree-sitter local symbol
picker, closes transient Insert-mode completion so it cannot reappear stale
after the palette closes.

Accepted snippets retain numbered tabstops in numeric order, select non-empty
placeholder/default ranges, use `Tab`/`Shift-Tab` to move through them and then
to `$0`, and keep repeated occurrences of the active tabstop synchronized for
ordinary insert, replacement, forward-delete, and backspace edits. The snippet
tabstops own `Tab`/`Shift-Tab` even if an automatic LSP or Markdown candidate
surface appears; arrows and `Ctrl-n`/`Ctrl-p` still navigate such candidates.
Moving to another tabstop closes the cursor-stale candidate surface. The snippet
session is discarded on incompatible movement/edit, mode exit, buffer/path
change, or version mismatch. Choice syntax currently inserts its first choice
without an interactive selector. Variables and transforms are preserved as
literal text rather than being partially evaluated or silently deleted.

## Dependency order

Implementation should proceed in this order so later features do not build on
incorrect routing or lifecycle assumptions:

1. Finish the remaining PROTO-04 dynamic behavior while preserving ROUTE-05 routing coverage.
2. Finish COMP-08 interactive choices/variable/transform semantics and SYNC-07 cancellation.
3. Finish EDIT-13 resource-operation/server-edit trust policy, then extend
   FORMAT-14 to Save As and ordered code-actions-on-save.
4. Extend DIAG-12 document pull diagnostics with workspace and related-document
   reports; HIER-18 document highlights are complete.
5. Finish SYMBOL-15 query/resolve and HINT-16 refresh/resolve behavior, then
   expand TEST-21 across restart/crash, multi-root, and additional real-server
   cases.

SEM-17 and the hierarchy portion of HIER-18 are explicitly outside the pinned
Helix parity target.

## Installing external language servers

Language servers remain external programs, matching Helix's model. Gargo does
not download them.

For JavaScript, JSX, TypeScript, and TSX, install Node.js, TypeScript, and
`typescript-language-server`, then ensure the two executables are on `PATH`:

```bash
npm install --global typescript typescript-language-server
command -v typescript-language-server
```

See the upstream
[`typescript-language-server` installation documentation](https://github.com/typescript-language-server/typescript-language-server#installing)
and [TypeScript download documentation](https://www.typescriptlang.org/download/).

For Java, install a compatible JDK and Eclipse JDT Language Server, then expose
its launcher as `jdtls` on `PATH`:

```bash
java -version
command -v jdtls
```

Use the upstream [Eclipse JDT Language Server project](https://github.com/eclipse-jdtls/eclipse.jdt.ls)
for installation and launch requirements.

The defaults use executable names from `PATH`; they do not install anything.
`LSP: Health` reports a stable `missing executable` state instead of retrying
the process on every edit, and includes the appropriate installation hint.

## Configuration example

LSP is enabled in the default plugin list. If `[plugins].enabled` is overridden,
keep `"lsp"` in that list. Supplying `[[lsp.servers]]` entries replaces the
default server list, so repeat every server that should remain available.

```toml
[plugins]
enabled = ["lsp", "gargo_server"]

[performance.lsp]
start_mode = "on_demand" # or "eager"

[lsp]
format_on_save = false # opt in to format-before-save for ordinary Ctrl-S

[[lsp.servers]]
id = "typescript-language-server"
command = "typescript-language-server"
args = ["--stdio"]
languages = ["javascript", "jsx", "typescript", "tsx"]
root = "project"

[[lsp.servers]]
id = "jdtls"
command = "jdtls"
args = []
languages = ["java"]
root = "project"
```

The schema also accepts `initialization_options` (aliases: `config` and
`initialization-options`), `environment`, `timeout_secs` (alias:
`timeout-secs`), and `required_root_patterns` (alias:
`required-root-patterns`). The plugin forwards environment and initialization
options, enforces timeouts, and gates startup on required root patterns.

Example:

```toml
initialization_options = { hostInfo = "gargo" }
environment = { NODE_OPTIONS = "--max-old-space-size=4096" }
timeout_secs = 30
required_root_patterns = ["package.json", "tsconfig.json"]
```

`~/.config/gargo/languages.toml` is an optional user-owned catalog overlay.
Server entries replace a built-in entry with the same ID and therefore must be
complete. Language entries can override the wire ID, roots, or ordered server
list for a statically linked language:

```toml
[[servers]]
id = "typescript-language-server"
command = "/opt/typescript-language-server"
args = ["--stdio"]
languages = ["javascript", "jsx", "typescript", "tsx"]

[[languages]]
id = "typescript"
language-servers = [
  { name = "typescript-language-server", except-features = ["format"] },
  { name = "eslint", only-features = ["diagnostics", "code-action"] },
]
roots = ["package.json", "tsconfig.json"]
```

A plain string remains shorthand for a server with every feature enabled.
Structured entries use Helix's exact, case-sensitive feature names:
`format`, `goto-declaration`, `goto-definition`, `goto-type-definition`,
`goto-reference`, `goto-implementation`, `signature-help`, `hover`,
`document-highlight`, `completion`, `code-action`, `document-links`,
`workspace-command`, `document-symbols`, `workspace-symbols`, `diagnostics`,
`pull-diagnostics`, `rename-symbol`, `inlay-hints`, `document-colors`, and
`call-hierarchy`.

`only-features` is an allow-list (like Helix, an omitted or empty list enables
all features); `except-features` is a deny-list. If both are present, the
deny-list wins. A non-empty allow-list containing only unknown names enables
nothing, while unknown deny-list names have no effect. Unknown servers are
skipped. Duplicate server references and
duplicate server definitions are compared case-insensitively and the first one
wins, so malformed or mixed-version catalogs remain safe and deterministic.

There is deliberately no project-local command catalog: opening a repository
must not execute a command supplied by that repository.

### Command and key status

Open the command palette with `SPC p`. The currently connected commands are:

| Palette label | Internal ID | Key | Current behavior |
|---|---|---|---|
| LSP: Hover | `lsp.hover` | — | Opens a wrapped, scrollable documentation popup |
| LSP: Go to Definition | `lsp.goto_definition` | `gd` in Normal/Visual; `F12` in any mode | Opens one result or a picker; Markdown keeps its built-in fallback |
| LSP: Go to Declaration | `lsp.goto_declaration` | `gD` in Normal/Visual | Opens one result or a picker |
| LSP: Go to Type Definition | `lsp.goto_type_definition` | `gy` in Normal/Visual | Opens one result or a picker |
| LSP: Go to Implementation | `lsp.goto_implementation` | `gi` in Normal/Visual | Opens one result or a picker |
| LSP: Find References | `lsp.find_references` | `gr` in Normal/Visual | Merges capable servers and opens one result or a picker |
| LSP: Completion | `lsp.completion` | `Ctrl-Space` in Insert mode | Opens the completion popup; identifier/trigger-character requests are also automatic |
| LSP: Signature Help | `lsp.signature_help` | — | Opens the signature/active-parameter popup; common/server trigger characters are automatic |
| LSP: Format Document | `lsp.format` | — | Requests and transactionally applies document edits |
| LSP: Format Selection | `lsp.format_selection` | — | Requests range formatting for a non-empty selection |
| LSP: Rename Symbol | `lsp.rename` | `SPC r` in Normal/Visual | Runs `prepareRename` when supported, prompts for the new name, then transactionally applies the returned workspace edit |
| LSP: Code Actions | `lsp.code_actions` | `SPC a` in Normal/Visual | Merges capable servers, includes overlapping diagnostics, resolves the selected action when needed, applies edits, then routes only server-advertised commands |
| LSP: Document Symbols | `lsp.document_symbols` | `SPC S` in Normal/Visual | Merges flat/hierarchical server symbols and opens a filterable location picker |
| LSP: Workspace Symbols | `lsp.workspace_symbols` | `SPC y` in Normal/Visual | Merges workspace symbols and opens a filterable location picker |
| LSP: Toggle Inlay Hints | `lsp.toggle_inlay_hints` | `SPC i` in Normal/Visual | Toggles inline hints and requests a bounded range anchored at the active scroll position |
| LSP: Document Highlights | `lsp.document_highlights` | — | Manually refreshes text/read/write occurrences at the active cursor; cursor movement also refreshes automatically |
| LSP: Toggle Document Highlights | `lsp.toggle_document_highlights` | — | Enables or disables automatic cursor-scoped occurrence highlighting and clears transient ranges |
| LSP: Document Colors | `lsp.document_colors` | — | Refreshes passive RGB range decorations; activation and edits also refresh automatically |
| LSP: Document Links | `lsp.document_links` | — | Opens an explicit document-link picker; selection resolves through the source server when needed, then opens only validated web/mail targets |
| LSP: Next Diagnostic | `lsp.diagnostic_next` | `g]` in Normal/Visual | Jumps to the next document diagnostic, wrapping at the end |
| LSP: Previous Diagnostic | `lsp.diagnostic_previous` | `g[` in Normal/Visual | Jumps to the previous document diagnostic, wrapping at the start |
| LSP: Document Diagnostics | `lsp.diagnostics_document` | `gq` in Normal/Visual | Opens a filterable picker with source/code/message and related-information preview |
| LSP: Workspace Diagnostics | `lsp.diagnostics_workspace` | `gQ` in Normal/Visual | Opens the merged workspace diagnostic picker |
| LSP: Restart | `lsp.restart` | — | Restarts attached instances and reopens their documents |
| LSP: Health | `lsp.health` | — | Reports routing, root, process state, capabilities, and missing-server guidance |

Inside the completion popup use arrows, `Ctrl-n`/`Ctrl-p`, or
`Tab`/`Shift-Tab`; `Enter` accepts and `Esc` closes it. Hover/signature
documentation uses arrows or `Ctrl-d`/`Ctrl-u` to scroll and `Esc` to close.

## Security boundary

Gargo does not read a language-server command line from `package.json`, Maven,
Gradle, editor metadata, or other project files, and it does not automatically
run `node_modules/.bin` or project scripts. Only built-in executable names and
commands explicitly placed in the user's Gargo configuration are candidates
for execution.

Code-action `Command` values inherit the producing server's `code-action`
feature policy and are sent back only to that same language-server instance,
and only when it advertised the exact identifier. Independently exposed
commands use the `workspace-command` policy. They are never passed to a shell.
Unsolicited `workspace/applyEdit`
requests and file create/rename/delete resource operations remain refused.
Document links never open from a server response alone: the user must select a
picker entry, and targets outside `http`, `https`, and `mailto` are refused.

An explicit `command` path in `~/.config/gargo/config.toml` is therefore a user
trust decision. `PATH` lookup also follows the environment supplied by the
user; do not put an untrusted project directory on `PATH`. Future server
discovery must preserve this boundary and require explicit consent before
executing a repository-local program.

## Pinned audit references

- [Helix LSP user features](https://docs.helix-editor.com/master/lsp.html)
- [Helix language and server configuration](https://docs.helix-editor.com/master/languages.html)
- [Helix language support table](https://docs.helix-editor.com/master/lang-support.html)
- [Helix client implementation at the audited commit](https://github.com/helix-editor/helix/blob/079a789e8cb08ead67f19e1971a1b7438b37354b/helix-lsp/src/client.rs)
- [Helix LSP commands at the audited commit](https://github.com/helix-editor/helix/blob/079a789e8cb08ead67f19e1971a1b7438b37354b/helix-term/src/commands/lsp.rs)
- [Helix language-server routing/configuration at the audited commit](https://github.com/helix-editor/helix/blob/079a789e8cb08ead67f19e1971a1b7438b37354b/helix-core/src/syntax/config.rs)
- [Helix Java/JavaScript/TypeScript definitions at the audited commit](https://github.com/helix-editor/helix/blob/079a789e8cb08ead67f19e1971a1b7438b37354b/languages.toml)
