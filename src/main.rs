use std::process::ExitCode;

use clap::{CommandFactory, Parser};
use clap_complete::env::CompleteEnv;

use rexattach::{attach, cli::Args};

fn main() -> ExitCode {
    // With COMPLETE=<shell> set, print completions and exit.
    CompleteEnv::with_factory(Args::command).complete();

    let args = Args::parse();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("rexattach: starting the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = rt.block_on(attach::run(args));
    // The thread reading stdin is blocked in read(); don't wait for it.
    rt.shutdown_background();
    match result {
        Ok(msg) => {
            eprintln!("{msg}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("rexattach: {e:#}");
            ExitCode::FAILURE
        }
    }
}
