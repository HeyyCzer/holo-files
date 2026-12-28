use std::path::Path;

use anyhow::bail;
use holo_state::{OpRecord, OpState};

use super::Ctx;
use crate::{OpsAction, StreamArgs, platform};

pub fn config(ctx: &Ctx) -> anyhow::Result<()> {
    println!("config : {}", ctx.paths.config_file.display());
    println!("state  : {}", ctx.paths.db().display());
    println!(
        "tokens : {} ({})",
        ctx.paths.tokens().display(),
        platform::TOKEN_PROTECTION
    );
    println!("logs   : {}", ctx.paths.logs().display());
    println!("trash  : {}", ctx.paths.trash().display());
    Ok(())
}

pub async fn status(ctx: &Ctx, stream: StreamArgs) -> anyhow::Result<()> {
    if stream.stream {
        return super::live::status(ctx, stream).await;
    }
    print_status(ctx)
}

fn print_status(ctx: &Ctx) -> anyhow::Result<()> {
    let roots = ctx.state.roots()?;
    if roots.is_empty() {
        println!("No sync roots.");
    }
    let daemon = super::daemon_running(ctx);
    for r in roots {
        let c = ctx.state.op_counts(&r.id)?;
        let items = ctx.state.item_count(&r.id)?;
        let synced = if r.cursor.is_some() {
            "initial sync done"
        } else {
            "initial sync pending"
        };
        println!("{}  ↔  {}:{}", r.local_path, r.account_id, r.remote_path);
        println!("   {items} items tracked, {synced}");
        println!(
            "   ops: {} pending, {} held, {} failed",
            c.pending, c.held, c.failed
        );
        if daemon && let Some(line) = super::pull_line(ctx, &r.id)? {
            println!("   {line}");
        }
        if c.held > 0 {
            println!(
                "   ! held operations need confirmation: `holo ops` then `holo ops release` or `holo ops discard`"
            );
        }
    }
    Ok(())
}

pub async fn ops(ctx: &Ctx, action: OpsAction, stream: StreamArgs) -> anyhow::Result<()> {
    if stream.stream && !matches!(action, OpsAction::List) {
        bail!("--stream only works with `holo ops` / `holo ops list`");
    }
    match action {
        OpsAction::List if stream.stream => super::live::ops(ctx, stream).await?,
        OpsAction::List => {
            let ops = ctx.state.ops(None)?;
            if ops.is_empty() {
                println!("Journal is empty.");
            }
            for o in &ops {
                println!("{}", op_line(o));
            }
        }
        OpsAction::Release => println!(
            "Released {} held operation(s).",
            ctx.state.release_held_ops(None)?
        ),
        OpsAction::Discard => println!(
            "Discarded {} held operation(s). Files whose deletion was held come back.",
            holo_engine::ops::discard_held(&ctx.state)?
        ),
        OpsAction::Retry => {
            let mut n = 0;
            for o in ctx
                .state
                .ops(None)?
                .into_iter()
                .filter(|o| o.state == OpState::Failed)
            {
                ctx.state.set_op_state(o.id, OpState::Pending, None)?;
                n += 1;
            }
            println!("Re-queued {n} failed operation(s).");
        }
    }
    Ok(())
}

fn op_line(o: &OpRecord) -> String {
    format!(
        "#{:<6} {:<8} {:<14} attempts={} {}{}",
        o.id,
        o.state.as_str(),
        o.kind,
        o.attempts,
        o.payload,
        o.last_error
            .as_ref()
            .map(|e| format!("  — {e}"))
            .unwrap_or_default()
    )
}

/// Pin = "always keep on this device"; unpin = "free up space".
pub fn pin(path: &Path, keep: bool) -> anyhow::Result<()> {
    platform::pin(path, keep)?;
    println!(
        "{} {}",
        if keep { "Pinned" } else { "Freed" },
        path.display()
    );
    Ok(())
}
