# Blood for Zed

A Zed extension with Blood syntax highlighting and a companion `blood-lsp` server.
Repository: https://github.com/selcuksarikoz/blood-lsp

The companion proxies `blood lsp --stdio` for hover, definitions, symbols and compiler diagnostics. It adds document/range formatting, lint diagnostics and quick fixes, identifier completion and document highlights. Syntax queries are from Blood v0.0.26, with a pinned Tree-sitter grammar.

## Local installation

Install Rust, Zed and Blood 0.0.26. Ensure `blood` is on PATH.

```sh
git clone https://github.com/selcuksarikoz/blood-lsp.git
cd blood-lsp
rustup target add wasm32-wasip2
scripts/install-local.sh
cargo build --locked --target wasm32-wasip2 --release
```

Add `~/.local/bin` to PATH, or configure `lsp.blood-lsp.binary.path` with the absolute path to the installed binary. In Zed's command palette, run `zed: install dev extension`, select this repository, then open `demo/` as a project. Disable any other Blood extension if it conflicts.

## File icon

![Blood icon](icons/blood.svg)

This extension includes **Blood Icons Dark** and **Blood Icons Light**, mapping `.blood` files to the official Blood droplet icon. After installing/rebuilding the extension, run `icon theme selector: toggle` in Zed's command palette and select the desired variant. Icon themes are selected separately from color themes and apply across the editor; this is not an override of your currently selected third-party icon theme.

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
        "formatter": {"indentWidth": 4, "useTabs": false, "maxBlankLines": 1},
        "lint": {"enable": true, "runOnChange": false, "debounceMs": 300},
        "completion": {"enable": true},
        "documentHighlight": {"enable": true}
      }
    }
  }
}
```

Binary arguments and environment overrides are supported. Explicit `initialization_options` take precedence over `settings`; `settings` are also forwarded as workspace configuration. Restart the language server after changing initialization options.

## Troubleshooting

- **Files show as Unknown:** confirm the development extension is installed and the file ends in `.blood`.
- **Language server does not start:** use absolute paths for `binary.path` and `bloodPath` in the settings above if Zed does not inherit your shell PATH.
- **Hover or definition is missing:** open a Blood package/workspace as the project root and run `blood check` there. The upstream server requires a working Blood installation.
- **Lint or quick fixes are missing:** save the file first. The demo intentionally produces one advisory finding rather than an error.

## Demo and verification

Inside `demo/`, run `blood test`, `blood check`, `blood lint`, and `blood build`. The intentional `needless_get_cloned` advice in `strings.blood` demonstrates quick fixes. Zed tasks provide run/test/check/lint/build commands.

```sh
cargo test --locked
cargo clippy --all-targets -- -D warnings
cargo test --manifest-path tools/blood-lsp/Cargo.toml
cargo test --manifest-path tools/blood-lsp/Cargo.toml real_blood -- --ignored
BLOOD_EXAMPLES=/path/to/examples cargo test --manifest-path tools/blood-lsp/Cargo.toml examples_are_idempotent -- --ignored
```

Development installation and syntax highlighting have been verified in Zed. Hover, definition and lint/fix round-trip have passed real-toolchain protocol tests. Other editor interactions have not yet been fully verified.

The real-toolchain tests require `blood` on PATH. The normal suite uses a fake child process and does not require Blood.

## Packaging and publishing

`scripts/build-release.sh [target-triple] [output-directory]` builds the companion and produces `blood-lsp-<target>.tar.gz` plus a SHA-256 checksum. Install the Rust target first. Linux release builds use musl for static linking; macOS builds use system libraries. `scripts/install-local.sh [destination-directory]` builds and installs locally.

CI checks both Rust crates and builds the extension for `wasm32-wasip2`. The release workflow builds Linux x86-64 and macOS ARM64/x86-64 archives on `v*` tags, then publishes a GitHub release. Hosted workflows have not yet been run. No release has been published by this local setup.

For the Zed registry, publish this repository, verify a development install, and submit it as an extension submodule to `zed-industries/extensions` following Zed's contributor guidelines. Repository creation alone does not register an extension.

## Limitations

- Completion is identifier-based, with keywords and snippets, not type-aware member completion. Rename, references and semantic tokens are not implemented by this companion.
- Formatting is line-oriented and does not reflow code. Multiline literal content is preserved.
- Lint reads disk content and runs only when it matches the buffer. `runOnChange` only re-lints once the buffer matches disk.
- Quick fixes temporarily run Blood's fixer on the real file and restore its bytes; they are offered only for clean buffers.
- Blood must be installed separately. Automatic companion downloads are not implemented; full Zed UI verification is pending.

MIT licensed. Upstream language query attribution is retained in `languages/blood/LICENSE`.
