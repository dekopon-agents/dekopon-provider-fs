use clap::{Parser, Subcommand};
use dekopon_provider_sdk::provider::{Proposal, Usage};

use crate::input::{DotDot, ReadInput, Slice, WriteInput, workspace_path};
use crate::{FsProvider, Read, Write};

const PATHS: &str = "Paths are relative to the conversation's workspace, which everyone in the conversation shares and which outlives the turn. A leading / names the workspace root, and a path with a .. component is refused.";

#[derive(Parser)]
#[command(
    name = "fs",
    version,
    about = "Files in the conversation's workspace: save once, read back in later turns",
    after_help = "Examples:\n  gh pr diff 42 | fs put pr.diff\n  fs cat pr.diff --lines 120:180\n  fs cat scripts/stats.py | python -\n  fs ls -l scripts\n  fs df\n\nls, cat, stat, du and df need fs.read; put, mkdir, rm and mv need fs.write.\nEach command reads at most 16 MiB and writes at most 16 MiB, in 256 KiB workspace calls.\n\nls, stat, du and df also work without the fs prefix: ls -l scripts is fs ls -l scripts."
)]
pub struct Fs {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List a directory; directories end in /
    #[command(
        long_about = "List a directory, one name per line, directories ending in /. With a file, print its name. -l adds kind (d or -), size in bytes and modification time (UTC).",
        after_help = PATHS
    )]
    Ls {
        /// Show kind, size in bytes and modification time
        #[arg(short = 'l')]
        long: bool,
        /// The directory; the workspace root when absent
        path: Option<String>,
    },
    /// Print a file, whole or a slice
    #[command(
        long_about = "Print a file, whole or a slice. --offset and --limit select bytes; --lines A:B selects lines A to B, counted from 1 as sed -n 'A,Bp' counts them (A: runs to the end). One fs cat reads at most 16 MiB: read a larger file in --offset/--limit slices.",
        after_help = PATHS
    )]
    Cat {
        path: String,
        /// Start at byte N
        #[arg(long, value_name = "N", conflicts_with = "lines")]
        offset: Option<u64>,
        /// Print at most N bytes
        #[arg(long, value_name = "N", conflicts_with = "lines")]
        limit: Option<u64>,
        /// Print lines A to B, or from A to the end with A:
        #[arg(long, value_name = "A:B", value_parser = lines)]
        lines: Option<(u64, Option<u64>)>,
    },
    /// Print an entry's kind, size and modification time
    #[command(after_help = PATHS)]
    Stat { path: String },
    /// Total the bytes, files and directories under a path
    #[command(
        long_about = "Total the bytes, files and directories under a path, the path itself not counted. One fs du makes at most 4,096 workspace calls, one per 1,024 entries of each directory.",
        after_help = PATHS
    )]
    Du {
        /// The workspace root when absent
        path: Option<String>,
    },
    /// Print the pool's usage, limits and headroom
    #[command(
        long_about = "Print the workspace pool's usage: bytes used and the cap, files and their cap, the largest file allowed, the headroom left and which limit sets it."
    )]
    Df,
    /// Save piped stdin to a file
    #[command(
        long_about = "Save piped stdin to PATH, replacing any file there. The new file replaces the old one all at once, when fs put itself succeeds. As in Bash, a pipe whose earlier command failed still writes what arrived. To keep the old file when a command fails, save its output in a variable first: out=$(cmd) && printf '%s\\n' \"$out\" | fs put PATH. Its directory must exist (fs mkdir -p). Empty stdin is refused and writes nothing, so input lost on the way in never empties a file. One fs put writes at most 16 MiB, its path counted; a quota refusal writes nothing and names the limit.",
        after_help = PATHS
    )]
    Put { path: String },
    /// Make a directory
    #[command(after_help = PATHS)]
    Mkdir {
        /// Make missing parents too, and accept a directory that exists
        #[arg(short = 'p')]
        parents: bool,
        path: String,
    },
    /// Remove a file or an empty directory
    #[command(
        long_about = "Remove a file or an empty directory, at once. A directory with entries is refused: remove them first. A PATH ending in / must be a directory.",
        after_help = PATHS
    )]
    Rm { path: String },
    /// Move or rename an entry
    #[command(
        long_about = "Move FROM to TO, at once. When TO is a directory, FROM moves into it under its own name; a file at TO is replaced. A FROM or TO ending in / must be a directory, so a file there is never replaced.",
        after_help = PATHS
    )]
    Mv { from: String, to: String },
}

fn lines(text: &str) -> Result<(u64, Option<u64>), String> {
    const FORM: &str = "expected A:B or A:, with line numbers from 1";
    let (from, to) = text.split_once(':').ok_or(FORM)?;
    let number = |part: &str| match part.parse::<u64>() {
        Ok(0) | Err(_) => Err(FORM.to_owned()),
        Ok(number) => Ok(number),
    };
    let from = number(from)?;
    let to = if to.is_empty() {
        None
    } else {
        Some(number(to)?)
    };
    Ok((from, to))
}

fn checked(path: String) -> Result<String, Usage> {
    match workspace_path(&path) {
        Ok(_) => Ok(path),
        Err(DotDot) => Err(Usage::new(format!(
            "fs: '{path}' has a .. component, which fs refuses"
        ))),
    }
}

pub(crate) fn propose(fs: Fs, stdin_piped: bool) -> Result<Proposal<FsProvider>, Usage> {
    let read = |input| Ok(Proposal::to::<Read>(input));
    let write = |input| Ok(Proposal::to::<Write>(input));
    match fs.command {
        Command::Ls { long, path } => read(ReadInput::Ls {
            path: path.map(checked).transpose()?,
            long,
        }),
        Command::Cat {
            path,
            offset,
            limit,
            lines,
        } => read(ReadInput::Cat {
            path: checked(path)?,
            slice: match (lines, offset, limit) {
                (Some((from, to)), _, _) => Some(Slice::Lines { from, to }),
                (None, None, None) => None,
                (None, offset, limit) => Some(Slice::Bytes {
                    offset: offset.unwrap_or(0),
                    limit,
                }),
            },
        }),
        Command::Stat { path } => read(ReadInput::Stat {
            path: checked(path)?,
        }),
        Command::Du { path } => read(ReadInput::Du {
            path: path.map(checked).transpose()?,
        }),
        Command::Df => read(ReadInput::Df),
        Command::Put { path } if !stdin_piped => Err(Usage::new(format!(
            "fs put saves piped stdin: `cmd | fs put {path}`"
        ))),
        Command::Put { path } => write(WriteInput::Put {
            path: checked(path)?,
        }),
        Command::Mkdir { parents, path } => write(WriteInput::Mkdir {
            path: checked(path)?,
            parents,
        }),
        Command::Rm { path } => write(WriteInput::Rm {
            path: checked(path)?,
        }),
        Command::Mv { from, to } => {
            // Both operands with a `..` component are named together.
            let refused: Vec<String> = [&from, &to]
                .into_iter()
                .filter(|path| workspace_path(path).is_err())
                .map(|path| format!("'{path}'"))
                .collect();
            match refused.as_slice() {
                [] => write(WriteInput::Mv { from, to }),
                [one] => Err(Usage::new(format!(
                    "fs: {one} has a .. component, which fs refuses"
                ))),
                both => Err(Usage::new(format!(
                    "fs: {} have a .. component, which fs refuses",
                    both.join(" and ")
                ))),
            }
        }
    }
}
