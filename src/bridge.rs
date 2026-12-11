//! The Matter bridge: root endpoint, an Aggregator, and one bridged On/Off Plug-in Unit per
//! activity. Adapted from rs-matter 0.5.1 `examples/src/bin/bridge.rs`.
//!
//! For now the activities are fake (SPEC.md phase 1 step 2): three plugs that behave like the
//! activities of one hub, so switching one on switches the others off. No hub is contacted.

use core::pin::pin;
use std::path::Path;
use std::sync::atomic::{AtomicU16, Ordering};

use rand::Rng;

use rs_matter::basic_info::BasicInfoConfig;
use rs_matter::crypto::{Crypto, default_crypto};
use rs_matter::dm::clusters::app::on_off::{
    self, EffectVariantEnum, NoLevelControl, OnOffHooks, OutOfBandMessage,
};
use rs_matter::dm::clusters::decl::bridged_device_basic_information::{
    self, ClusterHandler as _, KeepActiveRequest,
};
use rs_matter::dm::clusters::decl::on_off as on_off_cluster;
use rs_matter::dm::clusters::desc::{self, ClusterHandler as _};
use rs_matter::dm::clusters::groups::{self, ClusterHandler as _};
use rs_matter::dm::devices::test::{DAC_PRIVKEY, TEST_DEV_ATT};
use rs_matter::dm::devices::{
    DEV_TYPE_AGGREGATOR, DEV_TYPE_BRIDGED_NODE, DEV_TYPE_ON_OFF_PLUG_IN_UNIT,
};
use rs_matter::dm::endpoints::ROOT_ENDPOINT_ID;
use rs_matter::dm::networks::eth::EthNetwork;
use rs_matter::dm::{
    Async, Cluster, DataModel, Dataver, EmptyHandler, Endpoint, InvokeContext, Node, ReadContext,
};
use rs_matter::error::Error;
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

use crate::commissioning::Commissioning;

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

/// Names of the fake activities, on endpoints 2, 3 and 4.
const FAKE_ACTIVITIES: [&str; 3] = ["Fake Movie", "Fake Music", "Fake Game"];
const FIRST_BRIDGED_ENDPOINT: u16 = 2;

/// A pretend hub: at most one activity runs at a time.
struct FakeHub {
    /// Endpoint of the running activity, 0 when none.
    current: AtomicU16,
    /// One wake-up per activity, raised when `current` changes.
    changed: [Notification; FAKE_ACTIVITIES.len()],
}

impl FakeHub {
    const fn new() -> Self {
        Self {
            current: AtomicU16::new(0),
            changed: [
                Notification::new(),
                Notification::new(),
                Notification::new(),
            ],
        }
    }

    fn set_current(&self, endpoint: u16) {
        if self.current.swap(endpoint, Ordering::SeqCst) != endpoint {
            for n in &self.changed {
                n.notify();
            }
        }
    }
}

/// The device logic behind one bridged plug.
struct FakeActivity<'a> {
    hub: &'a FakeHub,
    endpoint: u16,
    name: &'static str,
}

impl FakeActivity<'_> {
    fn index(&self) -> usize {
        usize::from(self.endpoint - FIRST_BRIDGED_ENDPOINT)
    }
}

impl OnOffHooks for FakeActivity<'_> {
    // A plug has no Lighting feature: only OnOff with On, Off and Toggle.
    const CLUSTER: Cluster<'static> = on_off_cluster::FULL_CLUSTER
        .with_revision(6)
        .with_features(0)
        .with_attrs(with!(required))
        .with_cmds(with!(
            on_off_cluster::CommandId::Off
                | on_off_cluster::CommandId::On
                | on_off_cluster::CommandId::Toggle
        ));

    // The state belongs to the hub, not to this program: write it out at once and never
    // rely on it. (With real hubs the restored value is replaced by the hub's answer.)
    const PERSIST_DELAY_MS: u32 = 0;

    /// Called for a command from a Matter controller, and once at startup with the stored state.
    fn set_on_off(&self, on: bool) {
        if on {
            log::info!(
                "fake activity \"{}\": ON (a real hub would start it)",
                self.name
            );
            self.hub.set_current(self.endpoint);
        } else if self.hub.current.load(Ordering::SeqCst) == self.endpoint {
            log::info!(
                "fake activity \"{}\": OFF (a real hub would power off)",
                self.name
            );
            self.hub.set_current(0);
        }
    }

    async fn handle_off_with_effect(&self, _effect: EffectVariantEnum) {}

    /// Follows the hub: when another activity takes over, this plug reports Off without
    /// being driven. This is the path real hub events will take.
    async fn run<F: Fn(OutOfBandMessage)>(&self, notify: F) {
        loop {
            self.hub.changed[self.index()].wait().await;
            let on = self.hub.current.load(Ordering::SeqCst) == self.endpoint;
            notify(OutOfBandMessage::Update(on));
        }
    }
}

type FakeOnOff<'a> = on_off::OnOffHandler<'a, FakeActivity<'a>, NoLevelControl>;

/// Runs the bridge until the process is stopped. Fabrics, ACLs and counters persist in
/// `<state_dir>/kv`.
pub fn run(state_dir: &Path, commissioning: &Commissioning) -> Result<(), Error> {
    let stack = MATTER_STACK.uninit().init_with(MatterStack::init(
        &DEVICE,
        DevCommData::Passcode(commissioning.comm_data()),
        &TEST_DEV_ATT,
    ));

    let mut store = DirKvBlobStore::new(state_dir.join("kv"));
    let crypto = default_crypto(rand::rng(), DAC_PRIVKEY);
    let mut rand = crypto.rand()?;

    // Loads the stored state. A bridge that is in no home yet opens its commissioning
    // window here, and rs-matter logs the QR code and the pairing code.
    futures_lite::future::block_on(stack.startup(&crypto, &mut store))?;
    let kv = stack.kv(store);

    let hub = FakeHub::new();
    let handler = |index: usize, rand: &mut _| -> FakeOnOff<'_> {
        let endpoint = FIRST_BRIDGED_ENDPOINT + index as u16;
        on_off::OnOffHandler::new_standalone(
            Dataver::new_rand(rand),
            endpoint,
            rs_matter::persist::VENDOR_KEYS_START + 0x10 + index as u16,
            FakeActivity {
                hub: &hub,
                endpoint,
                name: FAKE_ACTIVITIES[index],
            },
        )
    };
    let on_off = [
        handler(0, &mut rand),
        handler(1, &mut rand),
        handler(2, &mut rand),
    ];

    let netif = crate::netif::LanNetif::new(crate::netif::wanted_from_env());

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
        data_model(stack.matter(), rand, &on_off),
        kv,
        // No user task to run
        (),
    ));

    futures_lite::future::block_on(matter)
}

const fn bridged_endpoint(id: u16) -> Endpoint<'static> {
    Endpoint::new(
        id,
        devices!(DEV_TYPE_ON_OFF_PLUG_IN_UNIT, DEV_TYPE_BRIDGED_NODE),
        clusters!(
            desc::DescHandler::CLUSTER,
            groups::GroupsHandler::CLUSTER,
            BridgedHandler::CLUSTER,
            FakeActivity::CLUSTER
        ),
    )
}

/// The node: root (0), Aggregator (1), then the bridged plugs.
const NODE: Node<'static> = Node {
    endpoints: &[
        root_endpoint!(eth),
        Endpoint::new(
            1,
            devices!(DEV_TYPE_AGGREGATOR),
            clusters!(desc::DescHandler::CLUSTER),
        ),
        bridged_endpoint(2),
        bridged_endpoint(3),
        bridged_endpoint(4),
    ],
};

fn data_model<'a>(
    matter: &'a Matter<'a>,
    mut rand: impl Rng + Copy,
    on_off: &'a [FakeOnOff<'a>; 3],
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
        // Descriptor and Groups are the same for every bridged endpoint.
        .chain(
            |e, c| e >= FIRST_BRIDGED_ENDPOINT && c == desc::DescHandler::CLUSTER.id,
            Async(desc::DescHandler::new(Dataver::new_rand(&mut rand)).adapt()),
        )
        .chain(
            |e, c| e >= FIRST_BRIDGED_ENDPOINT && c == groups::GroupsHandler::CLUSTER.id,
            Async(groups::GroupsHandler::new(Dataver::new_rand(&mut rand), matter).adapt()),
        );
    // OnOff and Bridged Device Basic Information differ per endpoint.
    let handler = handler
        .chain(
            |e, c| e == 2 && c == FakeActivity::CLUSTER.id,
            Async(on_off::HandlerAdaptor(&on_off[0])),
        )
        .chain(
            |e, c| e == 2 && c == BridgedHandler::CLUSTER.id,
            Async(BridgedHandler::new(Dataver::new_rand(&mut rand), FAKE_ACTIVITIES[0]).adapt()),
        )
        .chain(
            |e, c| e == 3 && c == FakeActivity::CLUSTER.id,
            Async(on_off::HandlerAdaptor(&on_off[1])),
        )
        .chain(
            |e, c| e == 3 && c == BridgedHandler::CLUSTER.id,
            Async(BridgedHandler::new(Dataver::new_rand(&mut rand), FAKE_ACTIVITIES[1]).adapt()),
        )
        .chain(
            |e, c| e == 4 && c == FakeActivity::CLUSTER.id,
            Async(on_off::HandlerAdaptor(&on_off[2])),
        )
        .chain(
            |e, c| e == 4 && c == BridgedHandler::CLUSTER.id,
            Async(BridgedHandler::new(Dataver::new_rand(&mut rand), FAKE_ACTIVITIES[2]).adapt()),
        );
    (NODE, handler)
}

/// Bridged Device Basic Information: what a bridged endpoint is called and whether the
/// device behind it can be reached.
#[derive(Clone, Debug)]
pub struct BridgedHandler {
    dataver: Dataver,
    label: &'static str,
}

impl BridgedHandler {
    pub const fn new(dataver: Dataver, label: &'static str) -> Self {
        Self { dataver, label }
    }

    pub const fn adapt(self) -> bridged_device_basic_information::HandlerAdaptor<Self> {
        bridged_device_basic_information::HandlerAdaptor(self)
    }
}

impl bridged_device_basic_information::ClusterHandler for BridgedHandler {
    const CLUSTER: Cluster<'static> = bridged_device_basic_information::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(required; bridged_device_basic_information::AttributeId::NodeLabel))
        .with_cmds(with!());

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    fn reachable(&self, _ctx: impl ReadContext) -> Result<bool, Error> {
        // With real hubs: whether the hub's event stream is connected.
        Ok(true)
    }

    /// The name Home apps offer for the endpoint: the activity name.
    fn node_label<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        builder: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        Ok(builder.set(self.label)?)
    }

    fn unique_id<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        _builder: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        // Not in the attribute list above, so never read.
        Err(rs_matter::error::ErrorCode::AttributeNotFound.into())
    }

    fn handle_keep_active(
        &self,
        _ctx: impl InvokeContext,
        _request: KeepActiveRequest<'_>,
    ) -> Result<(), Error> {
        // Not in the command list above, so never invoked.
        Err(rs_matter::error::ErrorCode::CommandNotFound.into())
    }
}
