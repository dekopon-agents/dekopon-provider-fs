use std::io::{BufWriter, Read, Write};

use dekopon_provider_sdk::provider::workspace::{
    DirEntry, EntryKind, EntryStat, Expect, Failure, StorageError,
};

use crate::diff::{text, unified};
use crate::edit::{Needle, Places};
use crate::error::{Budget, FsError, Op, Unedited, limit_name};
use crate::find::Expression;
use crate::format::{entry_line, size, time};
use crate::input::{
    Against, DotDot, ReadInput, Replacement, Slice, WriteInput, names_directory, shown,
    workspace_path,
};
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

/// Every target of `raws`, or one refusal naming each with a `..` component.
fn resolve_all(op: Op, raws: &[String]) -> Result<Vec<Target<'_>>, FsError> {
    let (mut targets, mut paths) = (Vec::with_capacity(raws.len()), Vec::new());
    for raw in raws {
        match target(raw) {
            Ok(target) => targets.push(target),
            Err(raw) => paths.push(raw),
        }
    }
    if paths.is_empty() {
        Ok(targets)
    } else {
        Err(FsError::DotDot { op, paths })
    }
}

fn paths_or_root(op: Op, paths: &[String]) -> Result<Vec<Target<'_>>, FsError> {
    if paths.is_empty() {
        Ok(vec![resolve(op, "")?])
    } else {
        resolve_all(op, paths)
    }
}

/// Keep workspace errors until the other paths have printed. A call limit or closed
/// stdout stops the whole command immediately.
#[derive(Default)]
struct PathErrors(Vec<FsError>);

impl PathErrors {
    fn record(&mut self, step: Step) -> Step {
        let Err(Stop::Failed(error)) = step else {
            return step;
        };
        let per_path = matches!(error, FsError::Workspace { .. });
        self.0.push(error);
        if per_path { Ok(()) } else { self.finish() }
    }

    fn finish(&mut self) -> Step {
        let Some(last) = self.0.pop() else {
            return Ok(());
        };
        if self.0.is_empty() {
            return Err(last.into());
        }
        Err(FsError::Several {
            earlier: std::mem::take(&mut self.0),
            last: Box::new(last),
        }
        .into())
    }
}

/// Runs one `fs.read` command against `pool`, printing to `out`; only `diff` reads `stdin`.
pub fn read<P: Pool, R: Read, W: Write>(
    pool: &P,
    input: &ReadInput,
    stdin: Option<R>,
    out: &mut W,
) -> Result<(), FsError> {
    let step = match input {
        ReadInput::Ls {
            path,
            long,
            human,
            directory,
        } => ls(pool, path.as_slice(), *long, *human, *directory, out),
        ReadInput::LsPaths {
            paths,
            long,
            human,
            directory,
        } => ls(pool, paths, *long, *human, *directory, out),
        ReadInput::Cat { path, slice } => {
            let pool = Counted::new(pool, Op::Cat);
            resolve(Op::Cat, path)
                .map_err(Stop::from)
                .and_then(|path| cat(&pool, &path, *slice, out))
        }
        ReadInput::Diff { old, new } => {
            let pool = Counted::new(pool, Op::Diff);
            diff(&pool, old, new, stdin, out)
        }
        ReadInput::Stat { path } => {
            let pool = Counted::new(pool, Op::Stat);
            resolve(Op::Stat, path)
                .map_err(Stop::from)
                .and_then(|path| stat(&pool, &path, out))
        }
        ReadInput::Du { path, human } => du(pool, path.as_slice(), *human, out),
        ReadInput::DuPaths { paths, human } => du(pool, paths, *human, out),
        ReadInput::Df { human } => df(pool, *human, out),
        ReadInput::Find { paths, expression } => {
            let pool = Counted::new(pool, Op::Find);
            let mut starts = resolve_all(Op::Find, paths)?;
            if starts.is_empty() {
                starts.push(resolve(Op::Find, ".")?);
            }
            find(&pool, &starts, &Expression::new(expression), out)
        }
    };
    match step {
        Ok(()) | Err(Stop::Closed) => Ok(()),
        Err(Stop::Failed(error)) => Err(error),
    }
}

/// Runs one `fs.write` command against `pool`; `put` reads `stdin`, and `edit` prints to `out`.
pub fn write<P: Pool, R: Read, W: Write>(
    pool: &P,
    input: &WriteInput,
    stdin: Option<R>,
    out: &mut W,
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
        WriteInput::Edit {
            paths,
            replacement,
            all,
        } => {
            let pool = Counted::new(pool, Op::Edit);
            let targets = resolve_all(Op::Edit, paths)?;
            match edit(&pool, &targets, replacement, *all, out) {
                // The SDK fails an invocation whose stdout closed, so its commits are dropped.
                Ok(()) | Err(Stop::Closed) => Ok(()),
                Err(Stop::Failed(error)) => Err(error),
            }
        }
        WriteInput::Mkdir { path, parents } => {
            let pool = Counted::new(pool, Op::Mkdir);
            mkdir(&pool, &resolve(Op::Mkdir, path)?.path, *parents)
        }
        WriteInput::Rm {
            path,
            recursive,
            force,
        } => {
            let pool = Counted::new(pool, Op::Rm);
            rm(&pool, &resolve(Op::Rm, path)?, *recursive, *force)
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

/// The file at `target`, open, and its size.
fn open<P: Pool>(pool: &Counted<'_, P>, target: &Target<'_>) -> Result<(P::File, u64), FsError> {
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
    let stat = pool
        .pool
        .file_stat(&file)
        .map_err(|error| pool.failed(path, error))?;
    Ok((file, stat.size))
}

/// The `size` bytes of an open file.
fn whole<P: Pool>(
    pool: &Counted<'_, P>,
    file: &P::File,
    path: &str,
    size: u64,
) -> Result<Vec<u8>, FsError> {
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    while (bytes.len() as u64) < size {
        let left = size - bytes.len() as u64;
        let want = u32::try_from(left.min(u64::from(CHUNK))).unwrap_or(CHUNK);
        let chunk = pool.read_at(file, path, bytes.len() as u64, want)?;
        if chunk.is_empty() {
            // An `edit` that wrote back less than the file held would cut it.
            return Err(FsError::workspace(pool.op(), path, Failure::Io));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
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
    pool: &P,
    paths: &[String],
    long: bool,
    human: bool,
    directory: bool,
    out: &mut impl Write,
) -> Step {
    let pool = Counted::new(pool, Op::Ls);
    let mut errors = PathErrors::default();
    let mut dirs = Vec::new();
    let mut gap = "";
    for target in paths_or_root(Op::Ls, paths)? {
        match found(&pool, &target) {
            Ok(entry) if directory || matches!(entry.kind, EntryKind::File) => {
                emit(
                    out,
                    entry_line(&target.path, &entry, long, human).as_bytes(),
                )?;
                gap = "\n";
            }
            Ok(_) => dirs.push(target),
            Err(error) => errors.record(Err(error.into()))?,
        }
    }
    // Only the directory operands wait for the files. Stream their entries a page at a time.
    let mut text = String::new();
    for dir in dirs {
        let mut heading = paths.len() > 1;
        errors.record(pool.pages(&dir.path, |page| {
            text.clear();
            if heading {
                text.push_str(&format!("{gap}{}:\n", dir.raw));
                heading = false;
                gap = "\n";
            }
            for entry in &page.entries {
                text.push_str(&entry_line(&entry.name, &entry.stat, long, human));
            }
            emit(out, text.as_bytes())
        }))?;
    }
    errors.finish()
}

fn cat<P: Pool>(
    pool: &Counted<'_, P>,
    target: &Target<'_>,
    slice: Option<Slice>,
    out: &mut impl Write,
) -> Step {
    let path = target.path.as_str();
    let (file, size) = open(pool, target)?;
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

fn diff<P: Pool, R: Read>(
    pool: &Counted<'_, P>,
    old: &str,
    new: &Against,
    stdin: Option<R>,
    out: &mut impl Write,
) -> Step {
    let new = match new {
        Against::Stdin => Ok(None),
        Against::File(path) => target(path).map(Some),
    };
    // Both operands with a `..` component are named together.
    let (old, new) = match (target(old), new) {
        (Ok(old), Ok(new)) => (old, new),
        (old, new) => {
            return Err(FsError::DotDot {
                op: Op::Diff,
                paths: old.err().into_iter().chain(new.err()).collect(),
            }
            .into());
        }
    };
    let path = old.path.as_str();
    let against = new
        .as_ref()
        .map_or(Against::Stdin, |new| Against::File(new.path.clone()));
    let too_large = || FsError::DiffTooLarge {
        old: path.to_owned(),
        new: against.clone(),
    };
    let file = |target: &Target<'_>| {
        let (file, size) = open(pool, target)?;
        if size > pool.read_left() {
            return Err(too_large());
        }
        whole(pool, &file, &target.path, size)
    };
    let before = file(&old)?;
    let after = match (&new, stdin) {
        (Some(new), _) => file(new)?,
        (None, Some(stdin)) => {
            let left = pool.read_left();
            let mut piped = Vec::new();
            stdin
                .take(left + 1)
                .read_to_end(&mut piped)
                .map_err(|error| FsError::Stdin {
                    op: Op::Diff,
                    path: path.to_owned(),
                    error: error.to_string(),
                })?;
            if piped.len() as u64 > left {
                return Err(too_large().into());
            }
            piped
        }
        (None, None) => {
            return Err(FsError::NoStdin {
                op: Op::Diff,
                path: path.to_owned(),
            }
            .into());
        }
    };
    if before == after {
        return Ok(());
    }
    let Some(old_text) = text(&before) else {
        let side = Against::File(path.to_owned());
        return Err(FsError::NotText { side }.into());
    };
    let Some(new_text) = text(&after) else {
        return Err(FsError::NotText { side: against }.into());
    };
    let mut out = BufWriter::with_capacity(CHUNK as usize, out);
    unified(path, old_text, new_text, &mut out).map_err(|_closed| Stop::Closed)?;
    Err(FsError::Different {
        old: path.to_owned(),
        new: against,
    }
    .into())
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

fn find<P: Pool>(
    pool: &Counted<'_, P>,
    starts: &[Target<'_>],
    expression: &Expression<'_>,
    out: &mut impl Write,
) -> Step {
    let mut errors = PathErrors::default();
    for start in starts {
        errors.record(walk(pool, start, expression, out))?;
    }
    errors.finish()
}

/// Resume the parent's current page after visiting a child directory. Keep only one
/// page per ancestor and extend the workspace key and printed path independently.
fn walk<P: Pool>(
    pool: &Counted<'_, P>,
    start: &Target<'_>,
    expression: &Expression<'_>,
    out: &mut impl Write,
) -> Step {
    struct Directory {
        key_len: usize,
        printed_len: usize,
        entries: std::vec::IntoIter<DirEntry>,
        cursor: Option<String>,
    }

    // An explicit empty operand names no entry. Only an omitted start defaults to ".".
    if start.raw.is_empty() {
        return Err(FsError::workspace(Op::Find, start.raw, Failure::NotFound).into());
    }
    let mut key = start.path.clone();
    let mut printed = start.raw.to_owned();
    let mut kind = kind_checked(pool, start)?
        .ok_or_else(|| FsError::workspace(Op::Find, start.raw, Failure::NotFound))?
        .kind;
    let mut stack = Vec::new();
    loop {
        for _ in 0..expression.prints(&printed, kind) {
            emit(out, format!("{printed}\n").as_bytes())?;
        }
        if matches!(kind, EntryKind::Directory) && stack.len() < expression.max_depth as usize {
            let page = pool.page(&key, None)?;
            stack.push(Directory {
                key_len: key.len(),
                printed_len: printed.len(),
                entries: page.entries.into_iter(),
                cursor: page.next_cursor,
            });
        }
        loop {
            let Some(dir) = stack.last_mut() else {
                return Ok(());
            };
            key.truncate(dir.key_len);
            printed.truncate(dir.printed_len);
            if let Some(entry) = dir.entries.next() {
                if !key.is_empty() {
                    key.push('/');
                }
                key.push_str(&entry.name);
                if !printed.ends_with('/') {
                    printed.push('/');
                }
                printed.push_str(&entry.name);
                kind = entry.stat.kind;
                break;
            }
            if let Some(cursor) = dir.cursor.take() {
                let page = pool.page(&key, Some(&cursor))?;
                dir.entries = page.entries.into_iter();
                dir.cursor = page.next_cursor;
            } else {
                stack.pop();
            }
        }
    }
}

fn du<P: Pool>(pool: &P, paths: &[String], human: bool, out: &mut impl Write) -> Step {
    let pool = Counted::new(pool, Op::Du);
    let mut errors = PathErrors::default();
    for target in paths_or_root(Op::Du, paths)? {
        errors.record(du_total(&pool, &target, human, out))?;
    }
    errors.finish()
}

fn du_total<P: Pool>(
    pool: &Counted<'_, P>,
    target: &Target<'_>,
    human: bool,
    out: &mut impl Write,
) -> Step {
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
            "path: {}\nbytes: {}\nfiles: {files}\ndirectories: {directories}\n",
            shown(path),
            size(bytes, human)
        )
        .as_bytes(),
    )
}

fn df<P: Pool>(pool: &P, human: bool, out: &mut impl Write) -> Step {
    let usage = pool.usage();
    let unit = if human { "" } else { " bytes" };
    let bytes = |count| format!("{}{unit}", size(count, human));
    emit(
        out,
        format!(
            "used: {}\ncap: {}\nfiles: {} of {}\nmax file: {}\nheadroom: {}, set by {}\nbroker headroom: {}\n",
            bytes(usage.used_bytes),
            bytes(usage.max_bytes),
            usage.files,
            usage.max_files,
            bytes(usage.max_file_bytes),
            bytes(usage.headroom_bytes),
            limit_name(usage.limiting),
            bytes(usage.broker_headroom_bytes),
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
            op: Op::Put,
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
                    op: Op::Put,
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

/// A file `edit` has checked: open until its commit, and read whole.
struct Edit<'a, F> {
    path: &'a str,
    file: F,
    text: Vec<u8>,
    places: Places,
}

/// Reads the file at `target` and finds the text in it.
fn checked<'a, P: Pool>(
    pool: &Counted<'_, P>,
    target: &'a Target<'_>,
    needle: &Needle<'_>,
    all: bool,
) -> Result<Result<Edit<'a, P::File>, Unedited>, FsError> {
    let path = target.path.as_str();
    let (file, size) = open(pool, target)?;
    if size > pool.read_left() {
        return Err(FsError::EditTooLarge {
            budget: Budget::Read,
        });
    }
    let text = whole(pool, &file, path, size)?;
    let places = needle.places(&text, all);
    Ok(match places.count() {
        0 => Err(Unedited::NotFound {
            path: path.to_owned(),
            crlf: needle.spans_lines() && text.windows(2).any(|pair| pair == b"\r\n"),
        }),
        count if count > 1 && !all => Err(Unedited::Repeated {
            path: path.to_owned(),
            places,
        }),
        _ => Ok(Edit {
            path,
            file,
            text,
            places,
        }),
    })
}

fn edit<P: Pool>(
    pool: &Counted<'_, P>,
    targets: &[Target<'_>],
    replacement: &Replacement,
    all: bool,
    out: &mut impl Write,
) -> Step {
    let needle = Needle::new(replacement.old());
    let new = replacement.replacing();
    let (mut edits, mut files) = (Vec::with_capacity(targets.len()), Vec::new());
    let mut writing: u64 = 0;
    for target in targets {
        match checked(pool, target, &needle, all) {
            Ok(Ok(edit)) => {
                let kept = edit.text.len() as u64 - edit.places.count() * needle.len();
                // The commit counts the path against the same budget.
                writing += kept + edit.places.count() * new.len() as u64 + edit.path.len() as u64;
                edits.push(edit);
            }
            Ok(Err(unedited)) => files.push(unedited),
            Err(FsError::Workspace { path, failure, .. }) => {
                files.push(Unedited::Workspace { path, failure });
            }
            // A limit is the whole call's, so it is the only thing said.
            Err(error) => return Err(error.into()),
        }
    }
    if writing > WRITE_LIMIT {
        return Err(FsError::EditTooLarge {
            budget: Budget::Write,
        }
        .into());
    }
    if !files.is_empty() {
        return Err(FsError::Unedited { files }.into());
    }
    let mut said = String::new();
    for Edit {
        path,
        file,
        text,
        places,
    } in edits
    {
        let failed = |error| pool.failed(path, error);
        pool.call(path)?;
        // Dropped on a failure, a staged file is discarded.
        let staged = pool.pool.stage(path).map_err(failed)?;
        let mut written = 0;
        for chunk in needle.replaced(&text, new).chunks(CHUNK as usize) {
            pool.call(path)?;
            pool.pool
                .write_at(&staged, written, chunk)
                .map_err(failed)?;
            written += chunk.len() as u64;
        }
        pool.call(path)?;
        pool.pool
            .commit(staged, Expect::Unchanged(&file))
            .map_err(failed)?;
        said.push_str(&format!("{path}: replaced {}, {places}\n", places.count()));
    }
    emit(out, said.as_bytes())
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

fn rm<P: Pool>(
    pool: &Counted<'_, P>,
    target: &Target<'_>,
    recursive: bool,
    force: bool,
) -> Result<(), FsError> {
    let path = target.path.as_str();
    if path.is_empty() {
        return Err(FsError::RemoveRoot);
    }
    if !recursive {
        if target.dir {
            kind_checked(pool, target)?;
        }
        pool.call(path)?;
        return match pool.pool.remove(path) {
            Err(StorageError {
                failure: Failure::NotFound,
                ..
            }) if force => Ok(()),
            result => result.map_err(|error| pool.failed(path, error)),
        };
    }

    // remove_any accepts an absent entry. Check the operand before walking the tree.
    let entry = match found(pool, target) {
        Err(FsError::Workspace {
            failure: Failure::NotFound,
            ..
        }) if force => return Ok(()),
        result => result?,
    };
    // Record parents before children, then queue in reverse order.
    let mut paths = vec![path.to_owned()];
    let mut bytes = path.len() as u64;
    let mut pending = Vec::new();
    if matches!(entry.kind, EntryKind::Directory) {
        pending.push(path.to_owned());
    }
    while let Some(dir) = pending.pop() {
        pool.pages(&dir, |page| -> Result<(), FsError> {
            for entry in page.entries {
                let child = format!("{dir}/{}", entry.name);
                bytes += child.len() as u64;
                if bytes > WRITE_LIMIT {
                    return Err(FsError::RemovalTooLarge {
                        path: path.to_owned(),
                    });
                }
                if matches!(entry.stat.kind, EntryKind::Directory) {
                    pending.push(child.clone());
                }
                paths.push(child);
            }
            Ok(())
        })?;
    }
    pool.queue_removals(path, paths)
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
