# Changelog

## 0.10.0 - 2026-12-30

- Show how to check fs after installing by digest (#16)

## 0.9.0 - 2026-12-30

- Guide readers from installing fs to saving and listing a file (#15)

## 0.8.0 - 2026-12-30

- Keep the old file when a command fails or prints nothing in the `fs put` examples (#14)

## 0.7.0 - 2026-12-30

- Add read-only workspace traversal with find and fs find (#12)

## 0.6.0 - 2026-12-29

- Support recursive and forced removal with fs rm (#13)

## 0.5.0 - 2026-12-29

- Accept several paths in ls and du (#11)

## 0.4.0 - 2026-12-26

- Make `ls -lh`, `du -sh` and `df -h` print readable sizes, instead of help or a refusal (#9)
- Name the repository in the first fs diff-saving example (#10)
- Release from main, without a pull request (#8)

### Added

- `fs diff OLD NEW`, under `fs.read`, prints a unified diff of two text files, and `fs diff OLD -` compares a file with piped text. It exits as `diff` does: 0 the same, 1 different, 2 trouble. `git apply` accepts the output.

## 0.3.0 - 2026-12-24

### Added

- `fs edit FILE... --old TEXT --new TEXT [--all]`, under `fs.write`, replaces exact text in every file it names, or says why not and writes nothing. Without `--all` the text must be in each file exactly once.
- `ls -d` prints the directory's own entry. `ls -a` and `-A` are accepted and change nothing: names starting with a dot are always listed.

## 0.2.1 - 2026-12-24

### Changed

- `fs put --help` and the README say what a pipe does from dekopon 0.130.0: as in Bash, `fs put` writes what arrived even when an earlier command failed. Both show how to keep the old file instead. What `fs put` does is unchanged. An older dekopon still keeps the old file.

## 0.2.0 - 2026-12-23

### Added

- `ls`, `stat`, `du` and `df` work without the `fs` prefix: `ls -l scripts` is `fs ls -l scripts`, under the same `fs.read` grant.

### Changed

- The provider needs a broker that serves `dekopon:storage` 0.2.0, which dekopon does from 0.128.0. Such a broker does not load provider 0.1.0, and an older broker does not load this one, so update both together.
- `fs put` counts the path against its 16 MiB limit, because the broker now does. A stdin that reaches the limit within the path's length is refused and writes nothing.
