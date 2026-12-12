//! Encrypted server backup wire format (`packages/shared/src/backup-crypto.mts`).
//!
//! Layout: `EAWHUBENC1\0` (11 B) || `salt` (16 B) || `iv` (12 B) || `tag` (16 B) || `ciphertext`.
//! Key derivation: `scrypt(passphrase, salt, N=32768, r=8, p=1, dk_len=32)`.
//! Cipher: `AES-256-GCM` with `AAD = b"EAWHUBENC1\0"`.

use aes_gcm::aead::AeadInPlace;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, Tag};
use scrypt::Params;
use zeroize::Zeroizing;

pub const BACKUP_MAGIC: &[u8; 11] = b"EAWHUBENC1\0";
const SALT_BYTES: usize = 16;
const IV_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
const HEADER_BYTES: usize = BACKUP_MAGIC.len() + SALT_BYTES + IV_BYTES + TAG_BYTES;
const SCRYPT_LOG_N: u8 = 15; // N = 32768
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;

pub fn is_encrypted_backup(data: &[u8]) -> bool {
    data.len() >= BACKUP_MAGIC.len() && &data[..BACKUP_MAGIC.len()] == BACKUP_MAGIC
}

fn derive_key(passphrase: &str, salt: &[u8; SALT_BYTES]) -> Result<Zeroizing<[u8; 32]>, String> {
    if passphrase.encode_utf16().count() < 12 {
        return Err("Backup passphrase must contain at least 12 characters".into());
    }
    let params = Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P, 32)
        .map_err(|err| format!("Invalid scrypt parameters: {err}"))?;
    let mut key = Zeroizing::new([0u8; 32]);
    scrypt::scrypt(passphrase.as_bytes(), salt, &params, key.as_mut())
        .map_err(|err| format!("Key derivation failed: {err}"))?;
    Ok(key)
}

pub fn encrypt_backup_with_nonces(
    plaintext: &[u8],
    passphrase: &str,
    salt: [u8; SALT_BYTES],
    iv: [u8; IV_BYTES],
) -> Result<Vec<u8>, String> {
    let key = derive_key(passphrase, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(key.as_ref())
        .map_err(|err| format!("Could not initialize AES-256-GCM: {err}"))?;
    let mut ciphertext = plaintext.to_vec();
    let tag = cipher
        .encrypt_in_place_detached(Nonce::from_slice(&iv), BACKUP_MAGIC, &mut ciphertext)
        .map_err(|err| format!("Backup encryption failed: {err}"))?;

    let mut out = Vec::with_capacity(HEADER_BYTES + ciphertext.len());
    out.extend_from_slice(BACKUP_MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&iv);
    out.extend_from_slice(tag.as_slice());
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

pub fn encrypt_backup(plaintext: &[u8], passphrase: &str) -> Result<Vec<u8>, String> {
    let mut salt = [0u8; SALT_BYTES];
    let mut iv = [0u8; IV_BYTES];
    getrandom::fill(&mut salt).map_err(|err| format!("Random salt generation failed: {err}"))?;
    getrandom::fill(&mut iv).map_err(|err| format!("Random IV generation failed: {err}"))?;
    encrypt_backup_with_nonces(plaintext, passphrase, salt, iv)
}

pub fn decrypt_backup(data: &[u8], passphrase: &str) -> Result<Vec<u8>, String> {
    if !is_encrypted_backup(data) {
        return Ok(data.to_vec());
    }
    if data.len() <= HEADER_BYTES {
        return Err("Encrypted backup is truncated".into());
    }
    let mut offset = BACKUP_MAGIC.len();
    let salt: [u8; SALT_BYTES] = data[offset..offset + SALT_BYTES]
        .try_into()
        .map_err(|_| "Encrypted backup salt is truncated")?;
    offset += SALT_BYTES;
    let iv = &data[offset..offset + IV_BYTES];
    offset += IV_BYTES;
    let tag = &data[offset..offset + TAG_BYTES];
    offset += TAG_BYTES;
    let mut plaintext = data[offset..].to_vec();

    let key = derive_key(passphrase, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(key.as_ref())
        .map_err(|err| format!("Could not initialize AES-256-GCM: {err}"))?;
    cipher
        .decrypt_in_place_detached(
            Nonce::from_slice(iv),
            BACKUP_MAGIC,
            &mut plaintext,
            Tag::from_slice(tag),
        )
        .map_err(|_| "Backup passphrase is incorrect or the backup is damaged".to_owned())?;
    Ok(plaintext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_encrypt_and_decrypt() {
        let payload =
            b"offline backup fixture with utf8: \xd0\xbf\xd1\x80\xd0\xb8\xd0\xb2\xd0\xb5\xd1\x82";
        let encrypted = encrypt_backup(payload, "correct horse battery staple").unwrap();
        assert!(is_encrypted_backup(&encrypted));
        assert_eq!(encrypted.len(), HEADER_BYTES + payload.len());
        let decrypted = decrypt_backup(&encrypted, "correct horse battery staple").unwrap();
        assert_eq!(decrypted, payload);
    }

    #[test]
    fn rejects_short_passphrase_wrong_passphrase_and_tampering() {
        assert!(encrypt_backup(b"abc", "too short").is_err());

        let mut encrypted =
            encrypt_backup(b"secret payload", "correct horse battery staple").unwrap();
        assert!(decrypt_backup(&encrypted, "wrong horse battery staple").is_err());

        let last = encrypted.len() - 1;
        encrypted[last] ^= 0x01;
        assert!(decrypt_backup(&encrypted, "correct horse battery staple").is_err());
    }

    #[test]
    fn rejects_truncated_and_passes_plaintext_through() {
        assert_eq!(decrypt_backup(b"plain", "short").unwrap(), b"plain");
        let truncated = [
            BACKUP_MAGIC.as_slice(),
            &[0u8; SALT_BYTES + IV_BYTES + TAG_BYTES],
        ]
        .concat();
        assert!(decrypt_backup(&truncated, "correct horse battery staple").is_err());
    }
}
