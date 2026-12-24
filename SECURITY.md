# Security policy

## Reporting

Report suspected vulnerabilities privately through GitHub's security-advisory flow for
`dekopon-agents/dekopon-provider-fs`. Do not include workspace content in a public issue.

## Authority boundary

Both capabilities reach the conversation's workspace pool only through `dekopon:storage/workspace`.
The pool is the one the broker prepared from the attested conversation; nothing in a proposal names
it. A proposal names paths inside the pool. The provider resolves `.` and `..` within the path and
refuses one that climbs above the root; the host checks every path again.

`fs.read` calls `open`, `read-at`, `stat`, `list` and `usage`, and nothing that writes. `fs.write`
calls `stage` (always from an empty file), `write-at`, `commit`, `discard`, `create-directory`,
`remove`, `rename` and `stat`, and for `edit` also `open` and `read-at`. `edit` prints how often a
text is in a file and on which lines, never the file's text, so a holder of `fs.write` alone can ask
whether a file holds a given text. It never calls `publish`, so a saved or edited file lands only
when the invocation succeeds. The broker grants each capability on its own: `fs.read` with the workspace
read-only and `fs.write` read-write. Under a read-only grant every write call is refused by the
host with `permission-denied`.

Handwritten code performs no WASI filesystem, network, subprocess, environment, clock or random
operation, and contains no `unsafe`; the only `unsafe` is wit-bindgen's export glue. The component
imports `dekopon:stdio/streams` and `dekopon:storage/workspace`, and `commandWords` is `["fs"]`.

The host enforces the pool quotas and the per-invocation call, read and write budgets. The provider
counts its own calls and bytes and refuses before the host's default budgets, so an oversized
request fails with a message instead of a host failure.

## Supply chain

`Cargo.lock` pins every transitive version and checksum. The SDK, testkit and broker host come from
a published dekopon release on crates.io. CI builds the component reproducibly with the shared
provider workflows.
