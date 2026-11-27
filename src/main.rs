use std::process::ExitCode;

use clap::Parser;
use clap_complete::env::CompleteEnv;

use rexattach::cli::{self, Args};
use rexattach::{attach, complete, hosts};

fn main() -> ExitCode {
    // With COMPLETE=<shell> set, print completions and exit.
    CompleteEnv::with_factory(complete::command).complete();

    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(e) => {
            let _ = e.print();
            if e.kind() == clap::error::ErrorKind::DisplayHelp {
                print_listing();
            }
            return ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(2));
        }
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("rexa: starting the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(cli::Command::Hosts { action }) = args.command {
        let result = rt.block_on(hosts::run(action));
        rt.shutdown_background();
        return match result {
            Ok(out) => {
                println!("{out}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("rexa: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    let result = rt.block_on(attach::run(args));
    // The thread reading stdin is blocked in read(); don't wait for it.
    rt.shutdown_background();
    match result {
        Ok(msg) => {
            eprintln!("{msg}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("rexa: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// After the help, the sessions and blocks on the server, if it answers
/// quickly.
fn print_listing() {
    let words: Vec<String> = std::env::args()
        .chain(std::iter::once(String::new()))
        .collect();
    if let Some(listing) = complete::listing(&words) {
        println!("\nOn the server now:\n{listing}");
    }
}
