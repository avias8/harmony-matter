# harmony-matter

Exposes the activities of Logitech Harmony hubs running the open-source
[Harmony-NG](https://github.com/iranl/harmony-ng) firmware as Matter devices, so Apple Home / Siri
and Google Home control them locally: no cloud, no Home Assistant.

`SPEC.md` is the source of truth for the design, the phases and the guardrails.

## Status

Phase 1 in progress.

- Done: hub client (list activities, current activity, `/ws` events, start activity, power off).
- Done: Matter bridge with three fake activities (`harmony-matter bridge`). It talks to no hub.
  Added to Apple Home from an iPhone on 2026-12-10; toggles work.
- Next: wire the bridge to the hubs (SPEC.md phase 1 step 3).

## Running the fake bridge on Windows

```
cargo run -- net-check      # is the LAN adapter ready for Matter (IPv6)?
cargo run -- bridge         # prints the QR code and pairing code on the first start
cargo run -- pairing-code   # shows them again
```

- Matter needs **IPv6** on the LAN adapter. `net-check` says so if it is off.
- State (pairings, setup passcode) lives in `%LOCALAPPDATA%\harmony-matter`, or
  `--state-dir <dir>` / `HARMONY_MATTER_STATE`. It holds secrets: keep it out of this folder.
  Deleting it makes the bridge a new, unpaired device.
- Windows Firewall asks once per executable path; allow it (UDP 5540 for Matter, UDP 5353 for mDNS).
- An unpaired bridge accepts pairing for 15 minutes after it starts. Restart it to try again.

## Build and test

```
cargo build
cargo test
```

Read-only check of real hubs (never starts or stops anything):

```
cargo run -- hub-check 10.0.0.245 10.0.0.121 --listen 5
```

Read-only tests against real hubs (ignored by default):

```
$env:HARMONY_LIVE_HOSTS = "10.0.0.245,10.0.0.121"; cargo test live -- --ignored --nocapture
```

## Hub tokens

A hub with login on needs a personal access token (`pat_...`). The program reads it from:

1. the environment variable `HARMONY_TOKEN`, if set;
2. else, on Windows, the Credential Manager generic credential `harmony-ng/<host>`.

Tokens are never printed, logged or stored by this program. Do not put them in files in this folder.

## Layout

- `src/hub/`: hub client. `http.rs` and `ws.rs` are a minimal HTTP/1.1 and WebSocket client
  (the hubs speak plain HTTP on the LAN; this avoids a large dependency tree on the 64 MB hub).
- `src/secrets.rs`: token lookup. Platform specifics stay here.
- `src/bridge.rs`: the Matter node (rs-matter): Aggregator and bridged On/Off plugs.
- `src/commissioning.rs`: setup passcode and discriminator, QR and pairing code.
- `src/netif.rs`: which Windows network adapter Matter uses.
- `tests/fixtures/`: responses recorded from the real hubs with read-only requests.
