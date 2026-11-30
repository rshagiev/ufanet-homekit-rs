use aes_gcm::{Aes128Gcm, KeyInit, Nonce, aead::Aead};
use base64::{
    Engine,
    alphabet::URL_SAFE,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use hkdf::Hkdf;
use p256::{PublicKey, SecretKey, ecdh::diffie_hellman, elliptic_curve::sec1::ToEncodedPoint};
use sha2::Sha256;

use crate::{Error, mcs::Push};

pub const BASE64: GeneralPurpose = GeneralPurpose::new(
    &URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

const TAG_BYTES: usize = 16;
const RECORD_BYTES: usize = 4096;

pub struct Keys {
    pub private: SecretKey,
    pub auth_secret: [u8; 16],
}

fn parameter<'a>(header: &'a str, key: &str) -> Option<&'a str> {
    header
        .split([';', ','])
        .filter_map(|part| part.split_once('='))
        .find_map(|(name, value)| {
            name.trim()
                .eq_ignore_ascii_case(key)
                .then_some(value.trim().trim_matches('"'))
        })
}

impl Keys {
    pub fn decrypt_push(&self, push: &Push) -> Result<Vec<u8>, Error> {
        let dh = push
            .header("crypto-key")
            .and_then(|value| parameter(value, "dh"))
            .ok_or("missing push sender key")?;
        let encryption = push
            .header("encryption")
            .ok_or("missing push encryption parameters")?;
        let salt = parameter(encryption, "salt").ok_or("missing push salt")?;
        let record_size = match parameter(encryption, "rs") {
            Some(value) => value.parse::<usize>()?,
            None => RECORD_BYTES,
        };
        let body = push.payload.as_deref().ok_or("missing push payload")?;
        self.decrypt(
            &BASE64.decode(dh)?,
            &BASE64.decode(salt)?,
            record_size,
            body,
        )
    }

    // Legacy aesgcm uses P-256 context and a two-byte padding length.
    fn decrypt(
        &self,
        sender: &[u8],
        salt: &[u8],
        record_size: usize,
        body: &[u8],
    ) -> Result<Vec<u8>, Error> {
        if salt.len() != 16 || sender.len() != 65 || !(3..=65_536).contains(&record_size) {
            return Err("invalid legacy ECE parameters".into());
        }
        let chunk_size = record_size + TAG_BYTES;
        if body.len() < TAG_BYTES + 2 || body.len() % chunk_size == 0 {
            return Err("truncated legacy ECE ciphertext".into());
        }

        let public = PublicKey::from_sec1_bytes(sender)?;
        let shared = diffie_hellman(self.private.to_nonzero_scalar(), public.as_affine());
        let mut secret = [0; 32];
        Hkdf::<Sha256>::new(Some(&self.auth_secret), shared.raw_secret_bytes())
            .expand(b"Content-Encoding: auth\0", &mut secret)
            .map_err(|_| "invalid ECE key derivation")?;
        let key_derivation = Hkdf::<Sha256>::new(Some(salt), &secret);

        let receiver = self.private.public_key().to_encoded_point(false);
        let mut context = b"P-256\0".to_vec();
        for key in [receiver.as_bytes(), sender] {
            context.extend_from_slice(&65u16.to_be_bytes());
            context.extend_from_slice(key);
        }
        let mut key = [0; 16];
        let mut iv = [0; 12];
        for (label, output) in [
            (&b"Content-Encoding: aesgcm\0"[..], &mut key[..]),
            (&b"Content-Encoding: nonce\0"[..], &mut iv[..]),
        ] {
            let mut info = Vec::from(label);
            info.extend_from_slice(&context);
            key_derivation
                .expand(&info, output)
                .map_err(|_| "invalid ECE key derivation")?;
        }

        let cipher = Aes128Gcm::new_from_slice(&key).expect("16-byte AES key");
        let mut plaintext = Vec::with_capacity(body.len());
        for (counter, record) in body.chunks(chunk_size).enumerate() {
            let mut nonce = iv;
            for (byte, counter_byte) in nonce[4..].iter_mut().zip((counter as u64).to_be_bytes()) {
                *byte ^= counter_byte;
            }
            let decrypted = cipher
                .decrypt(&Nonce::from(nonce), record)
                .map_err(|_| "cannot authenticate push payload")?;
            let padding = decrypted
                .first_chunk::<2>()
                .map(|size| usize::from(u16::from_be_bytes(*size)))
                .ok_or("missing ECE padding size")?;
            if decrypted
                .get(2..2 + padding)
                .is_none_or(|bytes| bytes.iter().any(|byte| *byte != 0))
            {
                return Err("invalid ECE padding".into());
            }
            plaintext.extend_from_slice(&decrypted[2 + padding..]);
        }
        Ok(plaintext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrypts_external_legacy_fixture_and_rejects_modified_ciphertext() {
        // Generated with web-push-libs/encrypted-content-encoding at bf0906c.
        let keys = Keys {
            private: SecretKey::from_slice(&[1; 32]).unwrap(),
            auth_secret: [0xa5; 16],
        };
        let mut data = BASE64
            .decode(concat!(
                "nTMD6NGUseCDE9HOUV64TR4zp7k99gKB4EyaWRtWOzC9P_Zv7xxU4kmRh-eDlgt",
                "fx61xgm35TBeJTLmEh7D6y5lFone4Am4xEpFYVZ8hlBlYdj5GJp5S3dY",
            ))
            .unwrap();
        let headers = [
            (
                "crypto-key",
                concat!(
                    "p256ecdsa=fixture; dh=BFUPRxAD89-Xw99QaseX9nIfsaH7e49vg9IkSYplyI4kE2",
                    "CT1wEuUJpzcVy9CwCjzA_0tcAbP_oZarH7MnA2uOY",
                ),
            ),
            ("encryption", "rs=32, salt=WlpaWlpaWlpaWlpaWlpaWg=="),
        ];
        let packet = Push::fixture("external", &headers, data.clone());
        assert_eq!(
            keys.decrypt_push(&packet).unwrap(),
            b"Ufanet test push crosses multiple legacy ECE records."
        );
        data[0] ^= 1;
        assert!(
            keys.decrypt_push(&Push::fixture("external", &headers, data))
                .is_err()
        );
    }
}
