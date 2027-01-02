<!--
SPDX-FileCopyrightText: 2027 Chris Palmer
SPDX-License-Identifier: AGPL-3.0-only
-->

# Security

pbpd faces the network, reads files that could come from anyone, and keeps what people
read. Reports are welcome.

## Reporting a vulnerability

Please
[report it privately](https://github.com/red-oxide/play-by-play/security/advisories/new)
on GitHub, not in a public issue. Say at which version or commit it is, what an attacker
needs to start with (nothing, a paired device, an admin's, a file in the library, or an
account on the machine), how to reproduce it, and what it lets them do.

There's one maintainer, so these are aims: a reply within a week, and an assessment
within two. Please allow 90 days before disclosing it. Only the latest release gets
fixes.

## What's trusted

- **Strangers** who can reach the port can ask to pair, a few at a time, and ask for
  `/health` and the API's description. Nothing else.
- **Paired devices** see the whole library, and only their own user's places, marks,
  time and private collections. They can't use up the server with what they send.
- **Admins** can change books and let devices in. With uploads on they can add to one
  library, and never replace anything in it.
- **Files in the library** can be damaged or made to do harm. Reading one may fail, but
  not stop the server, or read or write anything outside the library. That holds for
  `pbp organize` too, which is root while others may be able to write to the library.
- **Audible, Audnexus and Open Library** are asked when an admin wants them to be. They
  can be wrong, but can't have the server fetch something from anywhere else.
- **The control socket** is root's and the service's own, and can do everything.

## Not in scope

- Plain HTTP on a network others are on: put a proxy with TLS in front of it
- `behind_proxy` without a proxy, which lets clients pick their own address
- Someone who floods the port with connections: that's for the proxy, or a firewall
- Advisories in dependencies it doesn't reach; `cargo deny` checks those in CI
