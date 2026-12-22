mod cli;
mod cmd_core;
mod cmd_cow;
mod cmd_gov;

use clap::Parser;
use cli::{Cli, Command};
use std::process::ExitCode;

fn dispatch(args: Cli) -> Result<ExitCode, rafs_core::RafsError> {
    let vol = args.volume.as_path();
    let j = args.json;
    match args.command {
        Command::Mkfs { wal_mb, no_dedup } => cmd_core::run_mkfs(vol, wal_mb, no_dedup, j)?,
        Command::ImportDir { branch, src, prefix } => cmd_core::run_import_dir(vol, &branch, &src, &prefix, j)?,
        Command::ExportDir { ref_name, dst } => cmd_core::run_export_dir(vol, &ref_name, &dst, j)?,
        Command::Mount { mountpoint, branch, fast_fuse } => cmd_core::run_mount(vol, &mountpoint, branch, fast_fuse)?,
        Command::Write { branch, path, text, input_file, offset, agent } => {
            cmd_core::run_write(vol, &branch, &path, text, input_file.as_deref(), offset, agent, j)?
        }
        Command::Read { ref_name, path } => cmd_core::run_read(vol, &ref_name, &path, j)?,
        Command::Ls { ref_name, path } => cmd_core::run_ls(vol, &ref_name, &path, j)?,
        Command::Clone { branch, src, dst, agent } => cmd_core::run_clone(vol, &branch, &src, &dst, agent, j)?,
        Command::Stats => cmd_core::run_stats(vol, j)?,
        Command::Snapshot { action } => cmd_cow::run_snapshot(vol, action, j)?,
        Command::Branch { action } => cmd_cow::run_branch(vol, action, j)?,
        Command::Diff { from_ref, to_ref } => cmd_cow::run_diff(vol, &from_ref, &to_ref, j)?,
        Command::Merge { source, into, strategy, agent } => {
            let committed = cmd_cow::run_merge(vol, &source, &into, strategy, agent, j)?;
            if !committed {
                return Ok(ExitCode::from(2));
            }
        }
        Command::Rollback { target, branch, agent } => cmd_cow::run_rollback(vol, &target, &branch, agent, j)?,
        Command::Checkpoint { action } => cmd_cow::run_checkpoint(vol, action, j)?,
        Command::Log { branch, agent, path_prefix, limit } => {
            cmd_cow::run_log(vol, branch, agent, path_prefix, limit, j)?
        }
        Command::Quota { action } => cmd_gov::run_quota(vol, action, j)?,
        Command::Lease { action } => cmd_gov::run_lease(vol, action, j)?,
        Command::Guard { action } => cmd_gov::run_guard(vol, action, j)?,
        Command::Query { ref_name, prefix, glob, ext, tag_key, tag_value, changed_since, duplicates } => {
            cmd_gov::run_query(vol, &ref_name, prefix, glob, ext, tag_key, tag_value, changed_since, duplicates, j)?
        }
        Command::Tag { action } => cmd_gov::run_tag(vol, action, j)?,
        Command::Fsck => {
            if !cmd_gov::run_fsck(vol, j)? {
                return Ok(ExitCode::from(1));
            }
        }
        Command::Scrub => {
            if !cmd_gov::run_scrub_cmd(vol, j)? {
                return Ok(ExitCode::from(1));
            }
        }
        Command::Salvage { ref_name, out } => cmd_gov::run_salvage_cmd(vol, &ref_name, &out, j)?,
        Command::Export { ref_name, from, out } => cmd_gov::run_export_cmd(vol, &ref_name, from.as_deref(), &out, j)?,
        Command::Import { file, name, as_branch } => cmd_gov::run_import_cmd(vol, &file, &name, as_branch, j)?,
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let args = Cli::parse();
    match dispatch(args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("rafs error: {e}");
            ExitCode::FAILURE
        }
    }
}
