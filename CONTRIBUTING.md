# Contributing

Bug reports and pull requests are welcome. For anything security-related, see
[SECURITY.md](SECURITY.md) first.

## Before you open a pull request

```sh
cargo fmt --check
cargo clippy --all-targets   # pedantic lints are on, and CI treats warnings as errors
cargo test
scripts/e2e_radicale.sh      # the whole stack against a local CalDAV server (needs uv)
```

- A change in behaviour comes with a test that fails without it. `tests/server_tools.rs`
  drives the real server against an in-memory CalDAV server and is usually the place.
- Tests never talk to iCloud and never need credentials.
- Event text, calendar objects and tool arguments are untrusted input (see
  [SECURITY.md](SECURITY.md)). Arithmetic on stored values is checked, loops over stored data
  are bounded, and nothing a stored event says decides where credentials are sent.
- Updates edit the stored event line by line (`src/ical/build.rs`) so that whatever the
  server does not understand survives a write. Please keep it that way.
- New dependencies have to pass `cargo deny check` (`deny.toml`): permissive licences,
  crates.io only, maintained, no open advisories. A licence that is new to the project has
  to be added to `about.toml` as well, which the release uses to write the third-party
  notices.

## Releasing

1. Set the version in `Cargo.toml`, run `cargo check` so that `Cargo.lock` follows, and add
   a `## <version>` section to `CHANGELOG.md`.
2. Commit that to `main` and wait for CI.
3. Tag the commit `v<version>` and push the tag.

The release workflow (`.github/workflows/release.yml`) checks that the tag, `Cargo.toml` and
the changelog agree, builds and tests every target, attests the archives and publishes the
GitHub release. Starting the workflow by hand from the Actions tab rehearses all of that
without publishing anything.
