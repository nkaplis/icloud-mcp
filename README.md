# icloud-mcp

[![CI](https://github.com/nkaplis/icloud-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/nkaplis/icloud-mcp/actions/workflows/ci.yml)
[![Audit](https://github.com/nkaplis/icloud-mcp/actions/workflows/audit.yml/badge.svg)](https://github.com/nkaplis/icloud-mcp/actions/workflows/audit.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A [Model Context Protocol](https://modelcontextprotocol.io) server, written in Rust, that
connects to your **iCloud Calendar** over CalDAV and exposes it to Claude (Claude Desktop,
Claude Code, or any other MCP client).

Claude can list your calendars, read and search events (with recurring events expanded into
occurrences), create, update or delete events, and, if you opt in, invite people to events and
answer the invitations you receive.

## How it works

- Talks to iCloud's CalDAV endpoint (`https://caldav.icloud.com`) with your Apple ID and an
  **app-specific password**; nothing goes through third parties.
- Runs over stdio using the official Rust MCP SDK ([`rmcp`](https://crates.io/crates/rmcp)).
- Stores the app-specific password in the macOS Keychain (or the platform equivalent) so it
  never has to live in a config file.
- Edits events surgically: an update rewrites only the properties you changed and leaves
  Apple's timezone definitions, attendees and `X-` extensions untouched.
- Treats recurring events carefully: Claude must say whether it means one occurrence or the
  whole series before anything is changed or deleted.
- Sends no email itself: with `--allow-invitations`, it writes the `ORGANIZER`/`ATTENDEE`
  lines that make iCloud's own scheduling (RFC 6638) email invitations, updates, cancellations
  and replies, the same mechanism Calendar.app relies on. Without the flag, Claude cannot add
  or remove attendees or answer invitations. Events that already have attendees are a separate
  matter: changing or deleting one makes iCloud notify the people on it, and deleting an
  invitation declines it, with or without the flag, exactly as in Calendar.app.

## Install

icloud-mcp runs on macOS and Linux.

**A release binary**, for a Mac with Apple silicon. Download the archive from the
[releases page](https://github.com/nkaplis/icloud-mcp/releases) together with `SHA256SUMS`,
check it, and put the binary somewhere on your `PATH`:

```sh
shasum -a 256 -c SHA256SUMS --ignore-missing    # the download is intact
gh attestation verify icloud-mcp-*.tar.gz --repo nkaplis/icloud-mcp    # and was built by this repository
tar -xzf icloud-mcp-*.tar.gz
install icloud-mcp-*/icloud-mcp ~/.local/bin/
```

The second check needs the [GitHub CLI](https://cli.github.com); it confirms that the archive
was built by this repository's release workflow from the tagged source. The binary is signed
with a Developer ID and notarised by Apple, so macOS starts a downloaded copy as it is; it
confirms the notarisation with Apple the first time.

**From source**, on an Intel Mac, on Linux, or if you prefer to. This needs Rust 1.89 or newer
and a C compiler (for the TLS library; see the notes below):

```sh
AWS_LC_SYS_USE_SYSTEM=0 cargo install --locked --git https://github.com/nkaplis/icloud-mcp
# or, in a checkout: cargo install --locked --path .
```

The variable makes the TLS library build from the source `Cargo.lock` pins. A checkout sets it
in `.cargo/config.toml`, which `cargo install --git` does not read.

## Set up

1. **Create an app-specific password**: sign in at <https://account.apple.com>, open
   *Sign-In and Security → App-Specific Passwords*, and generate one (for example "icloud-mcp").
   Your account needs two-factor authentication enabled, which it almost certainly already has.

2. **Store the password** in your keychain and verify the connection:

   ```sh
   ICLOUD_USERNAME=you@icloud.com icloud-mcp set-password
   ICLOUD_USERNAME=you@icloud.com icloud-mcp check
   ```

   `check` prints the calendars that were found. The first run may trigger a macOS Keychain
   prompt; choose *Always Allow*. macOS ties that permission to the binary, and may ask
   again after a new version is installed. On Linux the password is kept in the Secret
   Service (GNOME Keyring, KWallet and the like).

   If you would rather not use the keychain, or the machine has none, set
   `ICLOUD_APP_PASSWORD` in the environment instead.

3. **Add the server to your MCP client.**

   **Claude Code**

   ```sh
   claude mcp add icloud-calendar -e ICLOUD_USERNAME=you@icloud.com -- "$(which icloud-mcp)"
   ```

   **Claude Desktop** — add this to `claude_desktop_config.json` (see
   [`examples/claude_desktop_config.json`](examples/claude_desktop_config.json)); use the
   absolute path to the binary, because Claude Desktop does not inherit your shell `PATH`:

   ```json
   {
     "mcpServers": {
       "icloud-calendar": {
         "command": "/Users/you/.cargo/bin/icloud-mcp",
         "env": {
           "ICLOUD_USERNAME": "you@icloud.com",
           "ICLOUD_MCP_DEFAULT_CALENDAR": "Home"
         }
       }
     }
   }
   ```

   To let Claude invite people and answer invitations, add `"ICLOUD_MCP_ALLOW_INVITATIONS": "true"`
   to `env` (or pass `--allow-invitations`). iCloud then emails the other participants on your
   behalf, so the tools are off unless you ask for them.

Then ask Claude things like *"What's on my calendar this week?"*, *"Move Thursday's dentist
appointment to 3pm"*, *"Skip next Monday's standup"*, *"Add a weekly standup on Mondays at
9 for the next ten weeks"*, *"Invite Sam to Friday's planning meeting"*, or *"Accept the
invitation from Alex."*

## Configuration

Every option is a flag or an environment variable.

| Environment variable           | Flag                 | Default                      | Meaning |
| ------------------------------ | -------------------- | ---------------------------- | ------- |
| `ICLOUD_USERNAME`              | `--username`         | *(required)*                 | Apple ID email address |
| `ICLOUD_APP_PASSWORD`          | `--password`         | keychain entry               | App-specific password |
| `ICLOUD_MCP_TIMEZONE`          | `--timezone`         | system timezone              | IANA zone used to interpret and display times (e.g. `Europe/London`) |
| `ICLOUD_MCP_DEFAULT_CALENDAR`  | `--default-calendar` | none                         | Calendar (id or name) used by `create_event` when Claude does not name one |
| `ICLOUD_MCP_ALLOW_INVITATIONS` | `--allow-invitations` | off                         | Let Claude invite people to events and reply to invitations (iCloud emails them). Off, attendees cannot be added or removed; events that already have attendees still notify them when changed or deleted |
| `ICLOUD_MCP_ORGANIZER_EMAIL`   | `--organizer-email`  | the address matching the username, else the first listed | Address new invitations are sent from; must be one of the account's calendar addresses (`check` lists them). Events that already have an organizer keep it |
| `ICLOUD_MCP_INVITE_DOMAINS`    | `--invite-domains`   | any                          | Comma-separated domains (subdomains included) people may be invited at; a guard against a prompt-injected "invite attacker@…" |
| `ICLOUD_CALDAV_URL`            | `--caldav-url`       | `https://caldav.icloud.com/` | CalDAV discovery URL (any CalDAV server works, e.g. Radicale for testing). Must be `https://`; plain `http://` is accepted only for `localhost`/loopback, because the password travels with every request |
| `RUST_LOG`                     |                      | `info`                       | Log filter; logs go to stderr |

Commands: `icloud-mcp` (or `serve`) runs the server, `check` verifies credentials and lists
calendars, `set-password` / `delete-password` manage the keychain entry.

## Tools

| Tool             | What it does |
| ---------------- | ------------ |
| `list_calendars` | Calendars with ids, names, colours, read-only, "holds events" and "shared from another account" flags |
| `list_events`    | Events in a window (default: next 7 days, max 400), across all or one calendar, recurring events expanded into occurrences |
| `search_events`  | Case-insensitive text search over titles, locations and descriptions (default window: −30 days … +1 year) |
| `get_event`      | One event by id (or one occurrence, with `recurrence_id`), including the raw iCalendar data |
| `create_event`   | New event: title, start/end, location, description, URL, `RRULE` recurrence, reminders, attendees to invite, optional client-chosen id |
| `update_event`   | Change any subset of fields of one occurrence (`recurrence_id`) or a whole series (`whole_series`); empty string clears a field; moving `start` keeps the duration; `attendees` replaces the invitation list |
| `delete_event`   | Delete an event, one occurrence (`recurrence_id`) or a whole series (`whole_series`); attendees get a cancellation, or the organizer a decline |
| `respond_to_invitation` | Accept, decline or tentatively accept an invitation you received, for the whole series or one occurrence (`recurrence_id`) |

Conventions the tools follow:

- Times are RFC 3339 in the configured timezone; all-day events use `YYYY-MM-DD`.
  Inputs also accept local date-times without an offset (`2026-11-08T10:00`), interpreted in
  that timezone.
- `end` is exclusive. For an all-day event spanning the 20th and 21st, `end` is the 22nd.
  A listing window whose `end` date equals its `start` date covers that whole day.
- A `calendar_id` may be the id *or* the display name of a calendar, as long as the name is
  unique; ambiguous names are rejected with the candidate ids.
- Every occurrence of a recurring event carries the series `id` and its own `recurrence_id`.
  Writes to a recurring event must say what they mean: `recurrence_id` changes or removes
  that one occurrence (an override or `EXDATE` is written), `whole_series: true` changes
  every occurrence. A call with neither is rejected rather than guessed.
- Moving a whole series moves its skipped and edited occurrences along; a weekly rule pinned
  to weekdays (`BYDAY`) follows the new weekday, and an `UNTIL` bound moves too, so the series
  keeps its last occurrence. Clearing the recurrence discards them.
- An event keeps the timezone it was created in when it is moved or resized; you name the new
  time in your own zone and only the instant changes. A series therefore goes on following
  its own zone's clock.
- `reminders_minutes_before` is the complete list of display reminders; `[]` removes them.
- Long descriptions are shortened in listings (`description_truncated: true`); `get_event`
  returns the full text.
- Listings carry `warnings` when a calendar could not be read or a series could not be
  expanded, instead of failing or silently dropping data.
- Event ids are matched exactly; a prefix of an id is "not found", never a different event.
- Attendees (when enabled): `attendees` on `create_event` invites people; on `update_event` it
  is the complete new list, so people left out are uninvited and people who stay keep their
  replies. `[]` on a whole event or series uninvites everyone; on one occurrence it removes
  the guests but keeps the organizer, because every part of a series must name the same one,
  and a series must have an organizer before single occurrences can get extra guests. You
  are listed as organizer and chair; an event created elsewhere under another of your
  aliases keeps that organizer line. Your own addresses and duplicates are never written as
  guests. Only the organizer can change attendees, and only on calendars the account owns.
- Invitations you receive (someone else organised the event and listed you as an attendee)
  carry `my_response` (`NEEDS-ACTION` until answered). They can only be answered with
  `respond_to_invitation` or have their reminders changed; everything else is refused with a
  pointer to the organizer. Deleting one declines it. Events that merely carry a foreign
  organizer, such as an imported conference schedule, are ordinary events.
- `SEQUENCE` follows RFC 5545: it is bumped when the organizer changes times or recurrence,
  left alone for titles, notes, reminders and attendee changes, and never touched on a copy
  of somebody else's event.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets   # pedantic lints are enabled
cargo test                   # unit tests, mocked CalDAV client tests, and MCP tool tests
cargo deny check             # advisories, licences and sources (needs cargo-deny; policy in deny.toml)
```

`tests/server_tools.rs` drives the real server over an in-memory MCP transport against a small
in-memory CalDAV server, so the tool contract (schemas, scope rules, warnings, exact ids) is
covered by `cargo test`. To exercise the whole stack against a real CalDAV implementation,
`scripts/e2e_radicale.sh` starts a throwaway [Radicale](https://radicale.org) server (via
`uvx`, or `RADICALE_CMD=radicale`), creates two calendars and walks through every tool over
MCP stdio; CI runs it too, against the pinned versions in `scripts/e2e-requirements.txt`:

```sh
scripts/e2e_radicale.sh
```

CI (`.github/workflows/`) runs all of the above on macOS and Linux, checks that the crate
still builds with the Rust version `Cargo.toml` declares, and fails when a dependency has a
security advisory, has been yanked or is no longer maintained; that last check also runs
weekly, since advisories appear without the code changing. Actions are pinned to commits and
Dependabot proposes the updates.

### Layout

```
src/
  main.rs            CLI (serve / check / set-password / delete-password)
  server/mod.rs      MCP tool handlers, scope resolution, per-calendar error isolation
  server/types.rs    Tool parameters and results (their doc comments are the JSON schemas)
  caldav/            CalDAV client: discovery, PROPFIND/REPORT, PUT/DELETE, retries, multistatus parsing
  ical/component.rs  Reading calendar objects into components and properties
  ical/event.rs      Reading VEVENTs, timezone handling, reminders, output shape
  ical/attendee.rs   Attendee/organizer lines, email validation, replies, "which addresses are me"
  ical/recur.rs      RRULE validation, UNTIL normalisation, the recurrence set and its work budget
  ical/expand.rs     Recurrence expansion (RRULE/RDATE/EXDATE + overrides) and occurrence lookup
  ical/build.rs      Writing new events; editing series, single occurrences and exceptions
  ical/lines.rs      Content-line plumbing: folding, blocks, date forms, escaping
  time.rs            Parsing/formatting of user-facing date-times
  config.rs          Environment, keychain and timezone resolution
```

## Notes and limitations

- Timed events are written with `TZID=<IANA zone>` and no embedded `VTIMEZONE`, relying on
  iCloud resolving zones by reference (RFC 7809). This works against Radicale and a live
  iCloud account; if Calendar.app ever shows such an event at the wrong time, please open an
  issue.
- `TZID`s that are not IANA names (Outlook's `W. Europe Standard Time`, prefixed
  `/freeassociation…/Europe/Berlin`) are resolved leniently or, failing that, interpreted in
  the configured timezone, so series created elsewhere still expand.
- Timezone rules come from the operating system's zone database, so they follow system
  updates; a copy built into the binary is used where the system has none.
- A local time that the clocks skip is read as RFC 5545 has it: 01:30 on a night when 01:00
  jumps to 02:00 is 02:30. A time that occurs twice is the first of the two.
- Recurrence rules Claude writes must be valid RFC 5545 (`RSCALE` and `SKIP` are not
  supported); rules already on the calendar are read leniently, ignoring parts that are not
  understood.
- Free-text fields are escaped and URLs, recurrence rules, ids and email addresses are
  validated, so text that a model pastes from the web cannot inject `ATTENDEE`/`ORGANIZER`
  lines; those are only ever written from the validated `attendees` list.
- Invitations rely on iCloud's server-side scheduling: the organizer address must be one of
  the account's calendar user addresses (discovered from the principal; override with
  `--organizer-email`), attendees never change `SEQUENCE`, and replies are written as
  `PARTSTAT` changes on your copy. When iCloud refuses a write it names a precondition, and
  the error message explains it (for example that an attendee may only change their reply
  and reminders). Verified against Radicale, the in-process fake and, in November 2026, a
  live iCloud account, where the invitations and replies were delivered. The flag stays opt-in because it lets the
  model email real people.
- Only ASCII email addresses are accepted for attendees; internationalised addresses are not
  supported.
- Every address that is invited is logged at `info` level, so the server's stderr is an
  audit trail of who the model invited.
- Credentials are only sent to the configured host and to other hosts of the same iCloud
  domain (`*.icloud.com`, or `*.icloud.com.cn`), whether a redirect or an address in a server
  response points there; never to third-party hosts, never over plain HTTP after HTTPS, and a
  plain-HTTP discovery URL is refused at start-up unless it is a loopback address.
- Calendar content is untrusted input. Anyone can put text on your calendar by sending you an
  invitation, and Claude reads it. The server tells the model to treat event text as data, the
  invitation tools are opt-in, and `--invite-domains` limits who can be invited, but no MCP
  server can make a model immune to prompt injection: keep the flag off unless you need it,
  and keep your client's tool-approval prompts on for the tools that write.
- Stored events are parsed defensively: component nesting is capped, and durations and dates
  that do not fit are ignored instead of trusted. A series that repeats too often to list
  (more than 1000 times in the window; `FREQ=SECONDLY`, say), or whose rule takes too long
  to work out, is shown once at most, with a warning, so that a single invitation can neither
  push every other event out of a listing nor stall it.
- `--allow-invitations` decides who can be newly invited and whether invitations can be
  answered. It is not a switch for notifications: an event that already has attendees can be
  changed or deleted without it, and iCloud then tells them, as it does for Calendar.app.
  Claude is told to confirm such changes with you first.
- A write that a gateway answers with 502/504 is reported rather than retried, because it may
  have gone through; check with `get_event` before repeating it.
- TLS uses rustls with the aws-lc backend, which offers the hybrid post-quantum key exchange
  X25519MLKEM768 first. iCloud's CalDAV servers accept it (checked in January 2027), so the
  connection is protected against traffic being recorded now and decrypted by a quantum
  computer later. A server that does not support it gets a classical key exchange; the
  connection is not refused. This is about the key exchange only; how the server proves its
  identity (its certificate) is up to the server.
  aws-lc is written in C: building needs a C compiler (the Xcode command line tools on macOS,
  `gcc` or `clang` on Linux), and `.cargo/config.toml` makes a build in a checkout use the
  source pinned in `Cargo.lock`, never a copy installed on the machine. `cargo install --git`
  does not read that file, which is why the command under *Install* sets
  `AWS_LC_SYS_USE_SYSTEM=0` itself.
- Reminders (`VTODO`) lists are listed but flagged `supports_events: false`; tasks are not
  managed.
- The password is sent with HTTP Basic auth over TLS, which is how iCloud CalDAV works.
  Treat the app-specific password like a password: you can revoke it at any time from your
  Apple account page.

- Platforms: the server is developed and used on macOS. The Linux build passes the same
  tests, but its keychain integration (the Secret Service) has seen little real use. Windows
  is untested.

## Security

Please report vulnerabilities privately; [SECURITY.md](SECURITY.md) says how, and what the
server treats as hostile input. Changes are listed in [CHANGELOG.md](CHANGELOG.md), and
[CONTRIBUTING.md](CONTRIBUTING.md) covers pull requests and how a release is made.

## License

MIT; see [LICENSE](LICENSE). Release archives carry the licences of the libraries built into
the binary in `THIRD-PARTY-LICENSES.txt`.

icloud-mcp is an independent project. It is not affiliated with, endorsed by or supported by
Apple or Anthropic. iCloud is a trademark of Apple Inc.; Claude is a trademark of
Anthropic, PBC.
