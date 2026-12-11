//! harmony-matter: exposes Harmony-NG hub activities as Matter devices. See SPEC.md.

mod bridge;
mod commissioning;
mod hub;
mod netif;
mod secrets;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use futures_lite::future::block_on;

use commissioning::Commissioning;
use hub::{DEFAULT_PORT, HubClient, HubError};

const USAGE: &str = "\
usage:
  harmony-matter bridge [--state-dir <dir>]
      Run the Matter bridge (for now with three fake activities; no hub is contacted).
      On a first start it prints the QR code and the manual pairing code.
  harmony-matter pairing-code [--state-dir <dir>]
      Print the QR code and the manual pairing code again.
  harmony-matter net-check
      Show the network adapters and whether the chosen one is ready for Matter.
  harmony-matter hub-check <host>... [--listen <seconds>]
      Read-only check of one or more hubs: status, activities, current activity,
      then live events for <seconds> (default 5). Never starts or stops anything.

State (Matter pairings and the setup passcode) is kept in --state-dir, else in the
directory named by HARMONY_MATTER_STATE, else in %LOCALAPPDATA%\\harmony-matter.
The bridge uses the wired LAN adapter, else Wi-Fi; HARMONY_MATTER_INTERFACE names another.
Hub tokens: environment variable HARMONY_TOKEN, else Windows Credential Manager
generic credential `harmony-ng/<host>`.";

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        // rs-matter logs the setup passcode (as QR and pairing code) from this module at
        // every start of an unpaired bridge. Keep it out of the log: `pairing-code` shows it.
        .filter_module("rs_matter_node", log::LevelFilter::Warn)
        // Memory bookkeeping, one line per allocation.
        .filter_module("rs_matter_stack::bump", log::LevelFilter::Warn)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("bridge") => state_dir(&args[1..]).and_then(|dir| bridge_command(&dir)),
        Some("pairing-code") => state_dir(&args[1..]).and_then(|dir| pairing_code(&dir)),
        Some("net-check") => net_check(),
        Some("hub-check") => hub_check(&args[1..]),
        _ => Err(USAGE.to_string()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// The state directory: `--state-dir`, else `HARMONY_MATTER_STATE`, else the per-user default.
fn state_dir(args: &[String]) -> Result<PathBuf, String> {
    match args {
        [] => {}
        [flag, dir] if flag == "--state-dir" => return Ok(PathBuf::from(dir)),
        _ => return Err(USAGE.to_string()),
    }
    if let Some(dir) = std::env::var_os("HARMONY_MATTER_STATE") {
        return Ok(PathBuf::from(dir));
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
    };
    base.map(|b| b.join("harmony-matter"))
        .ok_or_else(|| "cannot find a state directory; pass --state-dir".to_string())
}

fn bridge_command(dir: &Path) -> Result<(), String> {
    let (commissioning, created) = Commissioning::load_or_create(dir)
        .map_err(|e| format!("state directory {}: {e}", dir.display()))?;
    println!("State directory: {}", dir.display());
    if created {
        println!("New setup passcode generated. To add the bridge to a home, use:");
        commissioning
            .print_pairing_info(bridge::VENDOR_ID, bridge::PRODUCT_ID)
            .map_err(|e| format!("pairing code: {e:?}"))?;
    }
    bridge::run(dir, &commissioning).map_err(|e| format!("bridge stopped: {e:?}"))
}

fn pairing_code(dir: &Path) -> Result<(), String> {
    let (commissioning, _) = Commissioning::load_or_create(dir)
        .map_err(|e| format!("state directory {}: {e}", dir.display()))?;
    commissioning
        .print_pairing_info(bridge::VENDOR_ID, bridge::PRODUCT_ID)
        .map_err(|e| format!("pairing code: {e:?}"))
}

fn net_check() -> Result<(), String> {
    let adapters = netif::adapters().map_err(|e| format!("cannot list network adapters: {e}"))?;
    let wanted = netif::wanted_from_env();
    let chosen = netif::choose(&adapters, wanted.as_deref());
    for a in &adapters {
        let mark = if chosen.is_some_and(|c| c.index == a.index) {
            "*"
        } else {
            " "
        };
        let addrs: Vec<String> = a
            .ipv4
            .iter()
            .map(|ip| ip.to_string())
            .chain(a.ipv6.iter().map(|ip| ip.to_string()))
            .collect();
        println!(
            "{mark} {:<38} {:<4} index {:<3} {}",
            a.name,
            if a.up { "up" } else { "down" },
            a.index,
            addrs.join(", ")
        );
    }
    match chosen {
        None => Err("no connected Ethernet or Wi-Fi adapter found for Matter".to_string()),
        Some(a) if !a.has_ipv6() => Err(format!(
            "\"{}\" has no IPv6 address. Matter needs IPv6: enable \"Internet Protocol Version 6 \
             (TCP/IPv6)\" on this adapter.",
            a.name
        )),
        Some(a) => {
            println!("\"{}\" is ready for Matter.", a.name);
            Ok(())
        }
    }
}

fn hub_check(args: &[String]) -> Result<(), String> {
    let mut hosts = Vec::new();
    let mut listen = Duration::from_secs(5);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--listen" {
            let secs: u64 = it
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or("--listen needs a number of seconds")?;
            listen = Duration::from_secs(secs);
        } else if arg.starts_with('-') {
            return Err(format!("unknown option {arg}\n{USAGE}"));
        } else {
            hosts.push(arg.as_str());
        }
    }
    if hosts.is_empty() {
        return Err(USAGE.to_string());
    }
    let mut failed = false;
    for host in hosts {
        let token = secrets::load(&secrets::default_source(host))?;
        let client = HubClient::new(host, DEFAULT_PORT, Some(token));
        if let Err(e) = block_on(check_one(&client, listen)) {
            println!("{host}: FAILED: {e}");
            failed = true;
        }
    }
    if failed {
        Err("at least one hub failed the check".to_string())
    } else {
        Ok(())
    }
}

async fn check_one(client: &HubClient, listen: Duration) -> Result<(), HubError> {
    let status = client.status().await?;
    println!(
        "{}: \"{}\" id {} firmware {} api {} auth {} role {}",
        client.host(),
        status.hub_name,
        status.hub_id,
        status.version,
        status.api_version,
        if status.auth_enabled { "on" } else { "off" },
        status.role.as_deref().unwrap_or("?"),
    );
    let activities = client.activities().await?;
    for a in &activities {
        println!("  activity {:>3}  {}", a.id, a.name);
    }
    let state = client.current_activity().await?;
    let name = |id: &str| {
        activities
            .iter()
            .find(|a| a.id == id)
            .map_or("?", |a| a.name.as_str())
            .to_string()
    };
    match state.current() {
        Some(id) => println!("  current: {} ({}), {:?}", id, name(id), state.state),
        None => println!("  current: none (off), {:?}", state.state),
    }

    let mut events = client.events().await?;
    let deadline = Instant::now() + listen;
    println!("  /ws connected, listening {} s", listen.as_secs());
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let next = futures_lite::future::or(async { Some(events.next().await) }, async {
            async_io::Timer::after(left).await;
            None
        })
        .await;
        match next {
            None => break,
            Some(Ok(Some(event))) => println!("  event: {event:?}"),
            Some(Ok(None)) => {
                println!("  /ws closed by the hub");
                break;
            }
            Some(Err(e)) => return Err(e),
        }
    }
    Ok(())
}
