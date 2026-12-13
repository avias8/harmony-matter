//! harmony-matter: exposes Harmony-NG hub activities as Matter devices. See SPEC.md.

mod bridge;
mod buttons;
mod commissioning;
mod config;
mod controller;
mod hub;
mod netif;
mod registry;
mod remote_keys;
mod rocker;
#[cfg(test)]
mod rocker_sim;
mod secrets;
mod state;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use futures_lite::future::block_on;

use commissioning::Commissioning;
use config::Config;
use hub::{DEFAULT_PORT, HubClient, HubError};

const USAGE: &str = "\
usage:
  harmony-matter bridge [--config <file>] [--state-dir <dir>]
      Run the Matter bridge for the hubs of the configuration file.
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
The configuration is --config, else HARMONY_MATTER_CONFIG, else config.toml in the state directory.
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
        Some("bridge") => options(&args[1..]).and_then(|o| bridge_command(&o)),
        Some("pairing-code") => options(&args[1..]).and_then(|o| pairing_code(&o)),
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

/// Options of the commands that use the state directory.
struct Options {
    state_dir: PathBuf,
    config: Option<PathBuf>,
}

/// `--state-dir`, else `HARMONY_MATTER_STATE`, else the per-user default; and `--config`,
/// else `HARMONY_MATTER_CONFIG`, else `config.toml` in the state directory.
fn options(args: &[String]) -> Result<Options, String> {
    let mut state_dir = std::env::var_os("HARMONY_MATTER_STATE").map(PathBuf::from);
    let mut config = std::env::var_os("HARMONY_MATTER_CONFIG").map(PathBuf::from);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let target = match arg.as_str() {
            "--state-dir" => &mut state_dir,
            "--config" => &mut config,
            _ => return Err(USAGE.to_string()),
        };
        *target = Some(PathBuf::from(it.next().ok_or_else(|| USAGE.to_string())?));
    }
    let state_dir = match state_dir {
        Some(dir) => dir,
        None => {
            let base = if cfg!(windows) {
                std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
            } else {
                std::env::var_os("XDG_STATE_HOME")
                    .map(PathBuf::from)
                    .or_else(|| {
                        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state"))
                    })
            };
            base.map(|b| b.join("harmony-matter"))
                .ok_or_else(|| "cannot find a state directory; pass --state-dir".to_string())?
        }
    };
    Ok(Options { state_dir, config })
}

fn bridge_command(options: &Options) -> Result<(), String> {
    let dir = &options.state_dir;
    let config_path = options
        .config
        .clone()
        .unwrap_or_else(|| dir.join("config.toml"));
    let config = Config::load(&config_path)?;
    let (commissioning, created) = Commissioning::load_or_create(dir)
        .map_err(|e| format!("state directory {}: {e}", dir.display()))?;
    println!("State directory: {}", dir.display());
    println!("Configuration:   {}", config_path.display());
    if created {
        println!("New setup passcode generated. To add the bridge to a home, use:");
        commissioning
            .print_pairing_info(bridge::VENDOR_ID, bridge::PRODUCT_ID)
            .map_err(|e| format!("pairing code: {e:?}"))?;
    }
    let plan = bridge::plan(&config, dir)?;
    if plan.slots.is_empty() {
        log::warn!("no activities known yet; the bridge has no devices until a hub answers");
    }
    match bridge::run(dir, &commissioning, plan).map_err(|e| format!("bridge stopped: {e:?}"))? {
        bridge::Outcome::Restart => restart(),
    }
}

/// Starts this program again with the same arguments and waits for it. Used when the set of
/// endpoints has to change: rs-matter's stack is built once per process.
fn restart() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot restart: {e}"))?;
    let status = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .status()
        .map_err(|e| format!("cannot restart: {e}"))?;
    std::process::exit(status.code().unwrap_or(1));
}

fn pairing_code(options: &Options) -> Result<(), String> {
    let dir = &options.state_dir;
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
            "\"{}\" has no IPv6 address. Matter needs IPv6. {}.",
            a.name,
            netif::IPV6_HINT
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
        // On the hub itself no token is needed: the hub treats requests from 127.0.0.1 as
        // admin (API.md section 11).
        let host: &str = host;
        let local = matches!(host, "127.0.0.1" | "localhost");
        let token = if local && std::env::var_os("HARMONY_TOKEN").is_none() {
            None
        } else {
            Some(secrets::load(&secrets::default_source(host))?)
        };
        let client = HubClient::new(host, DEFAULT_PORT, token);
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
