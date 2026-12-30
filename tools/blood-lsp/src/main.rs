//! `blood-lsp` — an enhanced language server for the Blood language.
//!
//! It proxies `blood lsp --stdio` and adds formatting, lint diagnostics,
//! code actions, completion and document highlights. Run with `--help` for
//! the available flags.

mod config;
mod features;
mod formatter;
mod hints;
mod lexer;
mod lint;
mod member_completion;
mod process;
mod quickfix;
mod rpc;
mod server;
mod symbols;
mod text;
mod types;
mod workspace;

const HELP: &str = "\
blood-lsp — enhanced language server for Blood

USAGE:
    blood-lsp [OPTIONS]

The server speaks LSP over stdin/stdout and is normally launched by Zed.

OPTIONS:
    --blood <PATH>   Path to the `blood` executable (default: $BLOOD_BIN, then `blood` on PATH)
    --no-child       Do not spawn `blood lsp --stdio`; serve formatting, lint, completion and
                     highlights only
    --stdio          Accepted for compatibility (stdio is the only transport)
    --version, -V    Print the version and exit
    --help, -h       Print this help and exit

ENVIRONMENT:
    BLOOD_BIN        Fallback path to the `blood` executable
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut opts = server::ServerOptions::default();
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--blood" => {
                i += 1;
                match args.get(i) {
                    Some(path) => opts.blood_override = Some(path.clone()),
                    None => {
                        eprintln!("blood-lsp: --blood requires a path");
                        std::process::exit(2);
                    }
                }
            }
            "--no-child" | "--no-lsp" => opts.spawn_child = false,
            "--stdio" => {}
            "--version" | "-V" => {
                println!("blood-lsp {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                print!("{HELP}");
                return;
            }
            other => {
                if let Some(path) = other.strip_prefix("--blood=") {
                    opts.blood_override = Some(path.to_string());
                } else {
                    eprintln!("blood-lsp: unknown argument `{other}`\n\n{HELP}");
                    std::process::exit(2);
                }
            }
        }
        i += 1;
    }
    server::run(opts);
}

#[cfg(test)]
mod cli_tests {
    //! CLI flag handling is exercised through the compiled binary in
    //! `tests/cli.rs`; this module only guards the help text.
    use super::HELP;

    #[test]
    fn help_documents_every_flag() {
        for flag in [
            "--blood",
            "--no-child",
            "--stdio",
            "--version",
            "--help",
            "BLOOD_BIN",
        ] {
            assert!(HELP.contains(flag), "help is missing {flag}");
        }
    }
}
