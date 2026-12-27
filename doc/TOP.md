Using the IPS packaging system on illumos can be somewhat frustrating:
Install/update actions which would result in only a handful of round trips to
the upstream package repo/mirror in other packaging systems (apt, pacman, etc)
resulting in dozens-thousands in IPS, due to its layout.  This makes latency to
the package mirrors, as well as its canonical repo, a key factor in local
package operation speed.  Another critical point: IPS mirrors do not expose the
same metadata info that the "main" repo does, forcing those metadata ops back
to the main, which may be located even further away (latency wise).

Do solve this, I'd like to create a caching IPS server, which unlike something
like a basic HTTP cache (squid, etc), can be intelligent about its contents.
It will mirror the metadata (doing refresh fetches when needed), and then pull
package contents on-demand.  It will also offer the admin means of
pruning/purging contents based on specified selection criteria (by name, age,
size, repo association, etc).  Package manifests will be stored on-disk, as
well as parsed into database records for easy querying.  Package contents will
be stored on disk (using a hierarchical dir structure, based on the CAS name,
something like aa/bb/cc/aabbcc..., since the files are each identified by a
hash.

Operations being done on behalf of the user, such as a metadata refresh, or
package download, will store into a temporary location, so the server is
resistant to state data corruption, should it be killed before completing the
operation and committing it to disk.

This repo mirror will serve one or more repositories, each with a configured
"main" source (where the metadata is sourced from) as well as 0 or more
mirrors, where package file contents can be downloaded from.


Technology choices:
- language: rust
- database: sqlite
- structured logging: tracing

API layout:
- /repo/{repo_name_path}/{endpoint} where repo_name_path is a path identifying
  the repo (for ex: omnios/151060/core) and endpoint is the IPS API endpoint
  (for ex: catalog/0/)

The repo is to be laid out as such:
- doc: documentation and notes about the project
- crates: "library" crates
- ipsmirror: the "main" server binary crate

Where it makes sense, independent functionality like parsing of IPS manifests
should be separated out into independent crates to make dev and testing easier


A clone of the `pkg5` source is located in the repo dir at `pkg5`, to be used
when specifics about the API and interfaces of the IPS protocol/format are
required.  Source code and docs are not to make references to this source,
however.
