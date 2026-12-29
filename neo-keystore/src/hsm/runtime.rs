//! HSM runtime construction and hardware-only initialization.
//!
//! No software signer is accepted as an HSM replacement. Missing features,
//! missing devices, authentication failures, and key discovery failures all
//! abort node wallet initialization instead of falling back to host keys.
//!
//! Phase 9 (F15): operator input (PINs, physical unlock confirmations) is no
//! longer read here. Authentication takes a [`CredentialProvider`], so CLI
//! adapters pass [`ConsoleCredentialProvider`] while library consumers inject
//! their own credential source.

#[cfg(test)]
use crate::hsm::credentials::ConsoleCredentialProvider;
use crate::hsm::credentials::CredentialProvider;
use crate::hsm::{HsmConfig, HsmDeviceInfo, HsmDeviceType, HsmError, HsmKeyInfo, HsmSigner};
use anyhow::{Context, Result, anyhow, bail};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tracing::info;

const MAX_CONCURRENT_HSM_THREADS: usize = 16;
static ACTIVE_HSM_OP_THREADS: AtomicUsize = AtomicUsize::new(0);
#[cfg(any(feature = "hsm-ledger", feature = "hsm-pkcs11"))]
static ACTIVE_HSM_WORKER_THREADS: AtomicUsize = AtomicUsize::new(0);

struct HsmOpPermit;

impl HsmOpPermit {
    fn try_acquire() -> Option<Self> {
        ACTIVE_HSM_OP_THREADS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < MAX_CONCURRENT_HSM_THREADS).then_some(current + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for HsmOpPermit {
    fn drop(&mut self) {
        ACTIVE_HSM_OP_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(any(feature = "hsm-ledger", feature = "hsm-pkcs11"))]
struct HsmWorkerPermit;

#[cfg(any(feature = "hsm-ledger", feature = "hsm-pkcs11"))]
impl HsmWorkerPermit {
    fn try_acquire() -> Option<Self> {
        ACTIVE_HSM_WORKER_THREADS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < MAX_CONCURRENT_HSM_THREADS).then_some(current + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

#[cfg(any(feature = "hsm-ledger", feature = "hsm-pkcs11"))]
impl Drop for HsmWorkerPermit {
    fn drop(&mut self) {
        ACTIVE_HSM_WORKER_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(any(feature = "hsm-ledger", all(test, feature = "hsm-pkcs11")))]
pub(crate) async fn spawn_hardware_blocking<T, F>(op: F) -> crate::hsm::HsmResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> crate::hsm::HsmResult<T> + Send + 'static,
{
    let permit = HsmWorkerPermit::try_acquire().ok_or_else(|| {
        HsmError::DeviceError("Too many concurrent HSM hardware operations".to_string())
    })?;
    let (tx, rx) = futures::channel::oneshot::channel();
    std::thread::Builder::new()
        .name("neo-hsm-hw".to_string())
        .spawn(move || {
            let _permit = permit;
            let _ = tx.send(op());
        })
        .map_err(|e| HsmError::DeviceError(format!("Failed to spawn HSM worker thread: {e}")))?;

    rx.await.map_err(|_| {
        HsmError::DeviceError("HSM hardware worker terminated without a response".to_string())
    })?
}

#[cfg(any(feature = "hsm-pkcs11", all(test, feature = "hsm-ledger")))]
pub(crate) async fn spawn_hardware_blocking_with_timeout<T, F>(
    timeout: std::time::Duration,
    op: F,
) -> crate::hsm::HsmResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> crate::hsm::HsmResult<T> + Send + 'static,
{
    let permit = HsmWorkerPermit::try_acquire().ok_or_else(|| {
        HsmError::DeviceError("Too many concurrent HSM hardware operations".to_string())
    })?;
    let timeout_msg = || {
        HsmError::DeviceError(format!(
            "HSM hardware operation timed out after {} ms",
            timeout.as_millis()
        ))
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        let (tx, rx) = futures::channel::oneshot::channel();
        std::thread::Builder::new()
            .name("neo-hsm-hw".to_string())
            .spawn(move || {
                let _permit = permit;
                let _ = tx.send(op());
            })
            .map_err(|e| {
                HsmError::DeviceError(format!("Failed to spawn HSM worker thread: {e}"))
            })?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(HsmError::DeviceError(
                "HSM hardware worker terminated without a response".to_string(),
            )),
            Err(_) => Err(timeout_msg()),
        }
    } else {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("neo-hsm-hw".to_string())
            .spawn(move || {
                let _permit = permit;
                let _ = tx.send(op());
            })
            .map_err(|e| {
                HsmError::DeviceError(format!("Failed to spawn HSM worker thread: {e}"))
            })?;
        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(timeout_msg()),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(HsmError::DeviceError(
                "HSM hardware worker terminated without a response".to_string(),
            )),
        }
    }
}

/// Initialized HSM state shared with the wallet adapter.
pub struct HsmRuntime {
    /// Authenticated hardware signer.
    pub signer: Arc<dyn HsmSigner>,
    /// Key explicitly selected or discovered after device authentication.
    pub active_key: HsmKeyInfo,
    /// Address version for the active network.
    pub address_version: u8,
}

impl std::fmt::Debug for HsmRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HsmRuntime")
            .field("device_info", self.signer.device_info())
            .field("active_key", &self.active_key)
            .field("address_version", &self.address_version)
            .finish_non_exhaustive()
    }
}

impl HsmRuntime {
    /// Returns information reported by the connected hardware device.
    pub fn device_info(&self) -> &HsmDeviceInfo {
        self.signer.device_info()
    }

    /// Returns whether the hardware signer completed authentication.
    pub fn is_ready(&self) -> bool {
        self.signer.is_ready()
    }
}

/// Initializes an HSM from a validated configuration.
///
/// Operator input is read exclusively through `credentials`; nothing in this
/// module touches a terminal. Pass [`ConsoleCredentialProvider`] for the
/// historical interactive behavior, or a custom [`CredentialProvider`] to
/// supply credentials from elsewhere.
///
/// Phase 3 S6b: the CLI mapping (`initialize_hsm(NodeCli)`) stays in neo-node;
/// this crate owns the hardware-only initialization policy.
// With both hardware backends disabled every match arm bails (fail-closed),
// so the post-authentication path is unreachable by construction.
#[cfg_attr(
    not(any(feature = "hsm-ledger", feature = "hsm-pkcs11")),
    allow(unreachable_code, unused_variables)
)]
pub async fn initialize_with_config(
    config: HsmConfig,
    address_version: u8,
    credentials: &dyn CredentialProvider,
) -> Result<HsmRuntime> {
    if config.max_pin_attempts == 0 {
        bail!("HSM max_pin_attempts must be greater than zero");
    }
    if config.timeout_ms == 0 {
        bail!("HSM timeout_ms must be greater than zero");
    }
    if config.device_type == HsmDeviceType::Pkcs11 && config.skip_pin {
        bail!("PKCS#11 PIN authentication cannot be skipped");
    }

    info!(
        target: "neo::hsm",
        device = %config.device_type,
        slot = config.slot,
        "Initializing hardware wallet"
    );

    let signer: Arc<dyn HsmSigner> = match config.device_type {
        HsmDeviceType::Ledger => {
            #[cfg(feature = "hsm-ledger")]
            {
                let device_index = u32::try_from(config.slot)
                    .context("Ledger device index exceeds the supported range")?;
                Arc::new(
                    crate::hsm::LedgerSigner::new_with_timeout(device_index, config.timeout_ms)
                        .context("failed to initialize Ledger device")?,
                )
            }
            #[cfg(not(feature = "hsm-ledger"))]
            {
                bail!("Ledger support is not enabled; rebuild with --features hsm-ledger");
            }
        }
        HsmDeviceType::Pkcs11 => {
            #[cfg(feature = "hsm-pkcs11")]
            {
                let library_path = config.pkcs11_lib.as_deref().ok_or_else(|| {
                    anyhow!("PKCS#11 library path is required (--hsm-pkcs11-lib)")
                })?;
                Arc::new(
                    crate::hsm::Pkcs11Signer::new_with_timeout(
                        library_path,
                        config.slot,
                        config.timeout_ms,
                    )
                    .context("failed to initialize PKCS#11 device")?,
                )
            }
            #[cfg(not(feature = "hsm-pkcs11"))]
            {
                bail!("PKCS#11 support is not enabled; rebuild with --features hsm-pkcs11");
            }
        }
    };

    authenticate(&*signer, &config, credentials).await?;
    if !signer.is_ready() {
        bail!("HSM authentication completed without a ready device");
    }
    if !signer
        .verify_device()
        .await
        .context("failed to verify HSM device")?
    {
        bail!("HSM device verification failed");
    }

    let active_key = match config.key_id.as_deref() {
        Some(key_id) => signer
            .get_key(key_id)
            .await
            .with_context(|| format!("failed to load HSM key {key_id}"))?,
        None => {
            let key_id = signer
                .default_key_id()
                .await
                .context("HSM did not provide a usable default key")?;
            signer
                .get_key(&key_id)
                .await
                .with_context(|| format!("failed to load HSM key {key_id}"))?
        }
    };

    info!(
        target: "neo::hsm",
        device = %config.device_type,
        key_id = %active_key.key_id,
        address = %active_key.neo_address(address_version),
        "Hardware wallet initialized"
    );

    Ok(HsmRuntime {
        signer,
        active_key,
        address_version,
    })
}

async fn authenticate(
    signer: &dyn HsmSigner,
    config: &HsmConfig,
    credentials: &dyn CredentialProvider,
) -> Result<()> {
    match config.device_type {
        HsmDeviceType::Ledger => {
            if !config.skip_pin {
                credentials
                    .confirm_device_unlock("Ledger")
                    .context("failed to confirm Ledger unlock")?;
            }
            signer
                .unlock("")
                .await
                .context("Ledger is not unlocked or the Neo app is not open")?;
        }
        HsmDeviceType::Pkcs11 => {
            let device = signer.device_info();
            let device_name = format!("{} {}", device.manufacturer, device.model);
            let mut last_error = None;
            for attempt in 1..=config.max_pin_attempts {
                let pin = credentials
                    .request_pin(&device_name)
                    .context("failed to acquire PKCS#11 PIN")?;
                match signer.unlock(pin.as_str()).await {
                    Ok(()) => return Ok(()),
                    Err(HsmError::InvalidPin) if attempt < config.max_pin_attempts => {
                        eprintln!("Invalid PIN. Attempt {attempt}/{}", config.max_pin_attempts);
                        last_error = Some(HsmError::InvalidPin);
                    }
                    Err(error) => return Err(error).context("failed to unlock PKCS#11 device"),
                }
            }
            return Err(last_error.unwrap_or(HsmError::PinRequired))
                .context("PKCS#11 authentication attempts exhausted");
        }
    }
    Ok(())
}

/// Runs an async hardware operation on a dedicated thread.
///
/// The public wallet interface is synchronous and may be called either inside
/// or outside Tokio. A dedicated thread avoids nested-runtime and
/// `block_in_place` panics while keeping blocking USB/PKCS#11 work off the
/// caller's async executor thread.
pub fn run_hardware_operation<F>(future: F) -> Result<F::Output>
where
    F: Future + Send,
    F::Output: Send,
{
    let permit = HsmOpPermit::try_acquire()
        .ok_or_else(|| anyhow!("Too many concurrent HSM hardware operations"))?;
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("neo-hsm-op".to_string())
            .spawn_scoped(scope, move || {
                let _permit = permit;
                futures::executor::block_on(future)
            })
            .map_err(|e| anyhow!("Failed to spawn HSM operation thread: {e}"))?;
        handle
            .join()
            .map_err(|_| anyhow!("HSM operation thread panicked"))
    })
}

/// Prints non-secret HSM status information.
pub fn print_hsm_status(runtime: &HsmRuntime) {
    let info = runtime.device_info();
    println!("HSM Status:");
    println!("  Device: {} {}", info.manufacturer, info.model);
    println!("  Type: {}", info.device_type);
    println!("  Connected: {}", info.is_connected);
    println!("  Ready: {}", runtime.is_ready());
    println!("  Active Key: {}", runtime.active_key.key_id);
    println!(
        "  Address: {}",
        runtime.active_key.neo_address(runtime.address_version)
    );
}

#[cfg(test)]
pub(crate) fn hsm_permit_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pkcs11_pin_bypass_is_rejected_before_loading_a_library() {
        let config = HsmConfig::pkcs11(
            std::path::PathBuf::from("this-library-must-not-be-loaded.dll"),
            0,
        )
        .with_skip_pin(true);

        let Err(error) = initialize_with_config(config, 0x35, &ConsoleCredentialProvider).await
        else {
            panic!("PIN bypass must fail closed");
        };
        assert!(error.to_string().contains("cannot be skipped"));
    }

    #[cfg(not(feature = "hsm-ledger"))]
    #[tokio::test]
    async fn ledger_feature_is_required_without_software_fallback() {
        let Err(error) =
            initialize_with_config(HsmConfig::ledger(0), 0x35, &ConsoleCredentialProvider).await
        else {
            panic!("missing Ledger feature must fail closed");
        };
        assert!(error.to_string().contains("hsm-ledger"));
    }

    #[test]
    fn hardware_operation_runs_inside_current_thread_tokio_runtime() {
        let _guard = hsm_permit_test_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let value = run_hardware_operation(async { 42 }).expect("hardware operation");
            assert_eq!(value, 42);
        });
    }

    #[cfg(any(feature = "hsm-ledger", feature = "hsm-pkcs11"))]
    #[test]
    fn test_hsm_timeout_non_tokio() {
        let _guard = hsm_permit_test_lock();
        let release =
            std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let worker_release = std::sync::Arc::clone(&release);
        let res: crate::hsm::HsmResult<()> = run_hardware_operation(async move {
            spawn_hardware_blocking_with_timeout(std::time::Duration::from_millis(25), move || {
                let (lock, cv) = &*worker_release;
                let mut done = lock.lock().unwrap();
                while !*done {
                    done = cv.wait(done).unwrap();
                }
                Ok(())
            })
            .await
        })
        .expect("outer op");
        assert!(res.unwrap_err().to_string().contains("timed out"));
        let (lock, cv) = &*release;
        *lock.lock().unwrap() = true;
        cv.notify_all();
        // Wait for the worker thread to drop its permit before releasing LOCK.
        while ACTIVE_HSM_WORKER_THREADS.load(Ordering::Acquire) > 0 {
            std::thread::yield_now();
        }
    }

    #[cfg(any(feature = "hsm-ledger", feature = "hsm-pkcs11"))]
    #[test]
    fn test_hsm_no_double_permit_deadlock() {
        let _guard = hsm_permit_test_lock();
        let wait_start = std::time::Instant::now();
        while (ACTIVE_HSM_OP_THREADS.load(Ordering::Acquire) > 0
            || ACTIVE_HSM_WORKER_THREADS.load(Ordering::Acquire) > 0)
            && wait_start.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::yield_now();
        }
        let state = std::sync::Arc::new((std::sync::Mutex::new(0usize), std::sync::Condvar::new()));
        let mut handles = Vec::with_capacity(MAX_CONCURRENT_HSM_THREADS);
        for _ in 0..MAX_CONCURRENT_HSM_THREADS {
            let st = std::sync::Arc::clone(&state);
            handles.push(std::thread::spawn(move || {
                run_hardware_operation(async move {
                    spawn_hardware_blocking(move || {
                        let (lock, cv) = &*st;
                        let mut count = lock.lock().unwrap();
                        *count += 1;
                        cv.notify_all();
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        while *count < MAX_CONCURRENT_HSM_THREADS {
                            let rem = deadline.saturating_duration_since(std::time::Instant::now());
                            assert!(!rem.is_zero(), "HSM workers did not all enter concurrently");
                            count = cv.wait_timeout(count, rem).unwrap().0;
                        }
                        Ok::<usize, HsmError>(1)
                    })
                    .await
                })
                .expect("outer op")
                .expect("inner worker")
            }));
        }
        let sum: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(sum, MAX_CONCURRENT_HSM_THREADS);
    }
}
