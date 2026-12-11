//! The bridge as a Matter controller of its own (SPEC.md 3.8).
//!
//! A Home app can share one of its devices with another controller: it opens a pairing
//! window and shows a code. Given that code, the bridge commissions the device onto a fabric
//! of its own, where it is administrator, then lists the device's lamps, blinds and switches.
//! The Rocker sends to them as it does to its bindings (rocker.rs), with no Home app needing
//! to write a binding or an ACL.
//!
//! State: `controller.json` in the state directory (fabric index, node ids, targets) and
//! `controller.key`, the fabric's root key, which signs the certificate of each paired
//! device. The key is a secret: it is never logged.

use std::num::NonZeroU8;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rand::Rng as _;
use rs_matter::Matter;
use rs_matter::cert::r#gen::VALID_FOREVER;
use rs_matter::cert::{MAX_CERT_TLV_AND_ASN1_LEN, MAX_CERT_TLV_LEN};
use rs_matter::crypto::{CanonAeadKey, CanonPkcSecretKey, Crypto, SecretKey, SigningSecretKey};
use rs_matter::dm::clusters::binding::Binding;
use rs_matter::dm::clusters::decl::bridged_device_basic_information::BridgedDeviceBasicInformationClient as _;
use rs_matter::dm::clusters::decl::descriptor::DescriptorClient as _;
use rs_matter::dm::clusters::decl::{level_control, on_off, window_covering};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::fabric::FabricPersist;
use rs_matter::onboard::cac::RcacGenerator;
use rs_matter::onboard::noc::NocGenerator;
use rs_matter::onboard::{CommissionOptions, Commissioner};
use rs_matter::pairing::qr::QrPayload;
use rs_matter::persist::DirKvBlobStore;
use rs_matter::sc::ExchangeInitiator as _;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::mdns::{CommissionableFilter, MdnsBrowseMatch, MdnsBrowseQuery};
use rs_matter::utils::sync::Notification;
use serde::{Deserialize, Serialize};

use crate::rocker::ROCKER_ENDPOINT;

/// The bridge's own node id on its fabric.
const CONTROLLER_NODE_ID: u64 = 0x0000_0001;
/// The first node id given to a paired device.
const FIRST_DEVICE_NODE_ID: u64 = 0x0000_0100;
/// Matter's test vendor id, as for the bridge itself.
const VENDOR_ID: u16 = 0xFFF1;
/// How long the browse for a device in pairing mode collects answers, per window.
const BROWSE_WINDOW_MS: u32 = 2000;
/// Cluster ids of the bridged device basic information cluster.
const BRIDGED_INFO: u32 = 0x0039;

/// A lamp, blind or switch the Rocker drives: an endpoint of a paired device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub node: u64,
    pub endpoint: u16,
    pub cluster: u32,
    pub label: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    fab_idx: Option<u8>,
    next_node: u64,
    targets: Vec<Target>,
}

/// What a pairing request ended with, for the hub's pairing dialog and the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Paired { node: u64, targets: Vec<Target> },
    Failed(String),
}

pub struct Controller {
    dir: PathBuf,
    saved: Mutex<Saved>,
    request: Mutex<Option<u32>>,
    short_discriminator: Mutex<u8>,
    wake: Notification,
    /// The last outcome, taken by whoever reports it.
    pub outcome: Mutex<Option<Outcome>>,
    pub done: Notification,
}

impl Controller {
    /// Loads the saved state from the state directory, if any.
    pub fn load(dir: &Path) -> Self {
        let saved = std::fs::read_to_string(dir.join("controller.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            dir: dir.to_path_buf(),
            saved: Mutex::new(saved),
            request: Mutex::new(None),
            short_discriminator: Mutex::new(0),
            wake: Notification::new(),
            outcome: Mutex::new(None),
            done: Notification::new(),
        }
    }

    /// The bindings the Rocker sends to on the bridge's own fabric.
    pub fn bindings(&self) -> Vec<Binding> {
        let saved = self.saved.lock().unwrap();
        let Some(fab_idx) = saved.fab_idx.and_then(NonZeroU8::new) else {
            return Vec::new();
        };
        saved
            .targets
            .iter()
            .map(|t| Binding {
                local_endpoint: ROCKER_ENDPOINT,
                fab_idx,
                node: Some(t.node),
                group: None,
                endpoint: Some(t.endpoint),
                cluster: Some(t.cluster),
            })
            .collect()
    }

    /// Asks for a pairing with a Matter manual pairing code (11 or 21 digits, dashes and
    /// spaces ignored). Err when the code is not one.
    pub fn request(&self, code: &str) -> Result<(), String> {
        let payload = QrPayload::parse_pairing_code(code.trim())
            .map_err(|_| "not a Matter pairing code".to_string())?;
        *self.short_discriminator.lock().unwrap() = payload.short_discriminator();
        *self.request.lock().unwrap() = Some(payload.passcode());
        self.wake.notify();
        Ok(())
    }

    fn save(&self) -> Result<(), Error> {
        let json = serde_json::to_string_pretty(&*self.saved.lock().unwrap())
            .map_err(|_| ErrorCode::Invalid)?;
        write_private(&self.dir.join("controller.json"), json.as_bytes())
    }

    /// Runs pairing requests one at a time. Never returns.
    pub async fn run<C: Crypto>(&self, matter: &Matter<'_>, crypto: &C) {
        loop {
            self.wake.wait().await;
            let Some(passcode) = self.request.lock().unwrap().take() else {
                continue;
            };
            let short = *self.short_discriminator.lock().unwrap();
            let outcome = match self.pair(matter, crypto, passcode, short).await {
                Ok((node, targets)) => {
                    log::info!("pairing: node {node:X} paired, {} target(s)", targets.len());
                    for t in &targets {
                        log::info!(
                            "pairing: endpoint {} \"{}\" (cluster {:#06x})",
                            t.endpoint,
                            t.label,
                            t.cluster
                        );
                    }
                    Outcome::Paired { node, targets }
                }
                Err(e) => {
                    log::warn!("pairing failed: {e:?}");
                    Outcome::Failed(format!("{e:?}"))
                }
            };
            *self.outcome.lock().unwrap() = Some(outcome);
            self.done.notify();
        }
    }

    async fn pair<C: Crypto>(
        &self,
        matter: &Matter<'_>,
        crypto: &C,
        passcode: u32,
        short_discriminator: u8,
    ) -> Result<(u64, Vec<Target>), Error> {
        let (fab_idx, key) = self.fabric(matter, crypto)?;

        // The device in pairing mode, found by the short discriminator of its code
        // (1 device in 16 shares it: each candidate is tried with the passcode).
        let query = MdnsBrowseQuery::Commissionable(CommissionableFilter {
            short_discriminator: Some(short_discriminator),
            ..Default::default()
        });
        let mut ids = Vec::new();
        matter
            .transport()
            .browse(&query, BROWSE_WINDOW_MS, |m| {
                if let MdnsBrowseMatch::Commissionable { id } = m {
                    ids.push(id);
                }
            })
            .await?;
        log::info!(
            "pairing: {} device(s) in pairing mode match the code",
            ids.len()
        );

        let node = {
            let mut saved = self.saved.lock().unwrap();
            saved.next_node = saved.next_node.max(FIRST_DEVICE_NODE_ID);
            saved.next_node
        };
        let mut noc_buf = [0u8; MAX_CERT_TLV_AND_ASN1_LEN];
        let mut nocs = NocGenerator::new(matter, key.reference(), fab_idx, &mut noc_buf)?;
        let mut buf = [0u8; MAX_CERT_TLV_LEN];
        let mut commissioner = Commissioner::new(matter, crypto, fab_idx, &mut nocs, &mut buf);
        // rs-matter cannot check a device's attestation yet (no DCL): the device is trusted
        // because the user read its code from a Home app that already has it.
        let opts = CommissionOptions {
            allow_test_attestation: true,
            ..CommissionOptions::default()
        };

        let mut last = Err(ErrorCode::NotFound.into());
        'devices: for id in ids {
            let addrs = match matter.transport().resolve_commissionable_addrs(id).await {
                Ok(addrs) => addrs,
                Err(e) => {
                    last = Err(e);
                    continue;
                }
            };
            for addr in addrs {
                match commissioner
                    .commission(addr, passcode, &opts, node, VALID_FOREVER, &())
                    .await
                {
                    Ok(result) => {
                        last = commissioner.complete_via_case(&result, &()).await;
                        if last.is_ok() {
                            break 'devices;
                        }
                    }
                    Err(e) => last = Err(e),
                }
            }
        }
        last?;
        {
            let mut saved = self.saved.lock().unwrap();
            saved.next_node = node + 1;
        }
        self.save()?;

        let targets = targets_of(matter, crypto, fab_idx, node).await?;
        {
            let mut saved = self.saved.lock().unwrap();
            saved.targets.retain(|t| t.node != node);
            saved.targets.extend(targets.iter().cloned());
        }
        self.save()?;
        Ok((node, targets))
    }

    /// The bridge's own fabric: made at the first pairing, then loaded.
    fn fabric<C: Crypto>(
        &self,
        matter: &Matter<'_>,
        crypto: &C,
    ) -> Result<(NonZeroU8, CanonPkcSecretKey), Error> {
        let key_path = self.dir.join("controller.key");
        let saved_idx = self.saved.lock().unwrap().fab_idx.and_then(NonZeroU8::new);
        if let Some(fab_idx) = saved_idx
            && matter.with_state(|state| state.fabrics.fabric(fab_idx).is_ok())
            && let Ok(bytes) = std::fs::read(&key_path)
        {
            let mut key = CanonPkcSecretKey::new();
            if bytes.len() == key.access().len() {
                key.access_mut().copy_from_slice(&bytes);
                return Ok((fab_idx, key));
            }
        }

        let mut fabric_id = [0u8; 8];
        crypto.rand()?.fill_bytes(&mut fabric_id);
        let mut rcac_buf = [0u8; MAX_CERT_TLV_AND_ASN1_LEN];
        let mut rcac_gen = RcacGenerator::new(&mut rcac_buf);
        let (root_key, rcac) =
            rcac_gen.generate(crypto, u64::from_be_bytes(fabric_id) | 1, VALID_FOREVER)?;

        let own_key = crypto.generate_secret_key()?;
        let mut csr_buf = [0u8; 256];
        let csr = own_key.csr(&mut csr_buf)?;
        let mut own_key_canon = CanonPkcSecretKey::new();
        own_key.write_canon(&mut own_key_canon)?;
        let mut noc_buf = [0u8; MAX_CERT_TLV_AND_ASN1_LEN];
        let mut nocs = NocGenerator::create(root_key.reference(), rcac, &[], &mut noc_buf)?;
        let noc = nocs.generate(crypto, csr, CONTROLLER_NODE_ID, &[], VALID_FOREVER)?;
        let mut ipk = CanonAeadKey::new();
        crypto.rand()?.fill_bytes(ipk.access_mut());

        let mut persist = FabricPersist::new(matter.kv(DirKvBlobStore::new(self.dir.join("kv"))));
        let fab_idx = matter.with_state(|state| {
            let fabric = state.fabrics.add(
                crypto,
                own_key_canon.reference(),
                rcac,
                noc,
                &[],
                Some(ipk.reference()),
                VENDOR_ID,
                CONTROLLER_NODE_ID,
            )?;
            let fab_idx = fabric.fab_idx();
            persist.store(fabric)?;
            persist.store_next_fab_idx(state.fabrics.next_fab_idx())?;
            Ok::<_, Error>(fab_idx)
        })?;

        write_private(&key_path, root_key.access())?;
        self.saved.lock().unwrap().fab_idx = Some(fab_idx.get());
        self.save()?;
        log::info!("pairing: made the bridge's own fabric (index {fab_idx})");
        Ok((fab_idx, root_key))
    }
}

/// The endpoints of a paired node the Rocker can drive, with their names.
async fn targets_of<C: Crypto>(
    matter: &Matter<'_>,
    crypto: &C,
    fab_idx: NonZeroU8,
    node: u64,
) -> Result<Vec<Target>, Error> {
    let parts: Vec<u16> = Exchange::initiate(matter, &crypto, fab_idx, node)
        .await?
        .descriptor()
        .parts_list_read_with(0, |list| {
            list.map(|list| list.iter().filter_map(Result::ok).collect())
        })
        .await??;

    let mut targets = Vec::new();
    for endpoint in parts {
        let clusters: Vec<u32> = Exchange::initiate(matter, &crypto, fab_idx, node)
            .await?
            .descriptor()
            .server_list_read_with(endpoint, |list| {
                list.map(|list| list.iter().filter_map(Result::ok).collect())
            })
            .await??;
        let Some(cluster) = [
            window_covering::FULL_CLUSTER.id,
            level_control::FULL_CLUSTER.id,
            on_off::FULL_CLUSTER.id,
        ]
        .into_iter()
        .find(|c| clusters.contains(c)) else {
            continue;
        };
        let mut label = String::new();
        if clusters.contains(&BRIDGED_INFO)
            && let Ok(name) = Exchange::initiate(matter, &crypto, fab_idx, node)
                .await?
                .bridged_device_basic_information()
                .node_label_read_with(endpoint, |name| name.map(|n| n.to_string()))
                .await
        {
            label = name.unwrap_or_default();
        }
        if label.is_empty() {
            label = format!("node {node:X} endpoint {endpoint}");
        }
        targets.push(Target {
            node,
            endpoint,
            cluster,
            label,
        });
    }
    Ok(targets)
}

/// Writes a file only its owner can read (the controller's key and state).
fn write_private(path: &Path, data: &[u8]) -> Result<(), Error> {
    let tmp = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    let mut file = options.open(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    Ok(())
}
