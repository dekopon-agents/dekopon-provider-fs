use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::find::{self, FindTerm};

/// One read of the conversation's workspace. Paths are relative to the workspace root; a leading
/// `/` names the root, `.` names the directory it is in, and a path with a `..` component is
/// refused.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(try_from = "ReadArgs", into = "ReadArgs")]
pub enum ReadInput {
    /// List a directory, or name a file; the workspace root when `path` is absent. With
    /// `directory`, name the directory itself. `human` prints the sizes of `long` as `1.4M`.
    Ls {
        path: Option<String>,
        long: bool,
        human: bool,
        directory: bool,
    },
    /// List files first, then directories, unless `directory` names each entry in order.
    LsPaths {
        paths: Vec<String>,
        long: bool,
        human: bool,
        directory: bool,
    },
    /// Print a file, whole or a slice.
    Cat { path: String, slice: Option<Slice> },
    /// Print a unified diff that turns the file `old` into `new`.
    Diff { old: String, new: Against },
    /// Print an entry's kind, size and modification time.
    Stat { path: String },
    /// Total the bytes, files and directories under a path; the root when absent.
    Du { path: Option<String>, human: bool },
    /// Print one total per path in the order given.
    DuPaths { paths: Vec<String>, human: bool },
    /// Print the pool's usage, limits and headroom.
    Df { human: bool },
    /// List matching entries under each path, starting at . when no path is given.
    Find {
        paths: Vec<String>,
        expression: Vec<FindTerm>,
    },
}

/// What `diff` compares a file with.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Against {
    /// Piped stdin, spelled `-`.
    Stdin,
    File(String),
}

impl From<String> for Against {
    fn from(raw: String) -> Self {
        if raw == "-" {
            Self::Stdin
        } else {
            Self::File(raw)
        }
    }
}

impl From<Against> for String {
    fn from(against: Against) -> Self {
        match against {
            Against::Stdin => "-".to_owned(),
            Against::File(path) => path,
        }
    }
}

impl std::fmt::Display for Against {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdin => f.write_str("stdin"),
            Self::File(path) => write!(f, "'{}'", shown(path)),
        }
    }
}

/// The read commands.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ReadCommand {
    Ls,
    Cat,
    Diff,
    Stat,
    Du,
    Df,
    Find,
}

/// `fs.read`'s input as it crosses the wire: one closed object for every command.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "Read the conversation's workspace: ls lists a directory, cat prints a file or a slice of it, diff shows what differs between two text files, stat describes an entry, du totals a tree, df shows the pool's usage, find lists matching paths in a tree. Nothing is written."
)]
pub struct ReadArgs {
    pub command: ReadCommand,
    /// One entry. Required by cat and stat. With neither path nor paths, ls and du read the workspace root. Unused by diff, df and find.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub path: Option<String>,
    /// For ls and du, give paths in order instead of path. For find, give starting paths as typed, defaulting to a single dot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1), inner(length(min = 1, max = 4096)))]
    pub paths: Option<Vec<String>>,
    /// find only: adjacent terms are ANDed before OR. Without print, print every match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<Vec<FindTerm>>,
    /// ls only: show kind, size and modification time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub long: bool,
    /// ls, du and df only: print sizes as 1.4M or 312K, in units of 1024 and rounded up.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub human: bool,
    /// ls only: show the directory itself, not what is in it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub directory: bool,
    /// cat only: the bytes or lines to print; the whole file when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice: Option<Slice>,
    /// diff only: the file with the old text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub old: Option<String>,
    /// diff only: the file with the new text, or - for piped stdin; a file called - is ./-.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub new: Option<String>,
}

/// The part of a file `cat` prints.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(tag = "by", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Slice {
    /// Bytes from `offset`, at most `limit` of them; to the end of the file when `limit` is absent.
    Bytes {
        #[serde(default)]
        offset: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u64>,
    },
    /// Lines `from` to `to`, counted from 1 as `sed -n 'FROM,TOp'` counts them; to the end of the
    /// file when `to` is absent. A `to` before `from` prints line `from` alone, as sed does.
    Lines {
        #[schemars(range(min = 1))]
        from: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(range(min = 1))]
        to: Option<u64>,
    },
}

/// One change to the conversation's workspace.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(try_from = "WriteArgs", into = "WriteArgs")]
pub enum WriteInput {
    /// Save piped stdin to the file at `path`, replacing it when the invocation succeeds.
    Put { path: String },
    /// Replace exact text in every file, or in none; at every place with `all`, else at the one
    /// place it is.
    Edit {
        paths: Vec<String>,
        replacement: Replacement,
        all: bool,
    },
    /// Make a directory; with `parents`, make missing parents too and accept one that exists.
    Mkdir { path: String, parents: bool },
    /// Remove a file or directory, including its contents with `recursive`.
    Rm {
        path: String,
        recursive: bool,
        force: bool,
    },
    /// Move an entry; into `to` when `to` is a directory, else replacing a file at `to`.
    Mv { from: String, to: String },
}

/// The text an edit looks for and what it puts there: never empty, and never the same.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Replacement {
    old: String,
    new: String,
}

/// Why two texts are no `Replacement`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoReplacement {
    EmptyOld,
    Same,
}

impl Replacement {
    pub fn new(old: String, new: String) -> Result<Self, NoReplacement> {
        if old.is_empty() {
            Err(NoReplacement::EmptyOld)
        } else if old == new {
            Err(NoReplacement::Same)
        } else {
            Ok(Self { old, new })
        }
    }

    pub(crate) const fn old(&self) -> &[u8] {
        self.old.as_bytes()
    }

    pub(crate) const fn replacing(&self) -> &[u8] {
        self.new.as_bytes()
    }
}

/// The write commands.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum WriteCommand {
    Put,
    Edit,
    Mkdir,
    Rm,
    Mv,
}

/// `fs.write`'s input as it crosses the wire: one closed object for every command.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "Change the conversation's workspace: put saves piped stdin to a file, edit replaces exact text in files, mkdir makes a directory, rm removes a file or directory (a whole tree with recursive), mv moves an entry."
)]
pub struct WriteArgs {
    pub command: WriteCommand,
    /// put, mkdir and rm: the entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub path: Option<String>,
    /// edit only: the files; all are changed or none is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(inner(length(min = 1, max = 4096)))]
    pub paths: Vec<String>,
    /// edit only: the text to replace, matched byte for byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub old: Option<String>,
    /// edit only: the text to put there; empty deletes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new: Option<String>,
    /// edit only: replace every place; without it `old` must be in each file exactly once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
    /// mkdir only: make missing parents too, and accept a directory that exists.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parents: bool,
    /// rm only: remove a directory and everything in it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recursive: bool,
    /// rm only: succeed silently if the path is missing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
    /// mv only: the entry to move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub from: Option<String>,
    /// mv only: where it goes; into it when it is a directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub to: Option<String>,
}

/// Every field of a wire input that its command does not take, or needs and lacks, at once.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Mismatch(Vec<String>);

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.join("; "))
    }
}

struct Check<'a> {
    command: &'a str,
    faults: Vec<String>,
}

impl Check<'_> {
    fn unused(&mut self, field: &str, present: bool) {
        if present {
            self.faults
                .push(format!("{} does not take {field}", self.command));
        }
    }

    fn needed<T>(&mut self, field: &str, value: Option<T>) -> Option<T> {
        if value.is_none() {
            self.faults.push(format!("{} needs {field}", self.command));
        }
        value
    }

    fn done<T>(self, value: Option<T>) -> Result<T, Mismatch> {
        match value {
            Some(value) if self.faults.is_empty() => Ok(value),
            _ => Err(Mismatch(self.faults)),
        }
    }
}

impl TryFrom<ReadArgs> for ReadInput {
    type Error = Mismatch;

    fn try_from(args: ReadArgs) -> Result<Self, Mismatch> {
        let command = args.command;
        let name = match command {
            ReadCommand::Ls => "ls",
            ReadCommand::Cat => "cat",
            ReadCommand::Diff => "diff",
            ReadCommand::Stat => "stat",
            ReadCommand::Du => "du",
            ReadCommand::Df => "df",
            ReadCommand::Find => "find",
        };
        let mut check = Check {
            command: name,
            faults: Vec::new(),
        };
        if command != ReadCommand::Ls {
            check.unused("long", args.long);
            check.unused("directory", args.directory);
        }
        if !matches!(command, ReadCommand::Ls | ReadCommand::Du | ReadCommand::Df) {
            check.unused("human", args.human);
        }
        if command != ReadCommand::Cat {
            check.unused("slice", args.slice.is_some());
        }
        if command != ReadCommand::Diff {
            check.unused("old", args.old.is_some());
            check.unused("new", args.new.is_some());
        }
        if matches!(
            command,
            ReadCommand::Diff | ReadCommand::Df | ReadCommand::Find
        ) {
            check.unused("path", args.path.is_some());
        }
        if matches!(command, ReadCommand::Ls | ReadCommand::Du) {
            if let Some(paths) = &args.paths {
                if args.path.is_some() {
                    check
                        .faults
                        .push(format!("{name} takes either path or paths"));
                }
                if paths.is_empty() {
                    check
                        .faults
                        .push(format!("{name} needs at least one entry in paths"));
                }
            }
        } else if command != ReadCommand::Find {
            check.unused("paths", args.paths.is_some());
        }
        if command != ReadCommand::Find {
            check.unused("expression", args.expression.is_some());
        }
        let input = match command {
            ReadCommand::Ls => Some(match args.paths {
                Some(paths) => Self::LsPaths {
                    paths,
                    long: args.long,
                    human: args.human,
                    directory: args.directory,
                },
                None => Self::Ls {
                    path: args.path,
                    long: args.long,
                    human: args.human,
                    directory: args.directory,
                },
            }),
            ReadCommand::Cat => check.needed("path", args.path).map(|path| Self::Cat {
                path,
                slice: args.slice,
            }),
            ReadCommand::Diff => {
                let old = check.needed("old", args.old);
                let new = check.needed("new", args.new);
                if old.as_deref() == Some("-") {
                    check
                        .faults
                        .push("diff needs a file in old; only new can be -".to_owned());
                }
                old.zip(new).map(|(old, new)| Self::Diff {
                    old,
                    new: new.into(),
                })
            }
            ReadCommand::Stat => check
                .needed("path", args.path)
                .map(|path| Self::Stat { path }),
            ReadCommand::Du => Some(match args.paths {
                Some(paths) => Self::DuPaths {
                    paths,
                    human: args.human,
                },
                None => Self::Du {
                    path: args.path,
                    human: args.human,
                },
            }),
            ReadCommand::Df => Some(Self::Df { human: args.human }),
            ReadCommand::Find => {
                let expression = args.expression.unwrap_or_default();
                if let Err(message) = find::validate(&expression) {
                    check.faults.push(message.to_owned());
                }
                Some(Self::Find {
                    paths: args.paths.unwrap_or_default(),
                    expression,
                })
            }
        };
        check.done(input)
    }
}

impl From<ReadInput> for ReadArgs {
    fn from(input: ReadInput) -> Self {
        let bare = |command, path| Self {
            command,
            path,
            paths: None,
            expression: None,
            long: false,
            human: false,
            directory: false,
            slice: None,
            old: None,
            new: None,
        };
        // Keep the existing proposals for the workspace root and a single entry.
        let entries = |command, mut paths: Vec<String>| {
            if paths.len() <= 1 {
                bare(command, paths.pop())
            } else {
                Self {
                    paths: Some(paths),
                    ..bare(command, None)
                }
            }
        };
        match input {
            ReadInput::Ls {
                path,
                long,
                human,
                directory,
            } => Self {
                long,
                human,
                directory,
                ..bare(ReadCommand::Ls, path)
            },
            ReadInput::LsPaths {
                paths,
                long,
                human,
                directory,
            } => Self {
                long,
                human,
                directory,
                ..entries(ReadCommand::Ls, paths)
            },
            ReadInput::Cat { path, slice } => Self {
                slice,
                ..bare(ReadCommand::Cat, Some(path))
            },
            ReadInput::Diff { old, new } => Self {
                old: Some(old),
                new: Some(new.into()),
                ..bare(ReadCommand::Diff, None)
            },
            ReadInput::Stat { path } => bare(ReadCommand::Stat, Some(path)),
            ReadInput::Du { path, human } => Self {
                human,
                ..bare(ReadCommand::Du, path)
            },
            ReadInput::DuPaths { paths, human } => Self {
                human,
                ..entries(ReadCommand::Du, paths)
            },
            ReadInput::Find { paths, expression } => Self {
                paths: (!paths.is_empty()).then_some(paths),
                expression: (!expression.is_empty()).then_some(expression),
                ..bare(ReadCommand::Find, None)
            },
            ReadInput::Df { human } => Self {
                human,
                ..bare(ReadCommand::Df, None)
            },
        }
    }
}

impl TryFrom<WriteArgs> for WriteInput {
    type Error = Mismatch;

    fn try_from(args: WriteArgs) -> Result<Self, Mismatch> {
        let command = args.command;
        let name = match command {
            WriteCommand::Put => "put",
            WriteCommand::Edit => "edit",
            WriteCommand::Mkdir => "mkdir",
            WriteCommand::Rm => "rm",
            WriteCommand::Mv => "mv",
        };
        let mut check = Check {
            command: name,
            faults: Vec::new(),
        };
        if command != WriteCommand::Mkdir {
            check.unused("parents", args.parents);
        }
        if command != WriteCommand::Rm {
            check.unused("recursive", args.recursive);
            check.unused("force", args.force);
        }
        if command != WriteCommand::Edit {
            check.unused("paths", !args.paths.is_empty());
            check.unused("old", args.old.is_some());
            check.unused("new", args.new.is_some());
            check.unused("all", args.all);
        }
        if matches!(command, WriteCommand::Mv | WriteCommand::Edit) {
            check.unused("path", args.path.is_some());
        }
        if command != WriteCommand::Mv {
            check.unused("from", args.from.is_some());
            check.unused("to", args.to.is_some());
        }
        let input = match command {
            WriteCommand::Put => check
                .needed("path", args.path)
                .map(|path| Self::Put { path }),
            WriteCommand::Edit => {
                let paths =
                    check.needed("paths", Some(args.paths).filter(|paths| !paths.is_empty()));
                let old = check.needed("old", args.old);
                let new = check.needed("new", args.new);
                let replacement = old.zip(new).and_then(|(old, new)| {
                    Replacement::new(old, new)
                        .map_err(|refused| {
                            check.faults.push(match refused {
                                NoReplacement::EmptyOld => "edit needs text in old".to_owned(),
                                NoReplacement::Same => {
                                    "edit needs old and new to differ".to_owned()
                                }
                            });
                        })
                        .ok()
                });
                paths
                    .zip(replacement)
                    .map(|(paths, replacement)| Self::Edit {
                        paths,
                        replacement,
                        all: args.all,
                    })
            }
            WriteCommand::Mkdir => check.needed("path", args.path).map(|path| Self::Mkdir {
                path,
                parents: args.parents,
            }),
            WriteCommand::Rm => check.needed("path", args.path).map(|path| Self::Rm {
                path,
                recursive: args.recursive,
                force: args.force,
            }),
            WriteCommand::Mv => {
                let from = check.needed("from", args.from);
                let to = check.needed("to", args.to);
                from.zip(to).map(|(from, to)| Self::Mv { from, to })
            }
        };
        check.done(input)
    }
}

impl From<WriteInput> for WriteArgs {
    fn from(input: WriteInput) -> Self {
        let bare = |command, path| Self {
            command,
            path,
            paths: Vec::new(),
            old: None,
            new: None,
            all: false,
            parents: false,
            recursive: false,
            force: false,
            from: None,
            to: None,
        };
        match input {
            WriteInput::Put { path } => bare(WriteCommand::Put, Some(path)),
            WriteInput::Edit {
                paths,
                replacement: Replacement { old, new },
                all,
            } => Self {
                paths,
                old: Some(old),
                new: Some(new),
                all,
                ..bare(WriteCommand::Edit, None)
            },
            WriteInput::Mkdir { path, parents } => Self {
                parents,
                ..bare(WriteCommand::Mkdir, Some(path))
            },
            WriteInput::Rm {
                path,
                recursive,
                force,
            } => Self {
                recursive,
                force,
                ..bare(WriteCommand::Rm, Some(path))
            },
            WriteInput::Mv { from, to } => Self {
                from: Some(from),
                to: Some(to),
                ..bare(WriteCommand::Mv, None)
            },
        }
    }
}

impl JsonSchema for ReadInput {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        ReadArgs::schema_name()
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        ReadArgs::json_schema(generator)
    }
}

impl JsonSchema for WriteInput {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        WriteArgs::schema_name()
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        WriteArgs::json_schema(generator)
    }
}

/// A path with a `..` component. `fs` refuses one anywhere: collapsing `dir/..` before
/// anything is checked would let `archive/../b` name the root's `b` while `archive` is a file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DotDot;

/// The workspace path the host takes: no leading `/`, no `.` or empty component. The root is the
/// empty string.
pub fn workspace_path(raw: &str) -> Result<String, DotDot> {
    let mut parts: Vec<&str> = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(DotDot),
            part => parts.push(part),
        }
    }
    Ok(parts.join("/"))
}

/// Whether `raw` names a directory by its spelling, as POSIX reads a path that ends in `/` or
/// `/.`: whatever is there must be a directory.
#[must_use]
pub fn names_directory(raw: &str) -> bool {
    raw.ends_with('/') || raw.rsplit('/').next() == Some(".")
}

/// How a workspace path is shown: the root as `/`, everything else relative.
#[must_use]
pub fn shown(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}
