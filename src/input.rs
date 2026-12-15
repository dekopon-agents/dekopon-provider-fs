use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One read of the conversation's workspace. Paths are relative to the workspace root; a leading
/// `/` names the root, `.` names the directory it is in, and a path with a `..` component is
/// refused.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(try_from = "ReadArgs", into = "ReadArgs")]
pub enum ReadInput {
    /// List a directory, or name a file; the workspace root when `path` is absent.
    Ls { path: Option<String>, long: bool },
    /// Print a file, whole or a slice.
    Cat { path: String, slice: Option<Slice> },
    /// Print an entry's kind, size and modification time.
    Stat { path: String },
    /// Total the bytes, files and directories under a path; the root when absent.
    Du { path: Option<String> },
    /// Print the pool's usage, limits and headroom.
    Df,
}

/// The read commands.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ReadCommand {
    Ls,
    Cat,
    Stat,
    Du,
    Df,
}

/// `fs.read`'s input as it crosses the wire: one closed object for every command.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "Read the conversation's workspace: ls lists a directory, cat prints a file or a slice of it, stat describes an entry, du totals a tree, df shows the pool's usage. Nothing is written."
)]
pub struct ReadArgs {
    pub command: ReadCommand,
    /// The entry; required by cat and stat, the workspace root for ls and du when absent, unused by df.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub path: Option<String>,
    /// ls only: show kind, size and modification time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub long: bool,
    /// cat only: the bytes or lines to print; the whole file when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice: Option<Slice>,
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
    /// Make a directory; with `parents`, make missing parents too and accept one that exists.
    Mkdir { path: String, parents: bool },
    /// Remove a file or an empty directory.
    Rm { path: String },
    /// Move an entry; into `to` when `to` is a directory, else replacing a file at `to`.
    Mv { from: String, to: String },
}

/// The write commands.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum WriteCommand {
    Put,
    Mkdir,
    Rm,
    Mv,
}

/// `fs.write`'s input as it crosses the wire: one closed object for every command.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "Change the conversation's workspace: put saves piped stdin to a file, mkdir makes a directory, rm removes a file or an empty directory, mv moves an entry."
)]
pub struct WriteArgs {
    pub command: WriteCommand,
    /// put, mkdir and rm: the entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub path: Option<String>,
    /// mkdir only: make missing parents too, and accept a directory that exists.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parents: bool,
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
            ReadCommand::Stat => "stat",
            ReadCommand::Du => "du",
            ReadCommand::Df => "df",
        };
        let mut check = Check {
            command: name,
            faults: Vec::new(),
        };
        if command != ReadCommand::Ls {
            check.unused("long", args.long);
        }
        if command != ReadCommand::Cat {
            check.unused("slice", args.slice.is_some());
        }
        let input = match command {
            ReadCommand::Ls => Some(Self::Ls {
                path: args.path,
                long: args.long,
            }),
            ReadCommand::Cat => check.needed("path", args.path).map(|path| Self::Cat {
                path,
                slice: args.slice,
            }),
            ReadCommand::Stat => check
                .needed("path", args.path)
                .map(|path| Self::Stat { path }),
            ReadCommand::Du => Some(Self::Du { path: args.path }),
            ReadCommand::Df => {
                check.unused("path", args.path.is_some());
                Some(Self::Df)
            }
        };
        check.done(input)
    }
}

impl From<ReadInput> for ReadArgs {
    fn from(input: ReadInput) -> Self {
        let (command, path, long, slice) = match input {
            ReadInput::Ls { path, long } => (ReadCommand::Ls, path, long, None),
            ReadInput::Cat { path, slice } => (ReadCommand::Cat, Some(path), false, slice),
            ReadInput::Stat { path } => (ReadCommand::Stat, Some(path), false, None),
            ReadInput::Du { path } => (ReadCommand::Du, path, false, None),
            ReadInput::Df => (ReadCommand::Df, None, false, None),
        };
        Self {
            command,
            path,
            long,
            slice,
        }
    }
}

impl TryFrom<WriteArgs> for WriteInput {
    type Error = Mismatch;

    fn try_from(args: WriteArgs) -> Result<Self, Mismatch> {
        let command = args.command;
        let name = match command {
            WriteCommand::Put => "put",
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
        if command == WriteCommand::Mv {
            check.unused("path", args.path.is_some());
        } else {
            check.unused("from", args.from.is_some());
            check.unused("to", args.to.is_some());
        }
        let input = match command {
            WriteCommand::Put => check
                .needed("path", args.path)
                .map(|path| Self::Put { path }),
            WriteCommand::Mkdir => check.needed("path", args.path).map(|path| Self::Mkdir {
                path,
                parents: args.parents,
            }),
            WriteCommand::Rm => check
                .needed("path", args.path)
                .map(|path| Self::Rm { path }),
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
        let (command, path, parents, from, to) = match input {
            WriteInput::Put { path } => (WriteCommand::Put, Some(path), false, None, None),
            WriteInput::Mkdir { path, parents } => {
                (WriteCommand::Mkdir, Some(path), parents, None, None)
            }
            WriteInput::Rm { path } => (WriteCommand::Rm, Some(path), false, None, None),
            WriteInput::Mv { from, to } => (WriteCommand::Mv, None, false, Some(from), Some(to)),
        };
        Self {
            command,
            path,
            parents,
            from,
            to,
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
