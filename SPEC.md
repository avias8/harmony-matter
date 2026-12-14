# harmony-matter: spec

A small Rust program that exposes Harmony-NG hub activities as **Matter** devices, so that
**Apple Home / Siri** and **Google Home / Assistant** control them locally, with no Home
Assistant and no cloud.

Status: draft v1 (2026-12-10). Owner: the household's admin (the user). Implementer: an agent working from this spec.

---

## 1. Goal

"Hey Siri, turn on Play Xbox" or "Hey Google, turn off Watch Apple TV" works with:
- no cloud service in the control path (no Logitech, no Home Assistant, no Cloud Run);
- one small Rust program on the local network;
- in the end, that program running **on the Harmony hubs themselves**.

## 2. Current environment (facts, checked 2026-12-10)

### Hubs (Harmony-NG 4.0.0, Linux 6.18.65-harmony)
| | Hub 1: **Theatre Hub** (Theatre room) | Hub 2: **Living Room Hub** (Living Room) |
|---|---|---|
| IP (DHCP, reservation recommended) | 10.0.0.245 | 10.0.0.121 |
| Hardware | Harmony Hub, skin 97 | Harmony Hub "Creemore", skin 106 |
| Token (Admin PAT, named "Home Assistant") | Windows Credential Manager target `harmony-ng/10.0.0.245` | `harmony-ng/10.0.0.121` |
| Rollback backup | `../harmony-hub-v4.0.0/backups/10.0.0.245-20261210-194429` | `../harmony-hub-v4.0.0/backups/10.0.0.121-20261210-200342` |

Hub 1's activities today: Watch Apple TV, Play Switch 2, Play Xbox, SAT/CAT TV, SA/CD,
Listen to Vinyls, Control the Sony Reciever, Play PS3. Hub 2 has no activities since 2026-12-10: the previous
owner's setup (Watch TV, Watch Apple TV) was deleted on the hub. Activity ids are small numbers as strings ("1", "2", ...) and are only unique
per hub; identify an activity by hub id (`hub_id` of `/api/status`) plus activity id.

Hub hardware: Atheros AR9330, MIPS 24Kc, **32-bit big-endian**; uClibc 1.0.24 userland;
~41 MB RAM available; ~6.9 MB free flash in `/data` (overlay); `hub_daemon` already binds
UDP 5353 (mDNS, advertises `_harmony-ng._tcp`). **The release kernel has no IPv6** (built without
it; see `/usr/lib/kernel6/modprobe.sh` comment about `net-pf-10`). Kernel modules are supported.
Both hubs run an IPv6 build since 2026-12-11 (Phase 2).
SSH: `ssh -i ~/.ssh/harmony_owner_ed25519 -o UserKnownHostsFile=~/.ssh/harmony_ng_known_hosts root@<ip>`.

### Harmony-NG API
- REST + WebSocket on port **8089**; OpenAPI spec and full docs in the Harmony-NG repo:
  `docs/API.md` (https://github.com/iranl/harmony-ng). **Read it; do not guess routes.**
- Login is **on** for both hubs. Send `Authorization: Bearer pat_…`. Requests without it get 401.
- Known routes: `GET /api/status`, `GET /api/auth/me`, `GET /api/activities`,
  `GET /api/current_activity`, `/ws` (live events; the first frame is a `snapshot`, then
  `activity_state` and `config_changed` pushes). Start: `POST /api/activity` with
  `{"activity":"<id>"}`; power off: `POST /api/poweroff` with `{}` (both JSON only; a request
  during a transition is queued by the hub, answer `state: "queued"`).
- Every route the bridge uses is open to the `user` role (API.md 11.5), so a `user` token would
  be enough; today's tokens are admin.
- Each API answer closes its connection; at most 16 WebSocket clients and 8 request workers per hub.
- The tokens in Credential Manager are stored as UTF-16 text (36 characters).

### PC (Windows 11 Pro)
Rust 1.100 stable (rustup), Docker Desktop (WSL2), Python 3.14, Git, OpenSSH, 7-Zip.
32 GB RAM, 24 threads. Hyper-V Manager is **not** enabled.

Network, as found 2026-12-10 (`harmony-matter net-check` shows the current state):
- Two adapters on the home LAN: `Ethernet 2` (10.0.0.67, wired) and `MediaTek Wi-Fi 7`
  (10.0.0.177). The bridge uses the wired one; `HARMONY_MATTER_INTERFACE` names another.
- IPv6 was unbound (`ms_tcpip6` off) on both LAN adapters; the user enabled it on `Ethernet 2`
  on 2026-12-10 (still off on the Wi-Fi adapter). Matter needs IPv6 (Apple's controllers reach
  accessories over IPv6 link-local): without it the bridge cannot be found.
- `Ethernet 2` has several global IPv6 addresses besides its link-local one. rs-matter
  advertises at most 4 and drops the rest, so `src/netif.rs` puts the link-local one first.
- Virtual adapters are present (WSL vEthernet with a link-local IPv6 address, VPN adapters);
  the bridge must never pick them.
- Both LAN connections have the Windows network category **Public**.
- UDP 5353 is already bound by Windows' own mDNS (`Dnscache`, svchost) and by another app.
  rs-matter's built-in responder binds it too, with address reuse, and coexists: checked with
  an mDNS query from the PC, which got the bridge's `_matterc._udp` records (port 5540,
  `VP=65521+32769`, `CM=1`) over IPv4 and IPv6. No Bonjour or other service is needed.
- Windows Firewall: the first run of the bridge raised the "allow this app" prompt and the user
  allowed it. That made two inbound Allow rules (TCP and UDP, Public profile) **for that one
  executable path** (`target\debug\harmony-matter.exe`). A release build, or the installed
  service of step 5, is another path and needs its own rule.

### Home ecosystems
- Apple: **Apple TV is the Apple home hub** (confirmed by the user).
- Google: a **Nest Hub Max** and **Nest Mini speakers**.
  Both kinds can act as Google Matter hubs for Matter-over-Wi-Fi/Ethernet devices; check Google's
  current list (https://support.google.com/googlehome/answer/12391458) for the exact models.
- Out of scope for v1: Meross MSH400 (HomeKit-only), SwitchBot Hub Mini, SwitchBot Universal Remote.

## 3. Design

### 3.1 Stack
- **rs-matter** (https://github.com/project-chip/rs-matter), pinned to the release `=0.5.1`
  (tag v0.5.1; the main branch has breaking changes after it). `src/bridge.rs` is adapted from
  that tag's `examples/src/bin/bridge.rs` (Aggregator + Bridged Nodes).
- rs-matter on Windows: its own adapter listing (`GenericNetifs`) reports no MAC address, misses
  link-local IPv6 addresses and takes any adapter. `src/netif.rs` replaces it (Windows
  `GetAdaptersAddresses`), choosing the wired LAN adapter, else Wi-Fi.
- An unpaired bridge opens its commissioning window at start for 15 minutes. After that,
  restart it to pair. rs-matter logs the setup code at each such start; the program silences
  that log module and shows the code itself (first start, and `harmony-matter pairing-code`).
- OnOff state changes that come from the hub reach Matter through `OnOffHooks::run` with
  `OutOfBandMessage::Update(bool)`; the fake bridge already uses this path.
- Async runtime: whatever rs-matter's examples use; keep the dependency set small.
- HTTP/WS client to the hubs: plain HTTP (the hubs are plain HTTP on the LAN). Implemented by
  hand in `src/hub/` (HTTP/1.1 and RFC 6455 text frames) on `async-io`, the runtime of
  rs-matter's examples, so no second runtime and no HTTP/WebSocket crates are pulled in.
- One crate, one binary `harmony-matter`. Code must build for:
  - `x86_64-pc-windows-msvc` (phase 1 runtime),
  - `x86_64-unknown-linux-gnu` (dev/test, Docker),
  - the hub (phase 3): big-endian MIPS32r2, static musl, built with nightly and
    `-Zbuild-std` from the target description `build/mips/mips-hub-linux-musl.json`.
    Rust's own `mips-unknown-linux-musl` cannot be used as it is: it is soft-float, while the
    hub's userland and Bootlin's musl C library use the hard-float ABI (the hub's CPU has no
    FPU; the kernel emulates it, `CONFIG_MIPS_FP_SUPPORT=y`). The target has no 64-bit atomics.
  Keep platform specifics (secret lookup, service install) behind small modules.

### 3.2 Matter model
- One Matter node (the bridge): endpoint 0 (root), endpoint 1 **Aggregator**, then one
  **Bridged Node** endpoint per activity, device type **On/Off Plug-in Unit** (Google shows it
  as an Outlet; Apple as an Outlet/Switch). Make the device type a config option
  (`plug` | `light`) in case one ecosystem presents it better.
- Each bridged endpoint: OnOff cluster, Bridged Device Basic Information (NodeLabel = activity
  name, Reachable = hub reachable), Descriptor.
- Optional, later: one "Hub power" endpoint per hub (Off = power off). Not in v1.
- Buttons (3.6): endpoints 2 to 8, one **Generic Switch** Bridged Node per configured button,
  so they never collide with the activities (from 10) and never move.
- The Rocker (3.7): endpoint 9, a **Dimmer Switch** and **Window Covering Controller**.
- Vendor ID **0xFFF1** (test), Product ID **0x8001**: the test device attestation certificate
  that ships with rs-matter is issued for exactly FFF1/8001, so another PID would fail
  attestation. Discriminator and passcode generated once and persisted (state directory, file
  `commissioning`); never the spec's well-known defaults (20202021, 3840).
- Commissioning **on-network** (no BLE): print the QR payload and manual pairing code on first
  start and on demand (`harmony-matter pairing-code`). Must support **multi-admin** so Apple
  Home and Google Home both control the same bridge (commission into one, then "share" or open a
  commissioning window from the other).
- Persist fabrics, ACLs, counters and IDs to a small on-disk store (config dir on Windows,
  `/data/harmony-matter/` on the hub). Survives restarts and upgrades.

### 3.3 Behaviour
- Activities on one hub are **mutually exclusive**:
  - OnOff → On: start that activity on its hub.
  - OnOff → Off: power the hub off **only if** that activity is the hub's current activity;
    otherwise just report Off.
  - After any change, all endpoints of that hub reflect the hub's real current activity.
- **State comes from the hub, not from guesses.** Subscribe to each hub's `/ws` events. The
  first frame of `/ws` is a snapshot with the current activity, so no extra read of
  `current_activity` is needed on connect and reconnect. Activity changes from the physical
  remote, the web UI or another app must appear in Apple Home and Google Home within ~1 s.
  - A settled `activity_state` (idle or running) is the truth. While a switch runs, its
    `activity` is still the previous one, so the bridge takes the target from
    `activity_progress` and shows it as On at once.
  - A Matter command changes what is shown before the hub answers; if the hub refuses the
    command, the bridge reads `current_activity` and shows that.
- Hub unreachable: mark its endpoints Reachable=false; reconnect with backoff (cap ~30 s).
  "Reachable" means the event stream is connected. Commands for an unreachable hub fail, so
  the Home app shows the failure.
- Activity list changes (added/renamed/removed on the hub): re-read on reconnect and on a
  `config_changed` event that lists `activities`. The bridge then restarts itself (it starts
  a new copy of the program): rs-matter 0.5.1 takes the endpoint list once per process.
  Endpoint IDs stay stable per (hub id, activity id): the mapping is kept in the file
  `endpoints` in the state directory, numbers start at 10 and are never reused, so Home apps
  keep names, rooms and automations. The file also lets the bridge start while a hub is
  unreachable.
- Names: NodeLabel = activity name, prefixed by a per-hub label from config only if two hubs
  share an activity name. NodeLabel holds 32 characters; longer names are cut.
- Commands are idempotent and serialised per hub (no overlapping starts). A newer command
  replaces one that is still waiting.

### 3.4 Configuration
TOML file, e.g.:
```toml
device_type = "plug"          # plug | light
[[hub]]
label = "Theatre Hub"
room = "Theatre"
host = "10.0.0.245"
token = { credman = "harmony-ng/10.0.0.245" }   # Windows; or { env = "HUB1_TOKEN" } or { file = "/data/harmony-matter/token" }
[[hub]]
label = "Living Room Hub"
room = "Living Room"
host = "10.0.0.121"
token = { credman = "harmony-ng/10.0.0.121" }
```
The file is `--config <file>`, else `HARMONY_MATTER_CONFIG`, else `config.toml` in the state
directory. `port` is optional (default 8089). Unknown keys are errors. This home's file is
`config.toml` in the repository; it holds no secrets.

On the hub itself (phase 3) the bridge talks to `127.0.0.1:8089` and needs no token: requests
from `127.0.0.1` are always admin (API.md section 11).

### 3.5 Secrets and logging
- Never log or print tokens, Matter passcodes after first display, or fabric keys.
- Logs: concise, levels via env (`RUST_LOG`). On the hub, log to syslog or a small rotating file
  in `/tmp` (RAM), never to flash in a loop.

### 3.6 Remote keys as buttons

With automatic remote keys enabled, a remembered PS3 Blu-ray remote also makes
the hidden Matter button device available at bridge startup. Pair before
starting the bridge. On a PS3-only Hub no hardware keys are assigned
automatically. Use the desktop mapper to choose the buttons. The existing
button order, configured names and endpoint allocation still apply.

The stock hub sent the remote's smart-home keys to a cloud gateway (SmartThings, for the
Meross lamps and SwitchBot curtains of this home). Harmony-NG has no such integration, and
the lights are already in Apple Home and Google Home, so the bridge hands the keys to them.
It is set up by itself: on a hub whose remote has smart-home keys, the keys just show up as
buttons in the Home apps.
- Keys: the Harmony Companion, Elite and Ultimate Home (`/api/rf/status` models `companion`,
  `elite`, `ultimate_home`) have Light 1, Light 2, Plug 1, Plug 2 (`Ha1` to `Ha4`: the 2x2
  pad numbered down each column, lights left, plugs right) and the dimmer rocker (`RockerUp`,
  `RockerDown`). Key N presses button N. Ha2 is Light 2 at endpoint 3 and Ha3 is Plug 1 at
  endpoint 4. Existing button numbers and bindings stay in place.
- Buttons: endpoints 2 to 8, one Generic Switch Bridged Node each, with the Switch cluster's
  MomentarySwitch, Release, LongPress and MultiPress features (MultiPressMax 2); NodeLabel is
  the button's name, always Reachable. Home apps assign each press to scenes or devices.
  `buttons = [...]` in the config names them (at most 7); without it, on a hub with such a
  remote, there are six, named after the keys' labels.
- Setup (`remote_keys = true`, the default; only as a hub plugin, for the hub at
  `127.0.0.1`), at every start: the hub gets the plugin's "Matter buttons" device (manifest
  `device_definition`, commands `Button1` to `Button7`, keyCode
  `PLUGIN:harmony-matter:ButtonN`, hidden on the remote) if it has none, and each key-map
  slot of such a remote gets its free keys bound to the device's buttons in its `"-1"` entry,
  so they work in every activity that does not bind them and in Off (API.md 7.6). A key the
  user bound is never changed. A map in the old layout, or with one activity and no `"-1"`
  entry (where a `"-1"` entry would change which keys fall back to that activity), is left as
  it is, with a warning in the log. A remote paired later is picked up at the next start.
- `hub_daemon` sends each press as a datagram to the socket `HARMONY_SOCKET`, which the
  plugin binds (docs/PLUGINS.md). Actions: `press`, `repeat`, `release`, `tap`.
- Events: a press sends InitialPress; a release within 0.7 s ShortRelease, then
  MultiPressComplete(1) when no second press starts within 0.4 s; a second press sends
  InitialPress, MultiPressOngoing(2), and its release ShortRelease, MultiPressComplete(2).
  Held 0.7 s: LongPress, then LongRelease. A held key with no repeat or release for 2 s is
  released (the hub's own rule for lost releases).
- Off the hub (no `HARMONY_SOCKET`) configured buttons exist but nothing presses them.
- **Installed on the Theatre Hub on 2026-12-11** (0.2.0, user's OK): at its first start the
  bridge created device 7 "Matter buttons" and bound the six keys in slot 1 (the Companion);
  slot 2 (an Ultimate One, no such keys) was left alone. Compared with copies taken before:
  only `activities/-1` was added to the slot 1 map and one device to `devices.json`. Apple
  Home shows the six buttons and offers Single, Double and Long Press for each (it shows
  "Dimmer +" as "Dimmer"). **Not yet checked:** a real key press. The hub had not heard from
  the Companion since `hub_rf` started (0 key events). Side note: the Companion's own activity
  keys are bound in the slot 2 map, not its own, so they may do nothing until that is sorted.
- **Key press tried on 2026-12-11** (Light 1 tap, double tap and hold, Dimmer + tap): nothing
  reached the bridge. The Theatre Hub's slot 1 still showed 0 radio frames, the Living Room
  Hub heard nothing either, while the Ultimate One in slot 2 was heard normally. Nothing works
  on the Companion, so its coin cell is probably flat; try again with a new battery before
  suspecting the pairing.

### 3.7 The rocker as a dimmer
The Home apps can give a button's presses only to scenes and on/off actions, so the Dimmer +
and − buttons cannot dim a lamp or move a blind by degrees. Matter's own answer is a dimmer
switch that sends commands to the devices it is bound to, as a wall switch does. The bridge
has one, the Rocker, next to the two buttons, which stay.
- Endpoint 9: device types Dimmer Switch (0x0104), Window Covering Controller (0x0203) and
  Bridged Node; server clusters Descriptor, Identify, **Binding** and Bridged Device Basic
  Information (NodeLabel "Dimmer"); client clusters OnOff, Level Control and Window
  Covering. Present when there are at least six buttons and `rocker = true` (the default).
- It follows buttons 5 and 6 (the `RockerUp` and `RockerDown` keys of 3.6): up brightens or
  opens, down dims or closes. Each event goes to every device bound to endpoint 9, by the
  binding's cluster:
  - Level Control (also a binding without a cluster): a tap (ShortRelease) is
    StepWithOnOff by 25 of 254 (about 10 %) in 0.3 s; a hold (LongPress) is MoveWithOnOff at
    64 a second; its release (LongRelease) is StopWithOnOff.
  - Window Covering: a tap reads CurrentPositionLiftPercent100ths and sends
    GoToLiftPercentage 10 % further (all the way when the position is not known); a hold is
    UpOrOpen or DownOrClose; its release is StopMotion.
  - OnOff: up is On, down is Off.
- The bridge opens a CASE session to each bound node itself (found over mDNS), so the bound
  device's ACL must let the bridge's node operate it, which is what a controller writing the
  binding does. One device that does not answer within 8 s does not hold up the others.
- Group bindings are skipped with a warning for now (they need group keys and counters).
- **Who writes the bindings:** Apple Home and Google Home do not configure bindings (Matter
  1.4) and may hide the Rocker. Today that takes a controller that does, such as `chip-tool`
  (`chip-tool binding write binding ...` on the bridge plus an ACL entry on the lamp or
  blind). This is ahead of the Home apps on purpose; the two buttons keep working meanwhile.
- **Checked** (`cargo test rocker_sim`): three Matter stacks in one process, the Rocker, a
  node with a dimmable lamp and a blind, and a controller that commissions both, writes the
  ACL and the two bindings. Taps, holds and releases go through the bridge's own sending
  code, over CASE and (stub) mDNS, and the controller reads back the lamp's level and the
  blind's position. **Not yet checked:** a real lamp or blind, and how each Home app shows
  endpoint 9.
- Size: sending commands brings in rs-matter's CASE initiator and IM client. The hub binary
  went from 2,101,484 to 2,298,104 bytes and the plugin archive to 996,591 bytes, under the
  hub's 1,048,576-byte upload limit (`PLUGIN_UPLOAD_MAX_BYTES`) with about 50 KB to spare.
  The next large feature may need room made first.
- **Room made on 2026-12-11** (measured with an unstripped hub build, code summed by crate):
  the hub build has no unwind tables (`.cargo/config.toml`; it aborts on a panic and is
  stripped, so they did nothing): 114 KB of binary, 57 KB of archive. And the Rocker passes
  its crypto to `Exchange::initiate` as rs-matter's commissioner does, so the CASE initiator
  is compiled once less: 8 KB of archive. Both together, with the pairing of 3.8: archive
  1,020,130 bytes, 28 KB under the limit. The slimmer binary ran on the Theatre Hub from
  `/tmp` (help, net-check, read-only hub-check; 1.8 MB RSS) and was removed. Further cuts,
  measured or estimated, kept for later: warn-level logging (12 KB of archive, loses the info
  log), the config file in JSON instead of TOML (about 17 KB), no QR in the log (about 5 KB),
  one sending path in `rocker::send` instead of ten (about 10 KB).
- **Installed on the Theatre Hub on 2026-12-11** (0.3.0, user's OK): endpoint 9 came up
  next to buttons 2 to 7 and activities 10 to 17, 2.3 MB RSS, no restarts; Apple (fabric 1)
  and Google (fabric 3) subscribed again. The devices and both key maps were unchanged,
  compared with copies taken just before. Nothing is bound to the Rocker yet.
- **Apple Home (iOS 26, 2026-12-11)** shows the Rocker as "Dimmer" with a house icon and a
  "Child Lock" Unlocked/Locked control of Apple's own making (nothing in the Rocker serves
  it, and no request reached endpoint 9), no actions, and it cannot be an automation's
  trigger. So in Apple Home today the rocker is used through the Dimmer + and − buttons.

## 4. Phases and acceptance

### Phase 1: bridge on the PC (Windows)
1. Hub client: list activities, read current activity, follow `/ws`, start activity, power off.
   Unit tests against recorded responses; an integration test behind a flag against the real hubs.
   **Done 2026-12-10.** Start and power off are not yet tried on a real hub.
2. Matter bridge with fake activities: commission into **Apple Home** from an iPhone; toggles work.
   **Done 2026-12-10** (confirmed by the user). The pairing survives a restart.
3. Wire to real hubs: Siri on/off starts/stops real activities; remote-initiated changes show up.
   **Done 2026-12-10** on the Theatre Hub (confirmed by the user). Checked: unit tests, and read-only against both hubs (endpoints
   planned, event streams followed, state agrees with `current_activity`). Confirmed by the
   user on 2026-12-10: the pairing survived the restart, the ten activities appear in Apple
   Home, On from Apple Home started "Watch Apple TV" on the Theatre Hub, and Off made the
   hub run its power off (the hub answered `stopping`). The projector stayed on: its power-off
   sequence on the hub needs a pause between its two Off presses, a hub configuration matter
   handled outside this project. When the Living Room Hub's activities were deleted on the
   hub, the bridge restarted itself and dropped their two endpoints (18 and 19, which stay
   retired). Also confirmed by the user on 2026-12-10: with the pause added on the hub, Off
   switches the projector off, and switching from one Theatre activity to another works.
   Changes made with the physical remote show up in Apple Home. Not yet checked: the
   Living Room Hub once it has activities again.
4. Multi-admin: add the same bridge to **Google Home** (needs a Google Home Developer Console
   project with a Matter integration for VID 0xFFF1 / the chosen PID, and a Google Matter hub).
   **Done 2026-12-11** with the bridge on the Theatre Hub (confirmed by the user):
   - Setup: a Developer Console integration "Control Bridge", VID 0xFFF1, PID 0x8001. Apple
     Home's "Turn On Pairing Mode" opened an enhanced commissioning window, and the Google Home
     app added the bridge with that code through the Nest Hub Max.
   - Result: Google became fabric 3 next to Apple's two, and subscribed. A start of "Watch Apple
     TV" from Google Home worked.
   - Pairing log: Google's first attempt timed out after Add NOC and was rolled back by the
     fail-safe; its retry completed. Google also read two attributes the bridge does not have
     (General Commissioning attribute 12, and a Google vendor cluster); that did not stop it.
   - The old Logitech-cloud "Harmony" link in Google Home (8 offline devices) was unlinked by
     the user.
5. Run as a Windows service or scheduled task at boot; Windows Firewall rules for the Matter
   port (UDP 5540) and mDNS. Investigate coexistence with Windows' own mDNS on 5353.

Acceptance: from a cold PC boot, Siri and Google Assistant can start and stop every activity on
both hubs; state stays correct when the physical remote is used; restart keeps pairings.

### Phase 2: IPv6 on the hub kernel (hub 2 first)
- Build the Harmony-NG 6.18 kernel with `CONFIG_IPV6=m` (module, so it loads only when used and
  does not slow Wi-Fi association) using the Harmony-NG repo's build (Bootlin toolchain), in
  Docker/WSL2. Same config otherwise; check the image still fits the flash layout.
- Install on **hub 2 (10.0.0.121)** with `tools/install_kernel6.py`, only after the user
  confirms. Verify `/proc/net/if_inet6`, link-local address on `ath0`, Wi-Fi connect time unchanged,
  all hub services healthy. Then hub 1.
  `--force` is not needed: on a 6.18 hub the tool hashes the kernel and root partitions and
  writes what differs from the images given with `--files`.
  **Installed on hub 2 on 2026-12-11** (user's OK), from the v4.0.0 release's
  `tools/install_kernel6.py --files <folder> --no-deploy`. The folder held the release's
  `static/hub_util` and rescue scripts plus the IPv6 kernel and root images. The IPv6 build was
  made with Ubuntu 24.04's gcc 12.4, the compiler of the release kernel (SHA-256: kernel
  `981df91b…`, root `8a617d4c…`). Before: the hub's partitions held the v4.0.0 release images
  exactly, so going back is the same tool with the release's own `kernel6` folder. After:
  both partitions hash to the new images; `ipv6` loads at boot; `ath0` has a link-local
  address, a SLAAC global address and a default route; `hub_daemon`, `hub_rf` and `hub_btstack`
  run. Nothing new listens on IPv6 (SSH and 8089 stay IPv4 only). Not measured: Wi-Fi connect
  time (the boot log reached "Device setup complete" at about 73 s).
- Write up the change so it can be offered upstream to Harmony-NG (the user decides whether to post).

### Phase 3: bridge on the hub
- Cross-compile for the hub (big-endian MIPS, see 3.1), static, `opt-level="z"`, LTO,
  `panic="abort"`, stripped. Budget: binary < 2 MB, RSS < 8 MB, idle CPU ~0%.
  **Build done 2026-12-10**, in Docker (`build/mips/`, see README): 2,035,944 bytes
  (1.94 MiB), 907 KB gzipped, statically linked. Debug and trace log text is compiled out of
  optimised builds to get there. Run under QEMU user emulation (`qemu-mips -cpu 24Kf`): the
  commands work, a request reaches a real hub, the bridge finds the network interface and
  starts Matter and mDNS.
  **Run on hub 2 on 2026-12-10** from `/tmp` (RAM, removed afterwards; kernel 6.18.65, no
  IPv6 yet): the binary starts, `net-check` picks `ath0` and reports the missing IPv6,
  `hub-check 127.0.0.1` reads the hub and follows `/ws` without a token (role admin), using
  1.8 MB of memory. The hub has about 41 MB of memory available and 7 MB of flash free.
  **Bridge run on hub 2 on 2026-12-11** (IPv6 kernel, from `/tmp`, 40 s, then removed with
  its state): `net-check` says `ath0` is ready; the bridge reads the hub over 127.0.0.1
  without a token (0 activities, so no devices), opens the commissioning window, publishes on
  mDNS and follows `/ws`. 2.1 MB RSS, 6.5 MB virtual, 3 threads. Not yet done: commissioning it
  from a phone, CPU use over time, a hub with activities.
- mDNS: `hub_daemon` owns UDP 5353. Find a way to coexist (SO_REUSEPORT/REUSEADDR, or publish
  Matter's `_matter._tcp` / `_matterc._udp` records through the hub's own mDNS). Document the choice.
  **Coexistence works as is** (checked 2026-12-11): rs-matter binds `[::]:5353` and `[::]:5540`
  while `hub_daemon` keeps `0.0.0.0:5353`; both bind without errors. Not yet checked: that a
  phone finds the bridge's records with `hub_daemon` answering on the same port.
- Start at boot via the Harmony-NG mechanism (`init.sh` / `rcS.local`, or the plugin system:
  read Harmony-NG `docs/PLUGINS.md`); survive Harmony-NG updates (`update.sh`) or document how to
  re-install.
  **Chosen: the plugin system** (`build/plugin/`). `hub_daemon` starts `bin/run` at boot,
  restarts it when it exits, and keeps `/data/harmony/plugin-data/harmony-matter/` across plugin
  and firmware updates. `bin/run` ignores the plugin socket argument and execs `harmony-matter
  bridge` with that folder as its state. The archive is 913 KB, under the 1 MB upload limit.
  **Installed on the Theatre Hub on 2026-12-11** (user's OK), after its IPv6 kernel. The PC
  bridge's state was copied in first (byte-identical), so the hub serves the node Apple Home
  paired on 2026-12-10. Within seconds of the start, the Apple home hub found it at its new
  address over mDNS and subscribed. The log shows "Device is already commissioned", endpoints
  10–17 for the 8 activities and 2.2 MB RSS; `/data` keeps 3.9 MB free. The Theatre Hub kernel
  was installed the same way as hub 2's (both partitions now hold the IPv6 images; the other
  session's `hub_daemon`, `hub_rf` and `hub_btstack` builds in `/data` were not touched).
  Tested on hardware with the bridge running (user, 2026-12-11): Play PS3 started from Apple
  Home, the PS3 reconnected over Bluetooth, and both the real Sony BD remote and the Harmony
  Ultimate's D-pad control the PS3 during Play PS3.
- One bridge per hub (each exposes only its own activities, via localhost). Re-commission into
  Apple Home and Google Home; retire the PC bridge.

## 5. Guardrails for whoever implements this
- **Never** reflash, factory-reset, reboot or change Wi-Fi on a hub, or change hub settings
  (users, tokens, MQTT, legacy port), without the user's explicit OK for that action.
- Ask the user before the first live activity start (it switches real equipment on).
- Do not revoke, print, commit or log the hub tokens. Read them from Credential Manager or env.
- Do not publish anything (GitHub issues, PRs, posts) without the user's OK.
- Keep the repo in this folder (`harmony-matter/`), under git; commit small, working steps.
- When a fact in this spec turns out wrong, fix the spec in the same commit.

## 6. Decisions and open questions

Decided (2026-12-10):
- Apple home hub: the Apple TV.
- Google: a **Nest Hub Max** (Google Matter hub) and Nest Mini speakers.
- Hub 1 = **Theatre Hub**, room **Theatre**. Hub 2 = **Living Room Hub**, room **Living Room**.
  Both hubs' activities are exposed. Matter has no "room" field a bridge can set for Apple or
  Google; the user assigns rooms in each app. So use `room` for docs/naming only, and give the
  bridged endpoints NodeLabels that read well in each room (the activity name).

Open (ask the user when they block you):
1. Plug vs light presentation, once both are tried in each app.
