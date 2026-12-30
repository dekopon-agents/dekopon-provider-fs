# dekopon-provider-fs

`fs` commands over a Dekopon conversation's workspace: `ls`, `cat`, `diff`, `put`, `edit`, `mkdir`, `rm`, `mv`, `stat`, `du`, `df`, `find`. Reads and writes are separate capabilities, so Cedar grants them apart.

An agent saves a diff, a data file or a script once, changes part of it in place, and reads it back in later turns, whole or a slice at a time:

```sh
gh pr diff 42 -R OWNER/REPO | fs put pr.diff
fs cat pr.diff --lines 120:180
fs cat scripts/stats.py | python -
fs edit src/config.rs --old 'LIMIT: usize = 1024;' --new 'LIMIT: usize = 2048;'
sed s/a/b/ notes.md | fs diff notes.md -
fs ls -l scripts src
du -sh scripts src
find . -type f -name '*.md'
fs df
```

`ls`, `stat`, `du`, `df` and `find` also work without the `fs` prefix: `ls -l scripts` is `fs ls -l scripts`, under the same `fs.read` grant. `cat` keeps its prefix, since the agent's shell has its own `cat`. The commands that write keep theirs too.

The folder is the conversation's workspace pool (`dekopon:storage/workspace`). Files outlive the turn and a broker restart, and everyone in the conversation sees the same folder. Another conversation has its own.

## Capabilities

| Capability | Commands | Effect | Workspace grant |
|---|---|---|---|
| `fs.read` | `ls`, `cat`, `diff`, `stat`, `du`, `df`, `find` | read-only | `access: read-only` |
| `fs.write` | `put`, `edit`, `mkdir`, `rm`, `mv` | local-write | `access: read-write` |

Both import `dekopon:storage/workspace` and nothing else: no HTTP, no clock, no other storage. The broker must serve `dekopon:storage` 0.2.0, as 0.128.0 does; provider 0.1.0 is the one for a broker that serves the older interface. A broker grants them like this:

```yaml
capabilities:
  fs:
    capabilities:
      fs.read:
        constraints:
          storage: {interface: workspace, access: read-only, scope: shared-conversation}
      fs.write:
        constraints:
          storage: {interface: workspace, access: read-write, scope: shared-conversation}
```

A principal granted only `fs.read` is refused every write command.

The typed inputs are one closed object per capability, `command` naming the command:

```json
{"command": "ls", "paths": ["scripts", "src"], "long": true}
{"command": "du", "paths": ["scripts", "src"], "human": true}
{"command": "cat", "path": "pr.diff", "slice": {"by": "lines", "from": 120, "to": 180}}
{"command": "diff", "old": "a.rs", "new": "b.rs"}
{"command": "find", "paths": ["."], "expression": ["file", {"name": "*.md"}]}
{"command": "mv", "from": "draft.md", "to": "reports/"}
{"command": "rm", "path": "repo", "recursive": true, "force": true}
{"command": "edit", "paths": ["a.rs", "b.rs"], "old": "forbid(unsafe_code)", "new": "deny(unsafe_code)"}
```

## Commands

Paths are relative to the workspace root. A leading `/` names the root and `.` names the directory it is in. A path with a `..` component anywhere is refused before anything is read or changed: a command line exits 2 (`usage`), a typed input 1 (`path`), or 2 for `diff`. A path ending in `/` or `/.` names a directory: a file there is refused with `not-a-directory` before anything changes, and `put` refuses such a path outright.

`ls` and `du` default to the workspace root. Their typed inputs take either one `path` or a nonempty `paths` array. If a path is missing, both commands report it on stderr, print the other results and exit 1. All paths share the limit of 4,096 workspace calls.

- **`fs ls [-l] [-h] [-d] [-a] [-A] [PATH...]`** lists one name per line, directories ending in `/`. With several paths it prints the files first, then each directory under a `DIR:` heading spelled as typed, with a blank line between blocks. Files and directories each keep their argument order. `-d` (`--directory`) prints each path's own entry in order, without headings or directory reads. `-l` adds kind (`d` or `-`), size in bytes and modification time in UTC. `-h` with `-l` prints sizes as people read them (see below). Names starting with a dot are always listed, so `-a` (`--all`) and `-A` (`--almost-all`) are accepted and change nothing. A listing is paged through the workspace's cursor, 1,024 entries a call, and printed page by page.
- **`fs find [PATH]... [-maxdepth N] [-type f|d] [-name GLOB] [-path GLOB] [-o] [-print]`** prints matching paths as it walks. Each start keeps its spelling and counts as depth 0. With no start, `find` prints `.` and paths beginning with `./`. Directories come before their contents, including dot names, with siblings in byte order. A missing start goes to stderr and sets exit status 1. The other starts still run.
- **`fs cat PATH [--offset N] [--limit N]`** prints bytes from `--offset` (default 0), at most `--limit` of them (default to the end). An offset past the end prints nothing.
- **`fs cat PATH --lines A:B`** prints lines A to B, counted from 1 as `sed -n 'A,Bp'` counts them: a last line without a newline is a line and is printed without one, `A:` runs to the end, B before A prints line A alone, and a range past the end prints what there is.
- **`fs diff OLD NEW`** prints what differs between two text files as a unified diff, and `fs diff OLD -` compares with piped text (see below).
- **`fs stat PATH`** prints path, kind, size and modification time.
- **`fs du [-s] [-h] [PATH...]`** prints one total per path in argument order. Each total counts file bytes, files and directories, excluding the starting directory itself. `-h` prints the bytes as people read them. `-s` is accepted and changes nothing.
- **`fs df [-h]`** prints the pool's usage: bytes used and the cap, files and their cap, the largest file allowed, the headroom left and which limit (`file-bytes`, `pool-bytes`, `pool-files`, `total-bytes` or `free-disk`) sets it, and the broker-wide headroom. `-h` prints the bytes as people read them.
- **`cmd | fs put PATH`** saves piped stdin to PATH, replacing any file there. Its directory must exist. Empty stdin is refused and writes nothing (see below).
- **`fs edit FILE... --old TEXT --new TEXT [--all]`** replaces exact text in every file, or says why not and writes nothing (see below).
- **`fs mkdir [-p] PATH`** makes a directory. `-p` makes missing parents and accepts a directory that exists.
- **`fs rm [-r] [-f] PATH`** removes a file or an empty directory. With `-r` (`-R`, `--recursive`) it also removes a directory and everything in it, including dot files. With `-f` (`--force`) a missing path succeeds silently. For example, `fs rm -rf repo` removes a clone if it exists. Name an entry inside the workspace, since `fs rm` refuses the root itself.
- **`fs mv FROM TO`** moves an entry. When TO is a directory, FROM moves into it under its own name; a file at TO is replaced.

`fs --help` and `fs COMMAND --help` say what each command does and its limits. `-h` is help too, except on `ls`, `du` and `df`.

### How `find` selects paths

`find . -type f -name '*.md'` prints Markdown files anywhere in the workspace. Quote globs so the shell passes them to `find`. Use `-type d` for directories. `-name` matches the last component and `-path` matches the whole printed path, where `*` can match slashes too.

`find a b -maxdepth 1 -type f -name '*.md' -o -path '*x*'` visits just `a`, `b` and their immediate children. It prints Markdown files and any entry whose path contains `x`. Adjacent tests must all pass. `-o` tries its right side only if its left side fails. `-maxdepth` limits the whole walk wherever it appears.

Without `-print`, each match prints once. With it, only a `-print` reached during evaluation prints a line. For example, `find . -type d -o -print` prints files. No matches means no output and exit 0.

### How `-h` prints sizes

`ls -lh`, `du -h` and `df -h` print sizes as GNU's `-h` does: `87`, `312K`, `1.4M`. Units are of 1024 bytes, and sizes are rounded up, with one digit after the point below 10. So 1,025 bytes are `1.1K`, and `df -h` can show slightly more headroom than there is. Without `-h` every size is exact.

### What `diff` prints

`diff` prints a unified diff that turns OLD into NEW, with three lines of context. It writes nothing, so it shows a change before it is saved:

```sh
$ sed 's/1024/2048/' src/config.rs | fs diff src/config.rs -
--- a/src/config.rs
+++ b/src/config.rs
@@ -1,3 +1,3 @@
 // Limits.
-const LIMIT: usize = 1024;
+const LIMIT: usize = 2048;
 const NAME: &str = "a";
fs diff: 'src/config.rs' and stdin differ
```

The last line is on stderr. Both header lines name OLD, from the workspace root, so `git apply` in a copy of the workspace makes the change in OLD. Lines end at a line feed alone, as `git` counts them.

The exit status is `diff`'s: 0 when the two are the same, and nothing is printed; 1 when they differ; 2 on trouble, such as a missing file. So a difference stops a script under `set -e` or before `&&`. `fs diff A B || [ $? -eq 1 ]` goes on after a difference and still stops on trouble.

Only NEW can be `-`; a file called `-` is `./-`. Files must be text, UTF-8 without NUL bytes. When one is not, `diff` says so, and equal files are still equal. An empty pipe compares as an empty file, so a diff that removes every line can mean that the input was lost on the way in (see `put`).

### How `put` writes

`put` streams stdin into a staged file in 256 KiB writes and `commit`s it; it never `publish`es. A committed write replaces the path all at once, when the `put` itself succeeds. A refused write, a stdin past the limit, a failed read or an empty stdin discards the staged bytes, and the old file is kept.

As in Bash, a pipe whose earlier command failed still writes what arrived. `make_report | fs put report.md` replaces `report.md` with whatever `make_report` printed before it failed. To keep the old file when `make_report` fails or prints nothing, check both its status and its output before writing.

```sh
report=$(make_report) && [ -n "$report" ] && printf '%s\n' "$report" | fs put report.md
```

This example is for text. `$( )` drops trailing newlines, so output consisting only of newlines also skips `fs put`. For nonempty text, `printf` adds one newline back.

`put` never saves an empty file. The 0.128.0 broker sometimes hands piped stdin to the provider as an immediate end of input, and from inside the provider that looks exactly like empty stdin. Refusing it turns the loss into an error the agent sees (`stdin was empty, so nothing was written`) instead of an emptied file; sending the same put again lands it. `put` replaces a file only after reading its input to the end, and relies on the host to fail an input that broke partway.

### How `edit` changes files

`edit` matches bytes, not a pattern, and changes no byte outside the match. It adds no newline. `--old` must be in each file exactly once, and places that overlap count as two: `aa` is in `aaa` twice. `--all` replaces every place, from left to right. `--new ''` deletes. Either text may start with `-`.

It prints a line for each file and no text from the file, naming ten lines at most:

```
a.rs: replaced 1, at line 56
b.rs: replaced 3, at lines 12, 40, 88
```

Every file is read and checked before any is written, and each one that can't be changed is named:

```
fs edit: 'a.rs': --old was not found; nothing was written
fs edit: 'b.rs': --old was not found; the file has CRLF line endings; nothing was written
fs edit: 'c.rs': --old is there 3 times, at lines 12, 40, 88; add surrounding lines, or pass --all; nothing was written
```

Text of several lines goes in a quoted here-document. `$( )` drops the last newline, so to delete a whole line put the text in plain quotes:

```sh
fs edit a.rs --old "$(cat <<'OLD'
fn a() {
    old();
OLD
)" --new "$(cat <<'NEW'
fn a() {
    new();
NEW
)"
fs edit a.rs --old 'use std::fs;
' --new ''
```

Each file is `commit`ted on the condition that it is still the file `edit` read, and the broker applies a call's commits all together or not at all. Three limits follow:

- If another writer changes a file while `edit` runs, the broker refuses the whole call after `edit` has printed its lines. The status is not 0, the broker's message names the path and says `changed`, and nothing was written. Naming one file twice in a call ends the same way.
- If the broker itself dies while it applies an edit of several files, some can be changed and others not. Each file is whole.
- Someone with `fs.write` and not `fs.read` can use `edit` to ask whether a file holds a given text. It never shows any.

### How `rm -r` removes a tree

`fs rm -r repo` lists each directory in pages of up to 1,024 entries. It queues each name for removal before its parent. The broker applies the whole queue when the command succeeds. If a directory still contains an unlisted entry, the broker refuses the whole removal with `not-empty`. The queue checks names, so a replacement at a listed path can be removed too.

Plain `rm`, `mv` and `mkdir` take effect immediately. Other writers can change the workspace while a command runs.

## Limits

The provider counts its workspace calls and bytes and stops before the broker's per-invocation budgets, so a large request fails with its own message instead of a host failure. These are the broker's defaults:

| Limit | Value | When crossed |
|---|---|---|
| Bytes `cat` reads (`maxReadBytesPerInvocation`) | 16 MiB | A byte range past it is refused before reading; `--lines` stops there and names the byte offset to read on from with `--offset` |
| Bytes `diff` reads, both sides together, piped text included | 16 MiB | Refused; nothing is printed |
| Bytes `put` writes (`maxWriteBytesPerInvocation`) | 16 MiB, the path counted | Refused; nothing is written |
| Bytes `edit` reads, over all its files | 16 MiB | Refused, and it is the only thing said; nothing is written |
| Bytes `edit` writes, over all its files | 16 MiB, the paths counted | The same |
| Paths queued by `rm -r`, including the named entry | 16 MiB | Nothing is removed. Remove subfolders first |
| Workspace calls (`maxHostCallsPerInvocation`) | 4,096 | Stops the walk. `ls`, `du` and `find` use one call per path plus one per page of up to 1,024 entries in each directory listed. `rm -r` also counts a usage lookup and each batch of removals |
| One file read or write call | 256 KiB | `cat` never holds more than one slice; `diff` and `edit` hold their files whole |

If an operator lowers a per-invocation budget, the host refuses first and the call fails as a host error.

Two files of several MiB each that differ almost everywhere can pass the broker's memory or fuel budget inside `diff`. The call then fails as a host error too, and nothing is printed.

Pool quotas are the broker's `storage.fs` settings (`perPool.maxBytes`, `perPool.maxFiles`, `perPool.maxFileBytes`, `maxTotalBytes`, `minFreeDiskBytes`). A write that would cross one is refused with the limit, used, cap and requested as the workspace reports them:

```
fs put: 'more.bin': quota-exceeded: the pool-bytes limit refused it (used 1900695, cap 2097152, requested 262144 bytes); nothing was written
```

Reads and writes to other paths keep working.

## Errors

Every error names the path and the workspace's failure (`not-found`, `already-exists`, `invalid-path`, `name-too-long`, `not-a-directory`, `is-a-directory`, `not-empty`, `permission-denied`, `quota-exceeded`, `changed`, `io`).

| Exit | Code | When |
|---|---|---|
| 0 | | Success |
| 1 | `workspace` | The workspace refused a call |
| 1 | `quota-exceeded` | A write would cross a pool quota |
| 1 | `limit` | One of the per-invocation limits above |
| 1 | `path` | A typed input whose path has a `..` component |
| 1 | `path` | `rm` of the workspace root |
| 1 | `path` | `put` of a path spelled as a directory (`dir/`) |
| 1 | `edit` | `edit` can't change one or more of its files: the text is missing or repeated, or the workspace refused to open or read one |
| 1 | `stdin` | `put` with nothing piped, stdin that failed to read, or empty stdin |
| 2 | `usage` | A command line the provider does not take, such as `edit` with an empty `--old`, or with `--old` and `--new` the same, or `diff` with `-` and nothing piped |
| 2 | `invalid-input` | A typed input the provider does not take, such as `long` on `cat` |
| 1 | `different` | `diff` printed a difference |
| 2 | `not-text` | `diff` of two files that differ, one of them not text |
| 2 | `workspace`, `limit`, `path`, `stdin` | The codes above, when the command is `diff` |
| 141 | | The reader of stdout went away; an `edit` that ends so writes nothing |

## Building and testing

```sh
../provider-workflows/build.sh                     # writes fs-provider.wasm
DEKOPON_PROVIDER_COMPONENT=$PWD/fs-provider.wasm cargo test --locked
DEKOPON_BROKERD=path/to/dekopon-brokerd python3 tests/verify_broker.py
```

- `tests/native.rs` runs every command over an in-memory pool behind the `Pool` trait.
- `tests/authority.rs` checks the manifest and the grant split, using the testkit's workspace host and the built component.
- `tests/broker.rs` checks how command lines become proposals.
- `tests/verify_broker.py` runs the component in a `dekopon-brokerd` of the pinned release (0.128.0). It checks persistence across invocations and a broker restart, 40 overwrites that each land or keep the old file, a file over one 256 KiB read round-tripping, a quota refusal at a lowered `perPool.maxBytes`, conversation isolation, `ls`, `stat`, `du` and `df` with and without the `fs` prefix, edits of one file, of several and of one near 16 MiB, diffs of files and of piped text, one recursive removal of 14,000 files in 2,500 directories with `df` back at its starting usage, and a grant of `fs.read` alone. CI does not run it.

Licensed under either of Apache-2.0 or MIT, at your option.
