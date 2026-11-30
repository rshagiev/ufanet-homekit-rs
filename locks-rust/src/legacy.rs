use async_trait::async_trait;
use hap::{
    Config, Error,
    pairing::{Pairing, Permissions},
    storage::Storage,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Deserialize)]
pub struct Identity {
    #[serde(rename = "signSk")]
    signing: String,
    #[serde(rename = "signPk")]
    public: String,
    #[serde(rename = "configVersion")]
    pub version: u64,
    #[serde(rename = "setupID")]
    pub setup: String,
    #[serde(rename = "pairedClients")]
    clients: BTreeMap<String, String>,
    #[serde(rename = "pairedClientsPermission")]
    permissions: BTreeMap<String, u8>,
}

impl Identity {
    pub fn keypair(&self) -> hap::Result<ed25519_dalek::Keypair> {
        let bytes: [u8; 64] = hex::decode(&self.signing)
            .map_err(|_| Error::Storage)?
            .try_into()
            .map_err(|_| Error::Storage)?;
        let seed =
            ed25519_dalek::SecretKey::from_bytes(&bytes[..32]).map_err(|_| Error::Storage)?;
        let public = ed25519_dalek::PublicKey::from(&seed);
        if public.as_bytes() != &bytes[32..]
            || hex::decode(&self.public).map_err(|_| Error::Storage)? != public.as_bytes()
        {
            return Err(Error::Storage);
        }
        Ok(ed25519_dalek::Keypair {
            secret: seed,
            public,
        })
    }

    fn validate(&self) -> hap::Result<()> {
        self.keypair()?;
        if self.version == 0
            || self.version >= 65535
            || self.setup.len() != 4
            || !self.setup.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            return Err(Error::Storage);
        }
        self.pairings()?;
        Ok(())
    }

    fn pairings(&self) -> hap::Result<HashMap<Uuid, (String, Pairing)>> {
        if self.clients.len() != self.permissions.len() {
            return Err(Error::Storage);
        }
        let mut entries = HashMap::new();
        let mut has_admin = false;
        for (name, value) in &self.clients {
            let id = Uuid::parse_str(name).map_err(|_| Error::Storage)?;
            let public = hex::decode(value)
                .map_err(|_| Error::Storage)?
                .try_into()
                .map_err(|_| Error::Storage)?;
            let permission =
                Permissions::from_byte(*self.permissions.get(name).ok_or(Error::Storage)?)?;
            has_admin |= permission == Permissions::Admin;
            if entries
                .insert(id, (name.to_owned(), Pairing::new(id, permission, public)))
                .is_some()
            {
                return Err(Error::Storage);
            }
        }
        if !has_admin {
            return Err(Error::Storage);
        }
        Ok(entries)
    }
}

/// Carries HAP's volatile cache in memory. Pairings remain in the existing Homebridge file.
pub struct LegacyStorage {
    identity_path: PathBuf,
    aid_cache: Vec<u64>,
    config: Option<Vec<u8>>,
    bytes: HashMap<String, Vec<u8>>,
}

impl LegacyStorage {
    pub fn open(path: PathBuf, aid_cache: Vec<u64>) -> hap::Result<(Identity, Self)> {
        let (_, identity) = read_identity(&path)?;
        identity.validate()?;
        let store = Self {
            identity_path: path,
            aid_cache,
            config: None,
            bytes: HashMap::new(),
        };
        Ok((identity, store))
    }

    fn update_pairing(&self, id: &Uuid, pairing: Option<&Pairing>) -> hap::Result<()> {
        let (mut value, mut identity) = read_identity(&self.identity_path)?;
        let existing = identity.pairings()?;
        let name = existing
            .get(id)
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| id.to_hyphenated().to_string());
        if let Some(pairing) = pairing {
            identity
                .clients
                .insert(name.clone(), hex::encode(pairing.public_key));
            identity
                .permissions
                .insert(name, pairing.permissions.as_byte());
        } else if identity.clients.remove(&name).is_some() {
            identity.permissions.remove(&name);
        } else {
            return Ok(());
        }
        // Validate the resulting set before replacing the live file, including the last admin.
        identity.pairings()?;
        let object = value.as_object_mut().ok_or(Error::Storage)?;
        object.insert(
            "pairedClients".into(),
            serde_json::to_value(&identity.clients)?,
        );
        object.insert(
            "pairedClientsPermission".into(),
            serde_json::to_value(&identity.permissions)?,
        );

        let parent = self.identity_path.parent().ok_or(Error::Storage)?;
        let mut pending = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut pending, &value)?;
        pending.flush()?;
        pending.as_file().sync_all()?;
        pending
            .persist(&self.identity_path)
            .map_err(|error| Error::Io(error.error))?;
        Ok(())
    }
}

fn read_identity(path: &Path) -> hap::Result<(Value, Identity)> {
    let raw: Value = serde_json::from_reader(File::open(path)?).map_err(|_| Error::Storage)?;
    let identity = serde_json::from_value(raw.clone()).map_err(|_| Error::Storage)?;
    Ok((raw, identity))
}

#[async_trait]
impl Storage for LegacyStorage {
    async fn load_config(&self) -> hap::Result<Config> {
        Ok(serde_json::from_slice(
            self.config.as_ref().ok_or(Error::Storage)?,
        )?)
    }

    async fn save_config(&mut self, config: &Config) -> hap::Result<()> {
        self.config = Some(serde_json::to_vec(config)?);
        Ok(())
    }

    async fn delete_config(&mut self) -> hap::Result<()> {
        self.config = None;
        Ok(())
    }

    async fn load_aid_cache(&self) -> hap::Result<Vec<u64>> {
        Ok(self.aid_cache.clone())
    }

    async fn save_aid_cache(&mut self, aid_cache: &[u64]) -> hap::Result<()> {
        self.aid_cache = aid_cache.to_vec();
        Ok(())
    }

    async fn delete_aid_cache(&mut self) -> hap::Result<()> {
        self.aid_cache.clear();
        Ok(())
    }

    async fn load_pairing(&self, id: &Uuid) -> hap::Result<Pairing> {
        let (_, identity) = read_identity(&self.identity_path)?;
        identity
            .pairings()?
            .remove(id)
            .map(|(_, pairing)| pairing)
            .ok_or(Error::Storage)
    }

    async fn save_pairing(&mut self, pairing: &Pairing) -> hap::Result<()> {
        self.update_pairing(&pairing.id, Some(pairing))
    }

    async fn delete_pairing(&mut self, id: &Uuid) -> hap::Result<()> {
        self.update_pairing(id, None)
    }

    async fn list_pairings(&self) -> hap::Result<Vec<Pairing>> {
        let (_, identity) = read_identity(&self.identity_path)?;
        Ok(identity
            .pairings()?
            .into_values()
            .map(|(_, pairing)| pairing)
            .collect())
    }

    async fn count_pairings(&self) -> hap::Result<usize> {
        Ok(self.list_pairings().await?.len())
    }

    async fn load_bytes(&self, key: &str) -> hap::Result<Vec<u8>> {
        self.bytes.get(key).cloned().ok_or(Error::Storage)
    }

    async fn save_bytes(&mut self, key: &str, value: &[u8]) -> hap::Result<()> {
        self.bytes.insert(key.into(), value.into());
        Ok(())
    }

    async fn delete_bytes(&mut self, key: &str) -> hap::Result<()> {
        self.bytes.remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn store_file(path: &Path) -> Value {
        let seed = ed25519_dalek::SecretKey::from_bytes(&[7u8; 32]).unwrap();
        let public = ed25519_dalek::PublicKey::from(&seed);
        let keypair = ed25519_dalek::Keypair {
            secret: seed,
            public,
        };
        let value = json!({
            "signSk": hex::encode(keypair.to_bytes()),
            "signPk": hex::encode(public.to_bytes()),
            "configVersion": 19,
            "setupID": "TEST",
            "pairedClients": {"A1234567-1234-1234-1234-123456789012": hex::encode([2; 32])},
            "pairedClientsPermission": {"A1234567-1234-1234-1234-123456789012": 1},
            "unrecognized": {"kept": true}
        });
        serde_json::to_writer(File::create(path).unwrap(), &value).unwrap();
        value
    }

    #[tokio::test]
    async fn preserves_homebridge_fields_and_legacy_controller_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AccessoryInfo.test.json");
        let initial = store_file(&path);
        let (_, mut store) = LegacyStorage::open(path.clone(), vec![1, 2, 4]).unwrap();
        assert_eq!(store.load_aid_cache().await.unwrap(), [1, 2, 4]);
        let id = Uuid::parse_str("a1234567-1234-1234-1234-123456789012").unwrap();
        assert_eq!(
            store.load_pairing(&id).await.unwrap().permissions,
            Permissions::Admin
        );
        assert!(store.delete_pairing(&id).await.is_err());
        assert!(
            store
                .save_pairing(&Pairing::new(id, Permissions::User, [9; 32]))
                .await
                .is_err()
        );
        let forbidden: Value = serde_json::from_reader(File::open(&path).unwrap()).unwrap();
        assert_eq!(initial, forbidden);

        let member = Uuid::new_v4();
        store
            .save_pairing(&Pairing::new(member, Permissions::User, [5; 32]))
            .await
            .unwrap();
        let changed: Value = serde_json::from_reader(File::open(&path).unwrap()).unwrap();
        assert!(changed["pairedClients"]["A1234567-1234-1234-1234-123456789012"].is_string());
        assert_eq!(
            changed["pairedClients"][member.to_string()],
            hex::encode([5; 32])
        );
        assert_eq!(changed["unrecognized"], initial["unrecognized"]);
        assert_eq!(changed["signSk"], initial["signSk"]);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        store.delete_pairing(&member).await.unwrap();
        let restored: Value = serde_json::from_reader(File::open(&path).unwrap()).unwrap();
        assert_eq!(initial, restored);
    }

    #[test]
    fn rejects_mismatched_signing_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AccessoryInfo.test.json");
        let mut identity = store_file(&path);
        identity["signPk"] = json!(hex::encode([0; 32]));
        serde_json::to_writer(File::create(&path).unwrap(), &identity).unwrap();
        assert!(LegacyStorage::open(path, vec![1, 2, 3]).is_err());
    }
}
