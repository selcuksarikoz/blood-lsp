<img src="icons/blood.svg" alt="Blood" width="40" height="40" />

# Blood for Zed

A Zed extension with Blood syntax highlighting and a companion `blood-lsp` server.
Repository: https://github.com/selcuksarikoz/blood-lsp

The companion proxies `blood lsp --stdio` for hover, definitions, symbols and compiler diagnostics. It adds document/range formatting, lint diagnostics and live quick fixes, signature help, inlay hints, scope-aware references and workspace rename, document highlights, and a cached symbol index (via `blood map` / `blood show`) for dotted path completion (`std.`, `std.sys.`, `std.sys.Fs.`), built-in/inferred receiver method completion, shorthand `.Variant` and struct-literal completion, per-segment hover on qualified paths, and generated read-only `std` reference stubs for go-to-definition. The Zed extension also ships syntax-highlighted completion/symbol labels, gutter run buttons (`main`, `test`, `prop`), built-in Blood tasks, Vim text objects, and 56 snippets (the standalone Dark/Light Blood file icon theme extension lives under `editors/zed-icons/`). Syntax queries are from Blood v0.0.26, with a pinned Tree-sitter grammar.

## Installation

Once installed in Zed, the extension automatically downloads a prebuilt `blood-lsp` binary from GitHub Releases (macOS ARM64/x86-64, Linux x86-64) if `blood-lsp` is not on `PATH` or configured via `lsp.blood-lsp.binary.path`. If `blood` is not on `PATH`, it also downloads the matching official `anomalyco/blood` toolchain release (following `toolchain` in `workspace.blood`/`package.blood` when pinned; disable with `"downloadBlood": false`).

### Local development

Install Rust and Zed (Blood is optional if you let the extension download it, or install Blood and put `~/.blood/bin` on `PATH`).

```sh
git clone https://github.com/selcuksarikoz/blood-lsp.git
cd blood-lsp
rustup target add wasm32-wasip2
scripts/install-local.sh
cargo build --locked --target wasm32-wasip2 --release
```

Add `~/.local/bin` to `PATH`, or configure `lsp.blood-lsp.binary.path` with the absolute path to the installed binary. In Zed's command palette, run `zed: install dev extension`, select this repository, then open `demo/` as a project. Disable any other Blood extension if it conflicts.

## File icon

Zed requires icon theme extensions to be packaged separately from language extensions, so **Blood Icons Dark** and **Blood Icons Light** live as a standalone extension under [`editors/zed-icons/`](editors/zed-icons/). To install it locally, run `zed: install dev extension` and select `editors/zed-icons/`, then run `icon theme selector: toggle` in Zed's command palette and select the desired variant. Icon themes are selected separately from color themes and apply across the editor; this is not an override of your currently selected third-party icon theme.

The **Select a Language** picker uses the same suffix-to-icon mapping (`blood`) and requires `file_finder.file_icons` to be enabled. Add these keys to your **user settings** to show the icon in the picker, file tree and tabs:

```json
{
  "icon_theme": {
    "mode": "system",
    "dark": "Blood Icons Dark",
    "light": "Blood Icons Light"
  },
  "file_finder": {"file_icons": true},
  "project_panel": {"file_icons": true},
  "tabs": {"file_icons": true}
}
```

Selecting an unrelated icon theme, such as Material Icon Theme, uses that theme's mappings instead. The Blood language extension cannot inject its mapping into another active theme; keeping that theme requires adding Blood support to the theme itself.

**Zed (Default)** does not include this extension's Blood mapping. The bundled Blood themes add only the Blood icon: Zed inherits its default file associations and falls back to default icons for the remaining types and folders. Select a Blood theme for the default icon set plus Blood support.

The SVG is copied unchanged from [Blood v0.0.26](https://github.com/anomalyco/blood/blob/v0.0.26/site/public/favicon.svg), with its MIT attribution in [icons/LICENSE](icons/LICENSE). See [Zed's icon theme documentation](https://zed.dev/docs/extensions/icon-themes) for the theme format.

## Snippets

All 56 snippets are defined in [snippets/blood.json](snippets/blood.json). In a `.blood` buffer, type a prefix below and accept the matching snippet completion. Use Tab to move through fields and Shift+Tab to move back. Repeated name/type fields update together.

These are editable templates: fill in their bodies and use expressions appropriate to your types. I/O snippets require the enclosing function to declare the relevant services and failures, or supply services with `provide`.

### Declarations

| Prefix | Expands to |
| --- | --- |
| `fn` | Function |
| `pfn` | Private helper function |
| `gfn` | Generic function with linked type placeholders |
| `ffn` | Function declaring its failure set |
| `sfn` | Function declaring services and failures |
| `main` | Main |
| `mainhost` | Main with host services and standard output |
| `namespace` | Namespace |
| `const` | Typed public constant |
| `type` | Public type alias |
| `struct` | Struct |
| `eqstruct` | Copyable value type with equality |
| `jsonstruct` | JSON serializable record |
| `enum` | Enum |
| `enump` | Enum with payload and empty variants |
| `error` | Structured failure payload |
| `service` | Service interface |
| `doc` | Documentation comment |

### Control flow

| Prefix | Expands to |
| --- | --- |
| `if` | Conditional block |
| `ife` | Conditional with alternative |
| `iflet` | If let |
| `letsome` | Unwrap Option with an early return |
| `match` | Match |
| `matchresult` | Handle both Result variants |
| `for` | For |
| `forv` | Iterate collection values |
| `formut` | Iterate a collection with exclusive access |
| `while` | Conditional loop |
| `loopstate` | Loop carrying explicit state |

### Failures and resource scopes

| Prefix | Expands to |
| --- | --- |
| `try` | Try catch |
| `tryresult` | Capture a failing call as a Result |
| `fail` | Raise a structured failure |
| `fallback` | Supply a fallback for a failing operation |
| `defer` | Cleanup on structured scope exit |
| `errdefer` | Cleanup on failure |
| `provide` | Provide |
| `arena` | Supply arena storage for scoped allocations |

### Collections

| Prefix | Expands to |
| --- | --- |
| `vec` | Empty typed vector |
| `veccap` | Reserve vector capacity |
| `mapnew` | Empty typed map |
| `setnew` | Empty typed set |
| `getview` | Borrow an element without cloning |
| `filter` | Filter with a closure |
| `sort` | Sort a collection in place |

### I/O and serialization

| Prefix | Expands to |
| --- | --- |
| `readtext` | Read UTF-8 text; requires Fs, IoError and Malformed |
| `writetext` | Write text; requires Fs and IoError |
| `stdout` | Write standard output; requires Stdio and IoError |
| `args` | Read arguments; index zero is the first user argument |
| `jsonencode` | Encode a value deriving std.Json |
| `jsondecode` | Decode JSON; propagates std.json.Bad |
| `parseu64` | Parse integer; propagates Malformed and Overflow |

### Testing and debugging

| Prefix | Expands to |
| --- | --- |
| `test` | Test |
| `testhost` | Test supplied with host services |
| `assert` | Assert a condition inside a test |
| `asserteq` | Assert equal values inside a test |
| `dbg` | Inspect a value on stderr during development |

For example, `getview` creates a borrowing guard:

```blood
if values.get_view(0) is .Some(value) {
    // Use value here without cloning it.
}
```

`mainhost` creates an entry point with host services and standard output. `ffn` creates a function with a failure declaration; `letsome` creates an Option guard with early return.

## Settings

```json
{
  "languages": {
    "Blood": {"format_on_save": "on", "formatter": "language_server"}
  },
  "lsp": {
    "blood-lsp": {
      "binary": {"path": "/absolute/path/to/blood-lsp"},
      "initialization_options": {
        "bloodPath": "/absolute/path/to/blood",
        "downloadBlood": true,
        "formatter": {"indentWidth": 4, "useTabs": false, "maxBlankLines": 1},
        "lint": {"enable": true, "runOnChange": false, "debounceMs": 300, "timeoutMs": 10000},
        "completion": {"enable": true},
        "documentHighlight": {"enable": true},
        "inlayHints": {"enable": true, "typeHints": true, "parameterNames": true}
      }
    }
  }
}
```

Binary arguments and environment overrides are supported. Explicit `initialization_options` take precedence over `settings`; `settings` are also forwarded as workspace configuration. Restart the language server after changing initialization options. `lint.timeoutMs` limits each lint/fix operation (default 10 seconds, clamped to 100–120,000 ms); timed-out commands are terminated and reaped.

## Other editors

`blood-lsp` is a standalone stdio language server; the Zed extension is one client.
To connect another LSP-capable editor, use:

- Server command: `blood-lsp --stdio` (or an absolute path to the executable).
- File extension: `.blood`; language/filetype identifier: `blood`.
- Workspace root: the directory containing `workspace.blood` or `package.blood`.
- Initialization options: the object under `lsp.blood-lsp.initialization_options` in the settings example above. The surrounding Zed settings keys are not part of LSP.

The server advertises full-document synchronization and UTF-16 positions. Blood must be on the server process's PATH, or supplied with `--blood /absolute/path/to/blood`. Neovim and Emacs can launch it through their LSP clients; VS Code needs a language-client extension. Syntax highlighting, snippets and icons require separate editor integration. These editors have not been tested end to end.

## Troubleshooting

- **Files show as Unknown:** confirm the extension is installed and the file ends in `.blood`.
- **Blood is missing:** `blood-lsp` checks `bloodPath`, `$BLOOD_BIN`, `PATH`, `~/.blood/bin/blood`, `~/.local/blood/blood`, and the extension's auto-downloaded toolchain fallback. If none is available (for example, offline or with `"downloadBlood": false`), it displays a warning with the [official installation guide](https://github.com/anomalyco/blood#get-started). Local formatting, completion, signature help, inlay hints, references and rename still work without Blood.
- **Language server does not start:** use absolute paths for `binary.path` and `bloodPath` if Zed does not inherit your shell `PATH` and automatic downloads are blocked.
- **Hover or definition is missing:** open a Blood package/workspace as the project root and run `blood check` there.
- **Lint or quick fixes are missing:** compiler quick fixes (`needs`, `fails`, `mut`/`move`, `let mut`, typos, missing fields) work live on unsaved buffers; `blood lint` diagnostics and `blood lint --fix` actions run after saving the file.

## Demo and verification

The demo contains these examples:

| File | Demonstrates |
| --- | --- |
| `src/main.blood` | Entry point, cross-file navigation and tests |
| `src/strings.blood` | Borrowing lint and automatic fix |
| `src/models.blood` | Derived equality, structs, enum payloads and interpolation |
| `src/collections.blood` | Iteration, accumulation and fallback values |
| `src/errors.blood` | Typed failures, propagation and catch recovery |
| `src/services.blood` | File services and tests using in-memory storage |

Inside `demo/`, run `blood test`, `blood check`, `blood lint`, and `blood build`. The intentional `needless_get_cloned` advice in `strings.blood` demonstrates quick fixes. Open `demo/` itself as the Zed project (`zed demo` from the repository root) so its `.zed/tasks.json` is loaded and `$ZED_WORKTREE_ROOT` points at the Blood package. Opening only the repository root does not load the nested worktree task list.

Use `task: spawn` to select one of nine Blood tasks: run, package test/check/lint, build, current-file test/check, lint-fix preview, or toolchain version. Code tasks save edited buffers first, reuse their terminal, and keep output visible; the version task does not save. Current-file tasks require an active `.blood` source file. The preview task uses `lint --fix --dry-run` and does not apply fixes. Blood can return exit code 1 when warnings remain unfixed; inspect the retained output for details.

Demo settings select `blood-lsp` explicitly and use four spaces consistently in the editor and formatter. Tasks use `blood` from the terminal PATH; an LSP-only `bloodPath` override does not change task commands. If necessary, configure your shell PATH or change the task command locally to your Blood executable. No machine-specific absolute paths are committed.

Current-file task labels show the relative target path. Zed's `task: rerun` reuses the previously captured file by default; use `task: spawn` to target the newly active file. File paths are passed as separate `args` entries, following [Zed's variable quoting guidance](https://zed.dev/docs/tasks#variable-quoting).

```sh
cargo test --locked
cargo clippy --all-targets -- -D warnings
cargo test --manifest-path tools/blood-lsp/Cargo.toml
cargo test --manifest-path tools/blood-lsp/Cargo.toml real_blood -- --ignored
BLOOD_EXAMPLES=/path/to/examples cargo test --manifest-path tools/blood-lsp/Cargo.toml examples_are_idempotent -- --ignored
```

Development installation, syntax highlighting, completion, hover, definition and quick fixes have been verified in Zed. Protocol tests cover `std` path completion, per-segment hover, stub navigation, live compiler quick fixes, signature help, inlay hints, references, rename, and `blood lint --fix` round-trips.

The real-toolchain tests require `blood` on PATH. The normal suite uses a fake child process and does not require Blood.

To measure local request latency, run:

```sh
cargo test --locked --release --manifest-path tools/blood-lsp/Cargo.toml local_request_latency -- --ignored --nocapture
```

This reports median and p95 stdio round-trip times for completion, highlights and formatting on generated documents of roughly 4 KB, 38 KB and 398 KB, with five warm-up requests and 50 measured requests per case. It excludes upstream compiler and lint latency, and does not impose machine-dependent CI timing thresholds. Native release builds optimize for speed (`opt-level = 3`).

## Packaging and publishing

`scripts/build-release.sh [target-triple] [output-directory]` builds the companion and produces `blood-lsp-<target>.tar.gz` plus a SHA-256 checksum. Install the Rust target first. Linux release builds use musl for static linking; macOS builds use system libraries. `scripts/install-local.sh [destination-directory]` builds and installs locally.

CI checks both Rust crates and builds the extension for `wasm32-wasip2`. The release workflow builds Linux x86-64 and macOS ARM64/x86-64 archives on `v*` tags, then publishes a GitHub release. When `blood-lsp` is not configured via `binary.path` or found on `PATH`, the Zed extension downloads the matching release archive automatically and caches it per version.

For the Zed registry, publish this repository, verify a development install, and submit it as an extension submodule to `zed-industries/extensions` following Zed's contributor guidelines. Repository creation alone does not register an extension.

## Limitations

- Completion covers `@` attributes, keywords, document identifiers, public fields of same-file structs (`p: Point`, including functions with `needs`/`fails` clauses), struct literal fields (`Point { | }`), shorthand enum variants (`.|`), methods on built-in/inferred local types (`str`, `Vec`, `Map`, `Set`, `Option`, `Result`, `Bytes`, numeric conversions), and dotted namespaces/types/services/prelude paths (`std.`, `std.sys.`, `std.sys.Fs.`, `Vec.`, workspace namespaces) via a background `blood map --read-only-store` index and cached on-demand `blood show --read-only-store` member lookups. Full generic type inference and cross-file local struct methods still require upstream compiler-backed completion. Semantic tokens are not implemented by this companion.
- Signature help (`textDocument/signatureHelp`), inlay hints (`textDocument/inlayHint` for inferred `let` types and call-site parameter names), and scope-aware `textDocument/references` + `textDocument/prepareRename` / `textDocument/rename` run locally across open buffers and package `.blood` files, refusing keyword/collision/stdlib renames.
- Qualified-path hover resolves individual indexed segments (`std`, `sys`, `Fs`, `read_text`) separately and forwards all other hover requests to `blood lsp --stdio`. Go-to-definition forwards to `blood lsp --stdio` first and falls back to generated read-only `.blood` reference stubs in a session temporary directory when upstream returns no location for `std` symbols or namespaces (stub files are excluded from compiler forwarding and linting).
- Formatting is line-oriented and does not reflow code. Multiline literal content is preserved.
- Lint reads disk content and runs only when it matches the buffer. `runOnChange` only re-lints once the buffer matches disk.
- Quick fixes run on a single background worker with at most 16 queued requests. Instant quick fixes work live on unsaved buffers for compiler diagnostics (`service_wiring` to add `needs { ... }`, `unhandled_failure` to add `fails { ... }`, `convention_mismatch` to pass `mut`/`move`, `old_syntax` to remove `let mut`, `did you mean` typo fixes, missing struct fields) and `unused_local` lint warnings (prefix with `_`). `blood lint --fix` actions apply to saved, clean buffers. Cancellation, timeout and document generation checks prevent cancelled or stale results from being returned; clients supporting versioned workspace edits receive the source document version.
- Fixes run in disposable source snapshots, never on the original file. Snapshots copy `.blood`, `.json` and `.lock` files, skip build/cache directories, and are limited to 10,000 entries / 64 MiB. Linked source trees and projects depending on files outside the copied package may not produce fixes. Only clean buffers are eligible.
- External command output is limited to 16 MiB per stream. On Unix, timeout/cancellation also terminates the command's process group; on Windows, it terminates the direct child.
- Zero-setup toolchain discovery: `blood` is discovered from `bloodPath`, `$BLOOD_BIN`, `PATH`, or default install locations (`~/.blood/bin/blood`, `~/.local/blood/blood`); when not found on `PATH`, the Zed extension automatically downloads the matching official `anomalyco/blood` release archive (respecting `toolchain: "..."` in `workspace.blood`/`package.blood`, opt-out with `"downloadBlood": false`). Prebuilt `blood-lsp` downloads cover macOS ARM64/x86-64 and Linux x86-64; other platforms require building `blood-lsp` locally and placing it on `PATH` or configuring `lsp.blood-lsp.binary.path`.

MIT licensed. Upstream language query attribution is retained in `languages/blood/LICENSE`.
