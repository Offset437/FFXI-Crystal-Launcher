//! OS-protected Credential Vault (Windows DPAPI / Linux Secret Service) + optional RFC 6238 TOTP.
//!
//! Credentials are NEVER written to plaintext `crystal.toml`.
//! - On Windows, `vault.bin` is sealed with `CryptProtectData` (current-user DPAPI master key).
//! - On Linux, secrets are stored in the desktop keyring (`org.freedesktop.secrets` via `secret-tool`)
//!   with only a 24-byte `CRV2KEY1` reference marker on disk (`0600`), automatically migrating any
//!   legacy `CRV2VLT1` file atomically.

use crate::util::{hex_nibble, unix_now_secs, zeroize_bytes, zeroize_string, Sha1};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum VaultError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Keyring(String),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("OS encryption error: {0}")]
    Crypto(String),
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountCredentials {
    #[serde(default)]
    pub se_id: String,
    #[serde(default)]
    pub se_password: String,
    #[serde(default)]
    pub pol_password: String,
    #[serde(default)]
    pub lsb_username: String,
    #[serde(default)]
    pub lsb_password: String,
    /// Retail only. Never use this key to authenticate a private-server login.
    #[serde(default, rename = "retail_totp_secret", skip_serializing_if = "Option::is_none")]
    pub totp_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsb_totp_secret: Option<String>,
    /// An older shared key with an unknown target. Retained for migration, never used to sign in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_totp_secret: Option<String>,
}

impl std::fmt::Debug for AccountCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccountCredentials([redacted])")
    }
}

impl Drop for AccountCredentials {
    fn drop(&mut self) {
        zeroize_string(&mut self.se_id);
        zeroize_string(&mut self.se_password);
        zeroize_string(&mut self.pol_password);
        zeroize_string(&mut self.lsb_username);
        zeroize_string(&mut self.lsb_password);
        clear_key(&mut self.totp_secret);
        clear_key(&mut self.lsb_totp_secret);
        clear_key(&mut self.legacy_totp_secret);
    }
}

fn clear_key(key: &mut Option<String>) {
    if let Some(mut value) = key.take() {
        zeroize_string(&mut value);
    }
}

/// Field presence only. A draft may be showing a different target than the saved profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CredentialStatus {
    pub se_id: bool,
    pub se_password: bool,
    pub pol_password: bool,
    pub lsb_username: bool,
    pub lsb_password: bool,
    pub totp: bool,
    pub lsb_totp: bool,
    pub legacy_totp: bool,
    pub pending: bool,
    /// This session has edits but no saved copy to compare them to.
    pub discard_only: bool,
}

impl CredentialStatus {
    pub fn has_login(self, private: bool) -> bool {
        if private {
            self.lsb_username && self.lsb_password
        } else {
            self.se_password || self.pol_password
        }
    }

    pub fn has_totp(self, private: bool) -> bool {
        if private { self.lsb_totp } else { self.totp }
    }
}

impl AccountCredentials {
    pub(crate) fn same_login(&self, other: &Self, private: bool) -> bool {
        if private {
            self.lsb_username == other.lsb_username
                && self.lsb_password == other.lsb_password
                && self.lsb_totp_secret == other.lsb_totp_secret
        } else {
            self.se_id == other.se_id
                && self.se_password == other.se_password
                && self.pol_password == other.pol_password
                && self.totp_secret == other.totp_secret
        }
    }

    pub(crate) fn private_otp(&self, unix_secs: u64) -> Option<String> {
        generate_totp(self.lsb_totp_secret.as_deref()?, unix_secs)
    }

    fn status(&self) -> CredentialStatus {
        let present = |key: &Option<String>| key.as_ref().is_some_and(|k| !k.trim().is_empty());
        CredentialStatus {
            se_id: !self.se_id.trim().is_empty(),
            se_password: !self.se_password.is_empty(),
            pol_password: !self.pol_password.is_empty(),
            lsb_username: !self.lsb_username.trim().is_empty(),
            lsb_password: !self.lsb_password.trim().is_empty(),
            totp: present(&self.totp_secret),
            lsb_totp: present(&self.lsb_totp_secret),
            legacy_totp: present(&self.legacy_totp_secret),
            pending: false,
            discard_only: false,
        }
    }

    fn clear_login(&mut self, private: bool) {
        if private {
            zeroize_string(&mut self.lsb_username);
            zeroize_string(&mut self.lsb_password);
            clear_key(&mut self.lsb_totp_secret);
        } else {
            zeroize_string(&mut self.se_id);
            zeroize_string(&mut self.se_password);
            zeroize_string(&mut self.pol_password);
            clear_key(&mut self.totp_secret);
        }
    }
}

fn read_entries<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, AccountCredentials>, D::Error> {
    // The old shared field is eligible for migration once. An unassigned key already
    // saved by this version must stay inactive when the player changes other fields.
    #[derive(Deserialize)]
    struct StoredLogin {
        #[serde(default)]
        totp_secret: Option<String>,
        #[serde(flatten)]
        credentials: AccountCredentials,
    }

    let entries = BTreeMap::<String, StoredLogin>::deserialize(deserializer)?;
    Ok(entries.into_iter().map(|(id, mut entry)| {
        let creds = &mut entry.credentials;
        if entry.totp_secret.is_some() && creds.legacy_totp_secret.is_none() {
            let fields = creds.status();
            if creds.totp_secret.is_none() && creds.lsb_totp_secret.is_none()
                && !fields.lsb_username && !fields.lsb_password && fields.has_login(false)
            {
                creds.totp_secret = entry.totp_secret.take();
            } else {
                creds.legacy_totp_secret = entry.totp_secret.take();
            }
        }
        clear_key(&mut entry.totp_secret);
        (id, entry.credentials)
    }).collect())
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct CredentialVault {
    // Older launchers would silently drop the separate authenticator keys on save.
    // They require "entries", so they must see a newer vault as unavailable.
    #[serde(rename = "entries_v2", alias = "entries", deserialize_with = "read_entries")]
    entries: BTreeMap<String, AccountCredentials>,
    /// Ephemeral in-memory credentials used when the user chooses session-only storage or while
    /// the desktop keyring is locked (never persisted to disk).
    #[serde(skip)]
    temporary: BTreeMap<String, AccountCredentials>,
    /// Non-fatal OS keyring lock/availability message surfaced in the UI.
    #[serde(skip)]
    pub access_error: Option<String>,
    #[cfg(target_os = "linux")]
    #[serde(skip)]
    reference: std::cell::Cell<Option<(u128, u128)>>,
    #[cfg(not(target_os = "linux"))]
    #[serde(skip)]
    revision: std::cell::Cell<crate::util::ProfileRevision>,
}

impl std::fmt::Debug for CredentialVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialVault")
            .field("saved_accounts", &self.entries.len())
            .field("temporary_accounts", &self.temporary.len())
            .field("access_error", &self.access_error)
            .finish()
    }
}

impl CredentialVault {
    const MAGIC: &'static [u8; 8] = b"CRV2VLT1";

    #[cfg(target_os = "linux")]
    pub fn load_or_default(data_dir: &Path) -> Result<Self, VaultError> {
        linux_keyring::load(data_dir)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn load_or_default(data_dir: &Path) -> Result<Self, VaultError> {
        let path = data_dir.join("vault.bin");
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err.into()),
        };
        if raw.len() < Self::MAGIC.len() || &raw[..Self::MAGIC.len()] != Self::MAGIC {
            return Err(VaultError::Crypto("invalid vault header".into()));
        }
        let mut plaintext = unprotect_bytes(&raw[Self::MAGIC.len()..])?;
        let parsed = serde_json::from_slice::<Self>(&plaintext);
        zeroize_bytes(&mut plaintext);
        let vault = parsed?;
        vault.revision.set(crate::util::ProfileRevision::read(&raw));
        Ok(vault)
    }

    /// The early Windows preview used a separate data directory. The copy
    /// must start at an empty destination, leaving its source untouched.
    #[cfg(windows)]
    pub(crate) fn for_new_profile(self) -> Self {
        self.revision.set(Default::default());
        self
    }

    #[cfg(target_os = "linux")]
    pub fn save(&self, data_dir: &Path) -> Result<(), VaultError> {
        if let Some(ref err) = self.access_error {
            return Err(VaultError::Keyring(err.clone()));
        }
        linux_keyring::save(self, data_dir)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn save(&self, data_dir: &Path) -> Result<(), VaultError> {
        if let Some(ref err) = self.access_error {
            return Err(VaultError::Keyring(err.clone()));
        }
        let mut plaintext = serde_json::to_vec(self)?;
        let sealed = protect_bytes(&plaintext);
        zeroize_bytes(&mut plaintext);
        let sealed = sealed?;
        let mut blob = Vec::with_capacity(Self::MAGIC.len() + sealed.len());
        blob.extend_from_slice(Self::MAGIC);
        blob.extend_from_slice(&sealed);
        let mut revision = self.revision.get();
        revision.write(&data_dir.join("vault.bin"), &blob)?;
        self.revision.set(revision);
        Ok(())
    }

    pub fn get(&self, account_id: &str) -> Option<&AccountCredentials> {
        self.temporary
            .get(account_id)
            .or_else(|| self.entries.get(account_id))
    }

    pub(crate) fn has_pending_sign_ins(&self) -> bool {
        !self.temporary.is_empty()
    }

    pub fn set(&mut self, account_id: impl Into<String>, mut creds: AccountCredentials) {
        let id = account_id.into();
        normalize_creds_totp(&mut creds);
        self.temporary.remove(&id);
        self.entries.insert(id, creds);
    }

    pub fn set_temporary(&mut self, account_id: impl Into<String>, mut creds: AccountCredentials) {
        normalize_creds_totp(&mut creds);
        self.temporary.insert(account_id.into(), creds);
    }

    pub fn take_temporary(&mut self) -> BTreeMap<String, AccountCredentials> {
        std::mem::take(&mut self.temporary)
    }

    /// Keep the last persisted version as the comparison point for a retry. The editor
    /// has already validated explicitly edited fields; don't normalize the other login.
    pub(crate) fn save_login(
        &mut self, data_dir: &Path, id: &str, creds: AccountCredentials,
    ) -> Result<(), VaultError> {
        if let Some(err) = &self.access_error {
            self.temporary.insert(id.to_owned(), creds);
            return Err(VaultError::Keyring(err.clone()));
        }
        let previous = self.entries.insert(id.to_owned(), creds);
        if let Err(err) = self.save(data_dir) {
            let edited = self.entries.remove(id).expect("just inserted");
            self.temporary.insert(id.to_owned(), edited);
            if let Some(previous) = previous {
                self.entries.insert(id.to_owned(), previous);
            }
            self.access_error = Some(format!("Failed to seal credential vault: {err}"));
            return Err(err);
        }
        self.temporary.remove(id);
        Ok(())
    }

    /// A batch import can fail after a successful unlock. Keep only the changed
    /// logins pending and restore the persisted baseline for conflict-aware Retry.
    pub(crate) fn save_import(&mut self, data_dir: &Path, before: Self) -> Result<(), VaultError> {
        self.save(data_dir).inspect_err(|err| {
            if self.access_error.is_some() {
                return; // Already locked, so import staged temporary credentials directly.
            }
            for (id, edited) in std::mem::replace(&mut self.entries, before.entries) {
                if self.entries.get(&id) != Some(&edited) {
                    self.temporary.insert(id, edited);
                }
            }
            self.access_error = Some(format!("Failed to seal credential vault: {err}"));
        })
    }

    /// An account ID must not become available for reuse with the old login attached.
    pub(crate) fn delete_account(&mut self, data_dir: &Path, id: &str) -> Result<(), VaultError> {
        if let Some(err) = &self.access_error {
            return Err(VaultError::Keyring(err.clone()));
        }
        if let Some(original) = self.entries.remove(id)
            && let Err(err) = self.save(data_dir)
        {
            self.entries.insert(id.to_owned(), original);
            self.access_error = Some(format!("Failed to seal credential vault: {err}"));
            return Err(err);
        }
        self.temporary.remove(id);
        Ok(())
    }

    /// Leave the session copy intact until both the read and the write have succeeded.
    pub(crate) fn retry_save(&self, data_dir: &Path) -> Result<Self, VaultError> {
        let mut loaded = Self::load_or_default(data_dir)?;
        if !self.temporary.is_empty() {
            for (id, creds) in &self.temporary {
                if let Some(base) = self.entries.get(id) {
                    let Some(current) = loaded.entries.get_mut(id) else {
                        if *creds == AccountCredentials::default() {
                            continue; // Already cleared by another session.
                        }
                        return Err(edit_conflict());
                    };
                    apply_login_edit(current, base, creds.clone())?;
                    if *current == AccountCredentials::default() {
                        loaded.entries.remove(id);
                    }
                } else if *creds != AccountCredentials::default() {
                    // The vault was locked at startup. Only supplied fields are known.
                    loaded.merge(id, creds.clone());
                }
            }
            loaded.save(data_dir)?;
        }
        Ok(loaded)
    }

    pub fn merge(&mut self, account_id: impl Into<String>, creds: AccountCredentials) {
        let id = account_id.into();
        self.temporary.remove(&id);
        let dst = self.entries.entry(id).or_default();
        merge_creds_into(dst, creds);
    }

    pub fn merge_temporary(&mut self, account_id: impl Into<String>, creds: AccountCredentials) {
        let id = account_id.into();
        if !self.temporary.contains_key(&id) {
            let base = self.entries.get(&id).cloned().unwrap_or_default();
            self.temporary.insert(id.clone(), base);
        }
        let dst = self.temporary.entry(id).or_default();
        merge_creds_into(dst, creds);
    }

    pub fn remove(&mut self, account_id: &str) {
        self.temporary.remove(account_id);
        self.entries.remove(account_id);
    }

    #[cfg(test)]
    pub fn is_session_only(&self, account_id: &str) -> bool {
        self.temporary.contains_key(account_id)
    }

    pub fn status(&self, account_id: &str) -> CredentialStatus {
        let mut status = self.get(account_id).map(AccountCredentials::status).unwrap_or_default();
        status.pending = self.temporary.contains_key(account_id);
        status.discard_only = status.pending && !self.entries.contains_key(account_id);
        status
    }

    /// Never clear an unseen saved login on behalf of an offline edit.
    pub(crate) fn discard_login_edits(&mut self, id: &str, private: bool) -> bool {
        if self.entries.contains_key(id) {
            return false;
        }
        let Some(edit) = self.temporary.get_mut(id) else {
            return false;
        };
        edit.clear_login(private);
        if *edit == AccountCredentials::default() {
            self.temporary.remove(id);
        }
        true
    }

    pub(crate) fn clear_login(
        &mut self, data_dir: &Path, id: &str, private: bool,
    ) -> Result<(), VaultError> {
        let Some(mut login) = self.get(id).cloned() else {
            return Ok(());
        };
        login.clear_login(private);
        if login == AccountCredentials::default() {
            // Clearing the last login is a retryable edit. Deleting a profile is not.
            return self.delete_account(data_dir, id).inspect_err(|_| {
                self.temporary.insert(id.to_owned(), login);
            });
        }
        self.save_login(data_dir, id, login)
    }

    pub fn has_credentials(&self, account_id: &str) -> bool {
        self.get(account_id).is_some_and(|c| {
            !c.se_password.is_empty() || !c.lsb_password.is_empty() || !c.pol_password.is_empty()
        })
    }
}

/// Domain-separation DPAPI entropy binding Crystal Launcher 2.x/1.3+ vault blobs.
/// Legacy `vault.bin` files sealed with `NULL` entropy still decrypt transparently on load and
/// upgrade automatically on next save.
#[cfg(windows)]
const VAULT_DPAPI_ENTROPY: &[u8] = b"CrystalLauncher.Vault.v2";

/// Decrypt an external DPAPI blob (Crystal Launcher 1.2.x `accounts.dpapi` or Forest `creds.dat`),
/// trying `NULL` entropy first with `VAULT_DPAPI_ENTROPY` fallback.
pub(crate) fn dpapi_unprotect(ciphertext: &[u8]) -> Result<Vec<u8>, VaultError> {
    #[cfg(windows)]
    {
        unprotect_bytes_with_entropy(ciphertext, None)
            .or_else(|_| unprotect_bytes_with_entropy(ciphertext, Some(VAULT_DPAPI_ENTROPY)))
    }
    #[cfg(not(windows))]
    {
        let _ = ciphertext;
        Err(VaultError::Crypto(
            "DPAPI decryption is only supported on Windows".into(),
        ))
    }
}

fn edit_conflict() -> VaultError {
    VaultError::Keyring("Saved credentials changed elsewhere. Reopen Crystal before saving.".into())
}

/// Replay explicit changes, including clears, without copying stale passwords from
/// the other login over newer values saved by a second launcher.
fn apply_login_edit(
    current: &mut AccountCredentials, base: &AccountCredentials, mut edited: AccountCredentials,
) -> Result<(), VaultError> {
    macro_rules! apply {
        ($($field:ident),+) => {$(
            if base.$field != edited.$field && current.$field != edited.$field {
                if current.$field != base.$field {
                    return Err(edit_conflict());
                }
                std::mem::swap(&mut current.$field, &mut edited.$field);
            }
        )+};
    }
    apply!(se_id, se_password, pol_password, lsb_username, lsb_password,
        totp_secret, lsb_totp_secret, legacy_totp_secret);
    Ok(())
}

fn merge_creds_into(dst: &mut AccountCredentials, mut creds: AccountCredentials) {
    if !creds.se_id.is_empty() {
        zeroize_string(&mut dst.se_id);
        dst.se_id = std::mem::take(&mut creds.se_id);
    }
    if !creds.se_password.is_empty() {
        zeroize_string(&mut dst.se_password);
        dst.se_password = std::mem::take(&mut creds.se_password);
    }
    if !creds.pol_password.is_empty() {
        zeroize_string(&mut dst.pol_password);
        dst.pol_password = std::mem::take(&mut creds.pol_password);
    }
    if !creds.lsb_username.is_empty() {
        zeroize_string(&mut dst.lsb_username);
        dst.lsb_username = std::mem::take(&mut creds.lsb_username);
    }
    if !creds.lsb_password.is_empty() {
        zeroize_string(&mut dst.lsb_password);
        dst.lsb_password = std::mem::take(&mut creds.lsb_password);
    }
    for (incoming, current) in [
        (&mut creds.totp_secret, &mut dst.totp_secret),
        (&mut creds.lsb_totp_secret, &mut dst.lsb_totp_secret),
    ] {
        if let Some(mut secret) = incoming.take() {
            if let Some(key) = normalize_totp_secret(&secret) {
                clear_key(current);
                *current = Some(key);
            }
            zeroize_string(&mut secret);
        }
    }
    if dst.legacy_totp_secret.is_none() {
        dst.legacy_totp_secret = creds.legacy_totp_secret.take();
    }
}

#[cfg(all(windows, test))]
pub(crate) fn dpapi_protect(plaintext: &[u8]) -> Result<Vec<u8>, VaultError> {
    protect_bytes(plaintext)
}

#[cfg(windows)]
fn dpapi_transform(
    input_bytes: &[u8],
    entropy: Option<&[u8]>,
    protect: bool,
) -> Result<Vec<u8>, VaultError> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let input = CRYPT_INTEGER_BLOB {
        cbData: input_bytes.len() as u32,
        pbData: input_bytes.as_ptr() as *mut u8,
    };
    let entropy_blob = entropy.map(|e| CRYPT_INTEGER_BLOB {
        cbData: e.len() as u32,
        pbData: e.as_ptr() as *mut u8,
    });
    let entropy_ptr = entropy_blob
        .as_ref()
        .map_or(std::ptr::null(), |b| b as *const CRYPT_INTEGER_BLOB);
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok = unsafe {
        if protect {
            CryptProtectData(
                &input,
                std::ptr::null(),
                entropy_ptr,
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                entropy_ptr,
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if ok == 0 || output.pbData.is_null() {
        let op = if protect {
            "CryptProtectData"
        } else {
            "CryptUnprotectData"
        };
        return Err(VaultError::Crypto(format!("DPAPI {op} failed")));
    }
    let out = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        zeroize_bytes(std::slice::from_raw_parts_mut(
            output.pbData,
            output.cbData as usize,
        ));
        LocalFree(output.pbData as _);
    }
    Ok(out)
}

#[cfg(windows)]
fn protect_bytes(plaintext: &[u8]) -> Result<Vec<u8>, VaultError> {
    dpapi_transform(plaintext, Some(VAULT_DPAPI_ENTROPY), true)
}

#[cfg(all(windows, test))]
fn protect_bytes_with_entropy(
    plaintext: &[u8],
    entropy: Option<&[u8]>,
) -> Result<Vec<u8>, VaultError> {
    dpapi_transform(plaintext, entropy, true)
}

#[cfg(windows)]
fn unprotect_bytes(ciphertext: &[u8]) -> Result<Vec<u8>, VaultError> {
    unprotect_bytes_with_entropy(ciphertext, Some(VAULT_DPAPI_ENTROPY))
        .or_else(|_| unprotect_bytes_with_entropy(ciphertext, None))
}

#[cfg(windows)]
fn unprotect_bytes_with_entropy(
    ciphertext: &[u8],
    entropy: Option<&[u8]>,
) -> Result<Vec<u8>, VaultError> {
    dpapi_transform(ciphertext, entropy, false)
}

#[cfg(all(not(windows), not(target_os = "linux")))]
fn protect_bytes(_plaintext: &[u8]) -> Result<Vec<u8>, VaultError> {
    Err(VaultError::Crypto(
        "Vault encryption is unsupported on this OS".into(),
    ))
}

#[cfg(all(not(windows), not(target_os = "linux")))]
fn unprotect_bytes(_ciphertext: &[u8]) -> Result<Vec<u8>, VaultError> {
    Err(VaultError::Crypto(
        "Vault encryption is unsupported on this OS".into(),
    ))
}

/// Linux Secret Service (`org.freedesktop.secrets`) backend using `secret-tool`
/// over a non-blocking duplex socket with timeout, directory `flock`, optimistic revision
/// concurrency checks, and migration from legacy `CRV2VLT1` files.
#[cfg(target_os = "linux")]
mod linux_keyring {
    use super::{AccountCredentials, CredentialVault, VaultError};
    use serde::{Deserialize, Serialize};
    use std::borrow::Cow;
    use std::collections::BTreeMap;
    use std::fs::{self, File};
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const KEY_HEADER: &[u8; 8] = b"CRV2KEY1";
    const UNAVAILABLE_MSG: &str =
        "Unlock the desktop keyring or use credentials for this session only.";

    #[derive(Serialize, Deserialize)]
    struct KeyringPayload<'a> {
        revision: u128,
        #[serde(rename = "entries_v2", alias = "entries", deserialize_with = "read_keyring_entries")]
        entries: Cow<'a, BTreeMap<String, AccountCredentials>>,
    }

    // Keyring records wrap the same entries as the Windows and legacy file formats.
    fn read_keyring_entries<'de, 'a, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Cow<'a, BTreeMap<String, AccountCredentials>>, D::Error> {
        super::read_entries(deserializer).map(Cow::Owned)
    }

    #[test]
    fn keyring_classifies_old_keys_the_same_way_as_file_storage() {
        let raw = br#"{"revision":1,"entries":{
            "retail":{"pol_password":"fixture","totp_secret":"JBSWY3DPEHPK3PXP"},
            "mixed":{"pol_password":"fixture","lsb_username":"local","totp_secret":"JBSWY3DPEHPK3PXP"}
        }}"#;
        let payload: KeyringPayload = serde_json::from_slice(raw).unwrap();
        let upgraded = serde_json::to_vec(&payload).unwrap();
        assert!(serde_json::from_slice::<super::tests::Beta6Vault>(&upgraded).is_err());
        let payload: KeyringPayload = serde_json::from_slice(&upgraded).unwrap();
        let retail = payload.entries["retail"].status();
        let mixed = payload.entries["mixed"].status();
        assert!(retail.totp && !retail.legacy_totp && !retail.lsb_totp);
        assert!(mixed.legacy_totp && !mixed.totp && !mixed.lsb_totp);
    }

    fn lock_dir(dir: &Path) -> Result<File, VaultError> {
        let f = File::open(dir)?;
        let deadline = Instant::now() + Duration::from_millis(350);
        loop {
            match f.try_lock() {
                Ok(()) => return Ok(f),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(VaultError::Keyring(
                        "Another Crystal process is updating saved credentials. Retry in a moment."
                            .into(),
                    ));
                }
                Err(fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }

    fn parse_marker(raw: &[u8]) -> Result<u128, VaultError> {
        let id_bytes: [u8; 16] = raw
            .strip_prefix(KEY_HEADER)
            .and_then(|rest| rest.try_into().ok())
            .ok_or_else(|| VaultError::Crypto("invalid Linux vault marker".into()))?;
        Ok(u128::from_be_bytes(id_bytes))
    }

    fn recover_legacy_tmp(tmp: &Path) -> Result<Option<CredentialVault>, VaultError> {
        let meta = match fs::symlink_metadata(tmp) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let my_uid = fs::metadata("/proc/self")?.uid();
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != my_uid {
            return Err(VaultError::Keyring(
                "Preserved unexpected vault.bin.tmp; inspect and remove it before unlocking."
                    .into(),
            ));
        }
        // O_NOFOLLOW differs by Linux arch (0o100_000 on arm/aarch64 vs 0o400_000 on x86/riscv).
        // O_NOFOLLOW | O_NONBLOCK prevents symlink swaps and FIFO hangs.
        #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
        const O_NOFOLLOW: i32 = 0o100_000;
        #[cfg(not(any(target_arch = "aarch64", target_arch = "arm")))]
        const O_NOFOLLOW: i32 = 0o400_000;
        let mut f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | 0o4_000)
            .open(tmp)?;
        let opened = f.metadata()?;
        if (meta.dev(), meta.ino()) != (opened.dev(), opened.ino()) {
            return Err(VaultError::Keyring(
                "vault.bin.tmp changed while opening; aborting recovery.".into(),
            ));
        }
        let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        let mut raw = Vec::new();
        f.read_to_end(&mut raw)?;
        let Some(body) = raw.strip_prefix(CredentialVault::MAGIC) else {
            super::zeroize_bytes(&mut raw);
            return Err(VaultError::Keyring(
                "Preserved unrecognized vault.bin.tmp; move it aside before unlocking.".into(),
            ));
        };
        let parsed = serde_json::from_slice::<CredentialVault>(body);
        super::zeroize_bytes(&mut raw);
        Ok(Some(parsed?))
    }

    pub(super) fn load(dir: &Path) -> Result<CredentialVault, VaultError> {
        if !dir.try_exists()? {
            return Ok(CredentialVault::default());
        }
        let _lock = lock_dir(dir)?;
        let path = dir.join("vault.bin");
        let tmp = dir.join("vault.bin.tmp");
        let pending = recover_legacy_tmp(&tmp)?;

        let vault = match fs::read(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(recovered) = pending.as_ref() else {
                    return Ok(CredentialVault::default());
                };
                create_entry(recovered, &path)?;
                recovered.clone()
            }
            Err(e) => return Err(e.into()),
            Ok(mut raw) => {
                if let Some(legacy) = raw.strip_prefix(CredentialVault::MAGIC) {
                    let parsed = serde_json::from_slice::<CredentialVault>(legacy);
                    super::zeroize_bytes(&mut raw);
                    let v = parsed?;
                    create_entry(&v, &path)?;
                    v
                } else {
                    let id_res = parse_marker(&raw);
                    super::zeroize_bytes(&mut raw);
                    let id = id_res?;
                    let mut bytes = backend::lookup(id)?;
                    let saved_res: Result<KeyringPayload, _> = serde_json::from_slice(&bytes);
                    let (entries, revision) = match saved_res {
                        Ok(saved) => (saved.entries.into_owned(), saved.revision),
                        Err(err) => {
                            super::zeroize_bytes(&mut bytes);
                            return Err(err.into());
                        }
                    };
                    super::zeroize_bytes(&mut bytes);
                    let v = CredentialVault {
                        entries,
                        ..Default::default()
                    };
                    v.reference.set(Some((id, revision)));
                    v
                }
            }
        };

        if let Some(recovered) = pending {
            if recovered.entries != vault.entries {
                return Err(VaultError::Keyring(
                    "vault.bin.tmp differs from saved vault; resolve manually before unlocking."
                        .into(),
                ));
            }
            let _ = fs::remove_file(&tmp);
        }
        Ok(vault)
    }

    fn encode_payload(vault: &CredentialVault, revision: u128) -> Result<Vec<u8>, VaultError> {
        Ok(serde_json::to_vec(&KeyringPayload {
            revision,
            entries: Cow::Borrowed(&vault.entries),
        })?)
    }

    fn create_entry(vault: &CredentialVault, path: &Path) -> Result<(), VaultError> {
        let id: u128 = rand::random();
        let revision: u128 = rand::random();
        let mut bytes = encode_payload(vault, revision)?;
        let store_res = backend::store(id, &bytes);
        if let Err(err) = store_res {
            super::zeroize_bytes(&mut bytes);
            return Err(err);
        }

        let commit = (|| -> Result<(), VaultError> {
            let mut verify = backend::lookup(id)?;
            let matches = verify == bytes;
            super::zeroize_bytes(&mut verify);
            if !matches {
                return Err(VaultError::Keyring(
                    "Could not verify the saved keyring entry.".into(),
                ));
            }
            let mut marker = Vec::with_capacity(24);
            marker.extend_from_slice(KEY_HEADER);
            marker.extend_from_slice(&id.to_be_bytes());
            crate::util::write_profile_atomic(path, &marker)?;
            Ok(())
        })();
        super::zeroize_bytes(&mut bytes);
        if let Err(err) = commit {
            backend::clear(id);
            return Err(err);
        }
        vault.reference.set(Some((id, revision)));
        Ok(())
    }

    pub(super) fn save(vault: &CredentialVault, dir: &Path) -> Result<(), VaultError> {
        fs::create_dir_all(dir)?;
        let _lock = lock_dir(dir)?;
        let path = dir.join("vault.bin");
        // An existing marker stays in place when only its keyring payload changes.
        crate::util::check_profile_write(&path)?;
        if fs::symlink_metadata(dir.join("vault.bin.tmp")).is_ok() {
            return Err(VaultError::Keyring(
                "vault.bin.tmp exists; move or resolve it before saving.".into(),
            ));
        }
        match (vault.reference.get(), fs::read(&path)) {
            (None, Err(e)) if e.kind() == io::ErrorKind::NotFound => create_entry(vault, &path),
            (Some((id, expected_rev)), Ok(raw)) if parse_marker(&raw)? == id => {
                let mut current_bytes = backend::lookup(id)?;
                let current_rev = match serde_json::from_slice::<KeyringPayload>(&current_bytes) {
                    Ok(current) => current.revision,
                    Err(err) => {
                        super::zeroize_bytes(&mut current_bytes);
                        return Err(err.into());
                    }
                };
                super::zeroize_bytes(&mut current_bytes);
                if current_rev != expected_rev {
                    return Err(VaultError::Crypto(
                        "Saved credentials changed elsewhere. Reopen Crystal before saving.".into(),
                    ));
                }
                let next_rev: u128 = rand::random();
                let mut next_bytes = encode_payload(vault, next_rev)?;
                let res = backend::store(id, &next_bytes);
                super::zeroize_bytes(&mut next_bytes);
                res?;
                vault.reference.set(Some((id, next_rev)));
                Ok(())
            }
            (_, Err(e)) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Err(VaultError::Crypto(
                "Saved credentials changed elsewhere. Reopen Crystal before saving.".into(),
            )),
        }
    }

    pub(super) fn run_helper(
        mut cmd: Command,
        input: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<Vec<u8>, VaultError> {
        let (mut local, remote) = UnixStream::pair()?;
        local.set_nonblocking(true)?;
        cmd.stdin(if input.is_some() {
            Stdio::from(OwnedFd::from(remote.try_clone()?))
        } else {
            Stdio::null()
        })
        .stdout(Stdio::from(OwnedFd::from(remote)))
        .stderr(Stdio::null());

        let mut child = cmd
            .spawn()
            .map_err(|_| VaultError::Keyring(UNAVAILABLE_MSG.into()))?;
        drop(cmd);

        let deadline = Instant::now() + timeout;
        let mut pending = input.unwrap_or_default();
        let mut closed_in = false;
        let mut closed_out = false;
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];

        let outcome = (|| loop {
            if Instant::now() >= deadline {
                return Err(VaultError::Keyring(
                    "Desktop keyring timed out. Unlock it and retry, or use session-only sign-in."
                        .into(),
                ));
            }
            let mut progressed = false;
            if !pending.is_empty() {
                match local.write(pending) {
                    Ok(0) => return Err(VaultError::Keyring(UNAVAILABLE_MSG.into())),
                    Ok(n) => {
                        pending = &pending[n..];
                        progressed = true;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => return Err(VaultError::Keyring(UNAVAILABLE_MSG.into())),
                }
            }
            if pending.is_empty() && !closed_in {
                let _ = local.shutdown(Shutdown::Write);
                closed_in = true;
            }
            if !closed_out {
                match local.read(&mut buf) {
                    Ok(0) => closed_out = true,
                    Ok(n) => {
                        out.extend_from_slice(&buf[..n]);
                        progressed = true;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => return Err(VaultError::Keyring(UNAVAILABLE_MSG.into())),
                }
            }
            if let Some(status) = child.try_wait()? {
                if !status.success() || !pending.is_empty() {
                    return Err(VaultError::Keyring(UNAVAILABLE_MSG.into()));
                }
                if closed_out {
                    return Ok(());
                }
            }
            if !progressed {
                std::thread::sleep(Duration::from_millis(10));
            }
        })();

        super::zeroize_bytes(&mut buf);
        if let Err(err) = outcome {
            super::zeroize_bytes(&mut out);
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
        Ok(out)
    }

    pub(super) fn resolve_secret_tool_in_dirs(
        fixed_paths: &[&Path],
        path_var: Option<&std::ffi::OsStr>,
    ) -> Option< std::path::PathBuf > {
        for cand in fixed_paths {
            if cand.is_file() {
                return Some((*cand).to_path_buf());
            }
        }
        let path_os = path_var?;
        for dir in std::env::split_paths(path_os) {
            if !dir.is_absolute() {
                continue;
            }
            let cand = dir.join("secret-tool");
            if let Ok(meta) = fs::metadata(&cand)
                && meta.is_file()
                && (meta.permissions().mode() & 0o111) != 0
            {
                return Some(cand);
            }
        }
        None
    }

    #[cfg(not(test))]
    mod backend {
        use super::*;

        fn invoke(action: &str, id: u128, input: Option<&[u8]>) -> Result<Vec<u8>, VaultError> {
            let fixed = [
                Path::new("/usr/bin/secret-tool"),
                Path::new("/run/current-system/sw/bin/secret-tool"),
                Path::new("/app/bin/secret-tool"),
                Path::new("/usr/local/bin/secret-tool"),
            ];
            let helper = resolve_secret_tool_in_dirs(&fixed, std::env::var_os("PATH").as_deref())
                .ok_or_else(|| {
                    VaultError::Keyring(format!(
                        "Install libsecret (`secret-tool`) for saved sign-in. {UNAVAILABLE_MSG}"
                    ))
                })?;
            let mut cmd = Command::new(helper);
            cmd.arg(action);
            if input.is_some() {
                cmd.args(["--label", "Crystal Launcher accounts"]);
            }
            cmd.args([
                "application",
                "crystal-launcher",
                "vault",
                &format!("{id:032x}"),
            ]);
            run_helper(cmd, input, Duration::from_secs(5))
        }

        pub(super) fn lookup(id: u128) -> Result<Vec<u8>, VaultError> {
            invoke("lookup", id, None)
        }
        pub(super) fn store(id: u128, bytes: &[u8]) -> Result<(), VaultError> {
            invoke("store", id, Some(bytes)).map(|_| ())
        }
        pub(super) fn clear(id: u128) {
            let _ = invoke("clear", id, None);
        }
    }

    #[cfg(test)]
    mod backend {
        use super::*;
        use std::cell::RefCell;
        use std::collections::HashMap;

        thread_local! {
            static MOCK: RefCell<HashMap<u128, Vec<u8>>> = RefCell::default();
        }
        pub(super) fn lookup(id: u128) -> Result<Vec<u8>, VaultError> {
            MOCK.with_borrow(|m| m.get(&id).cloned())
                .ok_or_else(|| VaultError::Keyring(UNAVAILABLE_MSG.into()))
        }
        pub(super) fn store(id: u128, bytes: &[u8]) -> Result<(), VaultError> {
            MOCK.with_borrow_mut(|m| {
                m.insert(id, bytes.to_vec());
            });
            Ok(())
        }
        pub(super) fn clear(id: u128) {
            MOCK.with_borrow_mut(|m| {
                m.remove(&id);
            });
        }
    }
}

// RFC 6238 TOTP (SHA-1, 6 digits, 30-second step)

fn normalize_creds_totp(creds: &mut AccountCredentials) {
    for key in [&mut creds.totp_secret, &mut creds.lsb_totp_secret] {
        if let Some(mut raw) = key.take() {
            *key = normalize_totp_secret(&raw);
            zeroize_string(&mut raw);
        }
    }
}

fn percent_decode_query_value(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if i + 2 >= bytes.len() {
                    zeroize_bytes(&mut out);
                    return None;
                }
                let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
                else {
                    zeroize_bytes(&mut out);
                    return None;
                };
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    match String::from_utf8(out) {
        Ok(s) => Some(s),
        Err(err) => {
            let mut invalid = err.into_bytes();
            zeroize_bytes(&mut invalid);
            None
        }
    }
}

fn canonicalize_base32(raw: &str) -> Option<String> {
    let mut canonical = String::with_capacity(raw.len());
    let mut saw_padding = false;
    for ch in raw.chars() {
        if ch.is_ascii_whitespace() || ch == '-' {
            continue;
        }
        if ch == '=' {
            saw_padding = true;
            continue;
        }
        if saw_padding {
            zeroize_string(&mut canonical);
            return None;
        }
        let upper = ch.to_ascii_uppercase();
        if matches!(upper, 'A'..='Z' | '2'..='7') {
            canonical.push(upper);
        } else {
            zeroize_string(&mut canonical);
            return None;
        }
    }
    if canonical.is_empty() {
        return None;
    }
    let Some(mut decoded) = decode_base32(&canonical) else {
        zeroize_string(&mut canonical);
        return None;
    };
    let valid = !decoded.is_empty();
    zeroize_bytes(&mut decoded);
    if valid {
        Some(canonical)
    } else {
        zeroize_string(&mut canonical);
        None
    }
}

/// Normalize a user-supplied TOTP secret into canonical uppercase Base32 (no whitespace,
/// hyphens, or `=` padding).
///
/// Accepts both raw Base32 keys (case-insensitive, ignoring whitespace/hyphens/trailing `=`)
/// and `otpauth://totp/...?...&secret=...` authenticator URIs with percent-decoding.
pub fn normalize_totp_secret(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed
        .get(..10)
        .is_some_and(|p| p.eq_ignore_ascii_case("otpauth://"))
    {
        let rest = &trimmed[10..];
        let (otp_type, after_type) = rest.split_once('/')?;
        if !otp_type.eq_ignore_ascii_case("totp") {
            return None;
        }
        let (_, query_and_frag) = after_type.split_once('?')?;
        let query = query_and_frag
            .split_once('#')
            .map_or(query_and_frag, |(q, _)| q);
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k.trim().eq_ignore_ascii_case("secret")
            {
                let mut decoded = percent_decode_query_value(v)?;
                let norm = canonicalize_base32(&decoded);
                zeroize_string(&mut decoded);
                return norm;
            }
        }
        return None;
    }
    canonicalize_base32(trimmed)
}

/// Compute a live 6-digit RFC 6238 TOTP preview and seconds remaining (`1..=30`) in the current
/// 30-second step for a raw Base32 secret or `otpauth://totp/...` URI.
pub fn preview_totp(input: &str) -> Option<(String, u64)> {
    preview_totp_at(input, unix_now_secs())
}

/// Deterministic helper for [`preview_totp`] at an explicit Unix timestamp.
pub fn preview_totp_at(input: &str, unix_secs: u64) -> Option<(String, u64)> {
    let code = generate_totp(input, unix_secs)?;
    let remaining = 30 - (unix_secs % 30);
    Some((code, remaining))
}

pub fn generate_totp(base32_secret: &str, unix_secs: u64) -> Option<String> {
    let mut normalized = normalize_totp_secret(base32_secret)?;
    let mut key = match decode_base32(&normalized) {
        Some(k) => k,
        None => {
            zeroize_string(&mut normalized);
            return None;
        }
    };
    zeroize_string(&mut normalized);
    if key.is_empty() {
        return None;
    }
    let counter = (unix_secs / 30).to_be_bytes();
    let mut digest = hmac_sha1(&key, &counter);
    zeroize_bytes(&mut key);
    let offset = (digest[19] & 0x0F) as usize;
    let bin = ((digest[offset] as u32 & 0x7F) << 24)
        | ((digest[offset + 1] as u32) << 16)
        | ((digest[offset + 2] as u32) << 8)
        | (digest[offset + 3] as u32);
    zeroize_bytes(&mut digest);
    Some(format!("{:06}", bin % 1_000_000))
}

fn decode_base32(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0u8;
    for ch in input.chars() {
        if ch == '=' || ch.is_ascii_whitespace() || ch == '-' {
            continue;
        }
        let val = match ch.to_ascii_uppercase() {
            'A'..='Z' => (ch.to_ascii_uppercase() as u8) - b'A',
            '2'..='7' => (ch as u8) - b'2' + 26,
            _ => return None,
        };
        acc = (acc << 5) | (val as u32);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; 20] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let mut h = Sha1::new();
        h.update(key);
        let mut hashed = h.finalize();
        k_block[..20].copy_from_slice(&hashed);
        zeroize_bytes(&mut hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5Cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    zeroize_bytes(&mut k_block);

    let mut inner = Sha1::new();
    inner.update(&ipad);
    inner.update(msg);
    zeroize_bytes(&mut ipad);
    let mut inner_hash = inner.finalize();

    let mut outer = Sha1::new();
    outer.update(&opad);
    outer.update(&inner_hash);
    zeroize_bytes(&mut opad);
    zeroize_bytes(&mut inner_hash);
    outer.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    // A required field in both the beta 6 vault and the keyring payload.
    #[derive(Deserialize)]
    pub(super) struct Beta6Vault {
        #[serde(rename = "entries")]
        _entries: serde::de::IgnoredAny,
    }

    #[test]
    fn legacy_keys_are_never_migrated_to_a_private_login() {
        let old = br#"{"entries":{
            "retail":{"se_id":"local","se_password":"fixture","totp_secret":"JBSWY3DPEHPK3PXP"},
            "private":{"lsb_username":"local","lsb_password":"fixture","totp_secret":"JBSWY3DPEHPK3PXP"},
            "mixed":{"se_password":"fixture","lsb_username":"local","totp_secret":"JBSWY3DPEHPK3PXP"},
            "empty":{"totp_secret":"JBSWY3DPEHPK3PXP"}
        }}"#;
        assert!(serde_json::from_slice::<Beta6Vault>(old).is_ok());
        let vault: CredentialVault = serde_json::from_slice(old).unwrap();
        let upgraded = serde_json::to_vec(&vault).unwrap();
        assert!(serde_json::from_slice::<Beta6Vault>(&upgraded).is_err());
        let reopened: CredentialVault = serde_json::from_slice(&upgraded).unwrap();
        for store in [&vault, &reopened] {
            assert!(store.status("retail").totp);
            assert!(!store.status("retail").legacy_totp);
            for id in ["private", "mixed", "empty"] {
                assert!(store.status(id).legacy_totp);
                assert!(!store.status(id).totp);
            }
            for id in ["retail", "private", "mixed", "empty"] {
                assert!(!store.status(id).lsb_totp);
                assert!(store.get(id).unwrap().private_otp(60).is_none());
            }
        }
    }

    #[test]
    fn later_edits_do_not_reclassify_or_erase_an_unassigned_key() {
        let old = br#"{"entries":{
            "empty":{"totp_secret":"JBSWY3DPEHPK3PXP"},
            "mixed":{"se_password":"fixture","lsb_username":"local","totp_secret":"JBSWY3DPEHPK3PXP"}
        }}"#;
        let mut vault: CredentialVault = serde_json::from_slice(old).unwrap();
        let mut edit = AccountCredentials::default();
        edit.se_password = "new fixture".into();
        vault.merge("empty", edit);
        let dir = crate::util::TestDir::new("vault-inactive");
        vault.clear_login(dir.path(), "mixed", true).unwrap();
        let reopened: CredentialVault = serde_json::from_slice(&serde_json::to_vec(&vault).unwrap()).unwrap();
        for id in ["mixed", "empty"] {
            let fields = reopened.status(id);
            assert!(fields.has_login(false) && fields.legacy_totp);
            assert!(!fields.totp && !fields.lsb_totp);
            assert!(reopened.get(id).unwrap().legacy_totp_secret.as_deref() == Some("JBSWY3DPEHPK3PXP"));
        }
    }

    #[test]
    fn partial_imports_keep_usable_keys_and_never_activate_ambiguous_ones() {
        let mut vault = CredentialVault::default();
        let mut active = AccountCredentials::default();
        active.totp_secret = Some("GEZDGNBVGY3TQOJQ".into());
        active.lsb_totp_secret = Some("JBSWY3DPEHPK3PXP".into());
        vault.set("test", active.clone());
        let mut patch = AccountCredentials::default();
        patch.totp_secret = Some("invalid!".into());
        patch.lsb_totp_secret = Some(String::new());
        patch.legacy_totp_secret = Some("JBSWY3DPEHPK3PXP".into());
        vault.merge("test", patch.clone());
        patch.legacy_totp_secret = Some("GEZDGNBVGY3TQOJQ".into());
        vault.merge_temporary("test", patch);
        active.legacy_totp_secret = Some("JBSWY3DPEHPK3PXP".into());
        assert_eq!(vault.get("test"), Some(&active));
    }

    #[test]
    fn independent_login_keys_survive_storage_and_targeted_clear() {
        let mut vault = CredentialVault::default();
        let mut credentials = AccountCredentials::default();
        credentials.se_id = "official".into();
        credentials.se_password = "official fixture".into();
        credentials.lsb_username = "server".into();
        credentials.lsb_password = "server fixture".into();
        credentials.totp_secret = Some("GEZDGNBVGY3TQOJQ".into());
        credentials.lsb_totp_secret = Some("jbsw-y3dp ehpk-3pxp".into());
        vault.set("test", credentials);
        let encoded = serde_json::to_vec(&vault).unwrap();
        let mut reopened: CredentialVault = serde_json::from_slice(&encoded).unwrap();
        let saved = reopened.get("test").unwrap();
        assert!(saved.totp_secret.as_deref() == Some("GEZDGNBVGY3TQOJQ"));
        assert!(saved.lsb_totp_secret.as_deref() == Some("JBSWY3DPEHPK3PXP"));
        assert!(saved.private_otp(60) == generate_totp("JBSWY3DPEHPK3PXP", 60));
        assert!(!format!("{saved:?}").contains("fixture"));
        let mut patch = AccountCredentials::default();
        patch.lsb_password = "session edit".into();
        reopened.merge_temporary("test", patch);
        assert!(reopened.status("test").pending);
        let dir = crate::util::TestDir::new("vault-clear");
        reopened.clear_login(dir.path(), "test", true).unwrap();
        let fields = reopened.status("test");
        assert!(fields.has_login(false) && fields.totp);
        assert!(!fields.has_login(true) && !fields.lsb_totp);
        assert!(reopened.get("test").unwrap().private_otp(60).is_none());
        reopened.clear_login(dir.path(), "test", false).unwrap();
        assert!(reopened.get("test").is_none());
    }

    #[test]
    fn vault_dpapi_roundtrip_never_writes_plaintext() {
        let dir = std::env::temp_dir().join(format!("crystal-vault-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let mut vault = CredentialVault::default();
        vault.set(
            "main",
            AccountCredentials {
                se_id: "adventurer".into(),
                se_password: "SuperSecretPassword!".into(),
                pol_password: "PolPass123".into(),
                lsb_username: String::new(),
                lsb_password: String::new(),
                totp_secret: Some("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ".into()),
                lsb_totp_secret: None,
                legacy_totp_secret: None,
            },
        );
        vault.save(&dir).unwrap();

        let raw = std::fs::read(dir.join("vault.bin")).unwrap();
        let raw_str = String::from_utf8_lossy(&raw);
        assert!(
            !raw_str.contains("SuperSecretPassword!"),
            "OS vault on disk must never contain plaintext passwords"
        );
        let dbg = format!("{vault:?} {:?}", vault.get("main").unwrap());
        assert!(
            !dbg.contains("SuperSecretPassword!") && !dbg.contains("PolPass123"),
            "Debug formatting must never leak credentials"
        );

        let loaded = CredentialVault::load_or_default(&dir).unwrap();
        assert_eq!(loaded.get("main"), vault.get("main"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_vault_migrates_legacy_plaintext_and_enforces_helper_timeout() {
        let dir = std::env::temp_dir().join(format!("crystal-vlt-mig-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = br#"CRV2VLT1{"entries":{"alt":{"pol_password":"OldPassword"}}}"#;
        std::fs::write(dir.join("vault.bin"), legacy).unwrap();

        let loaded = CredentialVault::load_or_default(&dir).unwrap();
        assert_eq!(loaded.get("alt").unwrap().pol_password, "OldPassword");
        let on_disk = std::fs::read(dir.join("vault.bin")).unwrap();
        assert!(on_disk.starts_with(b"CRV2KEY1"));
        assert!(!String::from_utf8_lossy(&on_disk).contains("OldPassword"));

        let mut hang = std::process::Command::new("/bin/sleep");
        hang.arg("15");
        let start = std::time::Instant::now();
        assert!(linux_keyring::run_helper(
            hang,
            Some(b"hello"),
            std::time::Duration::from_millis(80),
        )
        .is_err());
        assert!(start.elapsed() < std::time::Duration::from_secs(2));

        // Verify PATH lookup finds custom secret-tool binary (e.g. Nix/Homebrew/user profile).
        let bin_dir = dir.join("custom-bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_st = bin_dir.join("secret-tool");
        std::fs::write(&fake_st, b"#!/bin/sh\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_st, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let resolved = linux_keyring::resolve_secret_tool_in_dirs(
            &[Path::new("/nonexistent/secret-tool")],
            Some(bin_dir.as_os_str()),
        );
        assert_eq!(resolved.as_deref(), Some(fake_st.as_path()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_dpapi_enforces_domain_entropy_and_transparently_reads_legacy_null_entropy() {
        let legacy_sealed = protect_bytes_with_entropy(b"legacy-vault-json", None).unwrap();
        // Domain-separated decrypt alone must reject null-entropy blob...
        assert!(unprotect_bytes_with_entropy(&legacy_sealed, Some(VAULT_DPAPI_ENTROPY)).is_err());
        // ...while `unprotect_bytes` transparently falls back and recovers existing vaults!
        assert_eq!(unprotect_bytes(&legacy_sealed).unwrap(), b"legacy-vault-json");

        // Newly sealed vaults reject null-entropy callers (`CryptUnprotectData(..., NULL, ...)`).
        let v2_sealed = protect_bytes(b"v2-entropy-vault").unwrap();
        assert!(unprotect_bytes_with_entropy(&v2_sealed, None).is_err());
        assert_eq!(unprotect_bytes(&v2_sealed).unwrap(), b"v2-entropy-vault");
    }

    #[test]
    fn rfc6238_totp_matches_known_test_vector() {
        // RFC 6238 / RFC 4226 SHA-1 test secret "12345678901234567890" in Base32 at T=59s -> 287082
        let code = generate_totp("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ", 59).unwrap();
        assert_eq!(code, "287082");
    }

    #[test]
    fn normalize_and_preview_totp_handles_raw_base32_and_otpauth_uris() {
        // Raw Base32 with spaces, hyphens, lowercase, and trailing padding
        assert_eq!(
            normalize_totp_secret("  gezd-gnbv gy3t-qojq gezd-gnbv gy3t-qojq====  ").as_deref(),
            Some("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
        );

        // Standard otpauth://totp URI with issuer, percent-encoded secret padding, and fragment
        let uri = "otpauth://totp/Square%20Enix:adventurer?issuer=Square%20Enix&secret=gezd%2Dgnbv%20gy3tqojqgezdgnbvgy3tqojq%3D%3D&digits=6&period=30#frag";
        assert_eq!(
            normalize_totp_secret(uri).as_deref(),
            Some("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
        );
        assert_eq!(generate_totp(uri, 59).as_deref(), Some("287082"));

        // Case-insensitive scheme and query key + '+' decoded as space
        let uri_upper = "OTPAUTH://TOTP/FFXI?SECRET=GEZD+GNBV+GY3T+QOJQ+GEZD+GNBV+GY3T+QOJQ";
        assert_eq!(
            normalize_totp_secret(uri_upper).as_deref(),
            Some("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
        );

        // preview_totp_at reports exact code and remaining seconds in 1..=30
        assert_eq!(preview_totp_at(uri, 59), Some(("287082".into(), 1)));
        assert_eq!(preview_totp_at(uri, 30), Some(("287082".into(), 30)));
        assert_eq!(preview_totp_at(uri, 45), Some(("287082".into(), 15)));

        // Live preview_totp returns 6 ASCII digits and remaining in 1..=30
        let (live_code, live_rem) = preview_totp(uri).expect("live preview");
        assert_eq!(live_code.len(), 6);
        assert!(live_code.bytes().all(|b| b.is_ascii_digit()));
        assert!((1..=30).contains(&live_rem));

        // Reject invalid inputs: empty, too short (<1 byte), bad Base32 chars, mid padding,
        // HOTP URIs, missing secret param, malformed percent encoding
        assert_eq!(normalize_totp_secret(""), None);
        assert_eq!(normalize_totp_secret("   "), None);
        assert_eq!(normalize_totp_secret("A"), None);
        assert_eq!(normalize_totp_secret("JBSW=Y3DP"), None);
        assert_eq!(normalize_totp_secret("0189INVALID"), None);
        assert_eq!(
            normalize_totp_secret("otpauth://hotp/Test?secret=GEZDGNBVGY3TQOJQ"),
            None
        );
        assert_eq!(
            normalize_totp_secret("otpauth://totp/Test?issuer=SquareEnix"),
            None
        );
        assert_eq!(
            normalize_totp_secret("otpauth://totp/Test?secret=GEZD%ZZGNBV"),
            None
        );
        assert_eq!(preview_totp("not-valid-0189"), None);

        // Vault set / set_temporary / merge all persist normalized Base32
        let mut vault = CredentialVault::default();
        vault.set(
            "acct-uri",
            AccountCredentials {
                se_id: String::new(),
                se_password: String::new(),
                pol_password: String::new(),
                lsb_username: String::new(),
                lsb_password: String::new(),
                totp_secret: Some(uri.into()),
                lsb_totp_secret: None,
                legacy_totp_secret: None,
            },
        );
        assert_eq!(
            vault.get("acct-uri").and_then(|c| c.totp_secret.as_deref()),
            Some("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
        );

        vault.merge(
            "acct-uri",
            AccountCredentials {
                se_id: String::new(),
                se_password: String::new(),
                pol_password: String::new(),
                lsb_username: String::new(),
                lsb_password: String::new(),
                totp_secret: Some("  jbsw-y3dp ehpk-3pxp ".into()),
                lsb_totp_secret: None,
                legacy_totp_secret: None,
            },
        );
        assert_eq!(
            vault.get("acct-uri").and_then(|c| c.totp_secret.as_deref()),
            Some("JBSWY3DPEHPK3PXP")
        );

        vault.set_temporary(
            "acct-tmp",
            AccountCredentials {
                se_id: String::new(),
                se_password: String::new(),
                pol_password: String::new(),
                lsb_username: String::new(),
                lsb_password: String::new(),
                totp_secret: Some("otpauth://totp/Tmp?secret=jbswy3dpehpk3pxp".into()),
                lsb_totp_secret: None,
                legacy_totp_secret: None,
            },
        );
        assert_eq!(
            vault.get("acct-tmp").and_then(|c| c.totp_secret.as_deref()),
            Some("JBSWY3DPEHPK3PXP")
        );
    }

    #[test]
    fn retry_preserves_explicit_clears_and_other_login_edits() {
        let dir = crate::util::TestDir::new("vault-edit");
        let mut vault = CredentialVault::default();
        let mut both = AccountCredentials::default();
        both.se_password = "retail".into();
        both.totp_secret = Some("JBSWY3DPEHPK3PXP".into());
        both.lsb_username = "player".into();
        both.lsb_password = "private".into();
        vault.save_login(dir.path(), "main", both.clone()).unwrap();

        // Force a real write failure against a non-directory and leave the saved file intact.
        let blocked = dir.join("blocked");
        std::fs::write(&blocked, b"fixture").unwrap();
        let mut edit = both.clone();
        edit.totp_secret = None;
        edit.se_password = "new retail".into();
        assert!(vault.save_login(&blocked, "main", edit).is_err());
        assert!(vault.status("main").pending && !vault.status("main").totp);
        assert_eq!(vault.entries["main"], both);

        let mut second = CredentialVault::load_or_default(dir.path()).unwrap();
        both.lsb_password = "new private".into();
        second.save_login(dir.path(), "main", both.clone()).unwrap();
        let saved = vault.retry_save(dir.path()).unwrap();
        assert!(!saved.status("main").pending);
        let reopened = CredentialVault::load_or_default(dir.path()).unwrap();
        both.totp_secret = None;
        both.se_password = "new retail".into();
        assert_eq!(reopened.get("main"), Some(&both));
    }

    #[test]
    fn retry_applies_a_failed_clear_of_the_only_login_without_deleting_other_edits() {
        for private in [false, true] {
            let dir = crate::util::TestDir::new("vault-clear-retry");
            let mut vault = CredentialVault::default();
            let mut retail = AccountCredentials::default();
            retail.se_password = "retail".into();
            let mut server = AccountCredentials::default();
            server.lsb_username = "player".into();
            server.lsb_password = "private".into();
            let (first, other) = if private { (server, retail) } else { (retail, server) };
            vault.set("separate", first.clone());
            vault.save_login(dir.path(), "only", first.clone()).unwrap();
            let blocked = dir.join("blocked");
            std::fs::write(&blocked, b"fixture").unwrap();
            assert!(vault.clear_login(&blocked, "only", private).is_err());
            assert!(vault.retry_save(&blocked).is_err());
            assert!(vault.status("only").pending && !vault.status("only").has_login(private));
            assert!(vault.delete_account(dir.path(), "separate").is_err());
            let original = CredentialVault::load_or_default(dir.path()).unwrap();
            assert_eq!(original.get("only"), Some(&first));
            let cleared = vault.retry_save(dir.path()).unwrap();
            assert!(cleared.get("only").is_none());
            assert_eq!(cleared.get("separate"), Some(&first));
            assert!(CredentialVault::load_or_default(dir.path()).unwrap().get("only").is_none());
            let mut second = vault.retry_save(dir.path()).unwrap();
            assert!(second.get("only").is_none());

            // Another process may add the other login while a clear is pending.
            second.save_login(dir.path(), "only", first).unwrap();
            vault = CredentialVault::load_or_default(dir.path()).unwrap();
            assert!(vault.clear_login(&blocked, "only", private).is_err());
            second.merge("only", other.clone());
            second.save(dir.path()).unwrap();
            let saved = vault.retry_save(dir.path()).unwrap();
            assert_eq!(saved.get("only"), Some(&other));
            assert_eq!(CredentialVault::load_or_default(dir.path()).unwrap().get("only"), Some(&other));
        }
    }

    #[cfg(windows)]
    #[test]
    fn preview_vault_can_be_copied_only_to_an_empty_destination() {
        let source = crate::util::TestDir::new("preview-vault");
        let destination = crate::util::TestDir::new("preview-copy");
        let mut vault = CredentialVault::default();
        let mut login = AccountCredentials::default();
        login.se_password = "synthetic".into();
        vault.save_login(&source, "test", login.clone()).unwrap();
        let before = std::fs::read(source.join("vault.bin")).unwrap();
        let original = CredentialVault::load_or_default(&source).unwrap();
        original
            .clone()
            .for_new_profile()
            .save(&destination)
            .unwrap();
        assert!(original.for_new_profile().save(&destination).is_err());
        assert_eq!(
            CredentialVault::load_or_default(&destination)
                .unwrap()
                .get("test"),
            Some(&login)
        );
        assert!(std::fs::read(source.join("vault.bin")).unwrap() == before);
    }

    #[test]
    fn stale_profile_keeps_newer_vault_edits_and_retries_nonconflicting_fields() {
        let dir = crate::util::TestDir::new("vault-restored");
        let mut first = CredentialVault::default();
        let mut login = AccountCredentials::default();
        login.se_password = "old".into();
        first.save_login(&dir, "main", login.clone()).unwrap();
        let mut second = CredentialVault::load_or_default(&dir).unwrap();
        let mut newer = login.clone();
        newer.lsb_password = "server".into();
        second.save_login(&dir, "main", newer.clone()).unwrap();
        login.se_password = "edited".into();
        assert!(first.save_login(&dir, "main", login).is_err());
        assert!(first.status("main").pending);
        assert_eq!(
            CredentialVault::load_or_default(&dir).unwrap().get("main"),
            Some(&newer)
        );
        newer.se_password = "edited".into();
        assert_eq!(first.retry_save(&dir).unwrap().get("main"), Some(&newer));
        assert_eq!(
            CredentialVault::load_or_default(&dir).unwrap().get("main"),
            Some(&newer)
        );
    }

    #[test]
    fn retry_does_not_overwrite_a_conflicting_change_or_discard_session_edits() {
        let dir = crate::util::TestDir::new("vault-conflict");
        let mut vault = CredentialVault::default();
        let mut login = AccountCredentials::default();
        login.se_password = "original".into();
        vault.save_login(dir.path(), "main", login.clone()).unwrap();
        let mut second = CredentialVault::load_or_default(dir.path()).unwrap();
        login.se_password = "newer".into();
        second.save_login(dir.path(), "main", login).unwrap();
        vault.access_error = Some("offline".into());
        assert!(vault.clear_login(dir.path(), "main", false).is_err());
        assert!(vault.retry_save(dir.path()).is_err());
        assert!(vault.status("main").pending && !vault.status("main").has_login(false));
        let reopened = CredentialVault::load_or_default(dir.path()).unwrap();
        assert!(reopened.get("main").unwrap().se_password == "newer");
    }

    #[test]
    fn retry_keeps_temporary_login_until_storage_recovers() {
        let dir = crate::util::TestDir::new("vault-retry");
        let path = dir.join("vault.bin");
        std::fs::write(&path, b"unreadable fixture").unwrap();
        let mut session = CredentialVault::default();
        let mut login = AccountCredentials::default();
        login.lsb_username = "test".into();
        login.lsb_password = "fixture".into();
        session.set_temporary("test", login);
        assert!(session.retry_save(dir.path()).is_err());
        assert!(session.status("test").pending && session.status("test").has_login(true));
        assert_eq!(std::fs::read(&path).unwrap(), b"unreadable fixture");

        std::fs::rename(path, dir.join("unreadable")).unwrap();
        let saved = session.retry_save(dir.path()).unwrap();
        assert!(!saved.status("test").pending);
        let reopened = CredentialVault::load_or_default(dir.path()).unwrap();
        assert!(reopened.status("test").has_login(true));
        assert!(!reopened.status("test").has_login(false));
    }

    #[test]
    fn vault_save_refuses_overwrite_when_access_error_set_and_preserves_existing_file() {
        let dir = crate::util::TestDir::new("vault-access-err");
        let sentinel = b"CRV2VLT1-CORRUPT-OR-UNREADABLE-SENTINEL";
        let vault_path = dir.join("vault.bin");
        std::fs::write(&vault_path, sentinel).unwrap();

        let mut vault = CredentialVault {
            access_error: Some("DPAPI decrypt failed".into()),
            ..Default::default()
        };
        vault.set_temporary(
            "acct-1",
            AccountCredentials {
                se_id: "hero".into(),
                se_password: "secret".into(),
                pol_password: String::new(),
                lsb_username: String::new(),
                lsb_password: String::new(),
                totp_secret: None,
                lsb_totp_secret: None,
                legacy_totp_secret: None,
            },
        );
        let err = vault.save(dir.path()).expect_err("save must fail when access_error is set");
        assert!(matches!(err, VaultError::Keyring(_)));
        assert_eq!(
            std::fs::read(&vault_path).unwrap(),
            sentinel,
            "existing vault.bin must never be overwritten while access_error is set"
        );
    }

    #[test]
    fn merge_temporary_preserves_partial_fields_and_unlock_transfers_them() {
        let mut vault = CredentialVault {
            access_error: Some("locked".into()),
            ..Default::default()
        };
        vault.set_temporary(
            "acct-1",
            AccountCredentials {
                se_id: "hero".into(),
                se_password: "SePass!".into(),
                pol_password: String::new(),
                lsb_username: String::new(),
                lsb_password: String::new(),
                totp_secret: None,
                lsb_totp_secret: None,
                legacy_totp_secret: None,
            },
        );
        vault.merge_temporary(
            "acct-1",
            AccountCredentials {
                se_id: String::new(),
                se_password: String::new(),
                pol_password: "PolPass!".into(),
                lsb_username: String::new(),
                lsb_password: String::new(),
                totp_secret: None,
                lsb_totp_secret: None,
                legacy_totp_secret: None,
            },
        );
        let cur = vault.get("acct-1").unwrap();
        assert_eq!(cur.se_id, "hero");
        assert_eq!(cur.se_password, "SePass!");
        assert_eq!(cur.pol_password, "PolPass!");

        let mut unlocked = CredentialVault::default();
        for (id, creds) in vault.take_temporary() {
            unlocked.merge(id, creds);
        }
        let merged = unlocked.get("acct-1").unwrap();
        assert_eq!(merged.se_password, "SePass!");
        assert_eq!(merged.pol_password, "PolPass!");
    }

    #[cfg(not(windows))]
    #[test]
    fn dpapi_unprotect_returns_error_on_non_windows() {
        assert!(dpapi_unprotect(b"not-plaintext-ciphertext").is_err());
    }

    #[test]
    fn normalize_totp_secret_handles_multibyte_utf8_straddling_byte_10() {
        // Multi-byte UTF-8 characters (2-byte 'é', 3-byte '€', 4-byte '🔑') straddling byte 10.
        for sample in [
            "123456789é",
            "12345678€",
            "1234567🔑",
            "otpauth:/é?secret=JBSWY3DPEHPK3PXP",
            "  123456789é  ",
        ] {
            assert!(!sample.trim().is_char_boundary(10));
            assert_eq!(normalize_totp_secret(sample), None);
            assert_eq!(preview_totp_at(sample, 1_700_000_000), None);
        }
        assert_eq!(
            normalize_totp_secret("OTPAUTH://totp/SquareEnix:hero?secret=JBSWY3DPEHPK3PXP"),
            Some("JBSWY3DPEHPK3PXP".into())
        );
    }
}
