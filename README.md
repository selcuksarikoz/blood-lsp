# Blood for Zed

A Zed extension with Blood syntax highlighting and a companion `blood-lsp` server.
Repository: https://github.com/selcuksarikoz/blood-lsp

The companion proxies `blood lsp --stdio` for hover, definitions, symbols and compiler diagnostics. It adds document/range formatting, lint diagnostics and quick fixes, identifier completion and document highlights. Syntax queries are from Blood v0.0.26, with a pinned Tree-sitter grammar.

## Local installation

Install Rust, Zed and Blood 0.0.26. Ensure `blood` is on PATH.

```sh
rustup target add wasm32-wasip2
scripts/install-local.sh
cargo build --locked --target wasm32-wasip2 --release
```

Add `~/.local/bin` to PATH, or configure `lsp.blood-lsp.binary.path` with the absolute path to the installed binary. In Zed's command palette, run `zed: install dev extension`, select this repository, then open `demo/` as a project. Disable any other Blood extension if it conflicts.

## Snippets

56 snippets cover declarations, control flow, failures, collections, I/O, JSON, tests and services. Type `fn`, `ffn`, `mainhost`, `jsonstruct`, `letsome`, `getview`, `testhost` or `service` and choose the completion. Tab moves between editable fields; repeated type/name fields are linked. I/O and fallible snippets require the enclosing function to declare their services/failures.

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

## Demo and verification

Inside `demo/`, run `blood test`, `blood check`, `blood lint`, and `blood build`. The intentional `needless_get_cloned` advice in `strings.blood` demonstrates quick fixes. Zed tasks provide run/test/check/lint/build commands.

```sh
cargo test --locked
cargo clippy --all-targets -- -D warnings
cargo test --manifest-path tools/blood-lsp/Cargo.toml
cargo test --manifest-path tools/blood-lsp/Cargo.toml real_blood -- --ignored
BLOOD_EXAMPLES=/path/to/examples cargo test --manifest-path tools/blood-lsp/Cargo.toml examples_are_idempotent -- --ignored
```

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
- Blood must be installed separately. Automatic companion downloads and full Zed UI verification are still tracked in `plan.md`.

MIT licensed. Upstream language query attribution is retained in `languages/blood/LICENSE`.
