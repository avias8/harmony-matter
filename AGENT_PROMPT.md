You're building **harmony-matter**: a small Rust program that exposes Logitech Harmony hub
activities (running the open-source Harmony-NG firmware) as Matter devices, so Apple Home / Siri
and Google Home control them locally, with no cloud and no Home Assistant.

Working folder: `harmony-matter`
Read `SPEC.md` there first, in full. It holds the facts about the hubs, the design, the phases and
the guardrails. It is the source of truth; if you find something in it wrong, fix it in the same commit.

Your task now: **Phase 1, steps 1 and 2** of the spec.
1. Set up the project: `git init`, a Cargo binary crate `harmony-matter`, `.gitignore`
   (target/, any local state or secrets), and a short README.
2. Read Harmony-NG's `docs/API.md` (https://github.com/iranl/harmony-ng, raw file on
   raw.githubusercontent.com). Write the hub client: list activities, read the current activity,
   follow `/ws` events, start an activity, power off. Bearer token auth. Tokens come from Windows
   Credential Manager (generic credentials `harmony-ng/10.0.0.245` and `harmony-ng/10.0.0.121`)
   or an env var. Unit-test it against recorded responses. A read-only smoke test against the real
   hubs is fine (`/api/status`, `/api/activities`, `/api/current_activity`, `/ws`). **Do not start
   an activity or power off a hub without asking me first**: it switches real equipment.
3. Add rs-matter (pin an exact version or git rev), starting from its `examples/src/bin/bridge.rs`.
   Get a bridge with a few fake On/Off Plug-in Unit endpoints running natively on Windows, with
   on-network commissioning (QR payload and manual code printed), test VID 0xFFF1, a generated
   (not default) passcode/discriminator, and persistent storage. Find out and note what Windows
   needs (firewall for UDP 5540, coexistence with Windows' own mDNS on 5353, IPv6 link-local).
4. Stop when the fake bridge is ready to be added to Apple Home, and give me the exact steps to
   add it from my iPhone. Don't wire it to the real hubs yet.

Rules:
- Never reflash, reboot, factory-reset or reconfigure a hub, and never change hub users/tokens.
- Never print, log or commit the tokens or Matter secrets.
- Don't publish anything (issues, PRs, posts) without asking.
- Commit in small working steps. Keep dependencies few; this ends up on a 64 MB MIPS hub.
- If something blocks you (a missing fact, a tool to install, a choice that's mine), stop and ask.

When you finish, report: what works, how you checked it, what's left, and any spec changes.
