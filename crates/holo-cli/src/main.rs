use std::{fs::File, path::PathBuf};

use clap::{Parser, Subcommand};
use holo_cli::{
    OpsAction, ServiceAction, StreamArgs, cmd,
    config::{Config, Paths},
};
use holo_core::ProviderKind;

#[derive(Parser)]
#[command(
    name = "holo",
    version,
    about = "Fast OneDrive and Google Drive sync client"
)]
struct Cli {
    /// Verbose logging (`-v` debug, `-vv` trace).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show config/data locations.
    Config,
    /// Sign in to a cloud account (opens the browser).
    Login {
        /// `onedrive` or `gdrive`.
        #[arg(long, default_value = "onedrive")]
        provider: ProviderKind,
    },
    /// Sign out and forget an account's tokens.
    Logout { account: String },
    /// List accounts with quota.
    Accounts,
    /// Keep a folder in sync with the cloud (on Windows, with files on demand).
    AddRoot {
        /// Local folder (created if missing; on Windows: on NTFS, not under %TEMP%).
        local: PathBuf,
        /// Remote folder path, e.g. `/Documents`. Default: drive root.
        #[arg(long, default_value = "/")]
        remote: String,
        /// Account id (see `holo accounts`). Optional if there is only one.
        #[arg(long)]
        account: Option<String>,
        /// Create the remote folder (and missing parents) if it doesn't exist.
        #[arg(long)]
        create: bool,
    },
    /// Stop syncing a folder. Files that are only in the cloud disappear locally.
    RemoveRoot {
        /// Local path or root id.
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        root: Option<String>,
        /// Remove every sync root (used by the uninstaller).
        #[arg(long)]
        all: bool,
        /// Confirm.
        #[arg(long)]
        yes: bool,
    },
    /// List sync roots.
    Roots,
    /// Dry run: compare cloud, local folder and last sync; list what would change.
    ///
    /// For an existing root pass its path or id. Before `add-root`, pass the local
    /// folder plus `--remote` to preview the first sync (cold start).
    Plan {
        /// Sync root (path or id), or a local folder together with --remote.
        target: String,
        /// Remote folder for a root not added yet (cold-start preview).
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        account: Option<String>,
        /// Compare against a full remote listing instead of changes since last sync.
        #[arg(long)]
        full: bool,
        /// Don't hash same-name local files (faster; those show as "unverified").
        #[arg(long)]
        no_hash: bool,
        /// Write the full plan as JSON.
        #[arg(long)]
        json: Option<PathBuf>,
        /// Detail lines to print (0 = all). Only affects output, not the work done.
        #[arg(long, alias = "limit", default_value_t = 100)]
        show: usize,
        /// Stop listing the cloud after N items and show a PARTIAL plan (quick look;
        /// totals cover the sample only, no remote deletions are inferred).
        #[arg(long)]
        sample: Option<usize>,
    },
    /// Run the sync engine in the foreground (Ctrl+C to stop).
    Run,
    /// Show per-root sync status.
    Status {
        #[command(flatten)]
        stream: StreamArgs,
    },
    /// Inspect or act on the local operation journal.
    Ops {
        #[command(subcommand)]
        action: Option<OpsAction>,
        #[command(flatten)]
        stream: StreamArgs,
    },
    /// Run `holo run` in the background from logon on (scheduled task, launchd agent or
    /// systemd user unit).
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Pause syncing (all roots). On Windows, files still open on demand.
    Pause,
    /// Resume syncing after `holo pause`.
    Resume,
    /// "Always keep on this device" for a file or folder.
    #[cfg_attr(not(windows), command(hide = true))]
    Pin { path: PathBuf },
    /// "Free up space": keep only in the cloud.
    #[cfg_attr(not(windows), command(hide = true))]
    Free { path: PathBuf },
}

fn init_logging(
    verbose: u8,
    paths: &Paths,
    to_file: bool,
) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::{EnvFilter, fmt, prelude::*};
    let level = match verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    let filter = EnvFilter::try_from_env("HOLO_LOG")
        .unwrap_or_else(|_| EnvFilter::new(holo_cli::logging::filter(level)));
    let stderr = fmt::layer().with_target(false).with_writer(std::io::stderr);
    if to_file {
        let appender =
            holo_cli::logging::appender(paths, "holo").expect("falha ao criar o appender de log");
        let (writer, guard) = tracing_appender::non_blocking(appender);
        tracing_subscriber::registry()
            .with(filter)
            .with(stderr)
            .with(fmt::layer().with_ansi(false).json().with_writer(writer))
            .init();
        holo_cli::logging::log_panics();
        Some(guard)
    } else {
        tracing_subscriber::registry()
            .with(filter)
            .with(stderr)
            .init();
        None
    }
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let paths = Paths::resolve()?;
    let daemon = matches!(cli.command, Command::Run);
    let _guard = init_logging(cli.verbose, &paths, daemon);
    let lock_file = paths.lock();
    let mut lock = None;
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(execute(cli, paths, &mut lock));
    // Waits for blocking work: file changes a daemon still makes happen under its lock.
    drop(runtime);
    // Nobody sees the background daemon's stderr. A second instance giving up is routine
    // (the --always task tries every 5 minutes), so that isn't logged.
    if daemon
        && let Err(e) = &result
        && (lock.is_some() || !holo_cli::lock::held(&lock_file))
    {
        tracing::error!(error = %format!("{e:#}"), "daemon exited with an error");
    }
    result
}

/// `lock` receives the lock if this is the daemon.
async fn execute(cli: Cli, paths: Paths, lock: &mut Option<File>) -> anyhow::Result<()> {
    let cfg = Config::load(&paths)?;
    let ctx = cmd::Ctx::new(cfg, paths)?;

    match cli.command {
        Command::Config => cmd::misc::config(&ctx),
        Command::Login { provider } => cmd::accounts::login(&ctx, provider).await,
        Command::Logout { account } => cmd::accounts::logout(&ctx, &account).await,
        Command::Accounts => cmd::accounts::list(&ctx).await,
        Command::AddRoot {
            local,
            remote,
            account,
            create,
        } => cmd::roots::add(&ctx, &local, &remote, account.as_deref(), create).await,
        Command::RemoveRoot { root, all, yes } => match root {
            Some(root) => cmd::roots::remove(&ctx, &root, yes),
            None if all => cmd::roots::remove_all(&ctx, yes),
            None => unreachable!("clap requires a root or --all"),
        },
        Command::Roots => cmd::roots::list(&ctx),
        Command::Plan {
            target,
            remote,
            account,
            full,
            no_hash,
            json,
            show,
            sample,
        } => {
            cmd::plan::plan(
                &ctx,
                cmd::plan::PlanArgs {
                    target: &target,
                    remote: remote.as_deref(),
                    account: account.as_deref(),
                    full,
                    no_hash,
                    json: json.as_deref(),
                    show,
                    sample,
                },
            )
            .await
        }
        Command::Run => cmd::run::run(&ctx, lock).await,
        Command::Status { stream } => cmd::misc::status(&ctx, stream).await,
        Command::Ops { action, stream } => {
            cmd::misc::ops(&ctx, action.unwrap_or(OpsAction::List), stream).await
        }
        Command::Service { action } => cmd::service::service(&ctx, action).await,
        Command::Pause | Command::Resume => {
            let pause = matches!(cli.command, Command::Pause);
            holo_engine::context::set_paused(&ctx.state, pause)?;
            println!(
                "{}",
                if pause {
                    format!(
                        "Sync paused ({}). `holo resume` to continue.",
                        holo_cli::platform::PAUSED_NOTE
                    )
                } else {
                    "Sync resumed.".into()
                }
            );
            Ok(())
        }
        Command::Pin { path } => cmd::misc::pin(&path, true),
        Command::Free { path } => cmd::misc::pin(&path, false),
    }
}
