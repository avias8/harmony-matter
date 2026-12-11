//! harmony-matter: exposes Harmony-NG hub activities as Matter devices. See SPEC.md.

mod hub;
mod secrets;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use futures_lite::future::block_on;

use hub::{DEFAULT_PORT, HubClient, HubError};

const USAGE: &str = "\
usage:
  harmony-matter hub-check <host>... [--listen <seconds>]
      Read-only check of one or more hubs: status, activities, current activity,
      then live events for <seconds> (default 5). Never starts or stops anything.

Hub tokens: environment variable HARMONY_TOKEN, else Windows Credential Manager
generic credential `harmony-ng/<host>`.";

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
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
