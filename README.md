# ipsmirror

A caching mirror for illumos IPS package repositories. It keeps a full copy of the
metadata and downloads package files when they are first requested, so that `pkg`
does not need many slow round trips to a distant server. What it has stored stays
available while the upstream is down.

- Serves several repositories, each with a main source and optional mirrors
- Gets each package file from the source that should deliver it first, and tries the
  others if that fails
- Checks manifests against the catalog, and package files against the manifests,
  before storing them
- Sends package files to the client while they are still being downloaded
- Answers `pkg search` from its own copy of the manifests
- Repositories can be added, changed and removed while it runs

Publishing is not supported. Each repository has a single publisher, and clients
connect over plain HTTP, unless there is a reverse proxy for TLS.

The tests pass on Linux and illumos, and a full `pkg update` through a server on
Linux worked. What is still untested is in [doc/status.md](doc/status.md).

## Quick start

Building needs Rust 1.92 or later and a C compiler (for SQLite and the TLS
library):

```sh
cargo build --release
```

Create `/etc/ipsmirror.toml`:

```toml
listen = "[::]:8080"
state_dir = "/var/ipsmirror"
```

Start the server, as a user that can write to the state directory:

```sh
ipsmirror serve
```

As the same user, add a repository. This fetches its catalog and all manifests in
the background:

```sh
ipsmirror repo add omnios/151060/core https://pkg.omnios.org/r151060/core
ipsmirror status
```

Then use it as the origin on the clients, instead of the upstream:

```sh
pkg set-publisher -G '*' -M '*' -g http://mirror:8080/repo/omnios/151060/core omnios
```

`ipsmirror help` lists the other commands, such as `prune` to free up space.
All settings are in [config.rs](ipsmirror/src/config.rs), and the design is
described in [doc/design.md](doc/design.md).

## License

[Mozilla Public License 2.0](LICENSE)
