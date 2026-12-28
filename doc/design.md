# ipsmirror design

Goals and background are in [TOP.md](TOP.md). This records the design decisions
made for the first release. What is left to do is in [status.md](status.md).

## Client-facing behaviour

Clients configure ipsmirror as a publisher *origin*, not as a mirror, so that
metadata operations reach it instead of the upstream repository.

- Routes are `/repo/{repo name}/{endpoint}`. Repo names may span several path
  segments, so one catch-all route feeds our own path parser, which works on
  the raw path to keep percent-encoded package names intact.
- Clients may insert the publisher before the operation, as in
  `/repo/{repo name}/{publisher}/catalog/1/...`. Both forms are accepted.
- A repo mirrors a single publisher. For a depot with several, add one repo for
  each, with the publisher in the URL of the source: `http://host/repo/pub`.
  A catalog with packages of several is refused, and the last good one stays.
- Requests for any other publisher get a 404, except for `versions/0`, which is the
  same for all. As long as there is no catalog, or an empty one, the publisher is
  not known, and any is accepted: a 404 would be final for clients that only have
  to wait for the first catalog.
- Caches may keep responses, but have to ask each time whether they are still
  current. A manifest can be signed again under the same name, and the name of a
  file does not tell how it was compressed. This includes errors: a file that is
  not found becomes available once its manifest is stored.
- Served endpoints: `versions/0`, `publisher/0` and `/1`, `catalog/1`,
  `manifest/0` and `/1`, `file/0` and `/1`, `search/1`, `status/0`. Publishing is
  not supported.
- Publisher responses omit upstream origins and mirrors, so clients keep using
  this server.
- Clients connect over plain HTTP; TLS can be added by a reverse proxy.
  Upstream connections may use HTTPS.

## Metadata

- **Catalog refresh** happens on demand. A request for `catalog.attrs` triggers an
  upstream check if the configured cooldown has expired. The request waits for the
  result up to a timeout, then falls back to the last good catalog. Simultaneous
  requests share one check. An admin operation can force one: it joins a check
  that is already in progress, and otherwise always gets the catalog with all its
  parts, even if it has not changed. This repairs any damage to the stored one.
  A catalog that turns out to be damaged when it is read is fetched again at once,
  in spite of the cooldown. The cooldown also starts when a check fails, unless no
  catalog is stored yet, as there would be nothing to serve meanwhile. It does
  start if the catalog has several publishers, as only an admin can resolve that.
  With a timeout of 0, the last good catalog is always served at once, and the
  check runs in the background.
- **Catalog commit**: download to temporary files, verify every part, then switch
  to the new snapshot in one step. Until then, the previous one stays. Nothing
  that `catalog.attrs` lists is requested before its own signature was verified.
  Catalogs are signed, so they are served byte-for-byte. One without the part that
  lists the packages is only accepted if it says that it has none.
- All files of a catalog share a limit of 1 GiB, which is charged as data arrives.
  A refresh thus fails as soon as it is exceeded, no matter how many downloads run
  in parallel. The limit is there to protect the disk. OmniOS core needs 1.1 kB
  per package version, so there is room for almost a million of these.
- To verify and parse metadata, a file is read into memory as a whole, but only
  one at a time for each repo.
- The upstream `Last-Modified` of metadata is kept as the modification time of
  the stored file and passed on, as clients use it for conditional requests.
- **Manifests** are fetched eagerly in the background after a catalog change,
  with bounded concurrency. One requested by a client jumps the queue. The next
  successful catalog check resumes with those that are still missing, even if the
  catalog is the same. A client and the background task may fetch the same manifest
  at the same time, and it is enough if one of them succeeds. They are stored on
  disk and parsed into SQLite. One that arrives after the catalog has changed, and
  lists another digest, is dropped.

## Search

- Searches only use the local state. They go through the text of the stored
  manifests of all packages in the current catalog. There is no index: this takes a
  fraction of a second for all of OmniOS core. Only without any catalog, a search
  has it fetched first, like other requests that need it.
- Each search has one thread, which reads one manifest after the other. The results
  are sent as they are found, ordered by package.
- Manifests that are not stored, or cannot be read, are left out, and not fetched
  for this. The log has their number.
- The number of simultaneous searches is limited for the server as a whole, and any
  more get a 503 at once. A search has to end within 60 seconds, with the time
  that the client takes to receive the results. Otherwise it fails with a 503, or
  the response is aborted if a part of it was sent already.
- Differences from the depot of pkg5: its results are in the order of its index. It
  lists an action twice if both sides of an OR find it, here it is listed once. It
  also accepts several queries at once by POST, which is not supported. Lines of a
  manifest above 1 MiB are not searched.

## File store

- One content store is shared by all repos, two levels deep: the file with hash
  `aabbcc...` is stored at `aa/bb/aabbcc...`. The depth is not configurable.
  The store records a layout version, and the server refuses to open a layout
  it does not know.
- Files are stored and served exactly as received. Repositories normally send
  them gzip-compressed, so the store benefits from that. We never compress a
  file ourselves: one that arrives uncompressed is kept that way.
- Received bytes must match the compressed hashes in the manifest, if it has any,
  as clients reject anything else; otherwise the source counts as having failed.
  Without compressed hashes, the uncompressed ones are checked, against the file
  as received or after decompressing it.
- Only files that appear in a stored manifest of the repo are fetched or served.
  A request for any other gets a 404, without contacting a source. Manifests of a
  former publisher, which was replaced along with the sources, do not count.
- All hashes a manifest lists for those bytes are checked, SHA-2 as well as
  SHA-1. A server-wide setting, on by default, controls the SHA-2 checks. When
  off, they are skipped wherever a SHA-1 hash covers the same bytes.
- Package files, manifests and catalog files are all stored in the same way: write
  to temp under a size limit, fsync, verify, rename. A temporary file is deleted
  if anything goes wrong or the download is cancelled, and leftovers of a crash at
  startup.
- Files are named by the hash of their *uncompressed* content, but clients
  verify the hash of the *compressed* bytes. Two repos could thus need different
  bytes under one name. This is detected, and a separate variant is kept, as
  `<name>.<SHA-256 of the stored bytes>`.
- A file whose name is not a SHA-1 hash, and for which no other hash is known,
  cannot be verified and is refused.

## Disk and database consistency

- Exclusion is done in the application, with mutexes and the database. File
  locks such as `flock` are not used. The database is opened in exclusive mode,
  which also keeps a second server out of the state directory.
- A mutex protects the data inside it; there is no `Mutex<()>`. Work that has to
  exclude other work on the same file or repo is tracked as explicit state, with
  a condition variable to wait on. Unrelated work does not wait, and waiting can
  be given a way to bail out.
- A file is added before its database row, and a row is removed before its file.
  A crash can leave an orphan file, but not a row pointing at nothing. This
  includes power failures: a file and all directories above it are synced first.
- The database has a schema version. State from before the first release is not
  converted: the server refuses to open it.
- Each repo has an ID that is never reused, and a revision that changes with its
  sources. Metadata is only stored while both are the same as when it was
  requested, so nothing from a removed repo or former source is kept.
- A new manifest or catalog is stored beside the old one. The database switches
  to it in one transaction, and only then the old files are removed. Manifests
  have their SHA-1 hash in the file name for this.
- If a file is missing or the wrong size when requested, its row is dropped and
  the file is fetched again.
- Disk paths identify the repo, package and hash (including variants), so
  content records can be rebuilt from disk. Only history, such as last access
  time, would be lost.

## Fetch engine

Tracks latency, throughput and errors per source. Package files come from the
source that is expected to deliver them first, the main source and mirrors alike,
and others are tried if it fails. The expected time is the latency plus the time
to transfer a file of that size, so latency decides for small files, and
throughput for large ones. Duplicate requests are combined, unless the manifests
have changed what they say about the file. Content is streamed to the client while
it is stored.

- A response counts for or against its source once the store has verified the
  content, so one that is complete but wrong is a failure. Local problems, or a
  change of the repo meanwhile, say nothing about the source.
- There is no minimum speed. A source that turns out to be slow is avoided for new
  requests as long as there is a faster one, but still used if it is the only one.
  Only a transfer that receives nothing at all for a while is given up.
- The number of parallel requests is configurable, both per source and in total.
  Requests that clients wait for go ahead of background fetches.
- Requests to a source share connections: multiplexed over HTTP/2 where the
  source supports it, otherwise over a pool of reused HTTP/1.1 connections.
  HTTP/1.1 pipelining is not used. The HTTP library does not support it, and one
  slow response would hold up all those behind it.
- Mirrors may lack files. One that does so several times in a row, or refuses
  requests, is avoided for a while like one that fails.

## Unreachable sources

Clients wait very long for a repository that does not respond, so this server
must not pass such delays on.

- Everything in the local state is served without contacting a source, also after
  a restart. This includes information about publishers.
- A request that needs an unreachable source fails quickly, with status 503, which
  clients do not retry.
- The cost of finding out that a source is down is paid once. From then on no
  client request waits for it: the last good catalog is served at once, and files
  come from other sources or fail immediately. Such requests also have the
  source probed in the background, by a small request at most every 10 seconds,
  until it answers again. As it may answer nothing but that, clients use it only
  if no other source works, until it has passed a test: when a client asks for a
  file, the same file, or the first MiB of it, is also requested from the failed
  source in the background. Such tests happen one at a time, and for each source at
  growing intervals of up to 5 minutes, or an hour if clients fail despite them.
- Without requests from clients, a source that is down is left alone. The first
  ones after a quiet time may thus still fail, or get the old catalog, although
  the source is back.
- With the `offline` setting, no source is contacted at all.

The catalog still lists all packages, as it cannot be changed. Installing one
whose files are not stored fails while it is being downloaded.

## Admin interface

Operations are plain typed request/response functions, exposed as JSON over HTTP
on a Unix socket and driven by subcommands of the `ipsmirror` binary.
Authenticated REST could be added later with another listener and an auth layer.

The socket is in the state directory, below a directory that only the user running
the server can enter. The subcommands find it through the configuration file of the
server, or by `--state-dir`. One left by an earlier run is replaced, which is safe
as the database is already locked at that point.

Repos, with the URLs of their main source and mirrors, are kept in the database
and managed with admin commands (add, change, remove, list), which take effect
without a restart. The catalog of a new repo, or from a new main source, is
fetched in the background at once. The configuration file only has settings of
the server itself, such as its listen address, state directory, limits and
timeouts.

While the server runs, it routes requests by a table of the repos in memory, and
only changes them through the owner of that table. Sources are checked before
anything is stored. The transaction that commits a change also reads all repos,
together with a number that increases with each change. The table is then replaced
by this, unless it already has a higher number. The order in which simultaneous
changes get there thus does not matter, and no lock is held while the database
works. Repos that did not change keep their connections, measurements and tasks.
A change is completed even if the admin command is interrupted. If a stored mirror
turns out to be unusable, the others and the main source are used without it.

Where the name of a repo equals that of another repo plus one of its publishers,
the URLs belong to the repo with the longer name.

Pruning is manual, and removes package files to free up space. They are selected
by package name, age (last access, download, or publish date), size or repo, with
a dry-run mode. Files also used by packages outside the selection are kept.
Each file is checked again in the transaction that removes it. If some cannot be
deleted from disk, the error says how many of those removed are left.
Manifests are not pruned, as those in the catalog would be fetched again.

## Failures and logging

A panic ends the process (`panic = "abort"`), and SMF or another supervisor starts
it again. Nothing tries to go on after one: it is a bug, and the store has to cope
with being killed anyway. A signal lets requests finish for a limited time, and a
second one ends the server at once.

Error messages do not contain their cause, but have it as their source. Whoever
shows an error adds the causes, so that each appears once. Logs do this with
`WithCauses`, as most log formats would drop them.

Logs go to stderr, as text, logfmt or JSON (`log_format`). `log_filter` selects
what is logged, and `RUST_LOG` overrides it. Requests are spans, so that their
details are also part of the events they lead to. With `trace_file`, the same spans
and events are also written to a file for Perfetto. It is for debugging only: it grows
without limit, and is replaced with each start, once the state directory is open and
thus not in use by another server. If logs or traces cannot be written, the server
goes on without them.

## Technology

- axum serves both HTTP surfaces. The client-facing side is mostly raw files,
  the admin side needs a Unix socket, and logging uses tracing. Dropshot was
  considered, but it binds TCP only, logs via slog, and its main strength
  (typed JSON with OpenAPI) applies only to the admin side.
- tokio, reqwest with rustls, rusqlite with bundled SQLite, TOML configuration.
- Tokio's mutexes (`tokio::sync::Mutex`, and `RwLock` likewise) are not to be
  used. Their guards can be held across an await, where a cancelled future
  releases the lock with the protected state half-changed, and one that is not
  being polled keeps it locked. Use `std::sync::Mutex` for short sections
  without awaits, and channels or a task owning the state for anything longer.
- Must run on Linux and illumos, so only portable POSIX functionality is used.

## Crates

- `ips-types`, `ips-manifest`, `ips-catalog`: IPS formats; parsing only, no I/O
- `ips-search`: search queries, and finding their results in a manifest; no I/O
- `ipsmirror-store`: disk and SQLite state
- `ipsmirror-fetch`: upstream fetch engine
- `ipsmirror`: the server and admin commands

`ips-*` crates are generally useful; `ipsmirror-*` ones belong to this server.

Kinds of tests that a crate does not have are disabled in its `Cargo.toml`
(`test = false`, `doctest = false`). As `cargo test` silently skips those, enable
them in the same change that adds the first such test.
