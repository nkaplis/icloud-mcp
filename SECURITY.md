# Security

icloud-mcp holds the password to a calendar account and acts on it at the request of a
language model, so reports of security problems are very welcome.

## Reporting a problem

Please report it privately: open the repository's **Security** tab and choose **Report a
vulnerability**. Do not open a public issue for something that could be used against other
people's calendars.

Say what you did, what happened and what you expected, and include the calendar object or
the tool call that triggers it if there is one. You will get an answer as soon as the
maintainer can manage; this is a project maintained in spare time.

Fixes are made on the latest release only.

## What counts

The server is built on the assumption that two of its inputs are hostile:

- **Calendar content.** Anyone can put an event on your calendar by sending you an
  invitation. Nothing in an event may crash the server, stall it, make it send your
  credentials anywhere, or write calendar lines the tool call did not ask for.
- **Tool arguments.** The model may have been steered by text it read (in an event, on the
  web). Arguments are validated; free text cannot add attendees or other properties; people
  can only be invited when `--allow-invitations` is set, and only at `--invite-domains` when
  that is set.

A way around any of that is a vulnerability. So is anything that sends the app-specific
password to a host other than the configured CalDAV server and its iCloud domain, or over an
unencrypted connection.

Not in scope, because no server can prevent it: a model that is talked into misusing tools it
was legitimately given (deleting an event because an invitation's description said so, for
example). Keep your client's approval prompts on for the tools that write; the README's notes
explain what the server does to limit the damage.

## Checking a download

Release archives come with a `SHA256SUMS` file and a signed attestation that they were built
by this repository's release workflow from the tagged commit:

```sh
shasum -a 256 -c SHA256SUMS --ignore-missing
gh attestation verify icloud-mcp-*.tar.gz --repo nkaplis/icloud-mcp
```

From 0.1.1 on, the binary inside is also signed with the maintainer's Developer ID (team
`J7754952UR`) and notarised by Apple. macOS checks that by itself when a downloaded copy first
runs; to check it by hand:

```sh
codesign --verify --strict --check-notarization \
  --test-requirement='=notarized and certificate leaf[subject.OU] = "J7754952UR"' icloud-mcp
```
