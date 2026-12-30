use std::fmt;

use dekopon_provider_sdk::provider::workspace::{self, QuotaLimit, QuotaRefusal};
use dekopon_provider_sdk::provider::{Code, Failure};

use crate::edit::Places;
use crate::input::{Against, shown};
use crate::pool::{CALL_LIMIT, READ_LIMIT, WRITE_LIMIT};

const WORKSPACE: Code = Code::new("workspace").exiting(1);
const QUOTA: Code = Code::new("quota-exceeded").exiting(1);
const LIMIT: Code = Code::new("limit").exiting(1);
const PATH: Code = Code::new("path").exiting(1);
const EDIT: Code = Code::new("edit").exiting(1);
const STDIN: Code = Code::new("stdin").exiting(1);
const DIFFERENT: Code = Code::new("different").exiting(1);
const NOT_TEXT: Code = Code::new("not-text");

/// The status of every failure of `diff`: 1 says the files differ, as it does for diff(1).
const DIFF_TROUBLE: u8 = 2;

/// The command a failure belongs to; its name starts every message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Op {
    Ls,
    Cat,
    Diff,
    Stat,
    Du,
    Find,
    Put,
    Edit,
    Mkdir,
    Rm,
    Mv,
}

impl Op {
    const fn name(self) -> &'static str {
        match self {
            Self::Ls => "ls",
            Self::Cat => "cat",
            Self::Diff => "diff",
            Self::Stat => "stat",
            Self::Du => "du",
            Self::Find => "find",
            Self::Put => "put",
            Self::Edit => "edit",
            Self::Mkdir => "mkdir",
            Self::Rm => "rm",
            Self::Mv => "mv",
        }
    }
}

/// Which of one invocation's budgets the files of an `edit` would pass together.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Budget {
    Read,
    Write,
}

/// Why `edit` can't change one of its files.
#[derive(Debug)]
pub enum Unedited {
    /// The workspace refused a call on `path`.
    Workspace {
        path: String,
        failure: workspace::Failure,
    },
    /// The text is not in the file. `crlf`: it spans lines, and the file's lines end in CRLF.
    NotFound { path: String, crlf: bool },
    /// The text is there more than once, and not every place was asked for.
    Repeated { path: String, places: Places },
}

#[derive(Debug)]
pub enum FsError {
    /// Several paths failed. The last failure determines the exit code.
    Several {
        earlier: Vec<FsError>,
        last: Box<FsError>,
    },
    /// The workspace refused a call on `path`.
    Workspace {
        op: Op,
        path: String,
        failure: workspace::Failure,
    },
    /// Each of `paths` has a `..` component, which `fs` refuses.
    DotDot { op: Op, paths: Vec<String> },
    /// `put` was given a path spelled as a directory (`dir/`, `dir/.`).
    NotAFilePath { path: String },
    /// The workspace root itself cannot be removed.
    RemoveRoot,
    /// The paths of a recursive removal exceed the write budget.
    RemovalTooLarge { path: String },
    /// A byte range of `cat` that would read past the per-invocation read budget.
    ReadTooLarge { path: String, wanted: u64 },
    /// `cat --lines` ran out of read budget at byte `at`, inside line `line`.
    LinesStopped { path: String, line: u64, at: u64 },
    /// Piped stdin and the path are together longer than one invocation may write.
    StdinTooLarge { path: String },
    /// Every file `edit` can't change, in the order they were named.
    Unedited { files: Vec<Unedited> },
    /// The files of one `edit` are together longer than one invocation may read or write.
    EditTooLarge { budget: Budget },
    /// The command would make more workspace calls than one invocation may.
    TooManyCalls { op: Op, path: String },
    /// `diff` printed what differs.
    Different { old: String, new: Against },
    /// The sides of a `diff` differ, and `side` is not text.
    NotText { side: Against },
    /// The two sides of a `diff` are together longer than one invocation may read.
    DiffTooLarge { old: String, new: Against },
    /// `put`, or `diff` with `-`, with nothing piped.
    NoStdin { op: Op, path: String },
    /// `put` read no bytes. The broker can hand lost stdin to the guest as end of input, so an
    /// empty read never replaces a file.
    EmptyStdin { path: String },
    /// Reading piped stdin failed.
    Stdin { op: Op, path: String, error: String },
}

impl FsError {
    /// The command that failed.
    const fn op(&self) -> Op {
        match self {
            Self::Several { last, .. } => last.op(),
            Self::Workspace { op, .. }
            | Self::DotDot { op, .. }
            | Self::TooManyCalls { op, .. }
            | Self::NoStdin { op, .. }
            | Self::Stdin { op, .. } => *op,
            Self::RemoveRoot | Self::RemovalTooLarge { .. } => Op::Rm,
            Self::ReadTooLarge { .. } | Self::LinesStopped { .. } => Op::Cat,
            Self::Different { .. } | Self::NotText { .. } | Self::DiffTooLarge { .. } => Op::Diff,
            Self::NotAFilePath { .. } | Self::StdinTooLarge { .. } | Self::EmptyStdin { .. } => {
                Op::Put
            }
            Self::Unedited { .. } | Self::EditTooLarge { .. } => Op::Edit,
        }
    }

    pub(crate) fn workspace(op: Op, path: &str, failure: workspace::Failure) -> Self {
        Self::Workspace {
            op,
            path: path.to_owned(),
            failure,
        }
    }
}

pub(crate) const fn limit_name(limit: QuotaLimit) -> &'static str {
    match limit {
        QuotaLimit::FileBytes => "file-bytes",
        QuotaLimit::PoolBytes => "pool-bytes",
        QuotaLimit::PoolFiles => "pool-files",
        QuotaLimit::TotalBytes => "total-bytes",
        QuotaLimit::FreeDisk => "free-disk",
    }
}

fn refusal(f: &mut fmt::Formatter<'_>, refusal: &QuotaRefusal) -> fmt::Result {
    let unit = match refusal.limit {
        QuotaLimit::PoolFiles => "entries",
        QuotaLimit::FileBytes
        | QuotaLimit::PoolBytes
        | QuotaLimit::TotalBytes
        | QuotaLimit::FreeDisk => "bytes",
    };
    write!(
        f,
        "quota-exceeded: the {} limit refused it (used {}, cap {}, requested {} {unit})",
        limit_name(refusal.limit),
        refusal.used,
        refusal.cap,
        refusal.requested,
    )
}

fn failure(f: &mut fmt::Formatter<'_>, op: Op, failure: &workspace::Failure) -> fmt::Result {
    use workspace::Failure as F;
    let text = match failure {
        F::QuotaExceeded(refused) => return refusal(f, refused),
        F::NotFound if op == Op::Put => {
            "not-found: no such file or directory (its directory must exist; make it with fs mkdir -p)"
        }
        F::NotFound => "not-found: no such file or directory",
        F::AlreadyExists => "already-exists",
        F::InvalidPath => "invalid-path",
        F::NameTooLong => {
            "name-too-long: a name or the whole path is longer than the workspace stores"
        }
        F::NotADirectory => "not-a-directory",
        F::IsADirectory => "is-a-directory",
        F::NotEmpty if op == Op::Mv => {
            "not-empty: a directory with entries is in the way; fs mv replaces only an empty one"
        }
        F::NotEmpty => "not-empty: add -r to remove it and everything in it",
        F::PermissionDenied => {
            "permission-denied: this grant reads the workspace and does not write it"
        }
        F::Changed => "changed: another writer changed the path",
        F::Closed => "closed: the staged file was already finished",
        F::Io => "io: the workspace could not complete the call",
    };
    f.write_str(text)
}

impl fmt::Display for Unedited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Workspace { path, .. }
        | Self::NotFound { path, .. }
        | Self::Repeated { path, .. }) = self;
        write!(f, "fs edit: '{}': ", shown(path))?;
        match self {
            Self::Workspace {
                failure: refused, ..
            } => failure(f, Op::Edit, refused)?,
            Self::NotFound { crlf, .. } => {
                f.write_str("--old was not found")?;
                if *crlf {
                    f.write_str("; the file has CRLF line endings")?;
                }
            }
            Self::Repeated { places, .. } => write!(
                f,
                "--old is there {} times, {places}; add surrounding lines, or pass --all",
                places.count()
            )?,
        }
        f.write_str("; nothing was written")
    }
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Several { earlier, last } => {
                for error in earlier {
                    writeln!(f, "{error}")?;
                }
                last.fmt(f)
            }
            Self::Workspace {
                op,
                path,
                failure: refused,
            } => {
                let path = if *op == Op::Find { path } else { shown(path) };
                write!(f, "fs {}: '{path}': ", op.name())?;
                failure(f, *op, refused)?;
                if matches!(op, Op::Put | Op::Edit) {
                    f.write_str("; nothing was written")?;
                }
                Ok(())
            }
            Self::DotDot { op, paths } => {
                write!(f, "fs {}: ", op.name())?;
                for (index, path) in paths.iter().enumerate() {
                    let gap = if index == 0 { "" } else { ", " };
                    write!(f, "{gap}'{path}'")?;
                }
                let (subject, verb) = if paths.len() == 1 {
                    ("the path", "has")
                } else {
                    ("the paths", "have")
                };
                write!(f, ": {subject} {verb} a .. component, which fs refuses")
            }
            Self::NotAFilePath { path } => write!(
                f,
                "fs put: '{path}': names a directory; fs put saves a file, so name one, as in dir/name; nothing was written"
            ),
            Self::RemoveRoot => {
                f.write_str("fs rm: cannot remove the workspace root; name what is in it instead")
            }
            Self::RemovalTooLarge { path } => write!(
                f,
                "fs rm: '{path}': the paths total more than the {WRITE_LIMIT} bytes (16 MiB) one fs rm may write; nothing was removed; remove its subfolders first"
            ),
            Self::ReadTooLarge { path, wanted } => write!(
                f,
                "fs cat: '{}': reading {wanted} bytes would pass the {READ_LIMIT} bytes (16 MiB) one fs cat may read; read it in slices with --offset N --limit {READ_LIMIT}",
                shown(path)
            ),
            Self::LinesStopped { path, line, at } => write!(
                f,
                "fs cat: '{}': stopped at byte {at}, in line {line}, at the {READ_LIMIT} bytes (16 MiB) one fs cat may read; read on from there with --offset {at} --limit N",
                shown(path),
            ),
            Self::StdinTooLarge { path } => write!(
                f,
                "fs put: '{}': stdin and the path are together longer than the {WRITE_LIMIT} bytes (16 MiB) one fs put may write; nothing was written",
                shown(path)
            ),
            Self::Unedited { files } => {
                for (index, file) in files.iter().enumerate() {
                    let gap = if index == 0 { "" } else { "\n" };
                    write!(f, "{gap}{file}")?;
                }
                Ok(())
            }
            Self::EditTooLarge { budget } => {
                let (files, limit, verb) = match budget {
                    Budget::Read => ("the files", READ_LIMIT, "read"),
                    Budget::Write => ("the edited files and their paths", WRITE_LIMIT, "write"),
                };
                write!(
                    f,
                    "fs edit: {files} are together longer than the {limit} bytes (16 MiB) one fs edit may {verb}; edit fewer or smaller files at a time; nothing was written"
                )
            }
            Self::TooManyCalls { op: Op::Edit, path } => write!(
                f,
                "fs edit: '{}': this would take more than the {CALL_LIMIT} workspace calls one fs command may make; name fewer files; nothing was written",
                shown(path)
            ),
            Self::TooManyCalls { op: Op::Rm, path } => write!(
                f,
                "fs rm: '{}': this would take more than the {CALL_LIMIT} workspace calls one fs command may make; nothing was removed; remove its subfolders first",
                shown(path)
            ),
            Self::TooManyCalls { op, path } => write!(
                f,
                "fs {}: '{}': this would take more than the {CALL_LIMIT} workspace calls one fs command may make; name a smaller tree",
                op.name(),
                shown(path)
            ),
            Self::Different { old, new } => {
                write!(f, "fs diff: '{}' and {new} differ", shown(old))
            }
            Self::NotText { side } => write!(
                f,
                "fs diff: {side} is not text (UTF-8 without NUL bytes), so its lines can't be shown; the two differ"
            ),
            Self::DiffTooLarge { old, new } => write!(
                f,
                "fs diff: '{}' and {new} are together longer than the {READ_LIMIT} bytes (16 MiB) one fs diff may read; compare a part of each, saved with fs cat FILE --lines A:B | fs put PART",
                shown(old)
            ),
            Self::NoStdin { op: Op::Diff, path } => write!(
                f,
                "fs diff: '{}': nothing is piped; - is the piped text, as in `cmd | fs diff {} -`",
                shown(path),
                shown(path)
            ),
            Self::NoStdin { op, path } => write!(
                f,
                "fs {}: '{}': nothing is piped; fs put saves stdin, as in `cmd | fs put {}`",
                op.name(),
                shown(path),
                shown(path)
            ),
            Self::EmptyStdin { path } => write!(
                f,
                "fs put: '{}': stdin was empty, so nothing was written; fs put never saves an empty file",
                shown(path)
            ),
            Self::Stdin { op, path, error } => {
                write!(
                    f,
                    "fs {}: '{}': reading stdin failed: {error}",
                    op.name(),
                    shown(path)
                )?;
                if *op == Op::Put {
                    f.write_str("; nothing was written")?;
                }
                Ok(())
            }
        }
    }
}

impl Failure for FsError {
    fn code(&self) -> Code {
        let code = match self {
            Self::Several { last, .. } => return last.code(),
            Self::Workspace {
                failure: workspace::Failure::QuotaExceeded(_),
                ..
            } => QUOTA,
            Self::Workspace { .. } => WORKSPACE,
            Self::DotDot { .. } | Self::NotAFilePath { .. } | Self::RemoveRoot => PATH,
            Self::ReadTooLarge { .. }
            | Self::LinesStopped { .. }
            | Self::StdinTooLarge { .. }
            | Self::RemovalTooLarge { .. }
            | Self::EditTooLarge { .. }
            | Self::DiffTooLarge { .. }
            | Self::TooManyCalls { .. } => LIMIT,
            Self::Unedited { .. } => EDIT,
            Self::NoStdin { .. } | Self::EmptyStdin { .. } | Self::Stdin { .. } => STDIN,
            Self::NotText { .. } => NOT_TEXT,
            Self::Different { .. } => return DIFFERENT,
        };
        if self.op() == Op::Diff {
            code.exiting(DIFF_TROUBLE)
        } else {
            code
        }
    }
}
