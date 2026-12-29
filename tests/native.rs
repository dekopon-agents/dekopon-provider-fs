//! Every command over an in-memory pool behind `Pool`, as the provider runs over the workspace.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::Cursor;
use std::process::{Command, Stdio};

use dekopon_fs_provider::{
    Against, CHUNK, FsError, FsProvider, Pool, READ_LIMIT, ReadInput, Replacement, Slice,
    WRITE_LIMIT, WriteInput, read, write,
};
use dekopon_provider_sdk::CommandRunOutcome;
use dekopon_provider_sdk::provider::workspace::{
    DirEntry, EntryKind, EntryStat, Expect, Failure, Listing, Op as WorkspaceOp, PoolUsage,
    QuotaLimit, QuotaRefusal, StorageError,
};
use dekopon_provider_sdk::provider::{self, Failure as _};

const PAGE: usize = 2;
const MTIME: u64 = 1_765_708_200_000; // 2025-12-14T10:30:00Z

#[derive(Clone, Debug, Eq, PartialEq)]
enum Node {
    File(Vec<u8>),
    Dir,
}

/// A pool with the host's path rules, two-entry list pages, commits that land together when the
/// command succeeds, an optional `pool-bytes` cap, and an optional path whose commit is refused.
struct Tree {
    nodes: RefCell<BTreeMap<String, Node>>,
    cap: Option<u64>,
    refuses: Option<&'static str>,
    opened: Cell<usize>,
    stats: Cell<usize>,
    lists: Cell<usize>,
    removals: RefCell<Vec<String>>,
    max_call_bytes: u64,
    queue: RefCell<Vec<Commit>>,
}

/// A queued commit, and for `Expect::Unchanged` the file it was given.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Commit {
    path: String,
    bytes: Vec<u8>,
    unchanged: Option<Opened>,
}

/// An open file; `id` counts the opens, and `read` the bytes read through it.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Opened {
    id: usize,
    bytes: Vec<u8>,
    read: Cell<usize>,
}

struct Staged {
    path: String,
    bytes: RefCell<Vec<u8>>,
}

fn failed(path: &str, failure: Failure) -> StorageError {
    StorageError {
        path: format!("/{path}"),
        failure,
    }
}

impl Tree {
    fn new(entries: &[(&str, Option<&[u8]>)]) -> Self {
        let nodes = entries
            .iter()
            .map(|(path, bytes)| {
                (
                    (*path).to_owned(),
                    bytes.map_or(Node::Dir, |bytes| Node::File(bytes.to_vec())),
                )
            })
            .collect();
        Self {
            nodes: RefCell::new(nodes),
            cap: None,
            refuses: None,
            opened: Cell::new(0),
            stats: Cell::new(0),
            lists: Cell::new(0),
            removals: RefCell::new(Vec::new()),
            max_call_bytes: WRITE_LIMIT,
            queue: RefCell::new(Vec::new()),
        }
    }

    fn fixture() -> Self {
        Self::new(&[
            ("notes.md", Some(b"one\ntwo\nthree")),
            ("scripts", None),
            ("scripts/stats.py", Some(b"print(1)\n")),
            ("scripts/lib", None),
            ("scripts/lib/a.py", Some(b"a = 1\n")),
            ("scripts/lib/b.py", Some(b"b = 22\n")),
            ("scripts/empty", None),
        ])
    }

    fn capped(mut self, cap: u64) -> Self {
        self.cap = Some(cap);
        self
    }

    /// Ends an invocation as the host does: its commits land if it succeeded, else none does.
    fn finish<T>(&self, result: Result<T, FsError>) -> Result<T, FsError> {
        let removals = self.removals.take();
        if result.is_ok() && !removals.is_empty() {
            let before = self.nodes.borrow().clone();
            for path in removals {
                if let Err(error) = self.remove(&path)
                    && !matches!(error.failure, Failure::NotFound)
                {
                    self.nodes.replace(before);
                    return Err(FsError::Workspace {
                        op: dekopon_fs_provider::Op::Rm,
                        path,
                        failure: error.failure,
                    });
                }
            }
        }
        for commit in self.queue.take() {
            if result.is_ok() {
                self.nodes
                    .borrow_mut()
                    .insert(commit.path, Node::File(commit.bytes));
            }
        }
        result
    }

    fn key(path: &str) -> Result<String, StorageError> {
        let trimmed = path.trim_start_matches('/').trim_end_matches('/');
        if !trimmed.is_empty()
            && trimmed
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(failed(path, Failure::InvalidPath));
        }
        Ok(trimmed.to_owned())
    }

    fn node(&self, key: &str) -> Option<Node> {
        if key.is_empty() {
            return Some(Node::Dir);
        }
        self.nodes.borrow().get(key).cloned()
    }

    fn parent_is_dir(&self, key: &str) -> Result<(), StorageError> {
        let parent = key.rsplit_once('/').map_or("", |(parent, _)| parent);
        match self.node(parent) {
            Some(Node::Dir) => Ok(()),
            Some(Node::File(_)) => Err(failed(key, Failure::NotADirectory)),
            None => Err(failed(key, Failure::NotFound)),
        }
    }

    fn children(&self, key: &str, cursor: Option<&str>) -> Vec<(String, Node)> {
        let prefix = if key.is_empty() {
            String::new()
        } else {
            format!("{key}/")
        };
        self.nodes
            .borrow()
            .range(format!("{prefix}{}", cursor.unwrap_or(""))..)
            .take_while(|(path, _)| path.starts_with(&prefix))
            .filter_map(|(path, node)| {
                let name = path.strip_prefix(&prefix)?;
                (Some(name) != cursor && !name.is_empty() && !name.contains('/'))
                    .then(|| (name.to_owned(), node.clone()))
            })
            .take(PAGE + 1)
            .collect()
    }

    fn used(&self) -> u64 {
        self.nodes
            .borrow()
            .values()
            .map(|node| match node {
                Node::File(bytes) => bytes.len() as u64,
                Node::Dir => 0,
            })
            .sum()
    }

    fn file(&self, path: &str) -> Option<Vec<u8>> {
        match self.node(path) {
            Some(Node::File(bytes)) => Some(bytes),
            _ => None,
        }
    }
}

fn stat_of(node: &Node) -> EntryStat {
    match node {
        Node::File(bytes) => EntryStat {
            kind: EntryKind::File,
            size: bytes.len() as u64,
            modified_ms: MTIME,
        },
        Node::Dir => EntryStat {
            kind: EntryKind::Directory,
            size: 0,
            modified_ms: MTIME,
        },
    }
}

impl Pool for Tree {
    type File = Opened;
    type Staged = Staged;

    fn open(&self, path: &str) -> Result<Opened, StorageError> {
        match self.node(&Self::key(path)?) {
            Some(Node::File(bytes)) => {
                self.opened.set(self.opened.get() + 1);
                Ok(Opened {
                    id: self.opened.get(),
                    bytes,
                    read: Cell::new(0),
                })
            }
            Some(Node::Dir) => Err(failed(path, Failure::IsADirectory)),
            None => Err(failed(path, Failure::NotFound)),
        }
    }
    fn file_stat(&self, file: &Opened) -> Result<EntryStat, StorageError> {
        Ok(stat_of(&Node::File(file.bytes.clone())))
    }
    fn read_at(&self, file: &Opened, offset: u64, max: u32) -> Result<Vec<u8>, StorageError> {
        // The host caps every read at 256 KiB.
        let start = usize::try_from(offset).unwrap().min(file.bytes.len());
        let end = (start + max.min(CHUNK) as usize).min(file.bytes.len());
        file.read.set(file.read.get() + end - start);
        Ok(file.bytes[start..end].to_vec())
    }
    fn stat(&self, path: &str) -> Result<Option<EntryStat>, StorageError> {
        self.stats.set(self.stats.get() + 1);
        Ok(self.node(&Self::key(path)?).as_ref().map(stat_of))
    }
    fn list(&self, dir: &str, cursor: Option<&str>) -> Result<Listing, StorageError> {
        self.lists.set(self.lists.get() + 1);
        let key = Self::key(dir)?;
        match self.node(&key) {
            Some(Node::Dir) => {}
            Some(Node::File(_)) => return Err(failed(dir, Failure::NotADirectory)),
            None => return Err(failed(dir, Failure::NotFound)),
        }
        let mut entries: Vec<DirEntry> = self
            .children(&key, cursor)
            .into_iter()
            .map(|(name, node)| DirEntry {
                name,
                stat: stat_of(&node),
            })
            .collect();
        let next_cursor = (entries.len() > PAGE).then(|| {
            entries.truncate(PAGE);
            entries[PAGE - 1].name.clone()
        });
        Ok(Listing {
            entries,
            next_cursor,
        })
    }
    fn stage(&self, path: &str) -> Result<Staged, StorageError> {
        let key = Self::key(path)?;
        if let Some(Node::Dir) = self.node(&key) {
            return Err(failed(path, Failure::IsADirectory));
        }
        self.parent_is_dir(&key)?;
        Ok(Staged {
            path: key,
            bytes: RefCell::new(Vec::new()),
        })
    }
    fn write_at(&self, file: &Staged, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        // A staged file counts beside the committed one it replaces.
        let staged = file.bytes.borrow().len() as u64;
        if let Some(cap) = self.cap {
            let used = self.used() + staged;
            if used + bytes.len() as u64 > cap {
                return Err(StorageError {
                    path: format!("/{}", file.path),
                    failure: Failure::QuotaExceeded(QuotaRefusal {
                        limit: QuotaLimit::PoolBytes,
                        used,
                        cap,
                        requested: bytes.len() as u64,
                    }),
                });
            }
        }
        let mut staged = file.bytes.borrow_mut();
        let offset = usize::try_from(offset).unwrap();
        let length = staged.len().max(offset + bytes.len());
        staged.resize(length, 0);
        staged[offset..offset + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }
    fn commit(&self, file: Staged, expect: Expect<&Opened>) -> Result<(), StorageError> {
        if self.refuses == Some(file.path.as_str()) {
            return Err(failed(&file.path, Failure::Changed));
        }
        self.queue.borrow_mut().push(Commit {
            path: file.path,
            bytes: file.bytes.into_inner(),
            unchanged: match expect {
                Expect::Any => None,
                Expect::Unchanged(opened) => Some(opened.clone()),
                Expect::Absent => panic!("no fs command expects an absent file"),
            },
        });
        Ok(())
    }
    fn discard(&self, _file: Staged) {}
    fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        let key = Self::key(path)?;
        if self.node(&key).is_some() {
            return Err(failed(path, Failure::AlreadyExists));
        }
        self.parent_is_dir(&key)?;
        self.nodes.borrow_mut().insert(key, Node::Dir);
        Ok(())
    }
    fn remove(&self, path: &str) -> Result<(), StorageError> {
        let key = Self::key(path)?;
        match self.node(&key) {
            None => return Err(failed(path, Failure::NotFound)),
            Some(Node::Dir) if !self.children(&key, None).is_empty() => {
                return Err(failed(path, Failure::NotEmpty));
            }
            Some(_) if key.is_empty() => return Err(failed(path, Failure::InvalidPath)),
            Some(_) => {}
        }
        self.nodes.borrow_mut().remove(&key);
        Ok(())
    }
    fn queue(&self, ops: &[WorkspaceOp]) -> Result<(), StorageError> {
        let mut bytes = 0;
        for op in ops {
            let WorkspaceOp::RemoveAny(path) = op else {
                panic!("expected a removal")
            };
            bytes += path.len() as u64;
            assert!(bytes <= self.max_call_bytes);
            self.removals.borrow_mut().push(path.clone());
        }
        Ok(())
    }
    fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        let (from_key, to_key) = (Self::key(from)?, Self::key(to)?);
        let Some(source) = self.node(&from_key) else {
            return Err(failed(from, Failure::NotFound));
        };
        match (self.node(&to_key), &source) {
            (Some(Node::Dir), Node::File(_)) => return Err(failed(to, Failure::IsADirectory)),
            (Some(Node::File(_)), Node::Dir) => return Err(failed(to, Failure::NotADirectory)),
            (Some(Node::Dir), Node::Dir) if !self.children(&to_key, None).is_empty() => {
                return Err(failed(to, Failure::NotEmpty));
            }
            _ => {}
        }
        self.parent_is_dir(&to_key)?;
        let mut nodes = self.nodes.borrow_mut();
        let moved: Vec<(String, Node)> = nodes
            .iter()
            .filter(|(path, _)| **path == from_key || path.starts_with(&format!("{from_key}/")))
            .map(|(path, node)| (path.clone(), node.clone()))
            .collect();
        for (path, node) in moved {
            nodes.remove(&path);
            nodes.insert(format!("{to_key}{}", &path[from_key.len()..]), node);
        }
        Ok(())
    }
    fn usage(&self) -> PoolUsage {
        let cap = self.cap.unwrap_or(250 * 1024 * 1024);
        let used = self.used();
        PoolUsage {
            used_bytes: used,
            max_bytes: cap,
            files: self.nodes.borrow().len() as u64,
            max_files: 100_000,
            max_file_bytes: 100 * 1024 * 1024,
            broker_headroom_bytes: 40 * 1024 * 1024 * 1024,
            headroom_bytes: cap - used,
            max_call_bytes: self.max_call_bytes,
            limiting: QuotaLimit::PoolBytes,
        }
    }
}

fn run(pool: &Tree, input: ReadInput) -> Result<Vec<u8>, FsError> {
    let mut out = Vec::new();
    read(pool, &input, None::<Cursor<Vec<u8>>>, &mut out).map(|()| out)
}

fn text(pool: &Tree, input: ReadInput) -> String {
    String::from_utf8(run(pool, input).expect("read succeeds")).unwrap()
}

/// What a read command prints, from the words the agent types after `fs`.
fn typed(pool: &Tree, words: &[&str]) -> String {
    text(pool, read_input(words))
}

fn read_input(words: &[&str]) -> ReadInput {
    let argv: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    match provider::command::<FsProvider>(&argv, false) {
        CommandRunOutcome::Proposed { input, .. } => serde_json::from_value(input).unwrap(),
        other => panic!("{words:?}: {other:?}"),
    }
}

fn assert_read(pool: &Tree, words: &[&str], stdout: &str, status: u8, stderr: &str) {
    let mut out = Vec::new();
    let result = read(pool, &read_input(words), None::<&[u8]>, &mut out);
    let (exit, said) = result.map_or_else(
        |error| (error.code().status().get(), error.to_string()),
        |()| (0, String::new()),
    );
    assert_eq!(String::from_utf8(out).unwrap(), stdout, "{words:?}");
    assert_eq!((exit, said.as_str()), (status, stderr), "{words:?}");
}

fn cat(path: &str, slice: Option<Slice>) -> ReadInput {
    ReadInput::Cat {
        path: path.to_owned(),
        slice,
    }
}

fn lines(from: u64, to: Option<u64>) -> Option<Slice> {
    Some(Slice::Lines { from, to })
}

fn bytes(offset: u64, limit: Option<u64>) -> Option<Slice> {
    Some(Slice::Bytes { offset, limit })
}

fn put(pool: &Tree, path: &str, stdin: &[u8]) -> Result<(), FsError> {
    let input = WriteInput::Put {
        path: path.to_owned(),
    };
    let mut out = Vec::new();
    let result = write(pool, &input, Some(Cursor::new(stdin.to_vec())), &mut out);
    assert!(out.is_empty());
    assert!(
        pool.queue
            .borrow()
            .iter()
            .all(|commit| commit.unchanged.is_none()),
        "fs put replaces whatever is at the path"
    );
    pool.finish(result)
}

fn changed(pool: &Tree, input: WriteInput) -> Result<(), FsError> {
    let mut out = Vec::new();
    let result = write(pool, &input, None::<Cursor<Vec<u8>>>, &mut out);
    assert!(out.is_empty());
    pool.finish(result)
}

/// `fs edit`: what it printed, or its error and proof that no file changed.
fn edit(pool: &Tree, paths: &[&str], old: &str, new: &str, all: bool) -> Result<String, FsError> {
    let before = pool.nodes.borrow().clone();
    let input = WriteInput::Edit {
        paths: paths.iter().map(|path| (*path).to_owned()).collect(),
        replacement: Replacement::new(old.to_owned(), new.to_owned()).unwrap(),
        all,
    };
    let mut out = Vec::new();
    let result = write(pool, &input, None::<Cursor<Vec<u8>>>, &mut out);
    let result = pool.finish(result);
    if result.is_err() {
        assert!(out.is_empty(), "a refused edit prints nothing");
        assert_eq!(*pool.nodes.borrow(), before);
    }
    result.map(|()| String::from_utf8(out).unwrap())
}

/// What a refused `fs edit` says; it exits 1.
fn unedited(pool: &Tree, paths: &[&str], old: &str, new: &str) -> String {
    let error = edit(pool, paths, old, new, false).unwrap_err();
    assert_eq!(error.code().status().get(), 1);
    error.to_string()
}

/// `sed -n 'FROM,TOp'`, for comparison.
fn sed(data: &[u8], from: u64, to: Option<u64>) -> Vec<u8> {
    let last = to.map(|to| to.max(from));
    let mut out = Vec::new();
    for (index, line) in data.split_inclusive(|byte| *byte == b'\n').enumerate() {
        let number = index as u64 + 1;
        if number >= from && last.is_none_or(|last| number <= last) {
            out.extend_from_slice(line);
        }
    }
    out
}

#[test]
fn cat_prints_a_whole_file_and_byte_slices() {
    let pool = Tree::fixture();
    assert_eq!(text(&pool, cat("notes.md", None)), "one\ntwo\nthree");
    assert_eq!(text(&pool, cat("/notes.md", bytes(4, Some(3)))), "two");
    assert_eq!(text(&pool, cat("./notes.md", bytes(8, None))), "three");
    assert_eq!(text(&pool, cat("notes.md", bytes(0, Some(0)))), "");
    // A range past the end prints what there is; an offset past the end prints nothing.
    assert_eq!(text(&pool, cat("notes.md", bytes(10, Some(100)))), "ree");
    assert_eq!(text(&pool, cat("notes.md", bytes(99, Some(5)))), "");
    assert_eq!(text(&pool, cat("./scripts/./stats.py", None)), "print(1)\n");
}

#[test]
fn cat_lines_count_as_sed_does() {
    let pool = Tree::fixture();
    // The last line has no newline and is still line 3, printed without one.
    assert_eq!(text(&pool, cat("notes.md", lines(3, Some(3)))), "three");
    assert_eq!(
        text(&pool, cat("notes.md", lines(2, Some(3)))),
        "two\nthree"
    );
    assert_eq!(text(&pool, cat("notes.md", lines(1, Some(1)))), "one\n");
    assert_eq!(text(&pool, cat("notes.md", lines(2, None))), "two\nthree");
    // Past the end: what there is, then nothing.
    assert_eq!(text(&pool, cat("notes.md", lines(3, Some(9)))), "three");
    assert_eq!(text(&pool, cat("notes.md", lines(4, Some(9)))), "");
    // TO before FROM prints line FROM alone, as sed does.
    assert_eq!(text(&pool, cat("notes.md", lines(2, Some(1)))), "two\n");
    let empty = Tree::new(&[("empty", Some(b""))]);
    assert_eq!(text(&empty, cat("empty", lines(1, None))), "");
}

#[test]
fn cat_lines_match_sed_across_host_reads() {
    // Lines of every length straddle the 256 KiB read boundaries.
    let mut data = Vec::new();
    let mut length = 0;
    while data.len() < 3 * CHUNK as usize + 1000 {
        data.extend(std::iter::repeat_n(b'x', length % 9000));
        data.push(b'\n');
        length += 977;
    }
    data.extend_from_slice(b"tail without newline");
    let total = data.split_inclusive(|byte| *byte == b'\n').count() as u64;
    let pool = Tree::new(&[("big.txt", Some(&data))]);
    for (from, to) in [
        (1, None),
        (1, Some(1)),
        (30, Some(70)),
        (total - 1, Some(total + 5)),
        (total, None),
        (total + 1, None),
        (57, Some(3)),
    ] {
        assert_eq!(
            run(&pool, cat("big.txt", lines(from, to))).unwrap(),
            sed(&data, from, to),
            "{from}:{to:?}"
        );
    }
    assert_eq!(run(&pool, cat("big.txt", None)).unwrap(), data);
    let at = CHUNK as u64 - 5;
    assert_eq!(
        run(&pool, cat("big.txt", bytes(at, Some(CHUNK as u64 + 10)))).unwrap(),
        data[at as usize..at as usize + CHUNK as usize + 10]
    );
}

#[test]
fn cat_refuses_a_range_past_the_read_budget_naming_the_slice_to_use() {
    let data = vec![b'a'; READ_LIMIT as usize + 1];
    let pool = Tree::new(&[("huge.bin", Some(&data))]);
    let error = run(&pool, cat("huge.bin", None)).unwrap_err();
    assert_eq!(error.code().as_str(), "limit");
    let message = error.to_string();
    assert!(message.contains("'huge.bin'"), "{message}");
    assert!(message.contains("16 MiB"), "{message}");
    assert!(message.contains("--offset"), "{message}");
    // A slice inside the budget reads.
    assert_eq!(
        run(&pool, cat("huge.bin", bytes(READ_LIMIT - 4, Some(8))))
            .unwrap()
            .len(),
        5
    );
    // --lines reads until the budget, then names the byte to read on from, which a fresh
    // invocation reaches without reading the first 16 MiB again.
    let error = run(&pool, cat("huge.bin", lines(1, None))).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "fs cat: 'huge.bin': stopped at byte {READ_LIMIT}, in line 1, at the {READ_LIMIT} bytes (16 MiB) one fs cat may read; read on from there with --offset {READ_LIMIT} --limit N"
        )
    );
    assert_eq!(
        run(&pool, cat("huge.bin", bytes(READ_LIMIT, Some(10)))).unwrap(),
        b"a"
    );
}

#[test]
fn errors_name_the_path_and_the_workspace_failure() {
    let pool = Tree::fixture();
    let missing = run(&pool, cat("nope.txt", None)).unwrap_err();
    assert_eq!(
        missing.to_string(),
        "fs cat: 'nope.txt': not-found: no such file or directory"
    );
    assert_eq!(missing.code().status().get(), 1);
    assert_eq!(missing.code().as_str(), "workspace");
    let directory = run(&pool, cat("scripts", None)).unwrap_err();
    assert_eq!(directory.to_string(), "fs cat: 'scripts': is-a-directory");
    let above = run(&pool, cat("../etc/passwd", None)).unwrap_err();
    assert_eq!(
        above.to_string(),
        "fs cat: '../etc/passwd': the path has a .. component, which fs refuses"
    );
    let ls = run(
        &pool,
        ReadInput::Ls {
            path: Some("gone".into()),
            long: false,
            human: false,
            directory: false,
        },
    )
    .unwrap_err();
    assert_eq!(
        ls.to_string(),
        "fs ls: 'gone': not-found: no such file or directory"
    );
}

#[test]
fn put_saves_stdin_and_cat_reads_it_back() {
    let pool = Tree::fixture();
    let data: Vec<u8> = (0..3 * CHUNK + 17)
        .map(|index| (index % 251) as u8)
        .collect();
    put(&pool, "scripts/data.bin", &data).unwrap();
    assert_eq!(pool.file("scripts/data.bin").unwrap(), data);
    assert_eq!(run(&pool, cat("scripts/data.bin", None)).unwrap(), data);
    put(&pool, "notes.md", b"new\n").unwrap();
    assert_eq!(text(&pool, cat("notes.md", None)), "new\n");
}

/// A reader that fails, as stdin lost on the way in can.
struct Broken;

impl std::io::Read for Broken {
    fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset",
        ))
    }
}

#[test]
fn put_never_replaces_a_file_with_empty_or_failed_stdin() {
    let pool = Tree::fixture();
    // The broker can hand lost stdin to the guest as end of input, so empty is refused.
    let empty = put(&pool, "notes.md", b"").unwrap_err();
    assert_eq!(empty.code().as_str(), "stdin");
    assert_eq!(empty.code().status().get(), 1);
    assert_eq!(
        empty.to_string(),
        "fs put: 'notes.md': stdin was empty, so nothing was written; fs put never saves an empty file"
    );
    assert_eq!(pool.file("notes.md").unwrap(), b"one\ntwo\nthree");
    put(&pool, "fresh.txt", b"").unwrap_err();
    assert!(pool.node("fresh.txt").is_none());
    let broken = write(
        &pool,
        &WriteInput::Put {
            path: "notes.md".into(),
        },
        Some(Broken),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert_eq!(broken.code().as_str(), "stdin");
    assert_eq!(
        broken.to_string(),
        "fs put: 'notes.md': reading stdin failed: connection reset; nothing was written"
    );
    assert_eq!(pool.file("notes.md").unwrap(), b"one\ntwo\nthree");
}

#[test]
fn a_path_spelled_as_a_directory_must_be_one() {
    let pool = Tree::fixture();
    put(&pool, "draft", b"draft\n").unwrap();
    put(&pool, "archive", b"archive\n").unwrap();
    let mv = |from: &str, to: &str| {
        changed(
            &pool,
            WriteInput::Mv {
                from: from.into(),
                to: to.into(),
            },
        )
    };
    let rm = |path: &str| changed(&pool, remove(path, false, false));
    // A file named with a trailing / or /. is refused before anything changes.
    for (result, said) in [
        (
            mv("draft", "archive/"),
            "fs mv: 'archive/': not-a-directory",
        ),
        (
            mv("draft", "archive/."),
            "fs mv: 'archive/.': not-a-directory",
        ),
        (mv("draft/", "archive"), "fs mv: 'draft/': not-a-directory"),
        (
            mv("draft", "absent/"),
            "fs mv: 'absent/': not-found: no such file or directory",
        ),
        (rm("archive/"), "fs rm: 'archive/': not-a-directory"),
        (rm("archive/."), "fs rm: 'archive/.': not-a-directory"),
        (
            put(&pool, "archive/", b"x"),
            "fs put: 'archive/': names a directory; fs put saves a file, so name one, as in dir/name; nothing was written",
        ),
        (
            put(&pool, "scripts/.", b"x"),
            "fs put: 'scripts/.': names a directory; fs put saves a file, so name one, as in dir/name; nothing was written",
        ),
    ] {
        assert_eq!(result.unwrap_err().to_string(), said);
    }
    assert_eq!(pool.file("draft").unwrap(), b"draft\n");
    assert_eq!(pool.file("archive").unwrap(), b"archive\n");
    assert!(pool.node("absent").is_none());
    let read = |input| run(&pool, input).unwrap_err().to_string();
    assert_eq!(
        read(cat("archive/", None)),
        "fs cat: 'archive/': not-a-directory"
    );
    assert_eq!(
        read(ReadInput::Stat {
            path: "archive/".into()
        }),
        "fs stat: 'archive/': not-a-directory"
    );
    assert_eq!(
        read(ReadInput::Ls {
            path: Some("archive/.".into()),
            long: false,
            human: false,
            directory: false,
        }),
        "fs ls: 'archive/.': not-a-directory"
    );
    // Without the slash a file is still replaced, and with it a directory still answers.
    mv("draft", "archive").unwrap();
    assert_eq!(pool.file("archive").unwrap(), b"draft\n");
    mv("archive", "scripts/").unwrap();
    assert_eq!(pool.file("scripts/archive").unwrap(), b"draft\n");
    mv("scripts/lib/", "lib/").unwrap();
    assert_eq!(pool.file("lib/a.py").unwrap(), b"a = 1\n");
    assert_eq!(
        read(cat("scripts/", None)),
        "fs cat: 'scripts': is-a-directory"
    );
    rm("scripts/empty/").unwrap();
    assert!(pool.node("scripts/empty").is_none());
}

#[test]
fn a_dot_dot_component_is_refused_before_anything_changes() {
    let pool = Tree::new(&[
        ("archive", Some(b"archive\n")),
        ("folder", None),
        ("folder/a", Some(b"folder a\n")),
        ("a", Some(b"root a\n")),
        ("b", Some(b"root b\n")),
        ("c", Some(b"root c\n")),
        ("d", Some(b"root d\n")),
        ("notes", None),
        ("notes/x", Some(b"x\n")),
    ]);
    let before = pool.nodes.borrow().clone();
    let mv = |from: &str, to: &str| {
        changed(
            &pool,
            WriteInput::Mv {
                from: from.into(),
                to: to.into(),
            },
        )
    };
    // Collapsed first, `archive/..` would be the root while `archive` is a file.
    for (result, said) in [
        (mv("folder/a", "archive/.."), "fs mv: 'archive/..'"),
        (mv("archive/../d", "e"), "fs mv: 'archive/../d'"),
        (
            changed(&pool, remove("archive/../b", false, false)),
            "fs rm: 'archive/../b'",
        ),
        (
            put(&pool, "archive/../c", b"new c\n"),
            "fs put: 'archive/../c'",
        ),
        (
            run(&pool, cat("./notes/../notes/x", None)).map(drop),
            "fs cat: './notes/../notes/x'",
        ),
    ] {
        let error = result.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("{said}: the path has a .. component, which fs refuses")
        );
        assert_eq!(error.code().as_str(), "path");
    }
    assert_eq!(*pool.nodes.borrow(), before);
}

#[test]
fn put_refusals_keep_the_old_file() {
    let pool = Tree::fixture();
    let no_stdin = changed(
        &pool,
        WriteInput::Put {
            path: "notes.md".into(),
        },
    )
    .unwrap_err();
    assert_eq!(no_stdin.code().as_str(), "stdin");
    assert!(no_stdin.to_string().contains("'notes.md'"), "{no_stdin}");
    let parent = put(&pool, "reports/today.md", b"x").unwrap_err();
    assert_eq!(
        parent.to_string(),
        "fs put: 'reports/today.md': not-found: no such file or directory (its directory must exist; make it with fs mkdir -p); nothing was written"
    );
    let directory = put(&pool, "scripts", b"x").unwrap_err();
    assert!(
        directory.to_string().contains("'scripts': is-a-directory"),
        "{directory}"
    );
    let too_long = put(&pool, "notes.md", &vec![b'z'; WRITE_LIMIT as usize + 1]).unwrap_err();
    assert_eq!(too_long.code().as_str(), "limit");
    assert!(too_long.to_string().contains("16 MiB"), "{too_long}");
    assert_eq!(pool.file("notes.md").unwrap(), b"one\ntwo\nthree");
}

#[test]
fn a_quota_refusal_names_the_limit_and_reads_keep_answering() {
    let pool = Tree::fixture().capped(64);
    let used = pool.used();
    let error = put(&pool, "notes.md", &[b'q'; 100]).unwrap_err();
    assert_eq!(error.code().as_str(), "quota-exceeded");
    assert_eq!(error.code().status().get(), 1);
    assert_eq!(
        error.to_string(),
        format!(
            "fs put: 'notes.md': quota-exceeded: the pool-bytes limit refused it (used {used}, cap 64, requested 100 bytes); nothing was written"
        )
    );
    assert_eq!(pool.file("notes.md").unwrap(), b"one\ntwo\nthree");
    assert_eq!(text(&pool, cat("notes.md", lines(2, Some(2)))), "two\n");
    put(&pool, "small.txt", b"ok").unwrap();
    assert_eq!(text(&pool, cat("small.txt", None)), "ok");
}

#[test]
fn mv_replaces_an_existing_file_and_moves_into_a_directory() {
    let pool = Tree::fixture();
    put(&pool, "draft.md", b"draft\n").unwrap();
    changed(
        &pool,
        WriteInput::Mv {
            from: "draft.md".into(),
            to: "notes.md".into(),
        },
    )
    .unwrap();
    assert_eq!(pool.file("notes.md").unwrap(), b"draft\n");
    assert!(pool.file("draft.md").is_none());
    changed(
        &pool,
        WriteInput::Mv {
            from: "notes.md".into(),
            to: "scripts/".into(),
        },
    )
    .unwrap();
    assert_eq!(pool.file("scripts/notes.md").unwrap(), b"draft\n");
    changed(
        &pool,
        WriteInput::Mv {
            from: "scripts/lib".into(),
            to: "lib".into(),
        },
    )
    .unwrap();
    assert_eq!(pool.file("lib/a.py").unwrap(), b"a = 1\n");
    let missing = changed(
        &pool,
        WriteInput::Mv {
            from: "nope".into(),
            to: "elsewhere".into(),
        },
    )
    .unwrap_err();
    assert_eq!(
        missing.to_string(),
        "fs mv: 'nope': not-found: no such file or directory"
    );
    let above = changed(
        &pool,
        WriteInput::Mv {
            from: "../a".into(),
            to: "../b".into(),
        },
    )
    .unwrap_err();
    assert_eq!(
        above.to_string(),
        "fs mv: '../a', '../b': the paths have a .. component, which fs refuses"
    );
    changed(
        &pool,
        WriteInput::Mkdir {
            path: "dest/lib".into(),
            parents: true,
        },
    )
    .unwrap();
    put(&pool, "dest/lib/kept.py", b"kept\n").unwrap();
    let occupied = changed(
        &pool,
        WriteInput::Mv {
            from: "lib".into(),
            to: "dest".into(),
        },
    )
    .unwrap_err();
    assert_eq!(
        occupied.to_string(),
        "fs mv: 'dest/lib': not-empty: a directory with entries is in the way; fs mv replaces only an empty one"
    );
}

fn remove(path: &str, recursive: bool, force: bool) -> WriteInput {
    WriteInput::Rm {
        path: path.into(),
        recursive,
        force,
    }
}

#[test]
fn rm_recursive_queues_the_whole_tree_and_leaves_its_neighbor() {
    let mut pool = Tree::new(&[
        ("repo", None),
        ("repo/.git", None),
        ("repo/.git/refs", None),
        ("repo/.git/refs/main", Some(b"main")),
        ("repo/.ignore", Some(b"ignored")),
        ("repo/empty", None),
        ("repo2", None),
        ("repo2/file", Some(b"kept")),
    ]);
    pool.max_call_bytes = 24; // Several batches, all pending until success.
    let before = pool.nodes.borrow().clone();
    let input = remove("./repo/", true, false);
    let queued = write(&pool, &input, None::<&[u8]>, &mut Vec::new());
    assert_eq!(*pool.nodes.borrow(), before);
    pool.finish(queued).unwrap();
    assert_eq!(pool.nodes.borrow().len(), 2);
    assert_eq!(pool.node("repo2"), Some(Node::Dir));
    assert_eq!(pool.file("repo2/file").unwrap(), b"kept");
    changed(&pool, remove("repo2/file", true, false)).unwrap();
    assert!(pool.node("repo2/file").is_none());
}

#[test]
fn rm_recursive_refuses_an_unlisted_child_without_removing_anything() {
    let pool = Tree::fixture();
    let input = remove("scripts", true, true);
    let queued = write(&pool, &input, None::<&[u8]>, &mut Vec::new());
    pool.nodes
        .borrow_mut()
        .insert("scripts/new".into(), Node::File(vec![1]));
    let before = pool.nodes.borrow().clone();
    assert!(matches!(
        pool.finish(queued),
        Err(FsError::Workspace {
            failure: Failure::NotEmpty,
            ..
        })
    ));
    assert_eq!(*pool.nodes.borrow(), before);
}

#[test]
fn rm_force_ignores_only_missing_paths_and_never_reads_the_root() {
    let pool = Tree::fixture();
    let before = pool.nodes.borrow().clone();
    for recursive in [false, true] {
        for path in [".", "/", "./"] {
            let error = changed(&pool, remove(path, recursive, true)).unwrap_err();
            assert_eq!(
                error.to_string(),
                "fs rm: cannot remove the workspace root; name what is in it instead"
            );
        }
    }
    let error = changed(&pool, remove("scripts/../notes.md", true, true)).unwrap_err();
    assert!(error.to_string().contains(".. component"));
    assert_eq!((pool.stats.get(), pool.lists.get()), (0, 0));
    for recursive in [false, true] {
        let error = changed(&pool, remove("missing", recursive, false)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "fs rm: 'missing': not-found: no such file or directory"
        );
        changed(&pool, remove("missing", recursive, true)).unwrap();
        let error = changed(&pool, remove("notes.md/", recursive, true)).unwrap_err();
        assert!(error.to_string().contains("not-a-directory"));
    }
    assert!(
        changed(&pool, remove("scripts", false, true))
            .unwrap_err()
            .to_string()
            .contains("not-empty")
    );
    assert_eq!(*pool.nodes.borrow(), before);
}

#[test]
fn rm_recursive_stops_at_the_call_and_path_limits_without_removing_anything() {
    let mut pool = Tree::new(&[("repo", None), ("repo/file", Some(b"keep"))]);
    for index in 0..2728 {
        let dir = format!("repo/d{index}");
        pool.nodes.borrow_mut().insert(dir.clone(), Node::Dir);
        pool.nodes
            .borrow_mut()
            .insert(format!("{dir}/f"), Node::File(vec![1]));
    }
    // 1 stat + 1365 pages + 2728 subdirectories + 1 usage leaves one call for the queue.
    let before = pool.nodes.borrow().clone();
    pool.max_call_bytes = 32 * 1024;
    let error = changed(&pool, remove("repo", true, true)).unwrap_err();
    assert_eq!(
        error.to_string(),
        "fs rm: 'repo': this would take more than the 4096 workspace calls one fs command may make; nothing was removed; remove its subfolders first"
    );
    assert_eq!(*pool.nodes.borrow(), before);
    pool.max_call_bytes = WRITE_LIMIT;
    changed(&pool, remove("repo", true, false)).unwrap();
    assert!(pool.nodes.borrow().is_empty());

    // 3128 bytes for the directory, 5353 paths of 3133 bytes and 3139 bytes left.
    let dir = "long/".repeat(625) + "dir";
    let pool = Tree::new(&[(&dir, None)]);
    for index in 0..5353 {
        pool.nodes
            .borrow_mut()
            .insert(format!("{dir}/{index:04}"), Node::File(vec![1]));
    }
    let last = format!("{dir}/0123456789");
    let over = format!("{last}x");
    pool.nodes
        .borrow_mut()
        .insert(over.clone(), Node::File(vec![2]));
    let before = pool.nodes.borrow().clone();
    let error = changed(&pool, remove(&dir, true, false)).unwrap_err();
    assert!(error.to_string().ends_with("16777216 bytes (16 MiB) one fs rm may write; nothing was removed; remove its subfolders first"));
    assert_eq!(*pool.nodes.borrow(), before);
    let file = pool.nodes.borrow_mut().remove(&over).unwrap();
    pool.nodes.borrow_mut().insert(last, file);
    changed(&pool, remove(&dir, true, false)).unwrap();
    assert!(pool.nodes.borrow().is_empty());
}

#[test]
fn rm_removes_files_and_empty_directories_and_refuses_the_rest() {
    let pool = Tree::fixture();
    let full = changed(&pool, remove("scripts/lib", false, false)).unwrap_err();
    assert_eq!(
        full.to_string(),
        "fs rm: 'scripts/lib': not-empty: add -r to remove it and everything in it"
    );
    assert!(pool.file("scripts/lib/a.py").is_some());
    for path in ["scripts/lib/a.py", "scripts/lib/b.py", "scripts/lib"] {
        changed(&pool, remove(path, false, false)).unwrap();
    }
    assert!(pool.node("scripts/lib").is_none());
    let gone = changed(&pool, remove("scripts/lib", false, false)).unwrap_err();
    assert!(gone.to_string().contains("not-found"), "{gone}");
}

#[test]
fn mkdir_makes_one_directory_or_with_parents_a_path() {
    let pool = Tree::fixture();
    changed(
        &pool,
        WriteInput::Mkdir {
            path: "out".into(),
            parents: false,
        },
    )
    .unwrap();
    let exists = changed(
        &pool,
        WriteInput::Mkdir {
            path: "out".into(),
            parents: false,
        },
    )
    .unwrap_err();
    assert_eq!(exists.to_string(), "fs mkdir: 'out': already-exists");
    let deep = changed(
        &pool,
        WriteInput::Mkdir {
            path: "a/b/c".into(),
            parents: false,
        },
    )
    .unwrap_err();
    assert!(deep.to_string().contains("not-found"), "{deep}");
    for _ in 0..2 {
        changed(
            &pool,
            WriteInput::Mkdir {
                path: "a/b/c".into(),
                parents: true,
            },
        )
        .unwrap();
    }
    assert!(matches!(pool.node("a/b/c"), Some(Node::Dir)));
    let through_file = changed(
        &pool,
        WriteInput::Mkdir {
            path: "notes.md/x".into(),
            parents: true,
        },
    )
    .unwrap_err();
    assert_eq!(
        through_file.to_string(),
        "fs mkdir: 'notes.md': not-a-directory"
    );
}

#[test]
fn ls_several_paths_groups_files_then_directories_in_argument_order() {
    let pool = Tree::fixture();
    put(&pool, "scripts/.hidden", b"x").unwrap();
    assert_read(
        &pool,
        &["ls", "scripts/lib/", "./scripts"],
        "scripts/lib/:\na.py\nb.py\n\n./scripts:\n.hidden\nempty/\nlib/\nstats.py\n",
        0,
        "",
    );
    assert_read(
        &pool,
        &["ls", "scripts/lib", "notes.md"],
        "notes.md\n\nscripts/lib:\na.py\nb.py\n",
        0,
        "",
    );
    assert_read(
        &pool,
        &[
            "ls",
            "scripts/empty",
            "scripts/stats.py",
            "notes.md",
            "scripts/lib",
        ],
        "scripts/stats.py\nnotes.md\n\nscripts/empty:\n\nscripts/lib:\na.py\nb.py\n",
        0,
        "",
    );
    assert_read(
        &pool,
        &["ls", "scripts/lib", "nope", "scripts/empty"],
        "scripts/lib:\na.py\nb.py\n\nscripts/empty:\n",
        1,
        "fs ls: 'nope': not-found: no such file or directory",
    );
    assert_read(
        &pool,
        &["ls", "nope", "scripts/empty", "notes.md/"],
        "scripts/empty:\n",
        1,
        "fs ls: 'nope': not-found: no such file or directory\nfs ls: 'notes.md/': not-a-directory",
    );
}

#[test]
fn ls_several_paths_honors_directory_long_and_human() {
    let pool = Tree::fixture();
    assert_read(
        &pool,
        &["ls", "-d", "scripts/", "notes.md", "scripts/lib"],
        "scripts/\nnotes.md\nscripts/lib/\n",
        0,
        "",
    );
    assert_eq!(pool.lists.get(), 0);
    assert_read(
        &pool,
        &["ls", "-l", "scripts/lib", "notes.md"],
        "-           13 2025-12-14T10:30:00Z notes.md\n\nscripts/lib:\n\
         -            6 2025-12-14T10:30:00Z a.py\n\
         -            7 2025-12-14T10:30:00Z b.py\n",
        0,
        "",
    );
    put(&pool, "big", &[0; 1025]).unwrap();
    assert_read(
        &pool,
        &["ls", "-ldh", "scripts", "big"],
        "d            0 2025-12-14T10:30:00Z scripts/\n-         1.1K 2025-12-14T10:30:00Z big\n",
        0,
        "",
    );
}

#[test]
fn du_several_paths_prints_each_total_even_around_a_missing_path() {
    let pool = Tree::new(&[
        ("a", None),
        ("a/file", Some(&[0; 1025])),
        ("b", Some(b"ok")),
    ]);
    let a = "path: a\nbytes: 1.1K\nfiles: 1\ndirectories: 0\n";
    let b = "path: b\nbytes: 2\nfiles: 1\ndirectories: 0\n";
    assert_read(&pool, &["du", "-sh", "a", "b"], &format!("{a}{b}"), 0, "");
    assert_read(
        &pool,
        &["du", "-sh", "a", "nope", "b"],
        &format!("{a}{b}"),
        1,
        "fs du: 'nope': not-found: no such file or directory",
    );
    assert_read(
        &pool,
        &["du", "-h", "b", "a", "b"],
        &format!("{b}{a}{b}"),
        0,
        "",
    );
}

#[test]
fn several_paths_are_all_checked_before_reading() {
    let pool = Tree::fixture();
    for command in ["ls", "du"] {
        let input = serde_json::from_value(serde_json::json!({
            "command": command, "paths": ["scripts", "../a", "b/.."]
        }))
        .unwrap();
        let error = run(&pool, input).unwrap_err();
        assert_eq!(error.code().as_str(), "path");
        assert_eq!(
            error.to_string(),
            format!(
                "fs {command}: '../a', 'b/..': the paths have a .. component, which fs refuses"
            )
        );
        assert_eq!((pool.stats.get(), pool.lists.get()), (0, 0));
    }
}

#[test]
fn several_paths_share_the_call_limit_and_stop_on_closed_stdout() {
    for command in ["ls", "du"] {
        let pool = Tree::fixture();
        let input = read_input(&[command, "notes.md", "scripts"]);
        read(&pool, &input, None::<&[u8]>, &mut Gone).unwrap();
        assert_eq!((pool.stats.get(), pool.lists.get()), (1, 0));

        let pool = Tree::fixture();
        let input = serde_json::from_value(serde_json::json!({
            "command": command, "paths": vec!["notes.md"; 4097]
        }))
        .unwrap();
        let error = run(&pool, input).unwrap_err();
        assert_eq!(error.code().as_str(), "limit");
        assert!(error.to_string().contains("4096 workspace calls"));
        assert_eq!(pool.stats.get(), 4096);
    }
}

#[test]
fn ls_pages_through_the_listing() {
    let pool = Tree::fixture();
    assert_eq!(
        text(
            &pool,
            ReadInput::Ls {
                path: None,
                long: false,
                human: false,
                directory: false,
            }
        ),
        "notes.md\nscripts/\n"
    );
    // Four entries in two-entry pages.
    assert_eq!(
        text(
            &pool,
            ReadInput::Ls {
                path: Some("scripts".into()),
                long: false,
                human: false,
                directory: false,
            }
        ),
        "empty/\nlib/\nstats.py\n"
    );
    assert_eq!(
        text(
            &pool,
            ReadInput::Ls {
                path: Some("scripts/lib".into()),
                long: true,
                human: false,
                directory: false,
            }
        ),
        "-            6 2025-12-14T10:30:00Z a.py\n-            7 2025-12-14T10:30:00Z b.py\n"
    );
    assert_eq!(
        text(
            &pool,
            ReadInput::Ls {
                path: Some("notes.md".into()),
                long: true,
                human: false,
                directory: false,
            }
        ),
        "-           13 2025-12-14T10:30:00Z notes.md\n"
    );
    assert_eq!(
        text(
            &pool,
            ReadInput::Stat {
                path: "scripts".into()
            }
        ),
        "path: scripts\nkind: directory\nsize: 0\nmodified: 2025-12-14T10:30:00Z\n"
    );
}

#[test]
fn du_totals_a_tree_and_df_prints_the_pools_usage() {
    let pool = Tree::fixture();
    assert_eq!(
        text(
            &pool,
            ReadInput::Du {
                path: None,
                human: false
            }
        ),
        "path: /\nbytes: 35\nfiles: 4\ndirectories: 3\n"
    );
    assert_eq!(
        text(
            &pool,
            ReadInput::Du {
                path: Some("scripts".into()),
                human: false,
            }
        ),
        "path: scripts\nbytes: 22\nfiles: 3\ndirectories: 2\n"
    );
    assert_eq!(
        text(
            &pool,
            ReadInput::Du {
                path: Some("scripts/stats.py".into()),
                human: false,
            }
        ),
        "path: scripts/stats.py\nbytes: 9\nfiles: 1\ndirectories: 0\n"
    );
    let capped = Tree::fixture().capped(1000);
    assert_eq!(
        text(&capped, ReadInput::Df { human: false }),
        "used: 35 bytes\ncap: 1000 bytes\nfiles: 7 of 100000\nmax file: 104857600 bytes\nheadroom: 965 bytes, set by pool-bytes\nbroker headroom: 42949672960 bytes\n"
    );
}

#[test]
fn h_prints_sizes_as_gnu_does_and_without_it_every_byte_is_the_same() {
    for (bytes, human) in [
        (0, "0"),
        (87, "87"),
        (1023, "1023"),
        (1024, "1.0K"),
        (1500, "1.5K"),
        (1_048_576, "1.0M"),
        (20_000_000, "20M"),
    ] {
        let contents = vec![b'x'; bytes];
        // The headroom is 1,500 bytes at every size.
        let pool = Tree::new(&[("f", Some(&contents))]).capped(bytes as u64 + 1500);
        for words in [["ls", "-lh"], ["ls", "-hl"], ["ls", "-lah"], ["ls", "-hAl"]] {
            let line = format!("- {human:>12} 2025-12-14T10:30:00Z f\n");
            assert_eq!(typed(&pool, &words), line, "{words:?}");
            assert_eq!(typed(&pool, &[words[0], words[1], "f"]), line, "{words:?}");
        }
        assert_eq!(
            typed(&pool, &["ls", "-l"]),
            format!("- {bytes:>12} 2025-12-14T10:30:00Z f\n")
        );
        assert_eq!(typed(&pool, &["ls", "-h"]), "f\n");

        let du = |size: &str| format!("path: /\nbytes: {size}\nfiles: 1\ndirectories: 0\n");
        for words in [
            &["du", "-h"][..],
            &["du", "-sh"],
            &["du", "-hs"],
            &["du", "-s", "-h", "."],
        ] {
            assert_eq!(typed(&pool, words), du(human), "{words:?}");
        }
        for words in [["du", "."], ["du", "-s"]] {
            assert_eq!(typed(&pool, &words), du(&bytes.to_string()), "{words:?}");
        }

        let df = typed(&pool, &["df", "-h"]);
        assert!(df.starts_with(&format!("used: {human}\n")), "{df}");
        assert!(
            df.ends_with(
                "files: 1 of 100000\nmax file: 100M\nheadroom: 1.5K, set by pool-bytes\nbroker headroom: 40G\n"
            ),
            "{df}"
        );
        let df = typed(&pool, &["df"]);
        assert!(df.starts_with(&format!("used: {bytes} bytes\n")), "{df}");
        assert!(
            df.contains("headroom: 1500 bytes, set by pool-bytes\n"),
            "{df}"
        );
    }
}

#[test]
fn ls_directory_prints_its_own_entry_and_reads_no_listing() {
    let pool = Tree::fixture();
    let ls = |path: Option<&str>, long| {
        text(
            &pool,
            ReadInput::Ls {
                path: path.map(str::to_owned),
                long,
                human: false,
                directory: true,
            },
        )
    };
    assert_eq!(ls(Some("scripts"), false), "scripts/\n");
    assert_eq!(ls(Some("scripts/"), false), "scripts/\n");
    assert_eq!(
        ls(Some("scripts"), true),
        "d            0 2025-12-14T10:30:00Z scripts/\n"
    );
    assert_eq!(ls(None, false), "/\n");
    assert_eq!(ls(Some("notes.md"), false), "notes.md\n");
    assert_eq!(pool.lists.get(), 0);
}

#[test]
fn edit_replaces_the_one_place_in_each_file_and_says_the_line() {
    let pool = Tree::new(&[
        ("a.rs", Some(b"#![forbid(x)]\nfn a() {}\n")),
        ("src", None),
        ("src/b.rs", Some(b"\n\n  #![forbid(x)]")),
    ]);
    assert_eq!(
        edit(
            &pool,
            &["a.rs", "./src/b.rs"],
            "forbid(x)",
            "deny(x)",
            false
        )
        .unwrap(),
        "a.rs: replaced 1, at line 1\nsrc/b.rs: replaced 1, at line 3\n"
    );
    assert_eq!(pool.file("a.rs").unwrap(), b"#![deny(x)]\nfn a() {}\n");
    assert_eq!(pool.file("src/b.rs").unwrap(), b"\n\n  #![deny(x)]");
    // Empty text deletes, here everything there is.
    edit(&pool, &["a.rs"], "fn a() {}\n", "", false).unwrap();
    assert_eq!(pool.file("a.rs").unwrap(), b"#![deny(x)]\n");
    edit(&pool, &["a.rs"], "#![deny(x)]\n", "", false).unwrap();
    assert_eq!(pool.file("a.rs").unwrap(), b"");
}

#[test]
fn edit_refuses_text_that_is_missing_or_there_more_than_once() {
    let crowded = "x\n".repeat(11);
    let pool = Tree::new(&[
        ("a.rs", Some(b"one\ntwo\none\n\none one\n")),
        ("aaa", Some(b"aaa")),
        ("dos.txt", Some(b"one\r\ntwo\r\n")),
        ("crowded", Some(crowded.as_bytes())),
    ]);
    for (path, old, said) in [
        ("a.rs", "three", "--old was not found"),
        ("a.rs", "one\none", "--old was not found"),
        ("dos.txt", "three", "--old was not found"),
        (
            "dos.txt",
            "one\ntwo",
            "--old was not found; the file has CRLF line endings",
        ),
        (
            "a.rs",
            "one",
            "--old is there 4 times, at lines 1, 3, 5; add surrounding lines, or pass --all",
        ),
        // Places that overlap count as two.
        (
            "aaa",
            "aa",
            "--old is there 2 times, at line 1; add surrounding lines, or pass --all",
        ),
        (
            "crowded",
            "x",
            "--old is there 11 times, at lines 1, 2, 3, 4, 5, 6, 7, 8, 9, 10 and more; add surrounding lines, or pass --all",
        ),
    ] {
        assert_eq!(
            unedited(&pool, &[path], old, "new"),
            format!("fs edit: '{path}': {said}; nothing was written")
        );
    }
}

#[test]
fn edit_all_replaces_every_place_from_left_to_right() {
    let pool = Tree::new(&[
        ("a.rs", Some(b"one\ntwo\none\n\none one\n")),
        ("aaa", Some(b"aaaaa")),
    ]);
    let all = |path: &str, old: &str, new: &str| edit(&pool, &[path], old, new, true);
    assert_eq!(
        all("a.rs", "one", "eleven").unwrap(),
        "a.rs: replaced 4, at lines 1, 3, 5\n"
    );
    assert_eq!(
        pool.file("a.rs").unwrap(),
        b"eleven\ntwo\neleven\n\neleven eleven\n"
    );
    assert_eq!(
        all("aaa", "aa", "b").unwrap(),
        "aaa: replaced 2, at line 1\n"
    );
    assert_eq!(pool.file("aaa").unwrap(), b"bba");
    let missing = all("aaa", "z", "y").unwrap_err().to_string();
    assert_eq!(
        missing,
        "fs edit: 'aaa': --old was not found; nothing was written"
    );
}

/// Every place of `old` in `file`, overlapping ones too, found the slow way.
fn everywhere(file: &[u8], old: &[u8]) -> usize {
    file.windows(old.len()).filter(|part| *part == old).count()
}

#[test]
fn edit_finds_what_a_plain_search_finds() {
    // Every text of up to five letters over a file of two letters that repeats in part.
    let file = "abaababaabaababaababbaabab";
    let pool = Tree::new(&[("f", Some(file.as_bytes()))]);
    for length in 1..=5 {
        for bits in 0..1_u32 << length {
            let old: String = (0..length)
                .map(|bit| if bits >> bit & 1 == 0 { 'a' } else { 'b' })
                .collect();
            pool.nodes
                .borrow_mut()
                .insert("f".into(), Node::File(file.into()));
            let one = edit(&pool, &["f"], &old, "-", false).map_err(|error| error.to_string());
            match everywhere(file.as_bytes(), old.as_bytes()) {
                0 => assert!(one.unwrap_err().contains("not found"), "{old}"),
                1 => assert_eq!(one.unwrap(), "f: replaced 1, at line 1\n", "{old}"),
                count => assert!(
                    one.unwrap_err().contains(&format!("there {count} times")),
                    "{old}"
                ),
            }
            pool.nodes
                .borrow_mut()
                .insert("f".into(), Node::File(file.into()));
            if file.contains(&old) {
                edit(&pool, &["f"], &old, "-", true).unwrap();
                assert_eq!(pool.file("f").unwrap(), file.replace(&old, "-").as_bytes());
            }
        }
    }
}

#[test]
fn edit_changes_no_other_byte() {
    // One match crosses the boundary between two host reads, and the file is over 256 KiB.
    let mut big: Vec<u8> = (0..2 * CHUNK + 77).map(|at| (at % 251) as u8).collect();
    let at = CHUNK as usize - 3;
    big[at..at + 6].copy_from_slice(b"NEEDLE");
    let cases: [(&[u8], &str, &str); 4] = [
        (b"one\ntwo", "two", "2"),
        (b"one\r\ntwo\r\nthree\r\n", "two", "2"),
        (b"\xff\xfe one \x00\x80 two \xc3", "two", "deux"),
        (&big, "NEEDLE", "a longer needle"),
    ];
    for (file, old, new) in cases {
        let pool = Tree::new(&[("f", Some(file))]);
        let start = file
            .windows(old.len())
            .position(|part| part == old.as_bytes())
            .unwrap();
        edit(&pool, &["f"], old, new, false).unwrap();
        let expected = [&file[..start], new.as_bytes(), &file[start + old.len()..]].concat();
        assert!(pool.file("f").unwrap() == expected, "{old}");
    }
}

#[test]
fn edit_names_every_file_it_cant_change_and_changes_none() {
    let pool = Tree::new(&[
        ("a", Some(b"old\n")),
        ("b", Some(b"old\n")),
        ("c", Some(b"other\n")),
        ("d", Some(b"old\n")),
        ("e", Some(b"old\n")),
        ("dir", None),
    ]);
    assert_eq!(
        unedited(&pool, &["a", "b", "c", "d", "e"], "old", "new"),
        "fs edit: 'c': --old was not found; nothing was written"
    );
    assert_eq!(
        unedited(
            &pool,
            &["gone", "a", "c", "dir", "dir/", "b/"],
            "old",
            "new"
        ),
        "fs edit: 'gone': not-found: no such file or directory; nothing was written\n\
         fs edit: 'c': --old was not found; nothing was written\n\
         fs edit: 'dir': is-a-directory; nothing was written\n\
         fs edit: 'dir': is-a-directory; nothing was written\n\
         fs edit: 'b/': not-a-directory; nothing was written"
    );
    // A typed input can name a path the command line refuses.
    assert_eq!(
        unedited(&pool, &["a", "../b", "c/.."], "old", "new"),
        "fs edit: '../b', 'c/..': the paths have a .. component, which fs refuses"
    );
}

#[test]
fn edit_commits_expect_the_files_it_read_and_a_refused_commit_fails_it() {
    let pool = Tree::new(&[("a", Some(b"old a")), ("b", Some(b"old b"))]);
    let input = WriteInput::Edit {
        paths: vec!["a".into(), "b".into()],
        replacement: Replacement::new("old".into(), "new".into()).unwrap(),
        all: false,
    };
    write(&pool, &input, None::<Cursor<Vec<u8>>>, &mut Vec::new()).unwrap();
    // Two opens, each read to its end, each the file its commit expects to be unchanged.
    let commit = |path: &str, id| Commit {
        path: path.to_owned(),
        bytes: format!("new {path}").into_bytes(),
        unchanged: Some(Opened {
            id,
            bytes: format!("old {path}").into_bytes(),
            read: Cell::new(5),
        }),
    };
    assert_eq!(pool.queue.take(), [commit("a", 1), commit("b", 2)]);
    assert_eq!(pool.opened.get(), 2);

    let mut pool = pool;
    pool.refuses = Some("b");
    assert_eq!(
        unedited(&pool, &["a", "b"], "old", "new"),
        "fs edit: 'b': changed: another writer changed the path; nothing was written"
    );
}

#[test]
fn edit_stops_at_the_limits_and_says_which() {
    let half = vec![b'a'; READ_LIMIT as usize / 2];
    let mut more = half.clone();
    more.extend_from_slice(b"b");
    let pool = Tree::new(&[
        ("half", Some(&half)),
        ("more", Some(&more)),
        ("small", Some(b"b")),
    ]);
    // The limit is all it says, though `half` lacks the text too.
    assert_eq!(
        unedited(&pool, &["half", "more"], "b", "c"),
        "fs edit: the files are together longer than the 16777216 bytes (16 MiB) one fs edit may read; edit fewer or smaller files at a time; nothing was written"
    );
    let over = "fs edit: the edited files and their paths are together longer than the 16777216 bytes (16 MiB) one fs edit may write; edit fewer or smaller files at a time; nothing was written";
    let room = WRITE_LIMIT as usize - half.len() - "more".len();
    assert_eq!(
        unedited(&pool, &["small", "more"], "b", &"c".repeat(room)),
        over
    );
    // One file and its path may fill the budget, and not pass it by a byte.
    assert_eq!(unedited(&pool, &["more"], "b", &"c".repeat(room + 1)), over);
    let full = edit(&pool, &["more"], "b", &"c".repeat(room), false).unwrap();
    assert_eq!(full, "more: replaced 1, at line 1\n");
    assert_eq!(pool.file("more").unwrap().len() + 4, WRITE_LIMIT as usize);

    let pool = Tree::fixture().capped(40);
    let refused = unedited(&pool, &["notes.md"], "two", "2");
    assert!(
        refused.starts_with("fs edit: 'notes.md': quota-exceeded"),
        "{refused}"
    );
    assert!(refused.ends_with("; nothing was written"), "{refused}");
    let many = vec!["scripts/lib/a.py"; 1400];
    assert_eq!(
        unedited(&Tree::fixture(), &many, "1", "2"),
        "fs edit: 'scripts/lib/a.py': this would take more than the 4096 workspace calls one fs command may make; name fewer files; nothing was written"
    );
}

/// `fs diff OLD NEW`, or `fs diff OLD -` when `stdin` is given: what it printed, its status and
/// what it said. The pool never changes.
fn diff(pool: &Tree, old: &str, new: &str, stdin: Option<&[u8]>) -> (String, u8, String) {
    let before = pool.nodes.borrow().clone();
    let input = ReadInput::Diff {
        old: old.to_owned(),
        new: Against::from(new.to_owned()),
    };
    let mut out = Vec::new();
    let result = read(
        pool,
        &input,
        stdin.map(|bytes| Cursor::new(bytes.to_vec())),
        &mut out,
    );
    assert_eq!(*pool.nodes.borrow(), before);
    assert!(pool.queue.borrow().is_empty());
    let (status, said) = result.map_or_else(
        |error| (error.code().status().get(), error.to_string()),
        |()| (0, String::new()),
    );
    (String::from_utf8(out).unwrap(), status, said)
}

/// Runs native `git apply` on `patch` in a folder of its own holding `files`, and returns what
/// they hold then.
fn git_apply(files: &[(&str, &[u8])], patch: &str) -> Vec<Vec<u8>> {
    static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let run = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("fs-diff-{}-{run}", std::process::id()));
    for (path, bytes) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    let mut git = Command::new("git")
        .arg("apply")
        .current_dir(&dir)
        // No repository around the folder and no settings of whoever runs the test.
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("git runs");
    std::io::Write::write_all(&mut git.stdin.take().unwrap(), patch.as_bytes()).unwrap();
    let applied = git.wait_with_output().unwrap();
    assert!(
        applied.status.success(),
        "{}\n{patch}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let after = files
        .iter()
        .map(|(path, _)| std::fs::read(dir.join(path)).unwrap())
        .collect();
    std::fs::remove_dir_all(dir).unwrap();
    after
}

#[test]
fn diff_shows_one_changed_line_as_one_hunk_of_three_lines_around_it() {
    let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
    let new = old.replace('5', "five");
    let pool = Tree::new(&[
        ("src", None),
        ("src/old", Some(old.as_bytes())),
        ("new", Some(new.as_bytes())),
    ]);
    let hunk = "--- a/src/old\n+++ b/src/old\n@@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+five\n 6\n 7\n 8\n";
    for spelled in ["src/old", "/src/./old"] {
        assert_eq!(
            diff(&pool, spelled, "./new", None),
            (
                hunk.to_owned(),
                1,
                "fs diff: 'src/old' and 'new' differ".to_owned()
            )
        );
    }
    assert_eq!(
        diff(&pool, "src/old", "-", Some(new.as_bytes())),
        (
            hunk.to_owned(),
            1,
            "fs diff: 'src/old' and stdin differ".to_owned()
        )
    );
}

#[test]
fn diff_of_equal_files_prints_nothing_and_succeeds() {
    let pool = Tree::new(&[
        ("a", Some(b"one\ntwo")),
        ("b", Some(b"one\ntwo")),
        ("a.bin", Some(b"\0\xff")),
        ("b.bin", Some(b"\0\xff")),
        ("empty", Some(b"")),
    ]);
    let same = (String::new(), 0, String::new());
    assert_eq!(diff(&pool, "a", "b", None), same);
    assert_eq!(diff(&pool, "a", "-", Some(b"one\ntwo")), same);
    assert_eq!(diff(&pool, "a.bin", "b.bin", None), same);
    assert_eq!(diff(&pool, "empty", "-", Some(b"")), same);
}

#[test]
fn git_apply_turns_old_into_new_and_leaves_new_alone() {
    let many: String = (0..60).map(|line| format!("line {line}\n")).collect();
    let scattered = many
        .replace("line 3\n", "")
        .replace("line 30\n", "line 30\nadded\n")
        .replace("line 59\n", "last");
    let mut cases: Vec<(&str, String, String)> = [
        ("dir/f", "a\nb\n", "a\nc\n"),
        ("f", many.as_str(), scattered.as_str()),
        ("f", scattered.as_str(), many.as_str()),
        ("f", "a\nb", "a\nb\n"),
        ("f", "a\nb\n", "a\nb"),
        ("f", "a\nb", "a\nc"),
        ("f", "", "a\n"),
        ("f", "a\nb\n", ""),
        ("f", "a\r\nb\r\n", "a\r\nc\r\n"),
        // A carriage return alone ends no line, not even the last.
        ("f", "a\rb\nc\r", "a\rx\nc\r"),
        ("f", "a\nc\r", "a\nd\r"),
        ("f", "é\n-- a/f\n", "è\n++ b/f\n"),
        ("my file \"q\".txt", "a\n", "b\n"),
        ("tab\tand\nline", "a\n", "b\n"),
    ]
    .map(|(path, old, new)| (path, old.to_owned(), new.to_owned()))
    .to_vec();
    // Files of a few short lines drawn from a small set, so lines repeat and move.
    let mut seed: u64 = 7;
    let mut drawn = || {
        let mut next = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed >> 33
        };
        let lines = next() % 24;
        let mut file: String = (0..lines).map(|_| format!("{}\n", next() % 4)).collect();
        if next() % 3 == 0 {
            file.pop();
        }
        file
    };
    cases.extend((0..40).map(|_| ("f", drawn(), drawn())));

    for (path, old, new) in &cases {
        if old == new {
            continue;
        }
        let pool = Tree::new(&[
            ("dir", None),
            (path, Some(old.as_bytes())),
            ("new", Some(new.as_bytes())),
        ]);
        let (patch, status, _) = diff(&pool, path, "new", None);
        assert_eq!(status, 1);
        assert_eq!(
            diff(&pool, path, "-", Some(new.as_bytes())).0,
            patch,
            "piped text compares as a file does"
        );
        // `new` already has the change, so a patch that names it would not apply.
        let after = git_apply(&[(path, old.as_bytes()), ("new", new.as_bytes())], &patch);
        assert_eq!(after, [new.as_bytes(), new.as_bytes()], "{patch}");
    }
}

#[test]
fn diff_exits_2_on_trouble_and_says_what_it_is_in_one_line() {
    let pool = Tree::new(&[
        ("a", Some(b"a\n")),
        ("dir", None),
        ("nul", Some(b"a\0b\n")),
        ("latin", Some(b"caf\xe9\n")),
    ]);
    let nothing_piped =
        "fs diff: 'a': nothing is piped; - is the piped text, as in `cmd | fs diff a -`";
    for (old, new, stdin, said) in [
        (
            "gone",
            "a",
            None,
            "fs diff: 'gone': not-found: no such file or directory",
        ),
        (
            "a",
            "gone",
            None,
            "fs diff: 'gone': not-found: no such file or directory",
        ),
        (
            "gone",
            "-",
            Some(&b"a\n"[..]),
            "fs diff: 'gone': not-found: no such file or directory",
        ),
        ("a", "dir", None, "fs diff: 'dir': is-a-directory"),
        ("a/", "a", None, "fs diff: 'a/': not-a-directory"),
        (
            "../a",
            "b/..",
            None,
            "fs diff: '../a', 'b/..': the paths have a .. component, which fs refuses",
        ),
        (
            "../a",
            "-",
            Some(b"a\n"),
            "fs diff: '../a': the path has a .. component, which fs refuses",
        ),
        ("a", "-", None, nothing_piped),
        (
            "nul",
            "a",
            None,
            "fs diff: 'nul' is not text (UTF-8 without NUL bytes), so its lines can't be shown; the two differ",
        ),
        (
            "a",
            "latin",
            None,
            "fs diff: 'latin' is not text (UTF-8 without NUL bytes), so its lines can't be shown; the two differ",
        ),
        (
            "a",
            "-",
            Some(b"\xff"),
            "fs diff: stdin is not text (UTF-8 without NUL bytes), so its lines can't be shown; the two differ",
        ),
    ] {
        assert_eq!(
            diff(&pool, old, new, stdin),
            (String::new(), 2, said.to_owned()),
            "{old} {new}"
        );
    }
    let broken = read(
        &pool,
        &ReadInput::Diff {
            old: "a".into(),
            new: Against::Stdin,
        },
        Some(Broken),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert_eq!(broken.code().status().get(), 2);
    assert_eq!(
        broken.to_string(),
        "fs diff: 'a': reading stdin failed: connection reset"
    );
}

#[test]
fn diff_reads_16_mib_over_both_sides_and_refuses_one_byte_more() {
    let half = "a".repeat(READ_LIMIT as usize / 2 - 1) + "\n";
    let more = format!("{half}b");
    let pool = Tree::new(&[
        ("half", Some(half.as_bytes())),
        ("same", Some(half.as_bytes())),
        ("more", Some(more.as_bytes())),
    ]);
    assert_eq!(diff(&pool, "half", "same", None).1, 0);
    assert_eq!(diff(&pool, "half", "-", Some(half.as_bytes())).1, 0);
    let refused = |new: &str| {
        (
            String::new(),
            2,
            format!(
                "fs diff: 'half' and {new} are together longer than the 16777216 bytes (16 MiB) one fs diff may read; compare a part of each, saved with fs cat FILE --lines A:B | fs put PART"
            ),
        )
    };
    assert_eq!(diff(&pool, "half", "more", None), refused("'more'"));
    assert_eq!(
        diff(&pool, "half", "-", Some(more.as_bytes())),
        refused("stdin")
    );
}

/// A reader of stdout that has gone away.
struct Gone;

impl std::io::Write for Gone {
    fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn diff_leaves_a_closed_stdout_to_the_sdk() {
    let pool = Tree::new(&[("a", Some(b"a\n")), ("b", Some(b"b\n"))]);
    let input = ReadInput::Diff {
        old: "a".into(),
        new: Against::File("b".into()),
    };
    // The SDK then exits 141, as for every other command.
    read(&pool, &input, None::<Cursor<Vec<u8>>>, &mut Gone).unwrap();
}

#[test]
fn find_walks_in_byte_order_across_pages_and_keeps_each_spelling() {
    let pool = Tree::new(&[
        ("w", None),
        ("w/.dot", Some(b"")),
        ("w/a.rs", Some(b"")),
        ("w/x", None),
        ("w/x/b.rs", Some(b"")),
        ("w/z", Some(b"")),
    ]);
    assert_eq!(
        typed(&pool, &["find", "w"]),
        "w\nw/.dot\nw/a.rs\nw/x\nw/x/b.rs\nw/z\n"
    );
    assert_eq!(
        typed(&pool, &["find"]),
        ".\n./w\n./w/.dot\n./w/a.rs\n./w/x\n./w/x/b.rs\n./w/z\n"
    );
    assert_eq!(typed(&pool, &["find", "-type", "d"]), ".\n./w\n./w/x\n");
    assert_eq!(
        typed(&pool, &["find", "/w//x/", "./w/.", "-name", "b.rs"]),
        "/w//x/b.rs\n./w/./x/b.rs\n"
    );
    assert_eq!(
        typed(&pool, &["find", "w/x/b.rs", "./w/x/", "-maxdepth", "0"]),
        "w/x/b.rs\n./w/x/\n"
    );
    assert_eq!(typed(&pool, &["find", "w/x/", "-name", "x"]), "w/x/\n");
    assert_eq!(typed(&pool, &["find", "-name", "*w/*"]), "");
    assert_eq!(typed(&pool, &["find", "-path", "./w*b.rs"]), "./w/x/b.rs\n");
    assert_eq!(typed(&pool, &["find", "-type", "f", "-name", "*.md"]), "");
}

#[test]
fn find_maxdepth_stops_before_listing_children() {
    let pool = Tree::fixture();
    assert_eq!(
        typed(&pool, &["find", "-type", "d", "-maxdepth", "0"]),
        ".\n"
    );
    assert_eq!((pool.stats.get(), pool.lists.get()), (1, 0));
    assert_eq!(
        typed(&pool, &["find", "-maxdepth", "1"]),
        ".\n./notes.md\n./scripts\n"
    );
    assert_eq!((pool.stats.get(), pool.lists.get()), (2, 1));
    assert_eq!(
        typed(&pool, &["find", "-type", "f", "-maxdepth", "1"]),
        "./notes.md\n"
    );
    assert_eq!((pool.stats.get(), pool.lists.get()), (3, 2));
}

#[test]
fn find_print_is_a_short_circuited_action() {
    let pool = Tree::fixture();
    assert_eq!(
        typed(
            &pool,
            &["find", "-type", "f", "-o", "-name", "lib", "-print"]
        ),
        "./scripts/lib\n"
    );
    assert_eq!(
        typed(
            &pool,
            &["find", "notes.md", "-print", "-type", "d", "-o", "-print"]
        ),
        "notes.md\nnotes.md\n"
    );
    assert_eq!(
        typed(
            &pool,
            &["find", "-type", "d", "-o", "-maxdepth", "1", "-print"]
        ),
        "./notes.md\n"
    );
    assert_eq!(
        typed(
            &pool,
            &[
                "find", "-name", "notes.md", "-o", "-type", "d", "-name", "lib"
            ]
        ),
        "./notes.md\n./scripts/lib\n"
    );
}

#[test]
fn find_matches_globs_and_gnu_find_when_available() {
    let pool = Tree::new(&[
        ("a", None),
        ("a/.a.md", Some(b"")),
        ("a/dir.md", None),
        ("a/dir.md/deep.md", Some(b"")),
        ("a/x", None),
        ("a/x/b", Some(b"")),
        ("b", None),
        ("b/abc.md", Some(b"")),
        ("b/xyz", Some(b"")),
        ("b/a*b", Some(b"")),
        ("b/skip", Some(b"")),
    ]);
    let cases: &[(&[&str], &str)] = &[
        (
            &[
                "find",
                "a",
                "b",
                "-maxdepth",
                "1",
                "-type",
                "f",
                "-name",
                "*.md",
                "-o",
                "-path",
                "*x*",
            ],
            "a/.a.md\na/x\nb/abc.md\nb/xyz\n",
        ),
        (
            &["find", "-type", "f", "-name", "[a-c]??.md"],
            "./b/abc.md\n",
        ),
        (&["find", "b", "-name", r"a\*b"], "b/a*b\n"),
        (&["find", "b", "-name", "[[:alpha:]]*.md"], "b/abc.md\n"),
        (&["find", "b", "-name", "*b*.*d"], "b/abc.md\n"),
        (
            &["find", "-path", "./a*/[!.]*.md"],
            "./a/dir.md\n./a/dir.md/deep.md\n",
        ),
        (
            &["find", "./a/", "-type", "f", "-o", "-name", "x", "-print"],
            "./a/x\n",
        ),
    ];
    for (words, expected) in cases {
        assert_eq!(typed(&pool, words), *expected, "{words:?}");
    }
    let Some(gnu) = ["find", "gfind"].into_iter().find(|cmd| {
        Command::new(cmd).arg("--version").output().is_ok_and(|v| {
            v.stdout.starts_with(b"find (GNU findutils)")
                || v.stdout.starts_with(b"gfind (GNU findutils)")
        })
    }) else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("fs-find-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    for (path, node) in pool.nodes.borrow().iter() {
        match node {
            Node::Dir => std::fs::create_dir(dir.join(path)).unwrap(),
            Node::File(data) => std::fs::write(dir.join(path), data).unwrap(),
        }
    }
    for (words, _) in cases {
        let result = Command::new(gnu)
            .current_dir(&dir)
            .args(&words[1..])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let sorted = |s: String| {
            let mut lines: Vec<_> = s.lines().map(str::to_owned).collect();
            lines.sort();
            lines
        };
        assert_eq!(
            sorted(typed(&pool, words)),
            sorted(String::from_utf8(result.stdout).unwrap()),
            "{words:?}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn find_reports_missing_starts_and_visits_the_rest() {
    let pool = Tree::fixture();
    let input = read_input(&[
        "find",
        "",
        "missing",
        "./notes.md",
        "notes.md/",
        "./absent",
        "scripts/lib/a.py",
    ]);
    let mut out = Vec::new();
    let error = read(&pool, &input, None::<&[u8]>, &mut out).unwrap_err();
    assert_eq!(out, b"./notes.md\nscripts/lib/a.py\n");
    assert_eq!(error.code().status().get(), 1);
    assert_eq!(
        error.to_string(),
        "fs find: '': not-found: no such file or directory\nfs find: 'missing': not-found: no such file or directory\nfs find: 'notes.md/': not-a-directory\nfs find: './absent': not-found: no such file or directory"
    );
    let input = serde_json::from_value(
        serde_json::json!({"command":"find","paths":["scripts","../a","b/.."]}),
    )
    .unwrap();
    let before = pool.stats.get();
    assert_eq!(
        run(&pool, input).unwrap_err().to_string(),
        "fs find: '../a', 'b/..': the paths have a .. component, which fs refuses"
    );
    assert_eq!(pool.stats.get(), before);
}

#[test]
fn find_streams_and_stops_at_a_closed_pipe_or_the_call_limit() {
    let pool = Tree::fixture();
    let input = read_input(&["find", "scripts", "-type", "d", "-name", "empty"]);
    read(&pool, &input, None::<&[u8]>, &mut Gone).unwrap();
    assert_eq!((pool.stats.get(), pool.lists.get()), (1, 1));

    let pool = Tree::new(&[("d", None), ("d/f", Some(b""))]);
    let input = ReadInput::Find {
        paths: vec!["d".into(); 2049],
        expression: vec![],
    };
    let mut out = Vec::new();
    let error = read(&pool, &input, None::<&[u8]>, &mut out).unwrap_err();
    assert_eq!(out, b"d\nd/f\n".repeat(2048));
    assert_eq!((pool.stats.get(), pool.lists.get()), (2048, 2048));
    assert_eq!(error.code().as_str(), "limit");
    assert_eq!(
        error.to_string(),
        "fs find: 'd': this would take more than the 4096 workspace calls one fs command may make; name a smaller tree"
    );

    let mut paths = vec!["missing".into()];
    paths.extend(vec!["d".into(); 2049]);
    let input = ReadInput::Find {
        paths,
        expression: vec![],
    };
    let error = run(&pool, input).unwrap_err();
    assert_eq!(error.code().as_str(), "limit");
    assert!(
        error
            .to_string()
            .starts_with("fs find: 'missing': not-found")
    );
    assert!(error.to_string().contains("4096 workspace calls"));
    assert_eq!(pool.stats.get() + pool.lists.get(), 8192);
}

#[test]
fn find_refuses_unsupported_words_and_malformed_expressions_before_a_walk() {
    for args in [
        &["-delete"][..],
        &["-exec", "rm", "{}", "+"],
        &["-size", "1"],
        &["-mtime", "1"],
        &["-print0"],
        &["!"],
        &["("],
        &["-not"],
        &["-iname"],
        &["-mindepth", "1"],
        &["-type", "l"],
        &["-type"],
        &["-maxdepth"],
        &["-maxdepth", "+1"],
        &["-name"],
        &["-path"],
        &["-maxdepth", "-1"],
        &["-maxdepth", "x"],
        &["-o", "-print"],
        &["-print", "-o"],
        &["-print", "-o", "-o", "-print"],
    ] {
        let words = [&["find", "."][..], args].concat();
        let argv: Vec<_> = words.iter().map(|w| w.to_string()).collect();
        let CommandRunOutcome::Failed { error } = provider::command::<FsProvider>(&argv, false)
        else {
            panic!("expected usage error for {words:?}")
        };
        assert_eq!(error.code, "usage");
        assert!(
            error
                .message
                .lines()
                .next()
                .unwrap()
                .contains(if args.contains(&"-o") { "-o" } else { args[0] }),
            "{}",
            error.message
        );
        assert!(error.message.contains("fs find [PATH]... [-maxdepth N] [-type f|d] [-name GLOB] [-path GLOB] [-o] [-print]"), "{}", error.message);
    }
}
