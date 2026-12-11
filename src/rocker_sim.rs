//! The Rocker against a simulated lamp and blind, all in this process (SPEC.md 3.7).
//!
//! Three Matter stacks talk over the loopback: the Rocker (a node with the bridge's Rocker
//! endpoint), a node with a dimmable lamp (endpoint 1) and a blind (endpoint 2), and a
//! controller standing in for a Home app. The controller commissions both nodes onto one
//! fabric, lets the Rocker operate the lamp and blind (ACL), and writes the two bindings.
//! Then rocker::send runs as a key press would, and the controller reads back the lamp's
//! level and the blind's position.
//!
//! Adapted from rs-matter's own binding test (rs-matter 0.5.1, tests/binding.rs and
//! tests/common, Apache-2.0, Copyright Project CHIP Authors).

use core::num::NonZeroU8;
use core::pin::pin;
use std::net::{Ipv6Addr, UdpSocket};
use std::sync::Mutex;

use rand::Rng;
use rs_matter::cert::r#gen::VALID_FOREVER;
use rs_matter::cert::{MAX_CERT_TLV_AND_ASN1_LEN, MAX_CERT_TLV_LEN};
use rs_matter::crypto::{
    CanonAeadKey, CanonPkcSecretKey, Crypto, SecretKey, SigningSecretKey, test_only_crypto,
};
use rs_matter::dm::clusters::app::level_control::{
    self, LevelControlClient as _, LevelControlHooks as _, test::TestLevelControlDeviceLogic,
};
use rs_matter::dm::clusters::app::on_off::{
    self, OnOffClient as _, OnOffHooks as _, test::TestOnOffDeviceLogic,
};
use rs_matter::dm::clusters::binding::{self, Binding, BindingHandler, Bindings};
use rs_matter::dm::clusters::decl::access_control::{
    AccessControlAttrWrites as _, AccessControlEntryAuthModeEnum, AccessControlEntryPrivilegeEnum,
};
use rs_matter::dm::clusters::decl::binding::BindingAttrWrites as _;
use rs_matter::dm::clusters::decl::window_covering::{
    self, AttributeId as WcAttr, CommandId as WcCmd, ConfigStatus, EndProductType, Feature,
    GoToLiftPercentageRequest, GoToLiftValueRequest, GoToTiltPercentageRequest,
    GoToTiltValueRequest, Mode, OperationalStatus, Type, WindowCoveringClient as _,
};
use rs_matter::dm::clusters::desc::{self, ClusterHandler as _};
use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
use rs_matter::dm::devices::{
    DEV_TYPE_DIMMABLE_LIGHT, DEV_TYPE_DIMMER_SWITCH, DEV_TYPE_WINDOW_COVERING,
    DEV_TYPE_WINDOW_COVERING_CONTROLLER,
};
use rs_matter::dm::networks::SysNetifs;
use rs_matter::dm::{
    Async, Cluster, DataModel, Dataver, Endpoint, InvokeContext, Node, ReadContext, WriteContext,
    endpoints,
};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::im::subscriptions::DEFAULT_MAX_SUBSCRIPTIONS;
use rs_matter::im::{ImClient as _, InteractionModel, InteractionModelState};
use rs_matter::onboard::cac::{IcacGenerator, RcacGenerator};
use rs_matter::onboard::noc::NocGenerator;
use rs_matter::onboard::{CommissionOptions, Commissioner};
use rs_matter::persist::DummyKvBlobStore;
use rs_matter::respond::DefaultResponder;
use rs_matter::sc::ExchangeInitiator as _;
use rs_matter::sc::pase::MAX_COMM_WINDOW_TIMEOUT_SECS;
use rs_matter::tlv::Nullable;
use rs_matter::transport::MatterBuffers;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::mdns::{DottedName, MdnsRemoteService};
use rs_matter::transport::network::{
    Address, IpAddr, MatterRemoteService, NoNetwork, SocketAddr, SocketAddrV6,
};
use rs_matter::utils::futures::{Coalesce, Either, select, select3};
use rs_matter::utils::init::InitMaybeUninit;
use rs_matter::utils::timers::{Duration, Timer};
use rs_matter::{Matter, clusters, devices, root_endpoint, with};
use static_cell::StaticCell;

use crate::rocker::{self, Act, Dir, LEVEL_STEP, ROCKER_ENDPOINT};

const TEST_PASSCODE: u32 = 20202021;
const PORT_ROCKER: u16 = 5591;
const PORT_DEVICES: u16 = 5592;
const NODE_ROCKER: u64 = 0x11;
const NODE_DEVICES: u64 = 0x22;
const CONTROLLER_NODE_ID: u64 = 112233;
const LAMP: u16 = 1;
const BLIND: u16 = 2;

type DeviceDmState = InteractionModelState<DEFAULT_MAX_SUBSCRIPTIONS, 0>;

static R_MATTER: StaticCell<Matter> = StaticCell::new();
static R_BUFFERS: StaticCell<MatterBuffers> = StaticCell::new();
static R_STATE: StaticCell<DeviceDmState> = StaticCell::new();
static D_MATTER: StaticCell<Matter> = StaticCell::new();
static D_BUFFERS: StaticCell<MatterBuffers> = StaticCell::new();
static D_STATE: StaticCell<DeviceDmState> = StaticCell::new();
static C_MATTER: StaticCell<Matter> = StaticCell::new();

// ---- The Rocker's node: the bridge's Rocker endpoint, without the bridge around it ----

const ROCKER_NODE: Node<'static> = Node {
    endpoints: &[
        root_endpoint!(eth),
        Endpoint::new_with_clients(
            ROCKER_ENDPOINT,
            devices!(DEV_TYPE_DIMMER_SWITCH, DEV_TYPE_WINDOW_COVERING_CONTROLLER),
            clusters!(desc::DescHandler::CLUSTER, binding::CLUSTER),
            &[
                on_off::FULL_CLUSTER.id,
                level_control::FULL_CLUSTER.id,
                window_covering::FULL_CLUSTER.id,
            ],
        ),
    ],
};

fn rocker_data_model<'a>(
    matter: &'a Matter<'a>,
    mut rand: impl Rng + Copy,
    bindings: &'a Bindings<{ rocker::MAX_BINDINGS }>,
) -> impl DataModel + 'a {
    (
        ROCKER_NODE,
        endpoints::EthSysHandlerBuilder::new()
            .netif_diag(&SysNetifs)
            .build(matter, rand)
            .chain(
                |e, c| e == ROCKER_ENDPOINT && c == desc::DescHandler::CLUSTER.id,
                Async(desc::DescHandler::new(Dataver::new_rand(&mut rand)).adapt()),
            )
            .chain(
                |e, c| e == ROCKER_ENDPOINT && c == binding::CLUSTER.id,
                Async(
                    BindingHandler::new(Dataver::new_rand(&mut rand), ROCKER_ENDPOINT, bindings)
                        .adapt(),
                ),
            ),
    )
}

// ---- The blind: a Window Covering that gets to where it is sent at once ----

struct Blind {
    dataver: Dataver,
    /// Current position, 0 (open) to 10000 (closed).
    position: Mutex<u16>,
    stops: Mutex<u32>,
}

impl Blind {
    const CLUSTER: Cluster<'static> = window_covering::FULL_CLUSTER
        .with_features(Feature::LIFT.bits() | Feature::POSITION_AWARE_LIFT.bits())
        .with_attrs(with!(
            required;
            WcAttr::CurrentPositionLiftPercent100ths | WcAttr::TargetPositionLiftPercent100ths
        ))
        .with_cmds(with!(
            WcCmd::UpOrOpen | WcCmd::DownOrClose | WcCmd::StopMotion | WcCmd::GoToLiftPercentage
        ));

    fn go(&self, to: u16) {
        *self.position.lock().unwrap() = to;
        self.dataver.changed();
    }
}

impl window_covering::ClusterHandler for Blind {
    const CLUSTER: Cluster<'static> = Blind::CLUSTER;

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }
    fn dataver_changed(&self) {
        self.dataver.changed();
    }
    fn r#type(&self, _: impl ReadContext) -> Result<Type, Error> {
        Ok(Type::RollerShade)
    }
    fn config_status(&self, _: impl ReadContext) -> Result<ConfigStatus, Error> {
        Ok(ConfigStatus::OPERATIONAL | ConfigStatus::LIFT_POSITION_AWARE)
    }
    fn operational_status(&self, _: impl ReadContext) -> Result<OperationalStatus, Error> {
        Ok(OperationalStatus::empty())
    }
    fn end_product_type(&self, _: impl ReadContext) -> Result<EndProductType, Error> {
        Ok(EndProductType::RollerShade)
    }
    fn mode(&self, _: impl ReadContext) -> Result<Mode, Error> {
        Ok(Mode::empty())
    }
    fn set_mode(&self, _: impl WriteContext, _: Mode) -> Result<(), Error> {
        Ok(())
    }
    fn current_position_lift_percent_100_ths(
        &self,
        _: impl ReadContext,
    ) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::some(*self.position.lock().unwrap()))
    }
    fn target_position_lift_percent_100_ths(
        &self,
        _: impl ReadContext,
    ) -> Result<Nullable<u16>, Error> {
        Ok(Nullable::some(*self.position.lock().unwrap()))
    }
    fn handle_up_or_open(&self, _: impl InvokeContext) -> Result<(), Error> {
        self.go(0);
        Ok(())
    }
    fn handle_down_or_close(&self, _: impl InvokeContext) -> Result<(), Error> {
        self.go(10000);
        Ok(())
    }
    fn handle_stop_motion(&self, _: impl InvokeContext) -> Result<(), Error> {
        *self.stops.lock().unwrap() += 1;
        Ok(())
    }
    fn handle_go_to_lift_percentage(
        &self,
        _: impl InvokeContext,
        request: GoToLiftPercentageRequest<'_>,
    ) -> Result<(), Error> {
        self.go(request.lift_percent_100_ths_value()?);
        Ok(())
    }
    fn handle_go_to_lift_value(
        &self,
        _: impl InvokeContext,
        _: GoToLiftValueRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    fn handle_go_to_tilt_value(
        &self,
        _: impl InvokeContext,
        _: GoToTiltValueRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    fn handle_go_to_tilt_percentage(
        &self,
        _: impl InvokeContext,
        _: GoToTiltPercentageRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
}

// ---- The other node: a dimmable lamp and a blind ----

const DEVICES_NODE: Node<'static> = Node {
    endpoints: &[
        root_endpoint!(eth),
        Endpoint::new(
            LAMP,
            devices!(DEV_TYPE_DIMMABLE_LIGHT),
            clusters!(
                desc::DescHandler::CLUSTER,
                TestOnOffDeviceLogic::CLUSTER,
                TestLevelControlDeviceLogic::CLUSTER
            ),
        ),
        Endpoint::new(
            BLIND,
            devices!(DEV_TYPE_WINDOW_COVERING),
            clusters!(desc::DescHandler::CLUSTER, Blind::CLUSTER),
        ),
    ],
};

type Lamp<'a> = (
    on_off::OnOffHandler<'a, TestOnOffDeviceLogic, TestLevelControlDeviceLogic>,
    level_control::LevelControlHandler<'a, TestLevelControlDeviceLogic, TestOnOffDeviceLogic>,
);

fn devices_data_model<'a>(
    matter: &'a Matter<'a>,
    mut rand: impl Rng + Copy,
    lamp: &'a Lamp<'a>,
    blind: &'a Blind,
) -> impl DataModel + 'a {
    (
        DEVICES_NODE,
        endpoints::EthSysHandlerBuilder::new()
            .netif_diag(&SysNetifs)
            .build(matter, rand)
            .chain(
                |e, c| (e == LAMP || e == BLIND) && c == desc::DescHandler::CLUSTER.id,
                Async(desc::DescHandler::new(Dataver::new_rand(&mut rand)).adapt()),
            )
            .chain(
                |e, c| e == LAMP && c == TestOnOffDeviceLogic::CLUSTER.id,
                Async(on_off::HandlerAdaptor(&lamp.0)),
            )
            .chain(
                |e, c| e == LAMP && c == TestLevelControlDeviceLogic::CLUSTER.id,
                Async(level_control::HandlerAdaptor(&lamp.1)),
            )
            .chain(
                |e, c| e == BLIND && c == Blind::CLUSTER.id,
                Async(window_covering::HandlerAdaptor(blind)),
            ),
    )
}

fn local(port: u16) -> SocketAddrV6 {
    SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 0, 0)
}

fn bind(port: u16) -> Result<async_io::Async<UdpSocket>, Error> {
    Ok(async_io::Async::<UdpSocket>::bind(
        std::net::SocketAddr::V6(local(port)),
    )?)
}

/// Answers each operational mDNS query for a node in `table`, in place of real mDNS.
async fn stub_mdns(matter: &Matter<'_>, table: &[(u64, SocketAddrV6)]) -> ! {
    let responder = matter.transport().mdns_responder();
    loop {
        let service = responder.wait_resolve_request().await;
        let MatterRemoteService::Operational { node_id, .. } = &service else {
            continue;
        };
        let Some((_, sock)) = table.iter().find(|(id, _)| id == node_id) else {
            continue;
        };
        let mut name = rs_matter::utils::storage::String::<128>::new();
        service.instance_name(&mut name);
        matter.transport().try_deposit_mdns_resolve(
            &MdnsRemoteService {
                instance_name: DottedName(name.as_str()),
                port: Some(sock.port()),
                addrs: core::iter::once(IpAddr::V6(*sock.ip())),
                txt: core::iter::empty(),
                scope_id: 0,
            },
            &[],
        );
    }
}

#[test]
fn rocker_drives_a_simulated_lamp_and_blind() {
    // Three Matter stacks do not fit the default test thread stack.
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| futures_lite::future::block_on(run_test()).unwrap())
        .unwrap()
        .join()
        .unwrap();
}

async fn run_test() -> Result<(), Error> {
    // ---- The Rocker ----
    let r_matter = R_MATTER.uninit().init_with(Matter::init(
        &TEST_DEV_DET,
        TEST_DEV_COMM,
        &TEST_DEV_ATT,
        PORT_ROCKER,
    ));
    let r_crypto = test_only_crypto();
    let r_rand = r_crypto.rand()?;
    let r_buffers = R_BUFFERS.uninit().init_with(MatterBuffers::init());
    let r_state = R_STATE.init(InteractionModelState::new());
    let r_kv = r_matter.kv(DummyKvBlobStore);
    let bindings = Bindings::<{ rocker::MAX_BINDINGS }>::new();
    let r_dm = InteractionModel::new(
        r_matter,
        &r_crypto,
        r_buffers,
        rocker_data_model(r_matter, r_rand, &bindings),
        &r_kv,
        r_state,
    );
    r_matter.open_basic_comm_window(MAX_COMM_WINDOW_TIMEOUT_SECS, &r_crypto, &())?;
    let r_responder = DefaultResponder::new(&r_dm);
    let r_net = bind(PORT_ROCKER)?;
    let r_fut = async {
        select3(
            r_matter.run(&r_crypto, &r_net, &r_net, NoNetwork),
            r_responder.run::<4, 4>(),
            r_dm.run(),
        )
        .coalesce()
        .await
    };

    // ---- The lamp and the blind ----
    let d_matter = D_MATTER.uninit().init_with(Matter::init(
        &TEST_DEV_DET,
        TEST_DEV_COMM,
        &TEST_DEV_ATT,
        PORT_DEVICES,
    ));
    let d_crypto = test_only_crypto();
    let mut d_rand = d_crypto.rand()?;
    let d_buffers = D_BUFFERS.uninit().init_with(MatterBuffers::init());
    let d_state = D_STATE.init(InteractionModelState::new());
    let d_kv = d_matter.kv(DummyKvBlobStore);
    let key = rs_matter::persist::VENDOR_KEYS_START + 0x10;
    let lamp: Lamp = (
        on_off::OnOffHandler::new(
            Dataver::new_rand(&mut d_rand),
            LAMP,
            key,
            TestOnOffDeviceLogic::new(false),
        ),
        level_control::LevelControlHandler::new(
            Dataver::new_rand(&mut d_rand),
            LAMP,
            key + 1,
            TestLevelControlDeviceLogic::new(),
        ),
    );
    lamp.0.init(Some(&lamp.1));
    lamp.1.init(Some(&lamp.0));
    let blind = Blind {
        dataver: Dataver::new_rand(&mut d_rand),
        position: Mutex::new(5000),
        stops: Mutex::new(0),
    };
    let d_dm = InteractionModel::new(
        d_matter,
        &d_crypto,
        d_buffers,
        devices_data_model(d_matter, d_rand, &lamp, &blind),
        &d_kv,
        d_state,
    );
    d_matter.open_basic_comm_window(MAX_COMM_WINDOW_TIMEOUT_SECS, &d_crypto, &())?;
    let d_responder = DefaultResponder::new(&d_dm);
    let d_net = bind(PORT_DEVICES)?;
    let d_fut = async {
        select3(
            d_matter.run(&d_crypto, &d_net, &d_net, NoNetwork),
            d_responder.run::<4, 4>(),
            d_dm.run(),
        )
        .coalesce()
        .await
    };

    // ---- The controller ----
    let c_matter =
        C_MATTER
            .uninit()
            .init_with(Matter::init(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 0));
    let c_crypto = test_only_crypto();
    let c_net = bind(0)?;

    let flow = async {
        let mut flow = pin!(flow(
            c_matter, &c_crypto, r_matter, &r_crypto, &bindings, &blind
        ));
        let mut timeout = pin!(Timer::after(Duration::from_secs(60)));
        match select(&mut flow, &mut timeout).await {
            Either::First(result) => result,
            Either::Second(_) => panic!("the rocker test timed out"),
        }
    };
    let controller = async {
        let mut transport = pin!(c_matter.run(&c_crypto, &c_net, &c_net, NoNetwork));
        let mut flow = pin!(flow);
        match select(&mut transport, &mut flow).await {
            Either::First(r) => panic!("the controller's transport stopped: {r:?}"),
            Either::Second(result) => result,
        }
    };
    let devices = async {
        let mut r_fut = pin!(r_fut);
        let mut d_fut = pin!(d_fut);
        select(&mut r_fut, &mut d_fut).coalesce().await
    };
    match select(pin!(devices), pin!(controller)).await {
        Either::First(r) => panic!("a device stopped: {r:?}"),
        Either::Second(result) => result,
    }
}

async fn flow<C: Crypto, RC: Crypto>(
    c_matter: &Matter<'_>,
    c_crypto: &C,
    r_matter: &Matter<'_>,
    r_crypto: &RC,
    bindings: &Bindings<{ rocker::MAX_BINDINGS }>,
    blind: &Blind,
) -> Result<(), Error> {
    let fab = commission_both(c_matter, c_crypto).await?;
    allow_rocker(c_matter, c_crypto, fab).await?;
    write_bindings(c_matter, c_crypto, fab).await?;
    assert_eq!(bindings.len(), 2, "both bindings reached the Rocker");

    // The Rocker finds the lamp and blind's node through (stub) mDNS, as on the hub.
    let table = [(NODE_DEVICES, local(PORT_DEVICES))];
    let presses = async {
        let lamp_binding = find(bindings, Some(LAMP));
        let blind_binding = find(bindings, Some(BLIND));
        let press = |binding, act| rocker::send(r_matter, r_crypto, binding, act);

        // Lamp: off at level 1. A tap up turns it on, one step up.
        assert!(!lamp_on(c_matter, c_crypto, fab).await?);
        let before = lamp_level(c_matter, c_crypto, fab).await?;
        assert!(press(&lamp_binding, Act::Step(Dir::Up)).await?);
        Timer::after(Duration::from_millis(800)).await;
        assert!(
            lamp_on(c_matter, c_crypto, fab).await?,
            "a tap up turns the lamp on"
        );
        let stepped = lamp_level(c_matter, c_crypto, fab).await?;
        assert_eq!(stepped, before + LEVEL_STEP, "a tap up is one step");

        // A hold moves it until the release.
        assert!(press(&lamp_binding, Act::Move(Dir::Up)).await?);
        Timer::after(Duration::from_millis(1000)).await;
        assert!(press(&lamp_binding, Act::Stop).await?);
        let held = lamp_level(c_matter, c_crypto, fab).await?;
        Timer::after(Duration::from_millis(500)).await;
        let after_stop = lamp_level(c_matter, c_crypto, fab).await?;
        assert!(
            held > stepped + 10 && held < 254,
            "a hold moves the lamp: {stepped} -> {held}"
        );
        assert_eq!(after_stop, held, "the release stops it");

        // A tap down is one step down.
        assert!(press(&lamp_binding, Act::Step(Dir::Down)).await?);
        Timer::after(Duration::from_millis(800)).await;
        assert_eq!(
            lamp_level(c_matter, c_crypto, fab).await?,
            held - LEVEL_STEP
        );

        // Blind: half closed. A tap down closes it a step, a tap up opens it a step.
        assert!(press(&blind_binding, Act::Step(Dir::Down)).await?);
        assert_eq!(blind_position(c_matter, c_crypto, fab).await?, 6000);
        assert!(press(&blind_binding, Act::Step(Dir::Up)).await?);
        assert_eq!(blind_position(c_matter, c_crypto, fab).await?, 5000);
        // A hold up opens it, its release stops it.
        assert!(press(&blind_binding, Act::Move(Dir::Up)).await?);
        assert_eq!(blind_position(c_matter, c_crypto, fab).await?, 0);
        assert!(press(&blind_binding, Act::Stop).await?);
        assert_eq!(
            *blind.stops.lock().unwrap(),
            1,
            "the release stops the blind"
        );
        assert!(press(&blind_binding, Act::Move(Dir::Down)).await?);
        assert_eq!(blind_position(c_matter, c_crypto, fab).await?, 10000);
        Ok::<_, Error>(())
    };
    match select(pin!(presses), pin!(stub_mdns(r_matter, &table))).await {
        Either::First(result) => result,
        Either::Second(_) => unreachable!(),
    }
}

fn find(bindings: &Bindings<{ rocker::MAX_BINDINGS }>, endpoint: Option<u16>) -> Binding {
    (0..bindings.len())
        .filter_map(|i| bindings.get(i))
        .find(|b| b.endpoint == endpoint)
        .expect("binding")
}

async fn lamp_on<C: Crypto>(m: &Matter<'_>, c: &C, fab: NonZeroU8) -> Result<bool, Error> {
    Exchange::initiate(m, c, fab, NODE_DEVICES)
        .await?
        .on_off()
        .on_off_read(LAMP)
        .await
}

async fn lamp_level<C: Crypto>(m: &Matter<'_>, c: &C, fab: NonZeroU8) -> Result<u8, Error> {
    let level = Exchange::initiate(m, c, fab, NODE_DEVICES)
        .await?
        .level_control()
        .current_level_read(LAMP)
        .await?;
    Ok(level.into_option().expect("a level"))
}

async fn blind_position<C: Crypto>(m: &Matter<'_>, c: &C, fab: NonZeroU8) -> Result<u16, Error> {
    let position = Exchange::initiate(m, c, fab, NODE_DEVICES)
        .await?
        .window_covering()
        .current_position_lift_percent_100_ths_read(BLIND)
        .await?;
    Ok(position.into_option().expect("a position"))
}

/// Builds the controller's fabric, then commissions the Rocker and the other node onto it.
async fn commission_both<C: Crypto>(matter: &Matter<'_>, crypto: &C) -> Result<NonZeroU8, Error> {
    const FABRIC_ID: u64 = 1;
    const ADMIN_VENDOR_ID: u16 = 0xFFF1;

    let mut rcac_buf = [0u8; MAX_CERT_TLV_AND_ASN1_LEN];
    let mut rcac_gen = RcacGenerator::new(&mut rcac_buf);
    let (rcac_priv, rcac) = rcac_gen.generate(crypto, FABRIC_ID, VALID_FOREVER)?;
    let mut icac_buf = [0u8; MAX_CERT_TLV_AND_ASN1_LEN];
    let mut icac_gen = IcacGenerator::new(&mut icac_buf);
    let (icac_priv, icac) =
        icac_gen.generate(crypto, rcac_priv.reference(), rcac, VALID_FOREVER)?;
    drop(rcac_priv);

    let key = crypto.generate_secret_key()?;
    let mut csr_buf = [0u8; 256];
    let csr = key.csr(&mut csr_buf)?;
    let mut key_canon = CanonPkcSecretKey::new();
    key.write_canon(&mut key_canon)?;

    let mut noc_buf = [0u8; MAX_CERT_TLV_AND_ASN1_LEN];
    let mut nocs = NocGenerator::create(icac_priv.reference(), rcac, icac, &mut noc_buf)?;
    let noc = nocs.generate(crypto, csr, CONTROLLER_NODE_ID, &[], VALID_FOREVER)?;

    let mut ipk = CanonAeadKey::new();
    crypto.rand()?.fill_bytes(ipk.access_mut());
    let fab = matter.with_state(|state| {
        state
            .fabrics
            .add(
                crypto,
                key_canon.reference(),
                rcac,
                noc,
                icac,
                Some(ipk.reference()),
                ADMIN_VENDOR_ID,
                CONTROLLER_NODE_ID,
            )
            .map(|f| f.fab_idx())
    })?;

    let mut buf = [0u8; MAX_CERT_TLV_LEN];
    let mut commissioner = Commissioner::new(matter, crypto, fab, &mut nocs, &mut buf);
    let opts = CommissionOptions {
        allow_test_attestation: true,
        ..CommissionOptions::default()
    };
    let table = [
        (NODE_ROCKER, local(PORT_ROCKER)),
        (NODE_DEVICES, local(PORT_DEVICES)),
    ];
    let both = async {
        for (node, sock) in table {
            let addr = Address::Udp(SocketAddr::V6(sock));
            let result = commissioner
                .commission(addr, TEST_PASSCODE, &opts, node, VALID_FOREVER, &())
                .await?;
            commissioner.complete_via_case(&result, &()).await?;
        }
        Ok::<_, Error>(())
    };
    match select(pin!(both), pin!(stub_mdns(matter, &table))).await {
        Either::First(r) => r?,
        Either::Second(_) => unreachable!(),
    }
    Ok(fab)
}

/// The lamp and blind's node: the controller administers it, the Rocker operates it.
async fn allow_rocker<C: Crypto>(m: &Matter<'_>, c: &C, fab: NonZeroU8) -> Result<(), Error> {
    let exchange = Exchange::initiate(m, c, fab, NODE_DEVICES).await?;
    let handle = exchange
        .write_with(None, |builder| {
            let acl = builder.write_requests()?.access_control_write().acl(0)?;
            let acl = acl
                .push()?
                .privilege(Some(AccessControlEntryPrivilegeEnum::Administer))?
                .auth_mode(Some(AccessControlEntryAuthModeEnum::CASE))?
                .subjects()?
                .some()?
                .non_null()?
                .push(&CONTROLLER_NODE_ID)?
                .end()?
                .targets()?
                .some()?
                .null()?
                .auxiliary_type(None)?
                .fabric_index(None)?
                .end()?;
            let acl = acl
                .push()?
                .privilege(Some(AccessControlEntryPrivilegeEnum::Operate))?
                .auth_mode(Some(AccessControlEntryAuthModeEnum::CASE))?
                .subjects()?
                .some()?
                .non_null()?
                .push(&NODE_ROCKER)?
                .end()?
                .targets()?
                .some()?
                .null()?
                .auxiliary_type(None)?
                .fabric_index(None)?
                .end()?;
            acl.end()?.end()?.end()?.end()
        })
        .await?;
    for status in handle.response()?.write_responses.iter() {
        assert_eq!(
            status?.status.status,
            rs_matter::im::IMStatusCode::Success,
            "ACL write"
        );
    }
    Ok(())
}

/// What a Home app or chip-tool would write: the Rocker drives the lamp and the blind.
async fn write_bindings<C: Crypto>(m: &Matter<'_>, c: &C, fab: NonZeroU8) -> Result<(), Error> {
    let exchange = Exchange::initiate(m, c, fab, NODE_ROCKER).await?;
    let handle = exchange
        .write_with(None, |builder| {
            let list = builder
                .write_requests()?
                .binding_write()
                .binding(ROCKER_ENDPOINT)?;
            let list = list
                .push()?
                .node(Some(NODE_DEVICES))?
                .group(None)?
                .endpoint(Some(LAMP))?
                .cluster(Some(level_control::FULL_CLUSTER.id))?
                .fabric_index(None)?
                .end()?;
            let list = list
                .push()?
                .node(Some(NODE_DEVICES))?
                .group(None)?
                .endpoint(Some(BLIND))?
                .cluster(Some(window_covering::FULL_CLUSTER.id))?
                .fabric_index(None)?
                .end()?;
            list.end()?.end()?.end()?.end()
        })
        .await?;
    for status in handle.response()?.write_responses.iter() {
        assert_eq!(
            status?.status.status,
            rs_matter::im::IMStatusCode::Success,
            "binding write"
        );
    }
    Ok(())
}
