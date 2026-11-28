use std::process::ExitCode;

use clap::Parser;
use mithshell::cli::Cli;
#[cfg(feature = "gpui-shell")]
use mithshell::gpui_shell::run;

fn main() -> ExitCode {
    let cli = Cli::parse();
    #[cfg(feature = "gpui-shell")]
    if matches!(cli.command, mithshell::cli::Command::Daemon { .. }) {
        // GLib's date formatting uses LC_TIME. Leave numeric parsing and the
        // other locale categories alone.
        // SAFETY: This is before GPUI or any daemon worker threads start.
        unsafe { libc::setlocale(libc::LC_TIME, c"".as_ptr()) };
    }

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("mithshell=info"))
        .format_timestamp_millis()
        .init();

    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mithshell: {error:#}");
            ExitCode::FAILURE
        }
    }
}
