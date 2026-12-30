# Files for Dekopon

Gives a [Dekopon](https://github.com/dekopon-agents/dekopon) agent a folder that belongs to the
conversation, and one command, `fs`: save piped text to a file, list, find, read a slice, compare, change
part of a file, move and remove. Files outlast the turn and a broker restart. It needs no account and
makes no network call.

## Install

These steps add it to Dekopon's [starter](https://github.com/dekopon-agents/dekopon#try-it). Run them in
the directory `render.py` made. They need Dekopon 0.134.0 or later. The starter runs both daemons as you,
so anything else you run can read or change the files. For real ones,
[give the broker a user of its own](https://github.com/dekopon-agents/dekopon/blob/main/docs/security-model.md#current-local-process-boundary).

1. To [install](https://dekopon-agents.github.io/providers/ship/#install)
   `ghcr.io/dekopon-agents/provider-fs` **by digest**, add it to your full `providers.yaml`
   (keep `cli-probe` for the starter).
   In `broker.yaml`, replace the `providers:` list with
   `providerSet: {lockPath: providers.lock.yaml, storePath: store}` and go to step 2.

   **For a local file**, download the plugin and check it.

   ```sh
   cd providers
   base=https://github.com/dekopon-agents/dekopon-provider-fs/releases/latest/download
   curl -fsSLO "$base/fs-provider.wasm"
   curl -fsSLO "$base/fs-provider.wasm.sha256"
   shasum -a 256 -c fs-provider.wasm.sha256
   cd ..
   ```

   In `broker.yaml`, add this under `providers:`

   ```yaml
     - providers/fs-provider.wasm
   ```

2. For either install, add this under `capabilities:` in `broker.yaml`. For read-only access,
   omit the `fs.write` block here and `, Dekopon::Action::"fs.write"` in step 3.

   ```yaml
     fs:
       constraints: {timeoutMs: 10000}
       capabilities:
         fs.read:
           constraints:
             storage: {interface: workspace, access: read-only, scope: shared-conversation}
         fs.write:
           constraints:
             storage: {interface: workspace, access: read-write, scope: shared-conversation}
   ```

   If the file has no `storage:` yet, add this at the end, against the left margin. It says where the
   broker keeps the files.

   ```yaml
   storage:
     rootPath: storage
     maxRootBytes: 2147483648
     maxNamespaceBytes: 67108864
     maxFileBytes: 16777216
     maxOpenHandles: 256
   ```

3. Add this to `policies.cedar`. It lets `alice` use the command through the agent `starter`.

   ```cedar
   @id("starter-fs")
   permit(principal == Dekopon::Principal::"alice",
          action in [Dekopon::Action::"fs.read", Dekopon::Action::"fs.write"],
          resource == Dekopon::Provider::"fs")
   when { context has via && context.via == "dekopon-gatewayd"
        && context has agent && context.agent == "starter" };
   ```

4. In `catalog.yaml`, the agent's `instructions` say it has one command
   and nothing else. Change both: it can also run `fs`,
   starting with `fs --help`.

5. For a local file, run `dekopon-brokerd check broker.yaml`. With `providerSet`, use a private check
   directory separate from the live store.

   ```sh
   dekopon-brokerd check broker.yaml --provider-set providers.yaml --store check-store
   ```

   Start the broker and gateway as the starter shows, then try the prompt for your access.

   **Read-only**

   ```sh
   dekopon-gatewayd fauxlack post --from alice --in dalice 'Run fs ls to list my files.'
   ```

   **Read and write**

   ```sh
   dekopon-gatewayd fauxlack post --from alice --in dalice 'Save a haiku as haiku.txt, then list your files.'
   ```

## What it leaves open

- Everybody in a conversation shares its folder. Whoever may use `fs.write` there can replace or delete
  what anybody else saved, and nothing brings it back.
- `fs.write` without `fs.read` isn't blind: `fs edit` says whether a file holds a text you name, how
  often and on which lines.
- `fs edit` checks every file before it changes one, but if the broker dies while it writes them, some
  may be changed and others not. Each file is whole.
- `fs rm -r` removes the names it listed, so a file somebody puts at one of them meanwhile goes too.
- Comparing two files of several megabytes that differ almost everywhere can use up what one call may
  use. `fs diff` then fails with the broker's error, not its own.
- When all conversations' folders reach 25 GiB together, the broker empties those unused longest, for good.
  To stop that, add `fs: {reclaimBudgetBytes: 0}` under `storage:`. Saving then fails at 40 GiB.

## Licence

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), as you choose.

Report a security hole [privately, in the main repository](https://github.com/dekopon-agents/dekopon/security/advisories/new),
not in a public issue. Keep what people saved out of any issue.
