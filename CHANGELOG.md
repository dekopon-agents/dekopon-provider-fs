# Changelog

## 0.2.0 - 2026-12-23

### Added

- `ls`, `stat`, `du` and `df` work without the `fs` prefix: `ls -l scripts` is `fs ls -l scripts`, under the same `fs.read` grant.

### Changed

- The provider needs a broker that serves `dekopon:storage` 0.2.0, which dekopon does from 0.128.0. Such a broker does not load provider 0.1.0, and an older broker does not load this one, so update both together.
- `fs put` counts the path against its 16 MiB limit, because the broker now does. A stdin that reaches the limit within the path's length is refused and writes nothing.
