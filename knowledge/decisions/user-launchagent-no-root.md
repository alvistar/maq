---
type: Decision
title: "The daemon runs as the user, never root"
description: "maq runs as a user LaunchAgent with a 0600 socket: freezing and measuring the user's own jobs needs no root."
status: stable
date: 2026-11-28
tags:
- launchd
- security
- root
- socket
sources: []
code_refs:
- src/service.rs
- src/daemon.rs
last_updated: 2026-11-28
stale_after: 2027-05-28
---

# The daemon runs as the user, never root

## Context and Problem Statement
membrake runs as a root LaunchDaemon with a 0666 socket. maq only reads the footprint of, and signals, processes the user started.
## Considered Options
- Root LaunchDaemon — more power than the job needs, and a socket any user can reach.
- User LaunchAgent.
## Decision Outcome
Chosen option: user LaunchAgent, label `maq`, socket mode 0600, peer checked with `getpeereid`. `maq service install` writes the plist; the Homebrew formula has no service block. Serialize plist and launchd
changes under one lock. A plist rename alone cannot keep a concurrent uninstall
from racing bootstrap and leaving a loaded service without its plist.
### Confirmation
The daemon refuses a peer whose uid differs from its own.
## Related
- [architecture](/architecture/architecture.md) — where the service sits
