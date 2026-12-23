//! Every command over an in-memory pool behind `Pool`, as the provider runs over the workspace.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Cursor;

use dekopon_fs_provider::{
    CHUNK, FsError, Pool, READ_LIMIT, ReadInput, Slice, WRITE_LIMIT, WriteInput, read, write,
};
use dekopon_provider_sdk::provider::Failure as _;
use dekopon_provider_sdk::provider::workspace::{
    DirEntry, EntryKind, EntryStat, Expect, Failure, Listing, PoolUsage, QuotaLimit, QuotaRefusal,
    StorageError,
};

const PAGE: usize = 2;
const MTIME: u64 = 1_765_708_200_000; // 2025-12-14T10:30:00Z

#[derive(Clone, Debug, Eq, PartialEq)]
enum Node {
    File(Vec<u8>),
    Dir,
}

/// A pool with the host's path rules, two-entry list pages, commits that land at once, and an
/// optional `pool-bytes` cap.
struct Tree {
    nodes: RefCell<BTreeMap<String, Node>>,
    cap: Option<u64>,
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

    fn children(&self, key: &str) -> Vec<(String, Node)> {
        let prefix = if key.is_empty() {
            String::new()
        } else {
            format!("{key}/")
        };
        self.nodes
            .borrow()
            .iter()
            .filter_map(|(path, node)| {
                let name = path.strip_prefix(&prefix)?;
                (!name.is_empty() && !name.contains('/')).then(|| (name.to_owned(), node.clone()))
            })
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
    type File = Vec<u8>;
    type Staged = Staged;

    fn open(&self, path: &str) -> Result<Vec<u8>, StorageError> {
        match self.node(&Self::key(path)?) {
            Some(Node::File(bytes)) => Ok(bytes),
            Some(Node::Dir) => Err(failed(path, Failure::IsADirectory)),
            None => Err(failed(path, Failure::NotFound)),
        }
    }
    fn file_stat(&self, file: &Vec<u8>) -> Result<EntryStat, StorageError> {
        Ok(stat_of(&Node::File(file.clone())))
    }
    fn read_at(&self, file: &Vec<u8>, offset: u64, max: u32) -> Result<Vec<u8>, StorageError> {
        // The host caps every read at 256 KiB.
        let start = usize::try_from(offset).unwrap().min(file.len());
        let end = (start + max.min(CHUNK) as usize).min(file.len());
        Ok(file[start..end].to_vec())
    }
    fn stat(&self, path: &str) -> Result<Option<EntryStat>, StorageError> {
        Ok(self.node(&Self::key(path)?).as_ref().map(stat_of))
    }
    fn list(&self, dir: &str, cursor: Option<&str>) -> Result<Listing, StorageError> {
        let key = Self::key(dir)?;
        match self.node(&key) {
            Some(Node::Dir) => {}
            Some(Node::File(_)) => return Err(failed(dir, Failure::NotADirectory)),
            None => return Err(failed(dir, Failure::NotFound)),
        }
        let mut entries: Vec<DirEntry> = self
            .children(&key)
            .into_iter()
            .filter(|(name, _)| cursor.is_none_or(|after| name.as_str() > after))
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
    fn commit(&self, file: Staged, expect: Expect<&Vec<u8>>) -> Result<(), StorageError> {
        assert!(
            matches!(expect, Expect::Any),
            "fs put replaces whatever is at the path"
        );
        self.nodes
            .borrow_mut()
            .insert(file.path, Node::File(file.bytes.into_inner()));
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
            Some(Node::Dir) if !self.children(&key).is_empty() => {
                return Err(failed(path, Failure::NotEmpty));
            }
            Some(_) if key.is_empty() => return Err(failed(path, Failure::InvalidPath)),
            Some(_) => {}
        }
        self.nodes.borrow_mut().remove(&key);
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
            (Some(Node::Dir), Node::Dir) if !self.children(&to_key).is_empty() => {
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
            max_call_bytes: 16 * 1024 * 1024,
            limiting: QuotaLimit::PoolBytes,
        }
    }
}

fn run(pool: &Tree, input: ReadInput) -> Result<Vec<u8>, FsError> {
    let mut out = Vec::new();
    read(pool, &input, &mut out).map(|()| out)
}

fn text(pool: &Tree, input: ReadInput) -> String {
    String::from_utf8(run(pool, input).expect("read succeeds")).unwrap()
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
    write(
        pool,
        &WriteInput::Put {
            path: path.to_owned(),
        },
        Some(Cursor::new(stdin.to_vec())),
    )
}

fn changed(pool: &Tree, input: WriteInput) -> Result<(), FsError> {
    write(pool, &input, None::<Cursor<Vec<u8>>>)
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
    let rm = |path: &str| changed(&pool, WriteInput::Rm { path: path.into() });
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
            long: false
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
            changed(
                &pool,
                WriteInput::Rm {
                    path: "archive/../b".into(),
                },
            ),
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

#[test]
fn rm_removes_files_and_empty_directories_and_refuses_the_rest() {
    let pool = Tree::fixture();
    let full = changed(
        &pool,
        WriteInput::Rm {
            path: "scripts/lib".into(),
        },
    )
    .unwrap_err();
    assert_eq!(
        full.to_string(),
        "fs rm: 'scripts/lib': not-empty: fs rm removes a file or an empty directory"
    );
    assert!(pool.file("scripts/lib/a.py").is_some());
    for path in ["scripts/lib/a.py", "scripts/lib/b.py", "scripts/lib"] {
        changed(&pool, WriteInput::Rm { path: path.into() }).unwrap();
    }
    assert!(pool.node("scripts/lib").is_none());
    let gone = changed(
        &pool,
        WriteInput::Rm {
            path: "scripts/lib".into(),
        },
    )
    .unwrap_err();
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
fn ls_pages_through_the_listing() {
    let pool = Tree::fixture();
    assert_eq!(
        text(
            &pool,
            ReadInput::Ls {
                path: None,
                long: false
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
                long: false
            }
        ),
        "empty/\nlib/\nstats.py\n"
    );
    assert_eq!(
        text(
            &pool,
            ReadInput::Ls {
                path: Some("scripts/lib".into()),
                long: true
            }
        ),
        "-            6 2025-12-14T10:30:00Z a.py\n-            7 2025-12-14T10:30:00Z b.py\n"
    );
    assert_eq!(
        text(
            &pool,
            ReadInput::Ls {
                path: Some("notes.md".into()),
                long: true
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
        text(&pool, ReadInput::Du { path: None }),
        "path: /\nbytes: 35\nfiles: 4\ndirectories: 3\n"
    );
    assert_eq!(
        text(
            &pool,
            ReadInput::Du {
                path: Some("scripts".into())
            }
        ),
        "path: scripts\nbytes: 22\nfiles: 3\ndirectories: 2\n"
    );
    assert_eq!(
        text(
            &pool,
            ReadInput::Du {
                path: Some("scripts/stats.py".into())
            }
        ),
        "path: scripts/stats.py\nbytes: 9\nfiles: 1\ndirectories: 0\n"
    );
    let capped = Tree::fixture().capped(1000);
    assert_eq!(
        text(&capped, ReadInput::Df),
        "used: 35 bytes\ncap: 1000 bytes\nfiles: 7 of 100000\nmax file: 104857600 bytes\nheadroom: 965 bytes, set by pool-bytes\nbroker headroom: 42949672960 bytes\n"
    );
}
