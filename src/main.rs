mod archive;
mod change;
mod cli;
mod commands;
mod deploy;
mod error;
mod fetch;
mod frontmatter;
mod fsx;
mod generate;
mod git;
mod http;
mod lock;
mod manifest;
mod manifest_edit;
mod paths;
mod skill;
mod store;
mod tree;
mod wellknown;

use clap::Parser;

fn main() -> std::process::ExitCode {
    let code = match cli::run(cli::Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("skill-manager: {error}");
            cli::EXIT_ABORTED
        }
    };
    let code = u8::try_from(code).expect("exit codes are 0, 1, or 2");
    assert!(code <= 2, "exit codes are 0, 1, or 2");
    std::process::ExitCode::from(code)
}
