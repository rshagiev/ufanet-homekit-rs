use crate::Error;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hap::Config;
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
use sha2::{Digest, Sha512};
use std::time::Duration;

pub struct Announcement {
    daemon: ServiceDaemon,
    full_name: String,
}

impl Announcement {
    #[allow(dead_code)]
    pub fn publish(config: &Config, setup_id: &str) -> Result<Self, Error> {
        let service = Self::service(config, setup_id)?;
        Self::register(config, service)
    }

    #[allow(dead_code)]
    pub fn publish_as(
        config: &Config,
        setup_id: &str,
        instance: &str,
        host: &str,
    ) -> Result<Self, Error> {
        let service = Self::service_as(config, setup_id, instance, host)?;
        Self::register(config, service)
    }

    fn register(config: &Config, mut service: ServiceInfo) -> Result<Self, Error> {
        let daemon = ServiceDaemon::new()?;
        daemon.disable_interface(IfKind::All)?;
        daemon.enable_interface(IfKind::Addr(config.host))?;
        service.set_interfaces(vec![IfKind::Addr(config.host)]);
        let full_name = service.get_fullname().to_owned();
        daemon.register(service)?;
        Ok(Self { daemon, full_name })
    }

    fn service(config: &Config, setup_id: &str) -> Result<ServiceInfo, Error> {
        let id = config.device_id.to_hex_string().to_ascii_uppercase();
        let unique_host = format!("{}.local.", id.replace(':', ""));
        let instance = config.name.replace(' ', "_");
        Self::service_as(config, setup_id, &instance, &unique_host)
    }

    fn service_as(
        config: &Config,
        setup_id: &str,
        instance: &str,
        host: &str,
    ) -> Result<ServiceInfo, Error> {
        let id = config.device_id.to_hex_string().to_ascii_uppercase();
        let hash = Sha512::digest(format!("{setup_id}{id}").as_bytes());
        let properties = [
            ("c#", config.configuration_number.to_string()),
            ("ff", "0".into()),
            ("id", id),
            ("md", config.name.clone()),
            ("pv", config.protocol_version.clone()),
            ("s#", "1".into()),
            ("sf", "0".into()),
            ("ci", (config.category as u8).to_string()),
            ("sh", STANDARD.encode(&hash[..4])),
        ];
        Ok(ServiceInfo::new(
            "_hap._tcp.local.",
            instance,
            host,
            config.host,
            config.port,
            properties.as_slice(),
        )?)
    }
}

impl Drop for Announcement {
    fn drop(&mut self) {
        if let Ok(result) = self.daemon.unregister(&self.full_name) {
            let _ = result.recv_timeout(Duration::from_millis(500));
        }
        let _ = self.daemon.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hap::{MacAddress, accessory::AccessoryCategory};

    #[test]
    fn advertises_the_existing_hap_identity_and_only_the_bound_address() {
        let config = Config {
            host: "192.168.1.1".parse().unwrap(),
            port: 51869,
            name: "Pilot Ufanet locks".into(),
            device_id: MacAddress::new([6, 42, 0, 1, 2, 3]),
            configuration_number: 11,
            protocol_version: "1.1".into(),
            category: AccessoryCategory::Bridge,
            ..Default::default()
        };
        let service = Announcement::service(&config, "PLT1").unwrap();
        assert_eq!(service.get_port(), 51869);
        assert_eq!(
            service.get_fullname(),
            "Pilot_Ufanet_locks._hap._tcp.local."
        );
        assert_eq!(service.get_hostname(), "062A00010203.local.");
        assert_eq!(service.get_addresses().len(), 1);
        assert_eq!(
            service.get_property_val_str("id"),
            Some("06:2A:00:01:02:03")
        );
        assert_eq!(service.get_property_val_str("c#"), Some("11"));
        assert_eq!(service.get_property_val_str("sf"), Some("0"));
        assert_eq!(service.get_property_val_str("sh"), Some("G4XGYA=="));
    }
}
