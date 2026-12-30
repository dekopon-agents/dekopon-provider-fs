mod commands;
mod diff;
mod edit;
mod error;
mod find;
mod format;
mod input;
mod pool;
mod run;

use dekopon_provider_sdk::provider::{
    self, Alias, Capability, Proposal, Provider, Stdout, Storage, Usage, Workspace,
};
use dekopon_provider_sdk::{EffectKind, RiskLevel};

pub use error::{FsError, Op};
pub use find::FindTerm;
pub use input::{Against, NoReplacement, ReadInput, Replacement, Slice, WriteInput};
pub use pool::{CHUNK, Pool, READ_LIMIT, WRITE_LIMIT};
pub use run::{read, write};

pub struct FsProvider;

/// `fs.read`: ls, cat, diff, stat, du, df and find.
pub struct Read;

/// `fs.write`: put, edit, mkdir, rm and mv.
pub struct Write;

/// `name` typed alone runs `fs` with `args` before the agent's own.
const fn short(name: &'static str, args: &'static [&'static str]) -> Alias {
    Alias {
        name,
        word: "fs",
        args,
    }
}

impl Provider for FsProvider {
    const ID: &'static str = "fs";
    const COMMAND_WORDS: &'static [&'static str] = &["fs"];
    // `cat` is a word of the agent's shell, so it can't be one.
    const ALIASES: &'static [Alias] = &[
        short("ls", &["ls"]),
        short("stat", &["stat"]),
        short("du", &["du"]),
        short("df", &["df"]),
        short("find", &["find"]),
    ];
    const DESCRIPTION: &'static str = "Files in the conversation's workspace: ls, cat, diff, stat, du, df and find read it; put, edit, mkdir, rm and mv change it";
    type Args = commands::Fs;
    type Capabilities = (Read, Write);

    fn propose(args: Self::Args, stdin_piped: bool) -> Result<Proposal<Self>, Usage> {
        commands::propose(args, stdin_piped)
    }
}

impl Capability for Read {
    type Provider = FsProvider;
    const NAME: &'static str = "read";
    const DESCRIPTION: &'static str = "List, print, compare, describe and total files in the conversation's workspace, and show its usage; at most 16 MiB read per call";
    const EFFECT: EffectKind = EffectKind::ReadOnly;
    const RISK: RiskLevel = RiskLevel::Low;
    type Input = ReadInput;
    type Needs = Storage<Workspace>;
    type Error = FsError;

    fn run(input: Self::Input, pool: Self::Needs, out: &mut Stdout) -> Result<(), Self::Error> {
        read(&pool, &input, provider::stdin(), out)
    }
}

impl Capability for Write {
    type Provider = FsProvider;
    const NAME: &'static str = "write";
    const DESCRIPTION: &'static str = "Save piped stdin to a file, replace exact text in files, make a directory, remove a file or directory (a whole tree with -r), or move an entry in the conversation's workspace; a saved or edited file replaces the old one only when the invocation succeeds";
    const EFFECT: EffectKind = EffectKind::LocalWrite;
    const RISK: RiskLevel = RiskLevel::Low;
    type Input = WriteInput;
    type Needs = Storage<Workspace>;
    type Error = FsError;

    fn run(input: Self::Input, pool: Self::Needs, out: &mut Stdout) -> Result<(), Self::Error> {
        write(&pool, &input, provider::stdin(), out)
    }
}

#[allow(unsafe_code)]
mod export {
    dekopon_provider_sdk::export!(super::FsProvider);
}
