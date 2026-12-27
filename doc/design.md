# ipsmirror design

Goals and background are in [TOP.md](TOP.md). This records the design decisions
made for the first release, and the milestones to get there.

## Client-facing behaviour

Clients configure ipsmirror as a publisher *origin*, not as a mirror, so that
metadata operations reach it instead of the upstream repository.

- Routes are `/repo/{repo name}/{endpoint}`. Repo names may span several path
  segments, so one catch-all route feeds our own path parser, which works on
  the raw path to keep percent-encoded package names intact.
- Served endpoints: `versions/0`, `publisher/0` and `/1`, `catalog/1`,
  `manifest/0` and `/1`, `file/0` and `/1`, `status/0`. `search` is passed
  through to the main source. Publishing is not supported.
- Publisher responses omit upstream origins and mirrors, so clients keep using
  this server.
- Clients connect over plain HTTP; TLS can be added by a reverse proxy.
  Upstream connections may use HTTPS.

## Metadata

- **Catalog refresh** happens on demand. A request for `catalog.attrs` triggers
  an upstream check if the configured cooldown has expired. The request waits
  for the result up to a timeout, then falls back to the last good catalog.
  Simultaneous requests share one check. An admin operation can force one.
- **Catalog commit**: download to a temporary location, verify every part, then
  switch to the new snapshot in one step. Catalogs are signed, so they are
  served byte-for-byte.
- **Manifests** are fetched eagerly in the background after a catalog change,
  with bounded concurrency. One requested by a client jumps the queue. They are
  stored on disk and parsed into SQLite.

## File store

- One content store is shared by all repos, two levels deep: the file with hash
  `aabbcc...` is stored at `aa/bb/aabbcc...`. The depth is not configurable.
  The store records a layout version, and the server refuses to open a layout
  it does not know.
- Commit sequence: write to temp, verify, fsync, rename. Leftover temporary
  files are removed at startup.
- Files are named by the hash of their *uncompressed* content, but clients
  verify the hash of the *compressed* bytes. Two repos could thus need different
  bytes under one name. This is detected, and a separate variant is kept.

## Disk and database consistency

- A file is added before its database row, and a row is removed before its file.
  A crash can leave an orphan file, but not a row pointing at nothing.
- If a file is missing or the wrong size when requested, its row is dropped and
  the file is fetched again.
- Disk paths identify the repo, package and hash (including variants), so
  content records can be rebuilt from disk. Only history, such as last access
  time, would be lost.

## Fetch engine

Tracks latency, throughput and errors per source. Picks the best mirror, retries
on others, then falls back to the main source. Duplicate requests are combined,
and content is streamed to the client while it is stored.

## Admin interface

Operations are plain typed request/response functions, exposed as JSON over HTTP
on a Unix socket and driven by subcommands of the `ipsmirror` binary.
Authenticated REST could be added later with another listener and an auth layer.
Pruning is manual: by name, age (last access, download, or publish date), size
or repo, with a dry-run mode. Files still used by another repo are kept.

## Technology

- axum serves both HTTP surfaces. The client-facing side is mostly raw files,
  the admin side needs a Unix socket, and logging uses tracing. Dropshot was
  considered, but it binds TCP only, logs via slog, and its main strength
  (typed JSON with OpenAPI) applies only to the admin side.
- tokio, reqwest with rustls, rusqlite with bundled SQLite, TOML configuration.
- Must run on Linux and illumos, so only portable POSIX functionality is used.

## Crates

- `ips-types`, `ips-manifest`, `ips-catalog`: IPS formats; parsing only, no I/O
- `ipsmirror-store`: disk and SQLite state
- `ipsmirror-fetch`: upstream fetch engine
- `ipsmirror-admin-api`: shared admin types
- `ipsmirror`: the server and admin commands

`ips-*` crates are generally useful; `ipsmirror-*` ones belong to this server.

## Milestones

1. Documentation and workspace
2. Parsing crates, tested against real repository samples
3. Store: schema, atomic commits, crash tests, listing of files and rows
4. Fetch engine, tested against slow, failing and corrupt sources
5. Server endpoints
6. Admin operations: status, refresh, prune
7. End-to-end run, then a check with a real `pkg` client on illumos

## Later

- `reconcile` admin command, safe while serving: finds orphan files, rows with
  missing files, and size mismatches, with an option to rehash contents.
  Reports by default; a repair mode adopts valid orphans, removes bad ones, and
  clears stale rows.
- Local search
- Read-ahead of a package's files when one of them is requested
- Automatic pruning policies
- Authenticated REST admin
