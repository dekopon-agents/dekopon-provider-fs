use std::io::{Read, Write};

use dekopon_provider_sdk::provider::workspace::{
    EntryKind, EntryStat, Expect, Failure, StorageError,
};

use crate::error::{FsError, Op, limit_name};
use crate::format::{entry_line, time};
use crate::input::{DotDot, ReadInput, Slice, WriteInput, names_directory, shown, workspace_path};
use crate::pool::{CHUNK, Counted, Pool, WRITE_LIMIT};

/// Why a command stopped early: a failure, or a reader that closed stdout.
enum Stop {
    Failed(FsError),
    Closed,
}

impl From<FsError> for Stop {
    fn from(error: FsError) -> Self {
        Self::Failed(error)
    }
}

type Step = Result<(), Stop>;

fn emit(out: &mut impl Write, bytes: &[u8]) -> Step {
    // The SDK reports a closed stdout as exit 141, as a shell does for SIGPIPE.
    out.write_all(bytes).map_err(|_closed| Stop::Closed)
}

/// A path as the host takes it, with the agent's spelling and whether that spelling names a
/// directory (`dir/`, `dir/.`).
struct Target<'a> {
    path: String,
    raw: &'a str,
    dir: bool,
}

/// The target `raw` names, or `raw` itself when it has a `..` component.
fn target(raw: &str) -> Result<Target<'_>, String> {
    match workspace_path(raw) {
        Ok(path) => Ok(Target {
            path,
            raw,
            dir: names_directory(raw),
        }),
        Err(DotDot) => Err(raw.to_owned()),
    }
}

fn resolve(op: Op, raw: &str) -> Result<Target<'_>, FsError> {
    target(raw).map_err(|raw| FsError::DotDot {
        op,
        paths: vec![raw],
    })
}

/// Runs one `fs.read` command against `pool`, printing to `out`.
pub fn read<P: Pool, W: Write>(pool: &P, input: &ReadInput, out: &mut W) -> Result<(), FsError> {
    let step = match input {
        ReadInput::Ls { path, long } => {
            let pool = Counted::new(pool, Op::Ls);
            resolve(Op::Ls, path.as_deref().unwrap_or(""))
                .map_err(Stop::from)
                .and_then(|path| ls(&pool, &path, *long, out))
        }
        ReadInput::Cat { path, slice } => {
            let pool = Counted::new(pool, Op::Cat);
            resolve(Op::Cat, path)
                .map_err(Stop::from)
                .and_then(|path| cat(&pool, &path, *slice, out))
        }
        ReadInput::Stat { path } => {
            let pool = Counted::new(pool, Op::Stat);
            resolve(Op::Stat, path)
                .map_err(Stop::from)
                .and_then(|path| stat(&pool, &path, out))
        }
        ReadInput::Du { path } => {
            let pool = Counted::new(pool, Op::Du);
            resolve(Op::Du, path.as_deref().unwrap_or(""))
                .map_err(Stop::from)
                .and_then(|path| du(&pool, &path, out))
        }
        ReadInput::Df => df(pool, out),
    };
    match step {
        Ok(()) | Err(Stop::Closed) => Ok(()),
        Err(Stop::Failed(error)) => Err(error),
    }
}

/// Runs one `fs.write` command against `pool`; `put` reads `stdin`.
pub fn write<P: Pool, R: Read>(
    pool: &P,
    input: &WriteInput,
    stdin: Option<R>,
) -> Result<(), FsError> {
    match input {
        WriteInput::Put { path } => {
            let pool = Counted::new(pool, Op::Put);
            let target = resolve(Op::Put, path)?;
            if target.dir {
                return Err(FsError::NotAFilePath { path: path.clone() });
            }
            put(&pool, &target.path, stdin)
        }
        WriteInput::Mkdir { path, parents } => {
            let pool = Counted::new(pool, Op::Mkdir);
            mkdir(&pool, &resolve(Op::Mkdir, path)?.path, *parents)
        }
        WriteInput::Rm { path } => {
            let pool = Counted::new(pool, Op::Rm);
            let target = resolve(Op::Rm, path)?;
            if target.dir {
                kind_checked(&pool, &target)?;
            }
            pool.call(&target.path)?;
            pool.pool
                .remove(&target.path)
                .map_err(|error| pool.failed(&target.path, error))
        }
        WriteInput::Mv { from, to } => {
            let pool = Counted::new(pool, Op::Mv);
            // Both operands with a `..` component are named together.
            match (target(from), target(to)) {
                (Ok(from), Ok(to)) => mv(&pool, &from, &to),
                (from, to) => Err(FsError::DotDot {
                    op: Op::Mv,
                    paths: from.err().into_iter().chain(to.err()).collect(),
                }),
            }
        }
    }
}

/// The entry at `target`, refusing a file where the spelling names a directory.
fn kind_checked<P: Pool>(
    pool: &Counted<'_, P>,
    target: &Target<'_>,
) -> Result<Option<EntryStat>, FsError> {
    match pool.stat(&target.path)? {
        Some(EntryStat {
            kind: EntryKind::File,
            ..
        }) if target.dir => Err(FsError::workspace(
            pool.op(),
            target.raw,
            Failure::NotADirectory,
        )),
        entry => Ok(entry),
    }
}

fn found<P: Pool>(pool: &Counted<'_, P>, target: &Target<'_>) -> Result<EntryStat, FsError> {
    kind_checked(pool, target)?
        .ok_or_else(|| FsError::workspace(pool.op(), &target.path, Failure::NotFound))
}

fn ls<P: Pool>(
    pool: &Counted<'_, P>,
    target: &Target<'_>,
    long: bool,
    out: &mut impl Write,
) -> Step {
    let path = target.path.as_str();
    let entry = found(pool, target)?;
    if matches!(entry.kind, EntryKind::File) {
        return emit(out, entry_line(path, &entry, long).as_bytes());
    }
    let mut text = String::new();
    pool.pages(path, |page| {
        text.clear();
        for entry in &page.entries {
            text.push_str(&entry_line(&entry.name, &entry.stat, long));
        }
        // A page is at most 1,024 lines; print it before asking for the next.
        emit(out, text.as_bytes())
    })
}

fn cat<P: Pool>(
    pool: &Counted<'_, P>,
    target: &Target<'_>,
    slice: Option<Slice>,
    out: &mut impl Write,
) -> Step {
    let path = target.path.as_str();
    if target.dir {
        kind_checked(pool, target)?;
    }
    pool.call(path)?;
    let file = pool
        .pool
        .open(path)
        .map_err(|error| pool.failed(path, error))?;
    pool.call(path)?;
    let size = pool
        .pool
        .file_stat(&file)
        .map_err(|error| pool.failed(path, error))?
        .size;
    match slice.unwrap_or(Slice::Bytes {
        offset: 0,
        limit: None,
    }) {
        Slice::Bytes { offset, limit } => {
            let start = offset.min(size);
            let end = limit.map_or(size, |limit| start.saturating_add(limit).min(size));
            if end - start > pool.read_left() {
                return Err(FsError::ReadTooLarge {
                    path: path.to_owned(),
                    wanted: end - start,
                }
                .into());
            }
            let mut at = start;
            while at < end {
                let want = u32::try_from((end - at).min(u64::from(CHUNK))).unwrap_or(CHUNK);
                let chunk = pool.read_at(&file, path, at, want)?;
                if chunk.is_empty() {
                    break;
                }
                at += chunk.len() as u64;
                emit(out, &chunk)?;
            }
            Ok(())
        }
        Slice::Lines { from, to } => lines(pool, &file, path, size, from, to, out),
    }
}

// Lines are counted as `sed -n 'FROM,TOp'` counts them: a last line without a newline is a line,
// and a TO before FROM prints line FROM alone.
fn lines<P: Pool>(
    pool: &Counted<'_, P>,
    file: &P::File,
    path: &str,
    size: u64,
    from: u64,
    to: Option<u64>,
    out: &mut impl Write,
) -> Step {
    let last = to.map(|to| to.max(from));
    let mut line: u64 = 1;
    let mut at: u64 = 0;
    while at < size {
        let left = pool.read_left();
        if left == 0 {
            return Err(FsError::LinesStopped {
                path: path.to_owned(),
                line,
                at,
            }
            .into());
        }
        let want = u32::try_from(left.min(u64::from(CHUNK)).min(size - at)).unwrap_or(CHUNK);
        let chunk = pool.read_at(file, path, at, want)?;
        if chunk.is_empty() {
            break;
        }
        at += chunk.len() as u64;
        let mut rest = chunk.as_slice();
        while !rest.is_empty() {
            let (piece, ends_line) = match rest.iter().position(|byte| *byte == b'\n') {
                Some(newline) => (&rest[..=newline], true),
                None => (rest, false),
            };
            rest = &rest[piece.len()..];
            if line >= from {
                emit(out, piece)?;
            }
            if ends_line {
                if last == Some(line) {
                    return Ok(());
                }
                line += 1;
            }
        }
    }
    Ok(())
}

fn stat<P: Pool>(pool: &Counted<'_, P>, target: &Target<'_>, out: &mut impl Write) -> Step {
    let path = target.path.as_str();
    let entry = found(pool, target)?;
    let kind = match entry.kind {
        EntryKind::File => "file",
        EntryKind::Directory => "directory",
    };
    emit(
        out,
        format!(
            "path: {}\nkind: {kind}\nsize: {}\nmodified: {}\n",
            shown(path),
            entry.size,
            time(entry.modified_ms)
        )
        .as_bytes(),
    )
}

fn du<P: Pool>(pool: &Counted<'_, P>, target: &Target<'_>, out: &mut impl Write) -> Step {
    let path = target.path.as_str();
    let entry = found(pool, target)?;
    let (mut bytes, mut files, mut directories) = (0_u64, 0_u64, 0_u64);
    match entry.kind {
        EntryKind::File => {
            bytes = entry.size;
            files = 1;
        }
        EntryKind::Directory => {
            let mut pending = vec![path.to_owned()];
            while let Some(dir) = pending.pop() {
                pool.pages(&dir, |page| -> Result<(), FsError> {
                    for entry in page.entries {
                        match entry.stat.kind {
                            EntryKind::File => {
                                bytes = bytes.saturating_add(entry.stat.size);
                                files += 1;
                            }
                            EntryKind::Directory => {
                                directories += 1;
                                pending.push(if dir.is_empty() {
                                    entry.name
                                } else {
                                    format!("{dir}/{}", entry.name)
                                });
                            }
                        }
                    }
                    Ok(())
                })?;
            }
        }
    }
    emit(
        out,
        format!(
            "path: {}\nbytes: {bytes}\nfiles: {files}\ndirectories: {directories}\n",
            shown(path)
        )
        .as_bytes(),
    )
}

fn df<P: Pool>(pool: &P, out: &mut impl Write) -> Step {
    let usage = pool.usage();
    emit(
        out,
        format!(
            "used: {} bytes\ncap: {} bytes\nfiles: {} of {}\nmax file: {} bytes\nheadroom: {} bytes, set by {}\nbroker headroom: {} bytes\n",
            usage.used_bytes,
            usage.max_bytes,
            usage.files,
            usage.max_files,
            usage.max_file_bytes,
            usage.headroom_bytes,
            limit_name(usage.limiting),
            usage.broker_headroom_bytes,
        )
        .as_bytes(),
    )
}

fn fill(stdin: &mut impl Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match stdin.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

fn put<P: Pool, R: Read>(
    pool: &Counted<'_, P>,
    path: &str,
    stdin: Option<R>,
) -> Result<(), FsError> {
    let Some(mut stdin) = stdin else {
        return Err(FsError::NoStdin {
            path: path.to_owned(),
        });
    };
    pool.call(path)?;
    let staged = pool
        .pool
        .stage(path)
        .map_err(|error| pool.failed(path, error))?;
    let mut buffer = vec![0; CHUNK as usize];
    let mut written: u64 = 0;
    let failed = loop {
        let read = match fill(&mut stdin, &mut buffer) {
            Ok(0) => break None,
            Ok(read) => read,
            Err(error) => {
                break Some(FsError::Stdin {
                    path: path.to_owned(),
                    error: error.to_string(),
                });
            }
        };
        // The commit counts the path against the same budget.
        if written + read as u64 + path.len() as u64 > WRITE_LIMIT {
            break Some(FsError::StdinTooLarge {
                path: path.to_owned(),
            });
        }
        if let Err(error) = pool.call(path) {
            break Some(error);
        }
        if let Err(error) = pool.pool.write_at(&staged, written, &buffer[..read]) {
            break Some(pool.failed(path, error));
        }
        written += read as u64;
    };
    // An empty read is what lost stdin looks like from here, so it never replaces a file.
    let failed = failed.or_else(|| {
        (written == 0).then(|| FsError::EmptyStdin {
            path: path.to_owned(),
        })
    });
    if let Some(error) = failed {
        pool.pool.discard(staged);
        return Err(error);
    }
    pool.call(path)?;
    pool.pool
        .commit(staged, Expect::Any)
        .map_err(|error| pool.failed(path, error))
}

fn mkdir<P: Pool>(pool: &Counted<'_, P>, path: &str, parents: bool) -> Result<(), FsError> {
    let create = |dir: &str| {
        pool.call(dir)?;
        pool.pool
            .create_directory(dir)
            .map_err(|error| pool.failed(dir, error))
    };
    if !parents {
        return create(path);
    }
    let mut prefix = String::new();
    for part in path.split('/').filter(|part| !part.is_empty()) {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        match pool.stat(&prefix)? {
            Some(EntryStat {
                kind: EntryKind::Directory,
                ..
            }) => {}
            Some(EntryStat {
                kind: EntryKind::File,
                ..
            }) => {
                return Err(FsError::workspace(
                    Op::Mkdir,
                    &prefix,
                    Failure::NotADirectory,
                ));
            }
            None => match create(&prefix) {
                Ok(()) => {}
                // Made meanwhile by another invocation: -p accepts a directory that exists.
                Err(FsError::Workspace {
                    failure: Failure::AlreadyExists,
                    ..
                }) if matches!(
                    pool.stat(&prefix)?,
                    Some(EntryStat {
                        kind: EntryKind::Directory,
                        ..
                    })
                ) => {}
                Err(error) => return Err(error),
            },
        }
    }
    Ok(())
}

fn mv<P: Pool>(pool: &Counted<'_, P>, from: &Target<'_>, to: &Target<'_>) -> Result<(), FsError> {
    // As mv(1): FROM or TO spelled as a directory (`dir/`) must be one, and a directory at TO
    // receives FROM under its own name.
    if from.dir {
        kind_checked(pool, from)?;
    }
    let at_to = kind_checked(pool, to)?;
    if to.dir && at_to.is_none() {
        // `mv dir new/` renames a directory; a file can't become one.
        match pool.stat(&from.path)? {
            Some(EntryStat {
                kind: EntryKind::Directory,
                ..
            }) => {}
            Some(_) => return Err(FsError::workspace(Op::Mv, to.raw, Failure::NotFound)),
            None => return Err(FsError::workspace(Op::Mv, &from.path, Failure::NotFound)),
        }
    }
    let (from, to) = (from.path.as_str(), to.path.as_str());
    let into = matches!(
        at_to,
        Some(EntryStat {
            kind: EntryKind::Directory,
            ..
        })
    ) && to != from;
    let target = match (into, from.rsplit('/').next()) {
        (true, Some(name)) if !name.is_empty() => {
            if to.is_empty() {
                name.to_owned()
            } else {
                format!("{to}/{name}")
            }
        }
        _ => to.to_owned(),
    };
    pool.call(from)?;
    pool.pool
        .rename(from, &target)
        .map_err(|StorageError { path, failure }| {
            // The host names the side it refused; show the agent's own spelling of it.
            let named = if path.trim_matches('/') == target {
                &target
            } else {
                from
            };
            FsError::workspace(Op::Mv, named, failure)
        })
}
