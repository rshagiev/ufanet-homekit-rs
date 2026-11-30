use crate::Error;
use hap::{
    HapType,
    accessory::HapAccessory,
    characteristic::{Characteristic, Format, HapCharacteristic, Perm, Unit},
    service::HapService,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

#[derive(Deserialize)]
pub struct AccessorySpec {
    pub aid: u64,
    pub services: Vec<ServiceSpec>,
}

#[derive(Deserialize)]
pub struct ServiceSpec {
    pub iid: u64,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    primary: bool,
    #[serde(default)]
    linked: Vec<u64>,
    characteristics: Vec<CharacteristicSpec>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CharacteristicSpec {
    iid: u64,
    #[serde(rename = "type")]
    kind: String,
    format: Format,
    perms: Vec<String>,
    description: Option<String>,
    #[serde(default)]
    value: Value,
    unit: Option<String>,
    min_value: Option<Value>,
    max_value: Option<Value>,
    min_step: Option<Value>,
    max_len: Option<u16>,
    max_data_len: Option<u32>,
    #[serde(rename = "valid-values")]
    valid_values: Option<Vec<Value>>,
    #[serde(rename = "valid-values-range")]
    valid_values_range: Option<[Value; 2]>,
}

impl AccessorySpec {
    pub fn build<R>(
        self,
        role: Option<R>,
        subtypes: &mut BTreeMap<String, String>,
    ) -> Result<Accessory<R>, Error> {
        let service_ids: HashSet<_> = self.services.iter().map(|service| service.iid).collect();
        let mut all_ids = HashSet::new();
        let mut services = Vec::new();
        for service in self.services {
            if service.iid == 0
                || !all_ids.insert(service.iid)
                || service
                    .linked
                    .iter()
                    .any(|iid| !service_ids.contains(iid) || *iid == service.iid)
            {
                return Err("invalid bridge service ID or link".into());
            }
            let subtype = subtypes.remove(&format!("{}.{}", self.aid, service.iid));
            let mut characteristics = Vec::new();
            for characteristic in service.characteristics {
                if characteristic.iid == 0 || !all_ids.insert(characteristic.iid) {
                    return Err("invalid bridge characteristic ID".into());
                }
                characteristics.push(characteristic.build(self.aid)?);
            }
            services.push(Service {
                iid: service.iid,
                kind: service.kind.parse()?,
                hidden: service.hidden,
                primary: service.primary,
                linked: service.linked,
                subtype,
                characteristics,
            });
        }
        Ok(Accessory {
            aid: self.aid,
            services,
            role,
        })
    }
}

impl CharacteristicSpec {
    fn build(self, aid: u64) -> Result<Characteristic<Value>, Error> {
        let perms = self
            .perms
            .iter()
            .map(|permission| match permission.as_str() {
                "pr" => Ok(Perm::PairedRead),
                "pw" => Ok(Perm::PairedWrite),
                "ev" => Ok(Perm::Events),
                _ => Err("unsupported bridge characteristic permission"),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let unit = match self.unit.as_deref() {
            None => None,
            Some("celsius") => Some(Unit::Celsius),
            Some("percentage") => Some(Unit::Percentage),
            Some("micrograms/m^3") => Some(Unit::MicrogramsPerCubicMeter),
            Some(_) => return Err("unsupported bridge unit".into()),
        };
        Ok(Characteristic::new(
            self.iid,
            aid,
            self.kind.parse()?,
            self.format,
            perms,
            self.description,
            None,
            self.value,
            unit,
            self.max_value,
            self.min_value,
            self.min_step,
            self.max_len,
            self.max_data_len,
            self.valid_values,
            self.valid_values_range,
            None,
            None,
        ))
    }
}

#[derive(Serialize)]
pub struct Accessory<R> {
    pub aid: u64,
    pub services: Vec<Service>,
    #[serde(skip)]
    pub role: Option<R>,
}

#[derive(Serialize)]
pub struct Service {
    pub iid: u64,
    #[serde(rename = "type")]
    pub kind: HapType,
    #[serde(skip_serializing_if = "is_false")]
    hidden: bool,
    #[serde(skip_serializing_if = "is_false")]
    primary: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    linked: Vec<u64>,
    #[serde(skip)]
    pub subtype: Option<String>,
    pub characteristics: Vec<Characteristic<Value>>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl<R: Send + Sync> HapAccessory for Accessory<R> {
    fn get_id(&self) -> u64 {
        self.aid
    }
    fn set_id(&mut self, id: u64) {
        self.aid = id;
    }
    fn get_service(&self, kind: HapType) -> Option<&dyn HapService> {
        self.services
            .iter()
            .find(|service| service.kind == kind)
            .map(|service| service as &dyn HapService)
    }
    fn get_mut_service(&mut self, kind: HapType) -> Option<&mut dyn HapService> {
        self.services
            .iter_mut()
            .find(|service| service.kind == kind)
            .map(|service| service as &mut dyn HapService)
    }
    fn get_services(&self) -> Vec<&dyn HapService> {
        self.services
            .iter()
            .map(|service| service as &dyn HapService)
            .collect()
    }
    fn get_mut_services(&mut self) -> Vec<&mut dyn HapService> {
        self.services
            .iter_mut()
            .map(|service| service as &mut dyn HapService)
            .collect()
    }
}

impl HapService for Service {
    fn get_id(&self) -> u64 {
        self.iid
    }
    fn set_id(&mut self, id: u64) {
        self.iid = id;
    }
    fn get_type(&self) -> HapType {
        self.kind
    }
    fn set_type(&mut self, kind: HapType) {
        self.kind = kind;
    }
    fn get_hidden(&self) -> bool {
        self.hidden
    }
    fn set_hidden(&mut self, value: bool) {
        self.hidden = value;
    }
    fn get_primary(&self) -> bool {
        self.primary
    }
    fn set_primary(&mut self, value: bool) {
        self.primary = value;
    }
    fn get_linked_services(&self) -> Vec<u64> {
        self.linked.clone()
    }
    fn set_linked_services(&mut self, ids: Vec<u64>) {
        self.linked = ids;
    }
    fn get_characteristic(&self, kind: HapType) -> Option<&dyn HapCharacteristic> {
        self.characteristics
            .iter()
            .find(|characteristic| characteristic.get_type() == kind)
            .map(|characteristic| characteristic as &dyn HapCharacteristic)
    }
    fn get_mut_characteristic(&mut self, kind: HapType) -> Option<&mut dyn HapCharacteristic> {
        self.characteristics
            .iter_mut()
            .find(|characteristic| characteristic.get_type() == kind)
            .map(|characteristic| characteristic as &mut dyn HapCharacteristic)
    }
    fn get_characteristics(&self) -> Vec<&dyn HapCharacteristic> {
        self.characteristics
            .iter()
            .map(|characteristic| characteristic as &dyn HapCharacteristic)
            .collect()
    }
    fn get_mut_characteristics(&mut self) -> Vec<&mut dyn HapCharacteristic> {
        self.characteristics
            .iter_mut()
            .map(|characteristic| characteristic as &mut dyn HapCharacteristic)
            .collect()
    }
}
