# Status

As of 2026-12-28. Decisions and reasons are in [design.md](design.md).

## Done

Everything planned for the first release is implemented: parsing, store, fetch
engine, server, and admin commands. All tests pass on Linux and illumos.

A full `pkg update` of an illumos machine worked, with the server on Linux and all
packages coming through it.

A run against the OmniOS r151060 core repo worked, but part of it was with an
earlier version: package files and offline use were not repeated since.

## Before the first release

- Install and search with a real `pkg` client, also with signed packages, a second
  publisher, a damaged file, and the upstream cut off
- Serve a real `pkg` client from illumos: only the tests were run there
- Check on illumos that other users cannot reach the admin socket
- SMF service, which has to restart the server after a crash
- Measure on a real disk, and only optimize if it matters:
  - each file request updates the access time in the database
  - each catalog request reads the size and publisher from the database

## Known limits

- During the first sync, a search only covers the manifests fetched so far, and the
  client cannot tell.
- HTTP/1.0 clients, which includes some reverse proxies, cannot tell that search
  results are incomplete after a failure.
- Searches by POST (several queries at once) are not supported.
- Packages with version numbers above 64 bits are skipped.
- A crash while pruning or replacing a manifest can leave files that the database
  no longer knows.
- If the first fetch of a catalog fails, it is only retried when a client asks for
  it, or by `refresh`.
- State directories of older schema versions are refused, not migrated.

## Later

- `reconcile` admin command, safe while serving: finds orphan files, rows with
  missing files, and size mismatches, with an option to rehash contents.
  Reports by default; a repair mode adopts valid orphans, removes bad ones, and
  clears stale rows.
- Removing the manifests of packages that are no longer in a repo's catalog
- Fetching chosen packages completely in advance, for use while offline
- Read-ahead of a package's files when one of them is requested
- Automatic pruning policies
- Authenticated REST admin
