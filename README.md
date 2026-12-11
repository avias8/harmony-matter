# harmony-matter

Exposes the activities of Logitech Harmony hubs running the open-source
[Harmony-NG](https://github.com/iranl/harmony-ng) firmware as Matter devices, so Apple Home / Siri
and Google Home control them locally: no cloud, no Home Assistant.

`SPEC.md` is the source of truth for the design, the phases and the guardrails.

## Status

Phase 1 in progress.

- Done: hub client (list activities, current activity, `/ws` events, start activity, power off).
- Done: Matter bridge, first with fake activities. Added to Apple Home from an iPhone on
  2026-12-10; toggles work.
- Done: the bridge serves the real activities of the hubs in `config.toml`. On starts the
  activity, Off powers its hub off, and changes made with the remote show up. Confirmed in
  Apple Home on the Theatre Hub on 2026-12-10.
- Done: the bridge runs **on the hub itself** as a Harmony-NG plugin (needs a hub kernel with
  IPv6, see SPEC.md phase 2). The Theatre Hub has run it since 2026-12-11 with the pairing
  moved over from the PC. Tested alongside it on that hub: the PS3 over Bluetooth, driven by
  both its own Sony BD remote and the Harmony Ultimate's D-pad.
- Done: **Google Home** too, on the same bridge (multi-admin), since 2026-12-11.

### Adding it to Google Home as well

Google Home accepts this uncertified bridge only for a Google account that declares it:
1. In the [Google Home Developer Console](https://console.home.google.com), create a project and
   add a Matter integration: type Control Bridge, Vendor ID `0xFFF1`, Product ID `0x8001`.
2. In Apple Home, open the bridge's settings and choose **Turn On Pairing Mode**; it shows a new
   one-time code. (Without Apple Home, the first pairing code works as long as the bridge has
   no controller yet.)
3. In the Google Home app, choose **+** › **Device** › **Matter-enabled device** and enter that
   code. A Google Matter hub (Nest Hub, Nest Hub Max, ...) must be on the same network.

### The remote's smart-home keys

On a hub, a Harmony Companion, Elite or Ultimate Home remote's smart-home keys (Light 1,
Light 2, Plug 1, Plug 2, Dimmer + and −) show up in the Home apps as six buttons, with nothing
to set up: the plugin adds a "Matter buttons" device to the hub and binds each free key to it,
in every activity and in Off. In Apple Home, open a button and choose what a single, double or
long press does (a scene, a lamp, a curtain). Keys you bound to something else stay as they
are. Name the buttons with `buttons = ["Lights", "Curtain", ...]` in the plugin's
`config.toml`, or turn the setup off with `remote_keys = false`.

The dimmer rocker is also a real Matter dimmer switch, the "Dimmer" device: bound to a lamp, a
tap dims or brightens it a step and holding keeps going until you let go; bound to blinds, a
tap moves them a step and holding opens or closes them. Apple Home and Google Home cannot set
up such bindings yet; a controller like `chip-tool` can (SPEC.md 3.7). Turn it off with
`rocker = false`.

## Running the bridge on a hub (Harmony-NG plugin)

The hub needs a Harmony-NG 6.18 kernel built with `CONFIG_IPV6=m`, because the release kernel
has no IPv6. The change is proposed upstream as
[iranl/harmony-ng#438](https://github.com/iranl/harmony-ng/pull/438). With it, IPv6 stays off on
a hub until a plugin asks for it: the manifest's `"needs": ["ipv6"]` turns it on when the plugin
starts (and off from the next boot once the plugin is disabled or removed). The hub's IPv6
addresses are random and stable, not built from its MAC.

**What this opens.** The hub then has a global IPv6 address, with no NAT in front of it, and its
kernel has no firewall. The bridge listens on UDP 5540 (Matter) on `[::]`, so wherever the router
does not filter incoming IPv6, that port can be reached from the internet. Matter protects it:
nothing is controlled without a commissioned fabric's keys (CASE), and commissioning needs the
setup code (PASE). Harmony-NG's own web UI, API and SSH stay on IPv4. If your router lets
incoming IPv6 through, block UDP 5540 from outside your network. Until a Harmony-NG release
includes it, the [v0.1.0 release](https://github.com/avias8/harmony-matter/releases/tag/v0.1.0)
has these files for hubs on Harmony-NG v4.0.0:
- the IPv6 kernel and root image, with install and undo steps;
- the ready-made plugin archive.

To build the plugin yourself instead, build the MIPS binary (below), then pack it:

```
sh build/plugin/pack.sh <MIPS harmony-matter binary> .     # makes harmony-matter.tar.gz (< 1 MB)
```

Upload `harmony-matter.tar.gz` in the hub's web UI (Plugins & Marketplace, Upload Archive).
Alternatively, POST it to `/api/plugins/install` as `{"sha256": ..., "archive_base64": ...}`.
`hub_daemon` then starts it at every boot and restarts it if it stops. The plugin reaches the hub
over 127.0.0.1, so it needs no token.

- State: `/data/harmony/plugin-data/harmony-matter/` (kept across plugin and firmware updates;
  uninstalling the plugin deletes it). `config.toml` there is written on the first start.
- Log: `/tmp/plugins/harmony-matter.log` (RAM). The first start prints the pairing QR code there.
- To move an existing pairing from a PC: stop the PC bridge for good, and copy its `kv`,
  `commissioning` and `endpoints` into that folder before installing. The hub then serves the
  same Matter node, and the Home apps find it at its new address without pairing again.
- Two bridges with the same state must never run at once.

## Running the bridge on Windows

```
cargo run -- net-check                       # is the LAN adapter ready for Matter (IPv6)?
cargo run -- bridge --config config.toml     # prints the QR code and pairing code on the first start
cargo run -- pairing-code                    # shows them again
```

- **The bridge switches real equipment** when someone uses its devices in a Home app.
- `config.toml` lists the hubs. Each activity becomes one device, named after the activity
  (with the hub's label in front when two hubs have an activity of the same name).
- Only one bridge can run at a time (it needs UDP port 5540).
- When activities are added, removed or renamed on a hub, the bridge restarts itself.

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

Build for the hub itself (big-endian MIPS, static; needs Docker, installs nothing on the PC):

```
docker build -t harmony-matter-mips build/mips
docker run --rm -v "${PWD}:/src:ro" -v hm-mips-target:/target -v hm-mips-registry:/opt/cargo/registry harmony-matter-mips
```

The binary is `/target/mips-hub-linux-musl/hub/harmony-matter` in the `hm-mips-target` volume
(about 2 MB). It has only been run under emulation so far, never on a hub.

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

- `bridge`: from where the hub's `token` entry in the configuration says: `credman`
  (Windows Credential Manager), `env` (an environment variable) or `file`.
- `hub-check` and the live tests: the environment variable `HARMONY_TOKEN` if set, else the
  Credential Manager generic credential `harmony-ng/<host>`.

Tokens are never printed, logged or stored by this program. Do not put them in files in this folder.

## Layout

- `src/hub/`: hub client. `http.rs` and `ws.rs` are a minimal HTTP/1.1 and WebSocket client
  (the hubs speak plain HTTP on the LAN; this avoids a large dependency tree on the 64 MB hub).
- `src/secrets.rs`: token lookup. Platform specifics stay here.
- `src/bridge.rs`: the Matter node (rs-matter): Aggregator, one bridged endpoint per activity,
  and the tasks that follow each hub and send it commands.
- `src/buttons.rs`, `src/remote_keys.rs`: the remote's smart-home keys as Matter buttons.
- `src/rocker.rs`: the dimmer rocker as a Matter dimmer switch; `src/rocker_sim.rs` tests it
  against a simulated lamp and blind.
- `src/state.rs`: what is shown as On, and how hub events and Matter commands change it.
- `src/registry.rs`: the endpoint number of every activity, kept in the state directory.
- `src/config.rs`: the configuration file.
- `src/commissioning.rs`: setup passcode and discriminator, QR and pairing code.
- `src/netif.rs`: which network adapter Matter uses (Windows, and Linux for the hub).
- `build/mips/`: the Docker build environment and target description for the hub.
- `tests/fixtures/`: responses recorded from the real hubs with read-only requests.
- `build/plugin/`: the Harmony-NG plugin (manifest, start script, packer).

## Credits

Built on [Harmony-NG](https://github.com/iranl/harmony-ng) by iranl and contributors (MIT), the
open firmware that makes the hub's local API possible, and on
[rs-matter](https://github.com/project-chip/rs-matter) (Apache-2.0 OR MIT); `src/rocker_sim.rs`
is adapted from rs-matter's binding test (Apache-2.0).
Not affiliated with Logitech or the Connectivity Standards Alliance. The bridge uses the Matter
test vendor id (0xFFF1) and is not certified, so the Home apps call it an uncertified accessory.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT),
at your option. Provided as is, without warranty of any kind: it switches real equipment and
runs as root on the hub, so use it at your own risk.
