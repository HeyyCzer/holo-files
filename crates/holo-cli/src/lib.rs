//! `holo` CLI internals, shared with the `holo-ui` tray app.

pub mod cmd;
pub mod config;
pub mod load;
pub mod lock;
pub mod logging;
pub mod platform;
pub mod providers;

use clap::Subcommand;

#[derive(Subcommand)]
pub enum ServiceAction {
    /// Start holo at logon (and now, unless --no-start). Re-running it
    /// keeps a task already in --always mode.
    Install {
        #[arg(long)]
        no_start: bool,
        /// Also run with nobody logged on, from boot on (servers; not on macOS). Windows
        /// asks for the account password, which Task Scheduler stores to log on as you.
        #[arg(long, conflicts_with = "logon")]
        always: bool,
        /// Run only while you're logged on (the default; switches an --always task back).
        #[arg(long)]
        logon: bool,
    },
    /// Stop the daemon and don't start it at logon any more.
    Uninstall,
    /// Start the daemon now through the task.
    Start {
        /// Replace a running daemon that `stop` can't reach (upgrades from 0.1.6 and
        /// older in --always mode): the new one, started by the task, stops it.
        #[arg(long)]
        replace: bool,
    },
    /// Ask the running daemon to shut down cleanly.
    Stop,
    /// Show whether the task is installed and the daemon is running.
    Status {
        /// Print nothing; exit code 0 if the daemon is running, 1 if not (for scripts).
        #[arg(long)]
        check: bool,
    },
}

#[derive(clap::Args, Clone, Copy)]
pub struct StreamArgs {
    /// Keep watching and print changes as they happen (Ctrl+C to stop).
    #[arg(long)]
    pub stream: bool,
    /// Poll interval for --stream, in milliseconds.
    #[arg(long, default_value_t = 1000, requires = "stream")]
    pub interval: u64,
}

#[derive(Subcommand)]
pub enum OpsAction {
    /// List queued operations (default).
    List,
    /// Allow held operations (e.g. after the mass-delete guard) to run.
    Release,
    /// Drop held operations.
    Discard,
    /// Re-queue permanently failed operations.
    Retry,
}
