#![allow(unsafe_code)]
//! PKCS#11 HSM signer implementation

use crate::hsm::device::{HsmDeviceInfo, HsmDeviceType};
use crate::hsm::error::{HsmError, HsmResult};
use crate::hsm::signer::{
    DeviceState, HsmKeyInfo, HsmSigner, normalize_public_key, script_hash_from_public_key,
};
use async_trait::async_trait;
use parking_lot::Mutex;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use zeroize::Zeroizing;

use cryptoki::{
    context::{CInitializeArgs, CInitializeFlags, Pkcs11},
    mechanism::Mechanism,
    object::{Attribute, AttributeType, ObjectClass, ObjectHandle},
    session::{Session, UserType},
    types::AuthPin,
};
use neo_cryptography::{Crypto, Hex, Secp256r1Crypto};

/// Thread-safe wrapper around cryptoki's `Pkcs11` context.
///
/// `cryptoki::context::Pkcs11` holds raw FFI pointers and is conservatively
/// `!Send + !Sync`. Safety: the context is initialized with
/// `CInitializeArgs::OsThreads` (PKCS#11 `CKF_OS_LOCKING_OK`), under which the
/// PKCS#11 v2.40 specification (section 2.2.2) requires the library to use OS
/// locking primitives so its function entry points are thread-safe.
struct ThreadSafePkcs11(Pkcs11);
// SAFETY: Initialized with `CKF_OS_LOCKING_OK` (`CInitializeArgs::OsThreads`),
// so PKCS#11 v2.40 §2.2.2 guarantees library entry points are thread-safe.
unsafe impl Send for ThreadSafePkcs11 {}
// SAFETY: Initialized with `CKF_OS_LOCKING_OK` (`CInitializeArgs::OsThreads`),
// so PKCS#11 v2.40 §2.2.2 guarantees library entry points are thread-safe.
unsafe impl Sync for ThreadSafePkcs11 {}

/// Thread-safe wrapper around cryptoki's `Session`.
///
/// Safety: the session is only ever reached through the
/// `Mutex<Option<ThreadSafeSession>>` on `Pkcs11Signer`, which serializes every
/// PKCS#11 call made through it, and the underlying PKCS#11 library is
/// initialized with `CKF_OS_LOCKING_OK` (see [`ThreadSafePkcs11`]).
struct ThreadSafeSession(Session);
// SAFETY: The session is only moved across threads while exclusively owned
// inside `Pkcs11Inner`'s `Mutex` (which provides `Sync` without claiming
// concurrent `&ThreadSafeSession` access is safe).
unsafe impl Send for ThreadSafeSession {}

/// PKCS#11 HSM signer
pub struct Pkcs11Signer {
    inner: Arc<Pkcs11Inner>,
}

struct Pkcs11Inner {
    device_info: HsmDeviceInfo,
    ctx: ThreadSafePkcs11,
    slot_index: u64,
    /// The single open session handle, guarded by a `Mutex`.
    ///
    /// A PKCS#11 session is a stateful handle into the token: object searches,
    /// attribute reads and `C_Sign*` calls all address the same session state.
    /// Issuing them concurrently on one handle is a data race inside the
    /// provider - the results (or the handle itself) may be corrupted, and the
    /// `!Send` FFI pointers are not protected by `CKF_OS_LOCKING_OK` (that flag
    /// only makes *distinct* entry points safe to call from different threads).
    ///
    /// The guard is therefore a `Mutex`, not a `RwLock`: every operation that
    /// touches the session holds it exclusively for its whole duration, so
    /// compound sequences such as "find the key object, then sign with it"
    /// cannot interleave with another caller's PKCS#11 calls.
    session: Mutex<Option<ThreadSafeSession>>,
    lock_epoch: AtomicU64,
    timeout: std::time::Duration,
    state: DeviceState,
}

impl std::fmt::Debug for Pkcs11Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pkcs11Signer")
            .field("device_info", &self.inner.device_info)
            .field("slot_index", &self.inner.slot_index)
            .finish_non_exhaustive()
    }
}

impl Pkcs11Signer {
    /// Create a new PKCS#11 signer with the default 30-second operation timeout.
    ///
    /// # Arguments
    /// * `library_path` - Path to the PKCS#11 library (.so/.dll)
    /// * `slot` - Slot index to use
    pub fn new(library_path: &Path, slot: u64) -> HsmResult<Self> {
        Self::new_with_timeout(
            library_path,
            slot,
            crate::hsm::HsmConfig::default().timeout_ms,
        )
    }

    /// Create a new PKCS#11 signer with an explicit per-operation timeout in milliseconds.
    pub fn new_with_timeout(library_path: &Path, slot: u64, timeout_ms: u64) -> HsmResult<Self> {
        if timeout_ms == 0 {
            return Err(HsmError::InitFailed(
                "PKCS#11 timeout must be greater than zero".to_string(),
            ));
        }
        let timeout = std::time::Duration::from_millis(timeout_ms);
        let ctx = Pkcs11::new(library_path)
            .map_err(|e| HsmError::Pkcs11Error(format!("Failed to load library: {e}")))?;

        ctx.initialize(CInitializeArgs::new(CInitializeFlags::OS_LOCKING_OK))
            .map_err(|e| HsmError::Pkcs11Error(format!("Failed to initialize: {e}")))?;

        let slots = ctx
            .get_slots_with_token()
            .map_err(|e| HsmError::Pkcs11Error(format!("Failed to get slots: {e}")))?;

        let slot_obj = slots.get(slot as usize).ok_or_else(|| {
            HsmError::DeviceNotFound(format!(
                "Slot {slot} not found. {} slot(s) available.",
                slots.len()
            ))
        })?;

        let token_info = ctx
            .get_token_info(*slot_obj)
            .map_err(|e| HsmError::Pkcs11Error(format!("Failed to get token info: {e}")))?;

        let device_info = HsmDeviceInfo {
            device_type: HsmDeviceType::Pkcs11,
            manufacturer: token_info.manufacturer_id().trim().to_string(),
            model: token_info.model().trim().to_string(),
            serial_number: Some(token_info.serial_number().trim().to_string()),
            firmware_version: Some(format!(
                "{}.{}",
                token_info.firmware_version().major(),
                token_info.firmware_version().minor()
            )),
            is_connected: true,
            requires_pin: true,
        };

        Ok(Self {
            inner: Arc::new(Pkcs11Inner {
                device_info,
                ctx: ThreadSafePkcs11(ctx),
                slot_index: slot,
                session: Mutex::new(None),
                lock_epoch: AtomicU64::new(0),
                timeout,
                state: DeviceState::new(),
            }),
        })
    }
}

impl Pkcs11Inner {
    /// Get the slot object for the configured slot index
    fn get_slot(&self) -> HsmResult<cryptoki::slot::Slot> {
        let slots = self
            .ctx
            .0
            .get_slots_with_token()
            .map_err(|e| HsmError::Pkcs11Error(e.to_string()))?;

        slots
            .get(self.slot_index as usize)
            .copied()
            .ok_or_else(|| HsmError::DeviceNotFound(format!("Slot {}", self.slot_index)))
    }

    /// Find the object of `class` by its label, or else by its hex-encoded ID.
    fn find_key(
        &self,
        session: &Session,
        class: ObjectClass,
        key_id: &str,
    ) -> HsmResult<ObjectHandle> {
        if key_id.is_empty() {
            return Err(HsmError::KeyNotFound(String::new()));
        }

        let first_match = |template: &[Attribute]| {
            session
                .find_objects(template)
                .map(|objects| objects.first().copied())
                .map_err(|e| HsmError::Pkcs11Error(e.to_string()))
        };

        // Try to find by label first
        if let Some(obj) = first_match(&[
            Attribute::Class(class),
            Attribute::Label(key_id.as_bytes().to_vec()),
        ])? {
            return Ok(obj);
        }

        // Fall back to the ID (hex-encoded)
        if let Ok(id_bytes) = Hex::try_decode(key_id)
            && !id_bytes.is_empty()
            && let Some(obj) = first_match(&[Attribute::Class(class), Attribute::Id(id_bytes)])?
        {
            return Ok(obj);
        }

        Err(HsmError::KeyNotFound(key_id.to_string()))
    }

    /// Runs `operation` while holding the session lock, so that a compound
    /// sequence of PKCS#11 calls cannot interleave with another caller's.
    fn with_session<T>(&self, operation: impl FnOnce(&Session) -> HsmResult<T>) -> HsmResult<T> {
        let guard = self.session.lock();
        let session = guard
            .as_ref()
            .map(|guarded| &guarded.0)
            .ok_or(HsmError::NotInitialized)?;
        operation(session)
    }

    /// Get key info from a key handle
    fn get_key_info_from_handle(
        &self,
        session: &Session,
        handle: ObjectHandle,
    ) -> HsmResult<HsmKeyInfo> {
        let attrs = session
            .get_attributes(
                handle,
                &[
                    AttributeType::Label,
                    AttributeType::Id,
                    AttributeType::EcPoint,
                    AttributeType::EcParams,
                ],
            )
            .map_err(|e| HsmError::Pkcs11Error(e.to_string()))?;

        let mut label_bytes: Option<Vec<u8>> = None;
        let mut id_bytes: Option<Vec<u8>> = None;
        let mut public_key: Option<Vec<u8>> = None;

        for attr in attrs {
            match attr {
                Attribute::Label(l) => {
                    label_bytes = Some(l);
                }
                Attribute::Id(id) => {
                    id_bytes = Some(id);
                }
                Attribute::EcPoint(point) => {
                    // EC point is DER-encoded, extract the raw point
                    public_key = Some(self.extract_ec_point(&point)?);
                }
                Attribute::EcParams(params) => {
                    self.validate_ec_params(&params)?;
                }
                _ => {}
            }
        }

        let (key_id, label) = resolve_key_identity(label_bytes, id_bytes)?;

        let public_key = public_key
            .ok_or_else(|| HsmError::Pkcs11Error("Could not get public key".to_string()))?;

        let public_key = normalize_public_key(&public_key)?;
        let script_hash = script_hash_from_public_key(&public_key)?;

        let mut info = HsmKeyInfo::new(key_id, public_key, script_hash);
        if let Some(l) = label {
            info = info.with_label(l);
        }

        Ok(info)
    }

    /// Extract raw EC point from DER-encoded EC point
    fn extract_ec_point(&self, der: &[u8]) -> HsmResult<Vec<u8>> {
        if der.is_empty() {
            return Err(HsmError::InvalidKeyFormat("EC point is empty".to_string()));
        }

        let point = if der.len() == 65 && der[0] == 0x04 {
            der
        } else if der[0] == 0x04 {
            match self.decode_der_octet_string(der) {
                Ok(Some(point)) => point,
                Ok(None) => der,
                Err(err) => return Err(err),
            }
        } else {
            der
        };

        normalize_public_key(point)
    }

    // Explicit lifetime: the returned slice borrows from `der`, not from
    // `&self` (default elision would tie the output to `&self` and fail to
    // compile - this module is feature-gated behind `pkcs11` and had never
    // been compiled).
    fn decode_der_octet_string<'a>(&self, der: &'a [u8]) -> HsmResult<Option<&'a [u8]>> {
        if der.len() < 2 || der[0] != 0x04 {
            return Ok(None);
        }

        let (len, offset) = match der[1] {
            len if len & 0x80 == 0 => (len as usize, 2usize),
            0x81 => {
                if der.len() < 3 || der[2] < 0x80 {
                    return Err(HsmError::InvalidKeyFormat(
                        "Invalid DER length for EC point".to_string(),
                    ));
                }
                (der[2] as usize, 3)
            }
            0x82 => {
                if der.len() < 4 {
                    return Err(HsmError::InvalidKeyFormat(
                        "Invalid DER length for EC point".to_string(),
                    ));
                }
                let len = ((der[2] as usize) << 8) | (der[3] as usize);
                if len < 0x100 {
                    return Err(HsmError::InvalidKeyFormat(
                        "Non-canonical DER length for EC point".to_string(),
                    ));
                }
                (len, 4)
            }
            _ => return Ok(None),
        };

        if offset.checked_add(len) != Some(der.len()) {
            return Err(HsmError::InvalidKeyFormat(
                "Invalid DER octet string length for EC point".to_string(),
            ));
        }

        let point = &der[offset..offset + len];
        if point.len() == 33 || point.len() == 65 {
            Ok(Some(point))
        } else {
            Ok(None)
        }
    }

    fn validate_ec_params(&self, params: &[u8]) -> HsmResult<()> {
        const SECP256R1_DER: &[u8] = &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
        const SECP256R1_RAW: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];

        if params == SECP256R1_DER || params == SECP256R1_RAW {
            Ok(())
        } else {
            Err(HsmError::InvalidKeyFormat(format!(
                "Unsupported EC params (expected secp256r1), got {}",
                Hex::encode(params)
            )))
        }
    }

    fn open_and_login_session(&self, pin: &str) -> HsmResult<Session> {
        let slot = self.get_slot()?;

        let session = self
            .ctx
            .0
            .open_rw_session(slot)
            .map_err(|e| HsmError::Pkcs11Error(format!("Failed to open session: {e}")))?;

        let auth_pin = AuthPin::new(pin.to_string().into_boxed_str());
        session
            .login(UserType::User, Some(&auth_pin))
            .map_err(|e| {
                let err_str = e.to_string();
                if err_str.contains("PIN_INCORRECT") || err_str.contains("CKR_PIN_INCORRECT") {
                    HsmError::InvalidPin
                } else if err_str.contains("PIN_LOCKED") || err_str.contains("CKR_PIN_LOCKED") {
                    HsmError::PinLocked
                } else {
                    HsmError::Pkcs11Error(format!("Login failed: {e}"))
                }
            })?;

        Ok(session)
    }
}

#[async_trait]
impl HsmSigner for Pkcs11Signer {
    fn device_info(&self) -> &HsmDeviceInfo {
        &self.inner.device_info
    }

    fn is_ready(&self) -> bool {
        self.inner.state.is_ready()
    }

    async fn unlock(&self, pin: &str) -> HsmResult<()> {
        let inner = Arc::clone(&self.inner);
        let timeout = inner.timeout;
        let epoch = inner.lock_epoch.load(Ordering::Acquire);
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut cancel_guard = CancelOnDrop {
            cancelled: Arc::clone(&cancelled),
            armed: true,
        };
        let cancelled_worker = Arc::clone(&cancelled);
        let pin = Zeroizing::new(pin.to_string());
        let res = crate::hsm::runtime::spawn_hardware_blocking_with_timeout(timeout, move || {
            let mut guard = inner.session.lock();
            if should_abort_unlock(&cancelled_worker, &inner.lock_epoch, epoch) {
                return Err(HsmError::DeviceError(
                    "PKCS#11 unlock cancelled after timeout or lock".to_string(),
                ));
            }
            if let Some(prev) = guard.take() {
                let _ = prev.0.logout();
                drop(prev);
            }
            let session = match inner.open_and_login_session(&pin) {
                Ok(session) => session,
                Err(err) => {
                    inner.state.lock();
                    return Err(err);
                }
            };
            if should_abort_unlock(&cancelled_worker, &inner.lock_epoch, epoch) {
                let _ = session.logout();
                drop(session);
                inner.state.lock();
                return Err(HsmError::DeviceError(
                    "PKCS#11 unlock cancelled after timeout or lock".to_string(),
                ));
            }

            *guard = Some(ThreadSafeSession(session));
            inner.state.activated("PKCS#11", &inner.device_info);

            Ok(())
        })
        .await;
        if res.is_ok() {
            cancel_guard.armed = false;
        }
        res
    }

    async fn verify_pin(&self, pin: &str) -> HsmResult<()> {
        let inner = Arc::clone(&self.inner);
        let timeout = inner.timeout;
        let pin = Zeroizing::new(pin.to_string());
        crate::hsm::runtime::spawn_hardware_blocking_with_timeout(timeout, move || {
            let _guard = inner.session.lock();
            if !inner.state.is_locked() {
                return Err(HsmError::DeviceError(
                    "Cannot verify PKCS#11 PIN while session is already unlocked".to_string(),
                ));
            }
            // Authenticate on a disposable local session while holding `inner.session`
            // so concurrent callers never observe a transient unlocked session or
            // race between the lock check and logout.
            let session = inner.open_and_login_session(&pin)?;
            let _ = session.logout();
            Ok(())
        })
        .await
    }

    fn lock(&self) {
        self.inner.lock_epoch.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.inner.session.lock();
        if let Some(session) = guard.take() {
            let _ = session.0.logout();
        }
        self.inner.state.lock();
    }

    fn is_locked(&self) -> bool {
        self.inner.state.is_locked()
    }

    async fn list_keys(&self) -> HsmResult<Vec<HsmKeyInfo>> {
        let inner = Arc::clone(&self.inner);
        let timeout = inner.timeout;
        crate::hsm::runtime::spawn_hardware_blocking_with_timeout(timeout, move || {
            // Exclusive access: object enumeration walks the session's object list.
            inner.with_session(|session| {
                // Find all EC public keys (easier to enumerate than private keys)
                let template = vec![Attribute::Class(ObjectClass::PUBLIC_KEY)];

                let objects = session
                    .find_objects(&template)
                    .map_err(|e| HsmError::Pkcs11Error(e.to_string()))?;

                let mut keys = Vec::new();
                for obj in objects {
                    if let Ok(key_info) = inner.get_key_info_from_handle(session, obj) {
                        keys.push(key_info);
                    }
                }

                Ok(keys)
            })
        })
        .await
    }

    async fn get_key(&self, key_id: &str) -> HsmResult<HsmKeyInfo> {
        let inner = Arc::clone(&self.inner);
        let timeout = inner.timeout;
        let key_id = key_id.to_string();
        crate::hsm::runtime::spawn_hardware_blocking_with_timeout(timeout, move || {
            // Exclusive access: object lookup and attribute reads share the session.
            inner.with_session(|session| {
                let handle = inner.find_key(session, ObjectClass::PUBLIC_KEY, &key_id)?;
                inner.get_key_info_from_handle(session, handle)
            })
        })
        .await
    }

    async fn sign(&self, key_id: &str, data: &[u8]) -> HsmResult<Vec<u8>> {
        if self.is_locked() {
            return Err(HsmError::PinRequired);
        }

        let inner = Arc::clone(&self.inner);
        let timeout = inner.timeout;
        let key_id = key_id.to_string();
        let data = data.to_vec();
        crate::hsm::runtime::spawn_hardware_blocking_with_timeout(timeout, move || {
            // The guard is held across both the private-key lookup and the signing
            // call: two callers must never operate on the same session handle at the
            // same time.
            inner.with_session(|session| {
                let key_handle = inner.find_key(session, ObjectClass::PRIVATE_KEY, &key_id)?;

                // Use ECDSA mechanism for secp256r1
                let mechanism = Mechanism::Ecdsa;

                let digest = Crypto::sha256(&data);
                // PKCS#11 CKM_ECDSA normally returns 64-byte raw `r || s`, while some
                // tokens return ASN.1 DER. Validate scalars and normalize to low-S.
                let signature = session
                    .sign(&mechanism, key_handle, &digest)
                    .map_err(|e| HsmError::SigningFailed(e.to_string()))?;
                if signature.len() == 64 {
                    Secp256r1Crypto::normalize_signature(&signature)
                        .map(|raw| raw.to_vec())
                        .map_err(|e| HsmError::SigningFailed(e.to_string()))
                } else {
                    crate::hsm::der::signature_to_raw(&signature)
                }
            })
        })
        .await
    }

    async fn get_public_key(&self, key_id: &str) -> HsmResult<Vec<u8>> {
        let key = self.get_key(key_id).await?;
        Ok(key.public_key)
    }

    async fn verify_device(&self) -> HsmResult<bool> {
        Ok(self.is_ready())
    }
}

struct CancelOnDrop {
    cancelled: Arc<AtomicBool>,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

fn should_abort_unlock(
    cancelled: &AtomicBool,
    lock_epoch: &AtomicU64,
    expected_epoch: u64,
) -> bool {
    cancelled.load(Ordering::Acquire) || lock_epoch.load(Ordering::Acquire) != expected_epoch
}

fn resolve_key_identity(
    label: Option<Vec<u8>>,
    id: Option<Vec<u8>>,
) -> HsmResult<(String, Option<String>)> {
    let label =
        label.and_then(|l| (!l.is_empty()).then(|| String::from_utf8_lossy(&l).to_string()));
    let key_id = id.and_then(|b| (!b.is_empty()).then(|| Hex::encode(&b)));
    let key_id = key_id
        .or_else(|| label.clone())
        .ok_or_else(|| HsmError::Pkcs11Error("Key has no label or ID".to_string()))?;
    Ok((key_id, label))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_key_identity_ignores_empty_id_and_label() {
        let (key_id, label) =
            resolve_key_identity(Some(b"validator-b".to_vec()), Some(vec![])).unwrap();
        assert_eq!(key_id, "validator-b");
        assert_eq!(label.as_deref(), Some("validator-b"));

        let (key_id, label) =
            resolve_key_identity(Some(b"validator-b".to_vec()), Some(vec![0xab, 0xcd])).unwrap();
        assert_eq!(key_id, "abcd");
        assert_eq!(label.as_deref(), Some("validator-b"));

        assert!(matches!(
            resolve_key_identity(Some(vec![]), Some(vec![])),
            Err(HsmError::Pkcs11Error(_))
        ));
        assert!(matches!(
            resolve_key_identity(None, None),
            Err(HsmError::Pkcs11Error(_))
        ));
    }

    #[test]
    fn unlock_abort_guard_trips_on_cancel_or_lock_epoch() {
        let cancelled = AtomicBool::new(false);
        let lock_epoch = AtomicU64::new(3);
        assert!(!should_abort_unlock(&cancelled, &lock_epoch, 3));

        cancelled.store(true, Ordering::Release);
        assert!(should_abort_unlock(&cancelled, &lock_epoch, 3));

        cancelled.store(false, Ordering::Release);
        lock_epoch.fetch_add(1, Ordering::AcqRel);
        assert!(should_abort_unlock(&cancelled, &lock_epoch, 3));
        assert!(!should_abort_unlock(&cancelled, &lock_epoch, 4));
    }

    #[test]
    fn cancel_on_drop_sets_flag_unless_disarmed() {
        let flag = Arc::new(AtomicBool::new(false));
        {
            let mut guard = CancelOnDrop {
                cancelled: Arc::clone(&flag),
                armed: true,
            };
            guard.armed = false;
        }
        assert!(!flag.load(Ordering::Acquire));

        {
            let _guard = CancelOnDrop {
                cancelled: Arc::clone(&flag),
                armed: true,
            };
        }
        assert!(flag.load(Ordering::Acquire));
    }
}
