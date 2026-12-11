# harmony-matter

Exposes the activities of Logitech Harmony hubs running the open-source
[Harmony-NG](https://github.com/iranl/harmony-ng) firmware as Matter devices, so Apple Home / Siri
and Google Home control them locally: no cloud, no Home Assistant.

`SPEC.md` is the source of truth for the design, the phases and the guardrails.

## Status

Phase 1 in progress.

- Done: hub client (list activities, current activity, `/ws` events, start activity, power off).
- Next: Matter bridge with fake endpoints, then wiring it to the hubs.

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
- `tests/fixtures/`: responses recorded from the real hubs with read-only requests.
