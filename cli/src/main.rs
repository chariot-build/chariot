use std::process::{ExitCode, exit};

use nix::{
    sys::signal::{SigHandler, Signal, kill, signal},
    unistd::Pid,
};

use crate::{commands::run_cli, reporter::error_line};

mod args;
mod build;
mod cache;
mod cli_config;
mod commands;
mod config;
mod gc;
mod reporter;
mod terminal;
mod tracer;

extern "C" fn handle_sigint(_: nix::libc::c_int) {
    let _ = kill(Pid::from_raw(0), Signal::SIGKILL);
    exit(1);
}

fn main() -> ExitCode {
    unsafe { signal(Signal::SIGINT, SigHandler::Handler(handle_sigint)) }.unwrap();

    if let Err(err) = run_cli() {
        eprintln!("{}", error_line(&err.to_string()));
        if err.chain().len() > 1 {
            eprintln!("Caused by:");
            for (i, sub_error) in err.chain().skip(1).enumerate() {
                for (j, line) in sub_error.to_string().lines().enumerate() {
                    if j == 0 {
                        eprintln!("  {i}: {line}");
                    } else {
                        eprintln!("     {line}");
                    }
                }
            }
        }

        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
