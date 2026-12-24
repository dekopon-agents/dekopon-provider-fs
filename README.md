# dekopon-provider-fs

`fs` commands over a Dekopon conversation's workspace: `ls`, `cat`, `put`, `mkdir`, `rm`, `mv`, `stat`, `du`, `df`. Reads and writes are separate capabilities, so Cedar grants them apart.

An agent saves a diff, a data file or a script once and reads it back in later turns, whole or a slice at a time:

```sh
gh pr diff 42 | fs put pr.diff
fs cat pr.diff --lines 120:180
fs cat scripts/stats.py | python -
fs ls -l scripts
fs df
```

`ls`, `stat`, `du` and `df` also work without the `fs` prefix: `ls -l scripts` is `fs ls -l scripts`, under the same `fs.read` grant. `cat` keeps its prefix, since the agent's shell has its own `cat`. The commands that write keep theirs too.

The folder is the conversation's workspace pool (`dekopon:storage/workspace`). Files outlive the turn and a broker restart, and everyone in the conversation sees the same folder. Another conversation has its own.

## Capabilities

| Capability | Commands | Effect | Workspace grant |
|---|---|---|---|
| `fs.read` | `ls`, `cat`, `stat`, `du`, `df` | read-only | `access: read-only` |
| `fs.write` | `put`, `mkdir`, `rm`, `mv` | local-write | `access: read-write` |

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
{"command": "cat", "path": "pr.diff", "slice": {"by": "lines", "from": 120, "to": 180}}
{"command": "mv", "from": "draft.md", "to": "reports/"}
```

## Commands

Paths are relative to the workspace root. A leading `/` names the root and `.` names the directory it is in. A path with a `..` component anywhere is refused before anything is read or changed: a command line exits 2 (`usage`), a typed input 1 (`path`). A path ending in `/` or `/.` names a directory: a file there is refused with `not-a-directory` before anything changes, and `put` refuses such a path outright.

- **`fs ls [-l] [PATH]`** lists a directory, one name per line, directories ending in `/`. With a file it prints the file's name. `-l` adds kind (`d` or `-`), size in bytes and modification time in UTC. A listing is paged through the workspace's cursor, 1,024 entries a call, and printed page by page.
- **`fs cat PATH [--offset N] [--limit N]`** prints bytes from `--offset` (default 0), at most `--limit` of them (default to the end). An offset past the end prints nothing.
- **`fs cat PATH --lines A:B`** prints lines A to B, counted from 1 as `sed -n 'A,Bp'` counts them: a last line without a newline is a line and is printed without one, `A:` runs to the end, B before A prints line A alone, and a range past the end prints what there is.
- **`fs stat PATH`** prints path, kind, size and modification time.
- **`fs du [PATH]`** totals bytes, files and directories under a path, the path itself not counted.
- **`fs df`** prints the pool's usage: bytes used and the cap, files and their cap, the largest file allowed, the headroom left and which limit (`file-bytes`, `pool-bytes`, `pool-files`, `total-bytes` or `free-disk`) sets it, and the broker-wide headroom.
- **`cmd | fs put PATH`** saves piped stdin to PATH, replacing any file there. Its directory must exist. Empty stdin is refused and writes nothing (see below).
- **`fs mkdir [-p] PATH`** makes a directory. `-p` makes missing parents and accepts a directory that exists.
- **`fs rm PATH`** removes a file or an empty directory. A directory with entries is refused.
- **`fs mv FROM TO`** moves an entry. When TO is a directory, FROM moves into it under its own name; a file at TO is replaced.

`fs --help` and `fs COMMAND --help` say what each command does and its limits.

### How `put` writes

`put` streams stdin into a staged file in 256 KiB writes and `commit`s it; it never `publish`es. A committed write replaces the path all at once, when the `put` itself succeeds. A refused write, a stdin past the limit, a failed read or an empty stdin discards the staged bytes, and the old file is kept.

As in Bash, a pipe whose earlier command failed still writes what arrived: `make_report | fs put report.md` replaces `report.md` with whatever `make_report` printed before it failed. To keep the old file, save the output in a variable and check the status first, then write it:

```sh
report=$(make_report) && printf '%s\n' "$report" | fs put report.md
```

When `make_report` fails, `fs put` never runs. This is for text: `$( )` drops trailing newlines and `printf` adds one back, so empty output is saved as a single newline.

`put` never saves an empty file. The 0.128.0 broker sometimes hands piped stdin to the provider as an immediate end of input, and from inside the provider that looks exactly like empty stdin. Refusing it turns the loss into an error the agent sees (`stdin was empty, so nothing was written`) instead of an emptied file; sending the same put again lands it. `put` replaces a file only after reading its input to the end, and relies on the host to fail an input that broke partway.

`rm`, `mv` and `mkdir` take effect at once, as the workspace defines them. Like native tools, `fs` takes no lock: what another writer does to the workspace while a command runs is not defended against.

## Limits

The provider counts its workspace calls and bytes and stops before the broker's per-invocation budgets, so a large request fails with its own message instead of a host failure. These are the broker's defaults:

| Limit | Value | When crossed |
|---|---|---|
| Bytes `cat` reads (`maxReadBytesPerInvocation`) | 16 MiB | A byte range past it is refused before reading; `--lines` stops there and names the byte offset to read on from with `--offset` |
| Bytes `put` writes (`maxWriteBytesPerInvocation`) | 16 MiB, the path counted | Refused; nothing is written |
| Workspace calls (`maxHostCallsPerInvocation`) | 4,096 | Refused; `du` over a very large tree is the one command that gets near it |
| One read or write call | 256 KiB | `cat` never holds more than one slice |

If an operator lowers a per-invocation budget, the host refuses first and the call fails as a host error.

Pool quotas are the broker's `storage.fs` settings (`perPool.maxBytes`, `perPool.maxFiles`, `perPool.maxFileBytes`, `maxTotalBytes`, `minFreeDiskBytes`). A write that would cross one is refused with the limit, used, cap and requested as the workspace reports them:

```
fs put: 'more.bin': quota-exceeded: the pool-bytes limit refused it (used 1900695, cap 2097152, requested 262144 bytes); nothing was written
```

Reads and writes to other paths keep working.

## Errors

Every error names the path and the workspace's failure (`not-found`, `already-exists`, `invalid-path`, `name-too-long`, `not-a-directory`, `is-a-directory`, `not-empty`, `permission-denied`, `quota-exceeded`, `io`).

| Exit | Code | When |
|---|---|---|
| 0 | | Success |
| 1 | `workspace` | The workspace refused a call |
| 1 | `quota-exceeded` | A write would cross a pool quota |
| 1 | `limit` | One of the per-invocation limits above |
| 1 | `path` | A typed input whose path has a `..` component |
| 1 | `path` | `put` of a path spelled as a directory (`dir/`) |
| 1 | `stdin` | `put` with nothing piped, stdin that failed to read, or empty stdin |
| 2 | `usage` | A command line the provider does not take |
| 2 | `invalid-input` | A typed input the provider does not take, such as `long` on `cat` |
| 141 | | The reader of stdout went away |

## Building and testing

```sh
../provider-workflows/build.sh                     # writes fs-provider.wasm
DEKOPON_PROVIDER_COMPONENT=$PWD/fs-provider.wasm cargo test --locked
DEKOPON_BROKERD=path/to/dekopon-brokerd python3 tests/verify_broker.py
```

- `tests/native.rs` runs every command over an in-memory pool behind the `Pool` trait.
- `tests/authority.rs` checks the manifest and the grant split, using the testkit's workspace host and the built component.
- `tests/broker.rs` checks how command lines become proposals.
- `tests/verify_broker.py` runs the component in a `dekopon-brokerd` of the pinned release (0.128.0). It checks persistence across invocations and a broker restart, 40 overwrites that each land or keep the old file, a file over one 256 KiB read round-tripping, a quota refusal at a lowered `perPool.maxBytes`, conversation isolation, `ls`, `stat`, `du` and `df` with and without the `fs` prefix, and a grant of `fs.read` alone. CI does not run it.

Licensed under either of Apache-2.0 or MIT, at your option.
