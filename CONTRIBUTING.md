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
the changelog agree, builds and tests the binary (for Macs with Apple silicon), signs it with
the Developer ID certificate, has Apple notarise it, attests the archive and publishes the
GitHub release. Starting the workflow by hand from the Actions tab rehearses all of that,
signing included, without publishing anything.

Signing needs five secrets, kept on the `release` environment and not on the repository:

| Secret | What it holds |
| --- | --- |
| `APPLE_CERTIFICATE_P12` | the Developer ID Application certificate with its key, exported as `.p12` and base64-encoded |
| `APPLE_CERTIFICATE_PASSWORD` | the password of that `.p12` |
| `APPLE_API_KEY` | an App Store Connect API key (the contents of its `.p8` file), used to reach the notary service |
| `APPLE_API_KEY_ID` | the ID of that key |
| `APPLE_API_ISSUER_ID` | the issuer ID shown next to the team's keys in App Store Connect |
