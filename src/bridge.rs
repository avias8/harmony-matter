//! The Matter bridge: root endpoint, an Aggregator, and one bridged endpoint per hub
//! activity. The Matter side is adapted from rs-matter 0.5.1 `examples/src/bin/bridge.rs`.
//!
//! One handler serves the OnOff cluster of every bridged endpoint and one the Bridged Device
//! Basic Information cluster; both look the endpoint up in the shared [`BridgeState`]. Beside
//! the Matter stack run two small tasks per hub: one follows the hub's event stream, one
//! sends the hub the commands that Matter controllers ask for. The configured buttons are
//! Generic Switch endpoints, pressed by the remote's keys through the plugin socket.

use core::future::Future;
use core::pin::{Pin, pin};
use core::task::{Context, Poll};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use rand::Rng;

use rs_matter::basic_info::BasicInfoConfig;
use rs_matter::crypto::{Crypto, default_crypto};
use rs_matter::dm::clusters::binding::{self, BindingHandler, Bindings};
use rs_matter::dm::clusters::decl::bridged_device_basic_information::{
    self as bridged, ClusterHandler as _, KeepActiveRequest,
};
use rs_matter::dm::clusters::decl::identify::ClusterHandler as _;
use rs_matter::dm::clusters::decl::on_off::{self as on_off, ClusterHandler as _};
use rs_matter::dm::clusters::decl::switch::{self, ClusterHandler as _};
use rs_matter::dm::clusters::decl::{level_control, window_covering};
use rs_matter::dm::clusters::desc::{self, ClusterHandler as _};
use rs_matter::dm::clusters::groups::{self, ClusterHandler as _};
use rs_matter::dm::clusters::identify::IdentifyHandler;
use rs_matter::dm::devices::test::{DAC_PRIVKEY, TEST_DEV_ATT};
use rs_matter::dm::devices::{
    DEV_TYPE_AGGREGATOR, DEV_TYPE_BRIDGED_NODE, DEV_TYPE_DIMMER_SWITCH, DEV_TYPE_GENERIC_SWITCH,
    DEV_TYPE_ON_OFF_LIGHT, DEV_TYPE_ON_OFF_PLUG_IN_UNIT, DEV_TYPE_WINDOW_COVERING_CONTROLLER,
};
use rs_matter::dm::endpoints::ROOT_ENDPOINT_ID;
use rs_matter::dm::networks::eth::EthNetwork;
use rs_matter::dm::{
    Async, Cluster, DataModel, Dataver, EmptyHandler, Endpoint, HandlerContext, InvokeContext,
    Node, ReadContext,
};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::persist::DirKvBlobStore;
use rs_matter::stack::MatterStack;
use rs_matter::stack::eth::PreexistingEthernet;
use rs_matter::stack::net::std::StdNetStack;
use rs_matter::tlv::{TLVBuilderParent, Utf8StrBuilder};
use rs_matter::transport::network::mdns::builtin::BuiltinMdns;
use rs_matter::utils::init::InitMaybeUninit;
use rs_matter::utils::sync::Notification;
use rs_matter::{DevCommData, Matter, clusters, devices, root_endpoint, with};

use static_cell::StaticCell;

use crate::buttons::{self, EventQueue, FIRST_BUTTON_ENDPOINT, SwitchEvent};
use crate::commissioning::Commissioning;
use crate::config::{Config, DeviceKind};
use crate::hub::{Activity, HubClient, HubError, HubEvent};
use crate::registry::{FIRST_ENDPOINT, Registry};
use crate::rocker::{self, ROCKER_ENDPOINT};
use crate::secrets;
use crate::state::{BridgeState, HubCommand, Slot};

/// CSA test vendor id. Home apps show the bridge as an uncertified accessory.
pub const VENDOR_ID: u16 = 0xFFF1;
/// The test device attestation certificate that ships with rs-matter is issued for
/// VID 0xFFF1 / PID 0x8001, so the product id must be this one.
pub const PRODUCT_ID: u16 = 0x8001;

const DEVICE: BasicInfoConfig<'static> = BasicInfoConfig {
    vid: VENDOR_ID,
    pid: PRODUCT_ID,
    hw_ver: 1,
    hw_ver_str: "1",
    sw_ver: 1,
    sw_ver_str: env!("CARGO_PKG_VERSION"),
    serial_no: "harmony-matter",
    manufacturing_date: "20261210",
    product_name: "Harmony Bridge",
    vendor_name: "harmony-matter",
    device_name: "Harmony Bridge",
    ..BasicInfoConfig::new()
};

/// The bump allocator size of the stack, in bytes. If it is too small the stack panics while
/// it starts; the futures of an unoptimized build are much bigger than those of a release one.
const BUMP_SIZE: usize = 32 * 1024;

/// The stack is allocated statically to avoid program stack blowups.
static MATTER_STACK: StaticCell<MatterStack<BUMP_SIZE, EthNetwork>> = StaticCell::new();

/// Longest wait between two attempts to reach a hub.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// NodeLabel holds at most 32 characters.
const MAX_LABEL: usize = 32;

/// One configured hub, ready to run.
pub struct Hub {
    pub label: String,
    pub client: HubClient,
    /// The activities the bridge serves for this hub: what its endpoints were built from.
    pub served: Vec<Activity>,
}

/// Everything `run` needs, gathered before Matter starts.
pub struct Plan {
    pub hubs: Vec<Hub>,
    pub slots: Vec<Slot>,
    pub device_kind: DeviceKind,
    /// The buttons' names, endpoints 2 onwards.
    pub buttons: Vec<String>,
    /// Whether the Rocker endpoint drives bound lamps and blinds from buttons 5 and 6.
    pub rocker: bool,
}

/// Why `run` returned without an error.
pub enum Outcome {
    /// A hub's activity list changed. The endpoints are fixed while the bridge runs, so the
    /// caller starts the bridge again.
    Restart,
}

/// Reads each hub's activity list (or, for a hub that cannot be reached, the list remembered
/// from last time) and gives every activity its endpoint.
pub fn plan(config: &Config, state_dir: &Path) -> Result<Plan, String> {
    let mut registry = Registry::load(state_dir).map_err(|e| format!("endpoint registry: {e}"))?;
    let mut hubs = Vec::new();
    let mut hub_ids = Vec::new();
    for hub in &config.hubs {
        let token = match hub.token_source() {
            Some(source) => {
                Some(secrets::load(&source).map_err(|e| format!("hub \"{}\": {e}", hub.label))?)
            }
            None => None,
        };
        let client = HubClient::new(hub.host.clone(), hub.port(), token);
        let read = futures_lite::future::block_on(async {
            let status = client.status().await?;
            Ok::<_, HubError>((status, client.activities().await?))
        });
        match read {
            Ok((status, activities)) => {
                log::info!(
                    "{}: \"{}\" at {} has {} activities",
                    hub.label,
                    status.hub_name,
                    hub.host,
                    activities.len()
                );
                registry.update(&hub.host, &status.hub_id, &activities);
            }
            Err(e) => log::warn!(
                "{}: cannot read {} ({e}); using the activities remembered from last time",
                hub.label,
                hub.host
            ),
        }
        hub_ids.push(registry.hub_id_at(&hub.host).map(str::to_string));
        hubs.push(Hub {
            label: hub.label.clone(),
            client,
            served: Vec::new(),
        });
    }
    registry
        .save(state_dir)
        .map_err(|e| format!("endpoint registry: {e}"))?;

    // Buttons: the configured ones; on a hub whose remote has smart-home keys, one per key
    // when none are configured, with the keys bound to them (SPEC.md 3.6).
    let mut buttons: Vec<String> = config.buttons.clone();
    let on_hub = std::env::var_os("HARMONY_SOCKET").is_some();
    if let Some(local) = hubs.iter().find(|h| h.client.host() == "127.0.0.1")
        && on_hub
        && config.remote_keys
    {
        let count = if buttons.is_empty() {
            crate::remote_keys::KEYS.len()
        } else {
            buttons.len()
        };
        match futures_lite::future::block_on(crate::remote_keys::setup(&local.client, count)) {
            Ok(true) if buttons.is_empty() => buttons = crate::remote_keys::default_names(),
            Ok(_) => {}
            Err(e) => log::warn!("remote keys: {e}"),
        }
    }

    let mut slots = Vec::new();
    for (index, hub_id) in hub_ids.iter().enumerate() {
        let Some(hub_id) = hub_id else { continue };
        for entry in registry.present(hub_id) {
            hubs[index].served.push(Activity {
                id: entry.activity_id.clone(),
                name: entry.name.clone(),
            });
            slots.push(Slot {
                endpoint: entry.endpoint,
                hub: index,
                activity_id: entry.activity_id.clone(),
                label: entry.name.clone(),
            });
        }
    }
    let labels: Vec<&str> = hubs.iter().map(|h| h.label.as_str()).collect();
    apply_labels(&mut slots, &labels);
    slots.sort_by_key(|s| s.endpoint);
    Ok(Plan {
        hubs,
        slots,
        device_kind: config.device_type,
        rocker: config.rocker && buttons.len() > rocker::DOWN_BUTTON,
        buttons: buttons
            .iter()
            .map(|b| b.trim().chars().take(MAX_LABEL).collect())
            .collect(),
    })
}

/// An activity name that exists on more than one hub gets its hub's label in front
/// (SPEC.md 3.3). Labels are cut to what NodeLabel can hold.
fn apply_labels(slots: &mut [Slot], hub_labels: &[&str]) {
    let names: Vec<(usize, String)> = slots
        .iter()
        .map(|s| (s.hub, s.label.to_lowercase()))
        .collect();
    for slot in slots.iter_mut() {
        let name = slot.label.to_lowercase();
        if names
            .iter()
            .any(|(hub, other)| *hub != slot.hub && *other == name)
        {
            slot.label = format!("{} {}", hub_labels[slot.hub], slot.label);
        }
        slot.label = slot.label.chars().take(MAX_LABEL).collect();
    }
}

/// A command waiting to be sent to a hub. A newer command replaces an older one that has
/// not been sent yet, as on the hub itself (API.md 4.3).
struct CommandSlot {
    pending: Mutex<Option<HubCommand>>,
    wake: Notification,
}

/// What the Matter handlers and the hub tasks share.
struct Shared {
    state: Mutex<BridgeState>,
    /// Raised when `state` may have changes that Matter subscribers have not been told.
    dirty: Notification,
    commands: Vec<CommandSlot>,
    /// Raised when a hub's activity list no longer matches the endpoints.
    restart: Notification,
    buttons: Vec<String>,
    button_events: EventQueue,
    rocker: bool,
}

impl Shared {
    fn new(slots: Vec<Slot>, hub_count: usize, buttons: Vec<String>, rocker: bool) -> Self {
        Self {
            state: Mutex::new(BridgeState::new(slots, hub_count)),
            dirty: Notification::new(),
            commands: (0..hub_count)
                .map(|_| CommandSlot {
                    pending: Mutex::new(None),
                    wake: Notification::new(),
                })
                .collect(),
            restart: Notification::new(),
            buttons,
            button_events: EventQueue::new(rocker),
            rocker,
        }
    }

    /// The button an endpoint is, if it is one.
    fn button(&self, endpoint: u16) -> Option<usize> {
        let index = usize::from(endpoint.checked_sub(FIRST_BUTTON_ENDPOINT)?);
        (index < self.buttons.len()).then_some(index)
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut BridgeState) -> R) -> R {
        let result = f(&mut self.state.lock().unwrap());
        self.dirty.notify();
        result
    }
}

/// Runs the bridge until the process is stopped or a hub's activity list changes. Fabrics,
/// ACLs and counters persist in `<state_dir>/kv`.
pub fn run(state_dir: &Path, commissioning: &Commissioning, plan: Plan) -> Result<Outcome, Error> {
    let stack = MATTER_STACK.uninit().init_with(MatterStack::init(
        &DEVICE,
        DevCommData::Passcode(commissioning.comm_data()),
        &TEST_DEV_ATT,
    ));

    let mut store = DirKvBlobStore::new(state_dir.join("kv"));
    let crypto = default_crypto(rand::rng(), DAC_PRIVKEY);
    let mut rand = crypto.rand()?;

    // Loads the stored state. A bridge that is in no home yet opens its commissioning
    // window here.
    futures_lite::future::block_on(stack.startup(&crypto, &mut store))?;
    let kv = stack.kv(store);

    for slot in &plan.slots {
        log::info!(
            "endpoint {}: {} \"{}\"",
            slot.endpoint,
            plan.hubs[slot.hub].label,
            slot.label
        );
    }
    for (index, name) in plan.buttons.iter().enumerate() {
        log::info!(
            "endpoint {}: button \"{name}\" (command Button{})",
            FIRST_BUTTON_ENDPOINT + index as u16,
            index + 1
        );
    }
    if plan.rocker {
        log::info!(
            "endpoint {ROCKER_ENDPOINT}: the rocker (buttons 5 and 6) for bound lamps and blinds"
        );
    }
    let node = node(
        &plan.slots,
        plan.device_kind,
        plan.buttons.len(),
        plan.rocker,
    );
    let shared = Shared::new(plan.slots, plan.hubs.len(), plan.buttons, plan.rocker);
    let bindings = Bindings::<{ rocker::MAX_BINDINGS }>::new();
    let controller = crate::controller::Controller::load(state_dir);

    let netif = crate::netif::LanNetif::new(crate::netif::wanted_from_env());
    let on_off_handler = OnOffHandler {
        dataver: Dataver::new_rand(&mut rand),
        shared: &shared,
    };
    let bridged_handler = BridgedHandler {
        dataver: Dataver::new_rand(&mut rand),
        shared: &shared,
    };
    let switch_handler = SwitchHandler {
        dataver: Dataver::new_rand(&mut rand),
        shared: &shared,
        pressed: Mutex::new([false; buttons::MAX_BUTTONS]),
    };

    let matter = pin!(stack.run_eth(
        PreexistingEthernet::new(
            // The UDP sockets of the node
            StdNetStack::new(),
            // The one adapter on the home LAN
            &netif,
            // No Ethernet diagnostics to report
            &(),
            // rs-matter's own mDNS responder, sharing UDP 5353 with the system's
            BuiltinMdns::new(),
        ),
        &crypto,
        data_model(
            stack.matter(),
            rand,
            node,
            &on_off_handler,
            &bridged_handler,
            &switch_handler,
            &bindings
        ),
        kv,
        // No user task to run
        (),
    ));

    let mut tasks: Vec<Pin<Box<dyn Future<Output = ()> + '_>>> = Vec::new();
    for (index, hub) in plan.hubs.iter().enumerate() {
        tasks.push(Box::pin(follow_hub(index, hub, &shared)));
        tasks.push(Box::pin(send_commands(index, hub, &shared)));
    }
    if let Some(queue) = &shared.button_events.rocker {
        tasks.push(Box::pin(rocker::run(
            stack.matter(),
            &crypto,
            &bindings,
            queue,
            &controller,
        )));
        tasks.push(Box::pin(controller.run(stack.matter(), &crypto)));
    }
    if !shared.buttons.is_empty() {
        // hub_daemon gives a plugin its socket's path (docs/PLUGINS.md).
        match std::env::var_os("HARMONY_SOCKET") {
            Some(socket) => tasks.push(Box::pin(buttons::listen(
                socket.into(),
                shared.buttons.len(),
                &shared.button_events,
                shared.rocker.then_some(&controller),
            ))),
            None => log::warn!(
                "buttons: HARMONY_SOCKET is not set (not run as a hub plugin): no key will press them"
            ),
        }
    }

    futures_lite::future::block_on(futures_lite::future::or(
        async {
            matter.await?;
            Err(ErrorCode::Invalid.into()) // the stack never returns without an error
        },
        futures_lite::future::or(
            async {
                shared.restart.wait().await;
                Ok(Outcome::Restart)
            },
            async {
                AllOf(tasks).await;
                unreachable!("hub tasks never finish")
            },
        ),
    ))
}

/// Polls every task; never finishes, because the hub tasks never do.
struct AllOf<'a>(Vec<Pin<Box<dyn Future<Output = ()> + 'a>>>);

impl Future for AllOf<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        for task in self.0.iter_mut() {
            let _ = task.as_mut().poll(cx);
        }
        Poll::Pending
    }
}

/// Keeps the hub's event stream open and feeds its events into the shared state.
async fn follow_hub(index: usize, hub: &Hub, shared: &Shared) {
    let mut backoff = Duration::from_secs(1);
    loop {
        match follow_hub_once(index, hub, shared, &mut backoff).await {
            Ok(()) => log::warn!("{}: the hub closed the event stream", hub.label),
            Err(e) => log::warn!("{}: {e}; next try in {} s", hub.label, backoff.as_secs()),
        }
        shared.with_state(|s| s.set_reachable(index, false));
        async_io::Timer::after(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn follow_hub_once(
    index: usize,
    hub: &Hub,
    shared: &Shared,
    backoff: &mut Duration,
) -> Result<(), HubError> {
    let mut events = hub.client.events().await?;
    *backoff = Duration::from_secs(1);
    log::info!("{}: connected", hub.label);
    check_activities(hub, shared).await?;
    while let Some(event) = events.next().await? {
        if let HubEvent::ConfigChanged { files } = &event
            && files.iter().any(|f| f == "activities")
        {
            check_activities(hub, shared).await?;
        }
        shared.with_state(|s| s.hub_event(index, &event));
    }
    Ok(())
}

/// Asks for a restart when the hub's activities are no longer the ones the endpoints were
/// built from (added, removed or renamed).
async fn check_activities(hub: &Hub, shared: &Shared) -> Result<(), HubError> {
    let mut now = hub.client.activities().await?;
    let mut served = hub.served.clone();
    now.sort_by(|a, b| a.id.cmp(&b.id));
    served.sort_by(|a, b| a.id.cmp(&b.id));
    if now != served {
        log::info!(
            "{}: the activity list changed; restarting the bridge",
            hub.label
        );
        shared.restart.notify();
    }
    Ok(())
}

/// Sends the hub what Matter controllers asked for, one request at a time.
async fn send_commands(index: usize, hub: &Hub, shared: &Shared) {
    let slot = &shared.commands[index];
    loop {
        slot.wake.wait().await;
        loop {
            let Some(command) = slot.pending.lock().unwrap().take() else {
                break;
            };
            let result = match &command {
                HubCommand::Start(id) => hub.client.start_activity(id).await,
                HubCommand::PowerOff => hub.client.power_off().await,
            };
            let what = match &command {
                HubCommand::Start(id) => {
                    let name = hub
                        .served
                        .iter()
                        .find(|a| &a.id == id)
                        .map_or("?", |a| a.name.as_str());
                    format!("start \"{name}\"")
                }
                HubCommand::PowerOff => "power off".to_string(),
            };
            match result {
                Ok(accepted) => log::info!("{}: {what}: {accepted:?}", hub.label),
                Err(e) => {
                    log::warn!("{}: {what} failed: {e}", hub.label);
                    // The command changed what is shown before it was sent. Put back what
                    // the hub really does; if it cannot be asked, its events will.
                    if let Ok(state) = hub.client.current_activity().await {
                        shared.with_state(|s| s.hub_state(index, &state));
                    }
                }
            }
        }
    }
}

const ROOT: Endpoint<'static> = root_endpoint!(eth);
const AGGREGATOR: Endpoint<'static> = Endpoint::new(
    1,
    devices!(DEV_TYPE_AGGREGATOR),
    clusters!(desc::DescHandler::CLUSTER),
);

const fn bridged_endpoint(id: u16, kind: DeviceKind) -> Endpoint<'static> {
    Endpoint::new(
        id,
        match kind {
            DeviceKind::Plug => devices!(DEV_TYPE_ON_OFF_PLUG_IN_UNIT, DEV_TYPE_BRIDGED_NODE),
            DeviceKind::Light => devices!(DEV_TYPE_ON_OFF_LIGHT, DEV_TYPE_BRIDGED_NODE),
        },
        clusters!(
            desc::DescHandler::CLUSTER,
            groups::GroupsHandler::CLUSTER,
            BridgedHandler::CLUSTER,
            OnOffHandler::CLUSTER
        ),
    )
}

const fn button_endpoint(id: u16) -> Endpoint<'static> {
    Endpoint::new(
        id,
        devices!(DEV_TYPE_GENERIC_SWITCH, DEV_TYPE_BRIDGED_NODE),
        clusters!(
            desc::DescHandler::CLUSTER,
            BridgedHandler::CLUSTER,
            SwitchHandler::CLUSTER
        ),
    )
}

/// The Rocker: a dimmer switch and window covering controller. It serves Binding (where it
/// sends to) and Identify, and is a client of OnOff, Level Control and Window Covering.
const ROCKER: Endpoint<'static> = Endpoint::new_with_clients(
    ROCKER_ENDPOINT,
    devices!(
        DEV_TYPE_DIMMER_SWITCH,
        DEV_TYPE_WINDOW_COVERING_CONTROLLER,
        DEV_TYPE_BRIDGED_NODE
    ),
    clusters!(
        desc::DescHandler::CLUSTER,
        IdentifyHandler::<()>::CLUSTER,
        binding::CLUSTER,
        BridgedHandler::CLUSTER
    ),
    &[
        on_off::FULL_CLUSTER.id,
        level_control::FULL_CLUSTER.id,
        window_covering::FULL_CLUSTER.id,
    ],
);

/// The node: root (0), Aggregator (1), the buttons (2 to 8), the Rocker (9), then one
/// endpoint per activity.
fn node(slots: &[Slot], kind: DeviceKind, button_count: usize, rocker: bool) -> Node<'static> {
    let mut endpoints = vec![ROOT, AGGREGATOR];
    endpoints.extend((0..button_count as u16).map(|i| button_endpoint(FIRST_BUTTON_ENDPOINT + i)));
    if rocker {
        endpoints.push(ROCKER);
    }
    endpoints.extend(
        slots
            .iter()
            .map(|slot| bridged_endpoint(slot.endpoint, kind)),
    );
    // The node lives as long as the process: the stack it is handed to is static.
    Node {
        endpoints: Box::leak(endpoints.into_boxed_slice()),
    }
}

fn data_model<'a>(
    matter: &'a Matter<'a>,
    mut rand: impl Rng + Copy,
    node: Node<'static>,
    on_off_handler: &'a OnOffHandler<'a>,
    bridged_handler: &'a BridgedHandler<'a>,
    switch_handler: &'a SwitchHandler<'a>,
    bindings: &'a Bindings<{ rocker::MAX_BINDINGS }>,
) -> impl DataModel + 'a {
    let handler = EmptyHandler
        .chain(
            |e, _| e == ROOT_ENDPOINT_ID,
            Async(MatterStack::<0, EthNetwork>::root_handler(
                matter,
                &(),
                rand,
            )),
        )
        // The Aggregator's descriptor lists every bridged endpoint as its part.
        .chain(
            |e, c| e == 1 && c == desc::DescHandler::CLUSTER.id,
            Async(desc::DescHandler::new_aggregator(Dataver::new_rand(&mut rand)).adapt()),
        )
        // One handler per cluster serves all bridged endpoints: buttons and activities.
        .chain(
            |e, c| e >= FIRST_BUTTON_ENDPOINT && c == desc::DescHandler::CLUSTER.id,
            Async(desc::DescHandler::new(Dataver::new_rand(&mut rand)).adapt()),
        )
        .chain(
            |e, c| e >= FIRST_ENDPOINT && c == groups::GroupsHandler::CLUSTER.id,
            Async(groups::GroupsHandler::new(Dataver::new_rand(&mut rand), matter).adapt()),
        )
        .chain(
            |e, c| e >= FIRST_ENDPOINT && c == OnOffHandler::CLUSTER.id,
            Async(on_off::HandlerAdaptor(on_off_handler)),
        )
        .chain(
            |e, c| e >= FIRST_BUTTON_ENDPOINT && c == BridgedHandler::CLUSTER.id,
            Async(bridged::HandlerAdaptor(bridged_handler)),
        )
        .chain(
            |e, c| e >= FIRST_BUTTON_ENDPOINT && c == SwitchHandler::CLUSTER.id,
            Async(switch::HandlerAdaptor(switch_handler)),
        )
        .chain(
            |e, c| e == ROCKER_ENDPOINT && c == IdentifyHandler::<()>::CLUSTER.id,
            Async(IdentifyHandler::new(Dataver::new_rand(&mut rand)).adapt()),
        )
        .chain(
            |e, c| e == ROCKER_ENDPOINT && c == binding::CLUSTER.id,
            Async(
                BindingHandler::new(Dataver::new_rand(&mut rand), ROCKER_ENDPOINT, bindings)
                    .adapt(),
            ),
        );
    (node, handler)
}

/// OnOff for every bridged endpoint: On starts the activity, Off powers its hub off.
struct OnOffHandler<'a> {
    dataver: Dataver,
    shared: &'a Shared,
}

impl OnOffHandler<'_> {
    fn command(&self, endpoint: u16, on: Option<bool>) -> Result<(), Error> {
        let mut state = self.shared.state.lock().unwrap();
        let is_on = state.is_on(endpoint).ok_or(ErrorCode::EndpointNotFound)?;
        if state.reachable(endpoint) != Some(true) {
            // The hub cannot be told: let the controller show that the command failed.
            return Err(ErrorCode::Busy.into());
        }
        let on = on.unwrap_or(!is_on);
        if let Some((hub, command)) = state.command(endpoint, on) {
            let slot = &self.shared.commands[hub];
            *slot.pending.lock().unwrap() = Some(command);
            slot.wake.notify();
        }
        drop(state);
        self.shared.dirty.notify();
        Ok(())
    }
}

impl on_off::ClusterHandler for OnOffHandler<'_> {
    // No Lighting feature: only the OnOff attribute with On, Off and Toggle.
    const CLUSTER: Cluster<'static> = on_off::FULL_CLUSTER
        .with_revision(6)
        .with_features(0)
        .with_attrs(with!(required))
        .with_cmds(with!(
            on_off::CommandId::Off | on_off::CommandId::On | on_off::CommandId::Toggle
        ));

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    /// Tells Matter subscribers what changed, whoever changed it: a controller's command,
    /// the remote, the hub's web UI or another app.
    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        loop {
            self.shared.dirty.wait().await;
            let changes = self.shared.state.lock().unwrap().take_changes();
            for change in changes {
                if change.on_off {
                    ctx.notify_attr_changed(
                        change.endpoint,
                        Self::CLUSTER.id,
                        on_off::AttributeId::OnOff as _,
                    );
                }
                if change.reachable {
                    ctx.notify_attr_changed(
                        change.endpoint,
                        BridgedHandler::CLUSTER.id,
                        bridged::AttributeId::Reachable as _,
                    );
                }
            }
        }
    }

    fn on_off(&self, ctx: impl ReadContext) -> Result<bool, Error> {
        let state = self.shared.state.lock().unwrap();
        Ok(state
            .is_on(ctx.attr().endpoint_id)
            .ok_or(ErrorCode::EndpointNotFound)?)
    }

    fn handle_off(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.command(ctx.cmd().endpoint_id, Some(false))
    }

    fn handle_on(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.command(ctx.cmd().endpoint_id, Some(true))
    }

    fn handle_toggle(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.command(ctx.cmd().endpoint_id, None)
    }

    // The three commands below belong to the Lighting feature, which CLUSTER leaves out,
    // so they are never invoked.
    fn handle_off_with_effect(
        &self,
        _ctx: impl InvokeContext,
        _request: on_off::OffWithEffectRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_on_with_recall_global_scene(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    fn handle_on_with_timed_off(
        &self,
        _ctx: impl InvokeContext,
        _request: on_off::OnWithTimedOffRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
}

/// Bridged Device Basic Information for every bridged endpoint: what it is called and
/// whether its hub can be reached.
struct BridgedHandler<'a> {
    dataver: Dataver,
    shared: &'a Shared,
}

impl bridged::ClusterHandler for BridgedHandler<'_> {
    const CLUSTER: Cluster<'static> = bridged::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(required; bridged::AttributeId::NodeLabel))
        .with_cmds(with!());

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    /// Whether the hub's event stream is connected. A button is always there.
    fn reachable(&self, ctx: impl ReadContext) -> Result<bool, Error> {
        let endpoint = ctx.attr().endpoint_id;
        if self.shared.button(endpoint).is_some()
            || (endpoint == ROCKER_ENDPOINT && self.shared.rocker)
        {
            return Ok(true);
        }
        let state = self.shared.state.lock().unwrap();
        Ok(state
            .reachable(ctx.attr().endpoint_id)
            .ok_or(ErrorCode::EndpointNotFound)?)
    }

    /// The name Home apps offer for the endpoint: the activity's or the button's name.
    fn node_label<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        if let Some(index) = self.shared.button(ctx.attr().endpoint_id) {
            return Ok(builder.set(&self.shared.buttons[index])?);
        }
        if ctx.attr().endpoint_id == ROCKER_ENDPOINT && self.shared.rocker {
            return Ok(builder.set("Dimmer")?);
        }
        let state = self.shared.state.lock().unwrap();
        let label = state
            .label(ctx.attr().endpoint_id)
            .ok_or(ErrorCode::EndpointNotFound)?;
        Ok(builder.set(label)?)
    }

    fn unique_id<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        _builder: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        // Not in the attribute list above, so never read.
        Err(ErrorCode::AttributeNotFound.into())
    }

    fn handle_keep_active(
        &self,
        _ctx: impl InvokeContext,
        _request: KeepActiveRequest<'_>,
    ) -> Result<(), Error> {
        // Not in the command list above, so never invoked.
        Err(ErrorCode::CommandNotFound.into())
    }
}

/// The Switch cluster of every button: a momentary switch that tells single, double and
/// long presses apart (SPEC.md 3.6).
struct SwitchHandler<'a> {
    dataver: Dataver,
    shared: &'a Shared,
    /// CurrentPosition of each button: pressed or not.
    pressed: Mutex<[bool; buttons::MAX_BUTTONS]>,
}

impl SwitchHandler<'_> {
    fn emit(ctx: &impl HandlerContext, endpoint: u16, event: SwitchEvent) -> Result<(), Error> {
        match event {
            SwitchEvent::InitialPress => {
                switch::InitialPress::emit_for(ctx, endpoint, |b| b.new_position(1)?.end())
            }
            SwitchEvent::LongPress => {
                switch::LongPress::emit_for(ctx, endpoint, |b| b.new_position(1)?.end())
            }
            SwitchEvent::ShortRelease => {
                switch::ShortRelease::emit_for(ctx, endpoint, |b| b.previous_position(1)?.end())
            }
            SwitchEvent::LongRelease => {
                switch::LongRelease::emit_for(ctx, endpoint, |b| b.previous_position(1)?.end())
            }
            SwitchEvent::MultiPressOngoing(n) => {
                switch::MultiPressOngoing::emit_for(ctx, endpoint, |b| {
                    b.new_position(1)?
                        .current_number_of_presses_counted(n)?
                        .end()
                })
            }
            SwitchEvent::MultiPressComplete(n) => {
                switch::MultiPressComplete::emit_for(ctx, endpoint, |b| {
                    b.previous_position(1)?
                        .total_number_of_presses_counted(n)?
                        .end()
                })
            }
        }
        .map(|_| ())
    }
}

impl switch::ClusterHandler for SwitchHandler<'_> {
    const CLUSTER: Cluster<'static> = switch::FULL_CLUSTER
        .with_features(
            switch::Feature::MOMENTARY_SWITCH.bits()
                | switch::Feature::MOMENTARY_SWITCH_RELEASE.bits()
                | switch::Feature::MOMENTARY_SWITCH_LONG_PRESS.bits()
                | switch::Feature::MOMENTARY_SWITCH_MULTI_PRESS.bits(),
        )
        .with_attrs(with!(required; switch::AttributeId::MultiPressMax))
        .with_cmds(with!());

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    /// Sends Matter subscribers the events of the remote's key presses.
    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        loop {
            self.shared.button_events.wake.wait().await;
            loop {
                let Some((endpoint, event, pressed)) =
                    self.shared.button_events.events.lock().unwrap().pop_front()
                else {
                    break;
                };
                let index = usize::from(endpoint - FIRST_BUTTON_ENDPOINT);
                let changed = {
                    let mut all = self.pressed.lock().unwrap();
                    std::mem::replace(&mut all[index], pressed) != pressed
                };
                if changed {
                    self.dataver_changed();
                    ctx.notify_attr_changed(
                        endpoint,
                        Self::CLUSTER.id,
                        switch::AttributeId::CurrentPosition as _,
                    );
                }
                if let Err(e) = Self::emit(&ctx, endpoint, event) {
                    log::warn!("button event {event:?}: {e:?}");
                }
            }
        }
    }

    fn number_of_positions(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(2)
    }

    fn current_position(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        let index = self
            .shared
            .button(ctx.attr().endpoint_id)
            .ok_or(ErrorCode::EndpointNotFound)?;
        Ok(u8::from(self.pressed.lock().unwrap()[index]))
    }

    fn multi_press_max(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(buttons::MULTI_PRESS_MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(hub: usize, name: &str) -> Slot {
        Slot {
            endpoint: 10,
            hub,
            activity_id: "1".into(),
            label: name.into(),
        }
    }

    #[test]
    fn only_names_shared_between_hubs_get_the_hub_label() {
        let mut slots = vec![
            slot(0, "Watch Apple TV"),
            slot(0, "Play Xbox"),
            slot(1, "Watch TV"),
            slot(1, "watch apple tv"),
        ];
        apply_labels(&mut slots, &["Theatre Hub", "Living Room Hub"]);
        let labels: Vec<&str> = slots.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Theatre Hub Watch Apple TV",
                "Play Xbox",
                "Watch TV",
                "Living Room Hub watch apple tv"
            ]
        );
    }

    /// Read-only against the real hubs of `config.toml`; sends no command. Run with
    /// `cargo test live -- --ignored`.
    #[test]
    #[ignore]
    fn live_follow_shows_what_the_hubs_do() {
        let config = Config::load(Path::new("config.toml")).unwrap();
        let dir = std::env::temp_dir().join(format!("harmony-matter-live-{}", std::process::id()));
        let plan = plan(&config, &dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!plan.slots.is_empty());
        let shared = Shared::new(plan.slots.clone(), plan.hubs.len(), Vec::new(), false);

        let mut tasks: Vec<Pin<Box<dyn Future<Output = ()> + '_>>> = Vec::new();
        for (index, hub) in plan.hubs.iter().enumerate() {
            tasks.push(Box::pin(follow_hub(index, hub, &shared)));
        }
        futures_lite::future::block_on(futures_lite::future::or(AllOf(tasks), async {
            async_io::Timer::after(Duration::from_secs(5)).await;
        }));

        let state = shared.state.lock().unwrap();
        for (index, hub) in plan.hubs.iter().enumerate() {
            let current = futures_lite::future::block_on(hub.client.current_activity()).unwrap();
            for slot in plan.slots.iter().filter(|s| s.hub == index) {
                assert_eq!(state.reachable(slot.endpoint), Some(true), "{}", slot.label);
                assert_eq!(
                    state.is_on(slot.endpoint),
                    Some(current.current() == Some(slot.activity_id.as_str())),
                    "{}",
                    slot.label
                );
            }
        }
    }

    #[test]
    fn labels_fit_node_label() {
        let mut slots = vec![slot(0, "An activity with a really long name that goes on")];
        apply_labels(&mut slots, &["Hub"]);
        assert_eq!(slots[0].label.chars().count(), 32);
    }
}
