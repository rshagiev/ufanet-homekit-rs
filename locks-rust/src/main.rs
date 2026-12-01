mod announce;
mod legacy;

use futures::FutureExt;
use hap::{
    Config, HapType, MacAddress,
    accessory::{AccessoryCategory, AccessoryInformation, HapAccessory, lock::LockAccessory},
    characteristic::{
        AsyncCharacteristicCallbacks, CharacteristicCallbacks, HapCharacteristic, Perm,
    },
    server::{IpServer, Server},
    service::{
        HapService, accessory_information::AccessoryInformationService,
        protocol_information::ProtocolInformationService,
    },
};
use legacy::LegacyStorage;
use serde::{Serialize, Serializer, ser::SerializeStruct};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    env,
    fs::File,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::mpsc;

type Error = Box<dyn std::error::Error + Send + Sync>;

struct Bridge {
    id: u64,
    information: AccessoryInformationService,
    protocol: Option<ProtocolInformationService>,
}

impl HapAccessory for Bridge {
    fn get_id(&self) -> u64 {
        self.id
    }
    fn set_id(&mut self, id: u64) {
        self.id = id;
    }

    fn get_service(&self, kind: HapType) -> Option<&dyn HapService> {
        self.get_services()
            .into_iter()
            .find(|service| service.get_type() == kind)
    }

    fn get_mut_service(&mut self, kind: HapType) -> Option<&mut dyn HapService> {
        self.get_mut_services()
            .into_iter()
            .find(|service| service.get_type() == kind)
    }

    fn get_services(&self) -> Vec<&dyn HapService> {
        let mut services: Vec<&dyn HapService> = vec![&self.information];
        if let Some(protocol) = &self.protocol {
            services.push(protocol);
        }
        services
    }

    fn get_mut_services(&mut self) -> Vec<&mut dyn HapService> {
        let mut services: Vec<&mut dyn HapService> = vec![&mut self.information];
        if let Some(protocol) = &mut self.protocol {
            services.push(protocol);
        }
        services
    }
}

impl Serialize for Bridge {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("HapAccessory", 2)?;
        state.serialize_field("aid", &self.id)?;
        state.serialize_field("services", &self.get_services())?;
        state.end()
    }
}

fn entries(value: &Value) -> Result<&[Value], Error> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| "invalid HAP layout".into())
}

fn with_type<'a>(values: &'a [Value], kind: &Value) -> Result<&'a Value, Error> {
    let mut matching = values.iter().filter(|entry| entry["type"] == *kind);
    match (matching.next(), matching.next()) {
        (Some(value), None) => Ok(value),
        _ => Err(format!("missing or duplicate HAP type {kind}").into()),
    }
}

fn positive_id(value: &Value) -> Result<u64, Error> {
    value
        .as_u64()
        .filter(|id| *id > 0)
        .ok_or_else(|| "invalid HAP identifier".into())
}

fn properties(spec: &Value) -> Result<AccessoryInformation, Error> {
    let information = with_type(entries(&spec["services"])?, &json!("3E"))?;
    let values = entries(&information["characteristics"])?;
    let required = |kind| -> Result<String, Error> {
        with_type(values, &json!(kind))?["value"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| "missing accessory information".into())
    };
    Ok(AccessoryInformation {
        manufacturer: required("20")?,
        model: required("21")?,
        name: required("23")?,
        serial_number: required("30")?,
        firmware_revision: Some(required("52")?),
        ..Default::default()
    })
}

async fn set_layout(accessory: &mut dyn HapAccessory, spec: &Value) -> Result<(), Error> {
    let sources = entries(&spec["services"])?;
    let services = accessory.get_mut_services();
    if services.len() != sources.len() {
        return Err("unsupported HAP service layout".into());
    }
    let mut ids = HashSet::new();
    for service in services {
        let kind = serde_json::to_value(service.get_type())?;
        let source = with_type(sources, &kind)?;
        let iid = positive_id(&source["iid"])?;
        if !ids.insert(iid) {
            return Err("duplicate HAP instance ID".into());
        }
        service.set_id(iid);
        service.set_primary(source["primary"].as_bool().unwrap_or(false));
        service.set_hidden(source["hidden"].as_bool().unwrap_or(false));
        let expected = entries(&source["characteristics"])?;
        let chars = service.get_mut_characteristics();
        if chars.len() != expected.len() {
            return Err(format!("unsupported HAP characteristics for service {kind}").into());
        }
        for characteristic in chars {
            let kind = serde_json::to_value(characteristic.get_type())?;
            let entry = with_type(expected, &kind)?;
            let iid = positive_id(&entry["iid"])?;
            if !ids.insert(iid)
                || serde_json::to_value(characteristic.get_format())? != entry["format"]
            {
                return Err(
                    format!("invalid identifier or format for characteristic {kind}").into(),
                );
            }
            characteristic.set_id(iid);
            let perms = entries(&entry["perms"])?
                .iter()
                .map(|value| match value.as_str() {
                    Some("pr") => Ok(Perm::PairedRead),
                    Some("pw") => Ok(Perm::PairedWrite),
                    Some("ev") => Ok(Perm::Events),
                    _ => Err("unsupported characteristic permission"),
                })
                .collect::<Result<Vec<_>, _>>()?;
            characteristic.set_min_value(entry.get("minValue").cloned())?;
            characteristic.set_max_value(entry.get("maxValue").cloned())?;
            characteristic.set_step_value(entry.get("minStep").cloned())?;
            let max = entry
                .get("maxLen")
                .map(|n| -> Result<u16, Error> { Ok(positive_id(n)?.try_into()?) })
                .transpose()?;
            characteristic.set_max_len(max);
            let valid = entry
                .get("valid-values")
                .map(|values| entries(values).map(<[Value]>::to_vec))
                .transpose()?;
            characteristic.set_valid_values(valid)?;
            if perms.contains(&Perm::PairedRead) {
                characteristic.set_value(entry["value"].clone()).await?;
            }
            characteristic.set_perms(perms);
        }
    }
    Ok(())
}

fn published_identity(layout: &Value, persist: PathBuf) -> Result<(MacAddress, PathBuf), Error> {
    let user = layout["username"]
        .as_str()
        .ok_or("missing Homebridge username")?;
    let device = user.parse::<MacAddress>()?;
    if !user.starts_with("06:") || user != device.to_hex_string().to_ascii_uppercase() {
        return Err("unexpected Homebridge child bridge identity".into());
    }
    let path = persist.join(format!("AccessoryInfo.{}.json", user.replace(':', "")));
    Ok((device, path))
}

fn lock_references(layout: &Value, ids: &[u64]) -> Result<HashMap<u64, String>, Error> {
    let refs: HashMap<u64, String> = serde_json::from_value(layout["refs"].clone())?;
    if refs.len() != 2 || !ids[1..].iter().all(|id| refs.contains_key(id)) {
        return Err("Homebridge lock references and published AIDs differ".into());
    }
    let mut used = HashSet::new();
    for reference in refs.values() {
        if reference.len() != 12
            || !reference
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !used.insert(reference)
        {
            return Err("invalid or duplicate intercom reference".into());
        }
    }
    Ok(refs)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let mut args = env::args_os().skip(1);
    let usage = "usage: ufanet-locks check LAYOUT PERSIST | serve LAYOUT PERSIST LAN_IP | fixture LAYOUT PORT | lan-fixture LAYOUT PORT LAN_IP";
    let mode = args.next().ok_or(usage)?;
    let source = args.next().ok_or(usage)?;
    let argument = args.next().ok_or(usage)?;
    let is_fixture = mode == "fixture" || mode == "lan-fixture";
    let use_lan = mode == "serve" || mode == "lan-fixture";
    let host = if use_lan {
        let address = args.next().ok_or(usage)?;
        let address = address.to_str().ok_or(usage)?.parse::<Ipv4Addr>()?;
        if !address.is_private() {
            return Err("the HAP server requires a private IPv4 address".into());
        }
        address
    } else {
        Ipv4Addr::LOCALHOST
    };
    if args.next().is_some() {
        return Err(usage.into());
    }
    let layout: Value = serde_json::from_reader(File::open(source)?)?;
    let specs = entries(&layout["accessories"])?;
    let ids: Vec<_> = specs
        .iter()
        .map(|spec| positive_id(&spec["aid"]))
        .collect::<Result<_, _>>()?;
    if ids.len() != 3 || ids[0] != 1 || ids.iter().collect::<HashSet<_>>().len() != ids.len() {
        return Err("expected a bridge and two distinct locks".into());
    }

    let mut fixture_dir = None;
    let mut references = HashMap::new();
    let (port, device_id, identity_path) = if is_fixture {
        if layout["identity"]["setupID"] != "PLT1" || !layout["refs"].is_null() {
            return Err("fixture mode only accepts the synthetic identity".into());
        }
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("AccessoryInfo.fixture.json");
        serde_json::to_writer(File::create(&path)?, &layout["identity"])?;
        fixture_dir = Some(dir);
        (
            argument.to_str().ok_or(usage)?.parse::<u16>()?,
            MacAddress::new([2, 0, 0, 0, 0x91, 0x12]),
            path,
        )
    } else if mode == "check" || mode == "serve" {
        let mapping = lock_references(&layout, &ids)?;
        if mode == "serve" {
            references = mapping
                .into_iter()
                .map(|(id, reference)| (id, Arc::<str>::from(reference)))
                .collect();
        }
        let (device, path) = published_identity(&layout, argument.into())?;
        (51869, device, path)
    } else {
        return Err(usage.into());
    };
    if port < 1024 {
        return Err("expected an unprivileged fixture port".into());
    }

    let (identity, storage) = LegacyStorage::open(identity_path, ids)?;
    // The preceding Go bridge seeded a fresh HAP store and incremented the
    // Homebridge number once when it first saved the accessory graph hash.
    let configuration_number = identity.version + u64::from(mode == "serve");
    let info = properties(&specs[0])?;
    let config = Config {
        host: IpAddr::V4(host),
        port,
        name: info.name.clone(),
        device_id,
        device_ed25519_keypair: identity.keypair()?,
        configuration_number,
        category: AccessoryCategory::Bridge,
        protocol_version: "1.1".into(),
        external_mdns: true,
        ..Default::default()
    };
    let server = IpServer::new(config, storage).await?;
    let protocol = entries(&specs[0]["services"])?
        .iter()
        .any(|service| service["type"] == "A2")
        .then(|| ProtocolInformationService::new(2, 1));
    let mut bridge = Bridge {
        id: 1,
        information: info.to_service(1, 1)?,
        protocol,
    };
    set_layout(&mut bridge, &specs[0]).await?;
    server.add_accessory(bridge).await?;

    for spec in &specs[1..] {
        let info = properties(spec)?;
        if is_fixture && !info.name.starts_with("Pilot ") {
            return Err("fixture labels must start with Pilot".into());
        }
        let aid = positive_id(&spec["aid"])?;
        let mut lock = LockAccessory::new(aid, info)?;
        set_layout(&mut lock, spec).await?;
        lock.lock_mechanism
            .lock_current_state
            .set_value(json!(1))
            .await?;
        lock.lock_mechanism
            .lock_target_state
            .set_value(json!(1))
            .await?;
        if mode == "serve" {
            let first_read = std::sync::Once::new();
            lock.lock_mechanism
                .lock_current_state
                .on_read(Some(move || {
                    first_read
                        .call_once(|| eprintln!("Ufanet Rust authenticated lock read aid={aid}"));
                    Ok(None)
                }));
        }
        let (tx, mut rx) = mpsc::channel(1);
        let reference = references.get(&aid).cloned();
        lock.lock_mechanism
            .lock_target_state
            .on_update_async(Some(move |old: u8, new: u8| {
                let reference = reference.clone();
                let tx = tx.clone();
                async move {
                    if new > 1 || new == 0 {
                        let time = unix_millis();
                        eprintln!(
                            "Ufanet lock write aid={aid} at_ms={time} old={old} target={new}"
                        );
                        if new > 1 || old == 0 {
                            eprintln!("Ufanet lock rejected aid={aid} write_at_ms={time}");
                            return Err("lock state update not allowed".into());
                        }
                        if let Some(reference) = reference {
                            open_door(aid, time, &reference).await?;
                        }
                        tx.try_send(time).inspect_err(|_| {
                            eprintln!(
                                "Ufanet lock indication queue failed aid={aid} write_at_ms={time}"
                            );
                        })?;
                    }
                    Ok(())
                }
                .boxed()
            }));
        let accessory = server.add_accessory(lock).await?;
        tokio::spawn(async move {
            while let Some(time) = rx.recv().await {
                if set_state(&accessory, HapType::LockCurrentState, 0)
                    .await
                    .is_err()
                {
                    eprintln!(
                        "Ufanet lock indication failed aid={aid} write_at_ms={time} stage=unlock"
                    );
                    break;
                }
                eprintln!("Ufanet lock indication aid={aid} write_at_ms={time} current=0");
                tokio::time::sleep(Duration::from_secs(1)).await;
                if set_state(&accessory, HapType::LockCurrentState, 1)
                    .await
                    .is_err()
                    || set_state(&accessory, HapType::LockTargetState, 1)
                        .await
                        .is_err()
                {
                    eprintln!(
                        "Ufanet lock indication failed aid={aid} write_at_ms={time} stage=reset"
                    );
                    break;
                }
                eprintln!("Ufanet lock indication aid={aid} write_at_ms={time} current=1 target=1");
            }
        });
    }
    if server.config_pointer().lock().await.configuration_number != configuration_number {
        return Err("Homebridge configuration number changed during import".into());
    }
    if mode == "check" {
        println!("Ufanet Rust loaded the existing HAP identity and lock layout");
        return Ok(());
    }
    let _announcement = if use_lan {
        let config = server.config_pointer();
        let config = config.lock().await;
        Some(announce::Announcement::publish(&config, &identity.setup)?)
    } else {
        None
    };
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = server.run_handle() => result?,
        _ = tokio::signal::ctrl_c() => (),
        _ = terminate.recv() => (),
    }
    drop(fixture_dir);
    Ok(())
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

async fn open_door(aid: u64, write_at: u128, reference: &str) -> Result<(), Error> {
    let started = Instant::now();
    let mut command = tokio::process::Command::new("/ufanet/ufanet-media");
    let status = tokio::time::timeout(
        Duration::from_secs(20),
        command
            .args(["open", "/var/lib/ufanet", reference])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await;
    let outcome = match &status {
        Ok(Ok(status)) if status.success() => "acknowledged",
        Ok(Ok(_)) => "provider_exit_failed",
        Ok(Err(_)) => "provider_process_error",
        Err(_) => "timeout",
    };
    let elapsed = started.elapsed().as_millis();
    eprintln!(
        "Ufanet lock provider aid={aid} write_at_ms={write_at} elapsed_ms={elapsed} outcome={outcome}"
    );
    if !status??.success() {
        return Err("Ufanet did not acknowledge the lock command".into());
    }
    Ok(())
}

async fn set_state(
    accessory: &std::sync::Arc<futures::lock::Mutex<Box<dyn HapAccessory>>>,
    kind: HapType,
    value: u8,
) -> Result<(), Error> {
    let mut accessory = accessory.lock().await;
    let lock = accessory
        .get_mut_service(HapType::LockMechanism)
        .ok_or("missing lock service")?;
    let state = lock
        .get_mut_characteristic(kind)
        .ok_or("missing lock state")?;
    state.set_value(json!(value)).await?;
    Ok(())
}
