use clap::{Arg, ArgAction, Parser, Subcommand};
use dekopon_provider_sdk::provider::{Proposal, Usage};

use crate::find;
use crate::input::{
    Against, DotDot, NoReplacement, ReadInput, Replacement, Slice, WriteInput, workspace_path,
};
use crate::{FsProvider, Read, Write};

const PATHS: &str = "Paths are relative to the conversation's workspace, which everyone in the conversation shares and which outlives the turn. A leading / names the workspace root, and a path with a .. component is refused.";

/// `--help` alone, for the commands whose `-h` prints sizes as people read them.
fn long_help() -> Arg {
    Arg::new("help")
        .long("help")
        .action(ArgAction::Help)
        .display_order(999)
        .help("Print help")
}

#[derive(Parser)]
#[command(
    name = "fs",
    version,
    about = "Files in the conversation's workspace: save once, edit in place, read back in later turns",
    after_help = "Examples:\n  gh pr diff 42 -R OWNER/REPO | fs put pr.diff\n  fs cat pr.diff --lines 120:180\n  fs cat scripts/stats.py | python -\n  fs edit src/config.rs --old 'LIMIT: usize = 1024;' --new 'LIMIT: usize = 2048;'\n  sed s/a/b/ notes.md | fs diff notes.md -\n  fs ls -l scripts\n  find . -type f -name '*.md'\n  fs df\n\nls, cat, diff, stat, du, df and find need fs.read; put, edit, mkdir, rm and mv need fs.write.\nEach command reads at most 16 MiB and writes at most 16 MiB. File reads and writes use 256 KiB calls.\n\nls, stat, du, df and find also work without the fs prefix: ls -l scripts is fs ls -l scripts."
)]
pub struct Fs {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List files and directories, with / after each directory
    #[command(
        long_about = "List one name per line, directories ending in /. With several paths, print files first, then each directory under its own heading, in the order given. Try fs ls -l src tests. -d prints each path itself in order, without headings. Names starting with a dot are always listed, so -a and -A change nothing.\n\n-l adds kind (d or -), size in bytes and modification time (UTC). -lh prints those sizes as 1.4M or 312K, in units of 1024 and rounded up. All paths share 4,096 workspace calls, one per path plus one per page of up to 1,024 entries.",
        override_usage = "fs ls [OPTIONS] [PATH...]",
        after_help = PATHS,
        disable_help_flag = true,
        arg = long_help()
    )]
    Ls {
        /// Show kind, size in bytes and modification time
        #[arg(short = 'l')]
        long: bool,
        /// With -l, print sizes as 1.4M or 312K
        #[arg(short = 'h')]
        human: bool,
        /// Print the directory's own entry, not what is in it
        #[arg(short = 'd', long)]
        directory: bool,
        /// Changes nothing: names starting with a dot are always listed
        #[arg(short = 'a', long)]
        all: bool,
        /// Changes nothing, as -a
        #[arg(short = 'A', long)]
        almost_all: bool,
        /// Files or directories, defaulting to the workspace root
        #[arg(value_name = "PATH")]
        paths: Vec<String>,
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
    /// Show what differs between two text files, or a file and piped text
    #[command(
        long_about = "Print a unified diff that turns OLD into NEW, with three lines of context. With - as NEW, compare OLD with the text piped in: sed s/a/b/ F | fs diff F - shows a change without saving it.\n\nThe exit status is diff's: 0 when they are the same, and nothing is printed; 1 when they differ; 2 on trouble, such as a missing file. A difference therefore stops a script under set -e or before &&; fs diff A B || [ $? -eq 1 ] goes on.\n\nBoth header lines name OLD, so git apply makes the change in OLD. Files must be text, UTF-8 without NUL bytes, and one fs diff reads at most 16 MiB, both sides together. An empty pipe compares as an empty file.",
        after_help = PATHS
    )]
    Diff {
        /// The file with the old text
        old: String,
        /// The file with the new text, or - for piped text; a file called - is ./-
        new: String,
    },
    /// Print an entry's kind, size and modification time
    #[command(after_help = PATHS)]
    Stat { path: String },
    /// Total the bytes, files and directories under each path
    #[command(
        long_about = "Total the bytes, files and directories under each path in order, excluding the starting directory itself. Try fs du -sh src tests. -h prints the bytes as 1.4M or 312K, in units of 1024 and rounded up. All paths share 4,096 workspace calls, one per path plus one per page of up to 1,024 entries in each directory visited.",
        override_usage = "fs du [OPTIONS] [PATH...]",
        after_help = PATHS,
        disable_help_flag = true,
        arg = long_help()
    )]
    Du {
        /// Print the bytes as 1.4M or 312K
        #[arg(short = 'h')]
        human: bool,
        /// Already the default, one total per path
        #[arg(short = 's')]
        summarize: bool,
        /// Files or directories, defaulting to the workspace root
        #[arg(value_name = "PATH")]
        paths: Vec<String>,
    },
    /// Print the pool's usage, limits and headroom
    #[command(
        long_about = "Print the workspace pool's usage: bytes used and the cap, files and their cap, the largest file allowed, the headroom left and which limit sets it. -h prints the bytes as 1.4M or 312K, in units of 1024 and rounded up.",
        disable_help_flag = true,
        arg = long_help()
    )]
    Df {
        /// Print the bytes as 1.4M or 312K
        #[arg(short = 'h')]
        human: bool,
    },
    /// List matching files and directories under each path
    #[command(
        override_usage = find::USAGE,
        long_about = "List each path (default .) and its descendants, including dot names. -maxdepth N limits the whole walk, starting at depth 0. -type f selects files and -type d directories.\n\nQuote globs. -name matches the last component. -path matches the printed path, where * matches / too. Adjacent tests must all pass. -o tries the next group only if the previous group failed. Matches print once unless you give -print, which prints wherever reached.\n\nTry find . -type f -name '*.md'\nOne fs find makes at most 4,096 workspace calls, one per start and one per page of up to 1,024 entries in each directory.",
        after_help = PATHS
    )]
    Find {
        #[arg(allow_hyphen_values = true, hide = true)]
        words: Vec<String>,
    },
    /// Save piped stdin to a file
    #[command(
        long_about = "Save piped stdin to PATH, replacing any file there. Its directory must exist (fs mkdir -p). The new file replaces the old one all at once, when fs put itself succeeds. As in Bash, a pipe whose earlier command failed still writes what arrived.\n\nTo keep the old file when a command fails or prints nothing, check its output before writing.\n  out=$(cmd) && [ -n \"$out\" ] && printf '%s\\n' \"$out\" | fs put PATH\n\nEmpty stdin is refused and writes nothing, so input lost on the way in never empties a file. One fs put writes at most 16 MiB, its path counted; a quota refusal writes nothing and names the limit.",
        after_help = PATHS
    )]
    Put { path: String },
    /// Replace exact text in files, or say why not
    #[command(
        long_about = "Replace the text --old with --new in each FILE. It matches bytes, not a pattern, and changes no other byte. --old must be in each FILE exactly once, and places that overlap count as two; --all replaces every place. --new '' deletes. It prints a line for each file: a.rs: replaced 1, at line 56. Every FILE is checked before any is written, so when one can't be changed none is, and each that can't is named. All the files of one fs edit may total 16 MiB, both as read and as written.\n\nSeveral lines, and a whole line deleted. $( ) drops the last newline, so the text that ends with one goes in plain quotes:\n  fs edit a.rs --old \"$(cat <<'OLD'\nfn a() {\n    old();\nOLD\n)\" --new \"$(cat <<'NEW'\nfn a() {\n    new();\nNEW\n)\"\n  fs edit a.rs --old 'use std::fs;\n' --new ''",
        after_help = PATHS
    )]
    Edit {
        #[arg(required = true, value_name = "FILE")]
        files: Vec<String>,
        /// The text to replace
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        old: String,
        /// The text to put there; '' deletes
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        new: String,
        /// Replace every place, left to right
        #[arg(long)]
        all: bool,
    },
    /// Make a directory
    #[command(after_help = PATHS)]
    Mkdir {
        /// Make missing parents too, and accept a directory that exists
        #[arg(short = 'p')]
        parents: bool,
        path: String,
    },
    /// Remove a file, an empty directory or, with -r, a whole tree
    #[command(
        long_about = "Remove a file or an empty directory. Use fs rm -rf repo to remove a directory and everything in it, if it exists. A PATH ending in / must be a directory. The workspace root cannot be removed. Name an entry inside it.\n\nWith -r, the command removes the whole tree or nothing. One call lists up to 1,024 entries of one directory. If the tree needs more than 4,096 workspace calls or 16 MiB of paths, remove its subfolders first.",
        after_help = PATHS
    )]
    Rm {
        /// Remove a directory and everything in it
        #[arg(short, visible_short_alias = 'R', long)]
        recursive: bool,
        /// Succeed silently if PATH is missing
        #[arg(short, long)]
        force: bool,
        path: String,
    },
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

/// `paths` as typed; every one with a `..` component is named together.
fn all_checked(paths: Vec<String>) -> Result<Vec<String>, Usage> {
    let refused: Vec<String> = paths
        .iter()
        .filter(|path| workspace_path(path).is_err())
        .map(|path| format!("'{path}'"))
        .collect();
    let verb = match refused.len() {
        0 => return Ok(paths),
        1 => "has",
        _ => "have",
    };
    Err(Usage::new(format!(
        "fs: {} {verb} a .. component, which fs refuses",
        refused.join(" and ")
    )))
}

pub(crate) fn propose(fs: Fs, stdin_piped: bool) -> Result<Proposal<FsProvider>, Usage> {
    let read = |input| Ok(Proposal::to::<Read>(input));
    let write = |input| Ok(Proposal::to::<Write>(input));
    match fs.command {
        Command::Ls {
            long,
            human,
            directory,
            all: _,
            almost_all: _,
            paths,
        } => read(ReadInput::LsPaths {
            paths: all_checked(paths)?,
            long,
            human,
            directory,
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
        Command::Diff { old, new } if old == "-" => Err(Usage::new(format!(
            "fs diff: only NEW can be -, the piped text: `cmd | fs diff {} -`; a file called - is ./-",
            if new == "-" { "FILE" } else { &new }
        ))),
        Command::Diff { old, new } => {
            all_checked(vec![old.clone(), new.clone()])?;
            let new = Against::from(new);
            if new == Against::Stdin && !stdin_piped {
                return Err(Usage::new(format!(
                    "fs diff compares with piped text when NEW is -: `cmd | fs diff {old} -`"
                )));
            }
            read(ReadInput::Diff { old, new })
        }
        Command::Stat { path } => read(ReadInput::Stat {
            path: checked(path)?,
        }),
        Command::Du {
            human,
            summarize: _,
            paths,
        } => read(ReadInput::DuPaths {
            paths: all_checked(paths)?,
            human,
        }),
        Command::Df { human } => read(ReadInput::Df { human }),
        Command::Find { mut words } => {
            let starts = words.iter().take_while(|word| find::is_path(word)).count();
            let expression = find::parse(words.split_off(starts))?;
            read(ReadInput::Find {
                paths: all_checked(words)?,
                expression,
            })
        }
        Command::Put { path } if !stdin_piped => Err(Usage::new(format!(
            "fs put saves piped stdin: `cmd | fs put {path}`"
        ))),
        Command::Put { path } => write(WriteInput::Put {
            path: checked(path)?,
        }),
        Command::Edit {
            files,
            old,
            new,
            all,
        } => {
            let paths = all_checked(files)?;
            let replacement = Replacement::new(old, new).map_err(|refused| {
                Usage::new(match refused {
                    NoReplacement::EmptyOld => {
                        "fs edit: --old is empty; give the text to replace; nothing was written"
                    }
                    NoReplacement::Same => {
                        "fs edit: --old and --new are the same; nothing was written"
                    }
                })
            })?;
            write(WriteInput::Edit {
                paths,
                replacement,
                all,
            })
        }
        Command::Mkdir { parents, path } => write(WriteInput::Mkdir {
            path: checked(path)?,
            parents,
        }),
        Command::Rm {
            path,
            recursive,
            force,
        } => write(WriteInput::Rm {
            recursive,
            force,
            path: checked(path)?,
        }),
        Command::Mv { from, to } => {
            all_checked(vec![from.clone(), to.clone()])?;
            write(WriteInput::Mv { from, to })
        }
    }
}
