use std::fmt;

use dekopon_provider_sdk::provider::workspace::{self, QuotaLimit, QuotaRefusal};
use dekopon_provider_sdk::provider::{Code, Failure};

use crate::input::shown;
use crate::pool::{CALL_LIMIT, READ_LIMIT, WRITE_LIMIT};

const WORKSPACE: Code = Code::new("workspace").exiting(1);
const QUOTA: Code = Code::new("quota-exceeded").exiting(1);
const LIMIT: Code = Code::new("limit").exiting(1);
const PATH: Code = Code::new("path").exiting(1);
const STDIN: Code = Code::new("stdin").exiting(1);

/// The command a failure belongs to; its name starts every message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Op {
    Ls,
    Cat,
    Stat,
    Du,
    Put,
    Mkdir,
    Rm,
    Mv,
}

impl Op {
    const fn name(self) -> &'static str {
        match self {
            Self::Ls => "ls",
            Self::Cat => "cat",
            Self::Stat => "stat",
            Self::Du => "du",
            Self::Put => "put",
            Self::Mkdir => "mkdir",
            Self::Rm => "rm",
            Self::Mv => "mv",
        }
    }
}

#[derive(Debug)]
pub enum FsError {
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
    /// A byte range of `cat` that would read past the per-invocation read budget.
    ReadTooLarge { path: String, wanted: u64 },
    /// `cat --lines` ran out of read budget at byte `at`, inside line `line`.
    LinesStopped { path: String, line: u64, at: u64 },
    /// Piped stdin and the path are together longer than one invocation may write.
    StdinTooLarge { path: String },
    /// The command would make more workspace calls than one invocation may.
    TooManyCalls { op: Op, path: String },
    /// `put` with nothing piped.
    NoStdin { path: String },
    /// `put` read no bytes. The broker can hand lost stdin to the guest as end of input, so an
    /// empty read never replaces a file.
    EmptyStdin { path: String },
    /// Reading piped stdin failed.
    Stdin { path: String, error: String },
}

impl FsError {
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
        F::NotEmpty => "not-empty: fs rm removes a file or an empty directory",
        F::PermissionDenied => {
            "permission-denied: this grant reads the workspace and does not write it"
        }
        F::Changed => "changed: another writer changed the path",
        F::Closed => "closed: the staged file was already finished",
        F::Io => "io: the workspace could not complete the call",
    };
    f.write_str(text)
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workspace {
                op,
                path,
                failure: refused,
            } => {
                write!(f, "fs {}: '{}': ", op.name(), shown(path))?;
                failure(f, *op, refused)?;
                if *op == Op::Put {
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
            Self::TooManyCalls { op, path } => write!(
                f,
                "fs {}: '{}': this would take more than the {CALL_LIMIT} workspace calls one fs command may make; name a smaller tree",
                op.name(),
                shown(path)
            ),
            Self::NoStdin { path } => write!(
                f,
                "fs put: '{}': nothing is piped; fs put saves stdin, as in `cmd | fs put {}`",
                shown(path),
                shown(path)
            ),
            Self::EmptyStdin { path } => write!(
                f,
                "fs put: '{}': stdin was empty, so nothing was written; fs put never saves an empty file",
                shown(path)
            ),
            Self::Stdin { path, error } => write!(
                f,
                "fs put: '{}': reading stdin failed: {error}; nothing was written",
                shown(path)
            ),
        }
    }
}

impl Failure for FsError {
    fn code(&self) -> Code {
        match self {
            Self::Workspace {
                failure: workspace::Failure::QuotaExceeded(_),
                ..
            } => QUOTA,
            Self::Workspace { .. } => WORKSPACE,
            Self::DotDot { .. } | Self::NotAFilePath { .. } => PATH,
            Self::ReadTooLarge { .. }
            | Self::LinesStopped { .. }
            | Self::StdinTooLarge { .. }
            | Self::TooManyCalls { .. } => LIMIT,
            Self::NoStdin { .. } | Self::EmptyStdin { .. } | Self::Stdin { .. } => STDIN,
        }
    }
}
