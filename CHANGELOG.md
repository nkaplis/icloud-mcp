# Changelog

What changed in each release, newest first. The section for a version becomes the notes of
its GitHub release, so it is written for the people who use the server.

## 0.1.1

The server itself is unchanged; this release changes how it is distributed.

- The macOS binary is signed with a Developer ID and notarised by Apple, so a copy
  downloaded with a browser starts without its quarantine having to be cleared first.
- A release now carries one binary, for Macs with Apple silicon. On an Intel Mac or on
  Linux, build from source as the README describes.

## 0.1.0

The first public release.

- Lists calendars, lists and searches events (recurring events expanded into occurrences),
  and creates, updates and deletes events on an iCloud Calendar account over CalDAV.
- Writes to a recurring event must say whether they mean one occurrence or the whole series.
- Optional (`--allow-invitations`): inviting people to events and answering invitations,
  through iCloud's own scheduling. `--invite-domains` limits who can be invited.
- The app-specific password is kept in the operating system's keychain, or taken from
  `ICLOUD_APP_PASSWORD`.
- Calendar content is treated as untrusted: parsing and recurrence expansion are bounded, and
  credentials are only ever sent to the configured host and its iCloud domain.
- TLS offers the hybrid post-quantum key exchange X25519MLKEM768 first.
- Binaries for macOS (Apple silicon and Intel) and Linux (x86-64 and arm64, statically
  linked), each with a signed build attestation.
