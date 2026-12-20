//! Ledger hardware wallet signer implementation

use crate::hsm::device::{HsmDeviceInfo, HsmDeviceType};
use crate::hsm::error::{HsmError, HsmResult};
use crate::hsm::signer::{
    DeviceState, HsmKeyInfo, HsmSigner, normalize_public_key, script_hash_from_public_key,
};
use async_trait::async_trait;
use hidapi::HidApi;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Ledger USB Vendor ID
const LEDGER_VENDOR_ID: u16 = 0x2c97;

/// Neo Ledger app CLA byte
const NEO_CLA: u8 = 0x80;

/// Ledger APDU instructions for Neo app
#[repr(u8)]
#[derive(Debug, Clone, Copy)]
enum NeoInstruction {
    GetVersion = 0x00,
    GetPublicKey = 0x04,
    SignTransaction = 0x08,
}

/// Ledger hardware wallet signer
pub struct LedgerSigner {
    inner: Arc<LedgerInner>,
}

struct LedgerInner {
    device_info: HsmDeviceInfo,
    hid_api: Mutex<HidApi>,
    device_index: u32,
    timeout_ms: i32,
    state: DeviceState,
}

impl std::fmt::Debug for LedgerSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LedgerSigner")
            .field("device_info", &self.inner.device_info)
            .field("device_index", &self.inner.device_index)
            .field("timeout_ms", &self.inner.timeout_ms)
            .finish_non_exhaustive()
    }
}

impl LedgerSigner {
    /// Creates a Ledger signer with an explicit device timeout.
    pub fn new_with_timeout(device_index: u32, timeout_ms: u64) -> HsmResult<Self> {
        let timeout_ms = i32::try_from(timeout_ms)
            .ok()
            .filter(|timeout| *timeout > 0)
            .ok_or_else(|| {
                HsmError::InitFailed(
                    "Ledger timeout must be between 1 and i32::MAX milliseconds".to_string(),
                )
            })?;
        let hid_api =
            HidApi::new().map_err(|e| HsmError::InitFailed(format!("Failed to init HID: {e}")))?;

        let device_info = Self::find_ledger_device(&hid_api, device_index)?;

        Ok(Self {
            inner: Arc::new(LedgerInner {
                device_info,
                hid_api: Mutex::new(hid_api),
                device_index,
                timeout_ms,
                state: DeviceState::new(),
            }),
        })
    }

    /// Find a Ledger device by index
    fn find_ledger_device(hid_api: &HidApi, index: u32) -> HsmResult<HsmDeviceInfo> {
        let devices: Vec<_> = hid_api
            .device_list()
            .filter(|d| d.vendor_id() == LEDGER_VENDOR_ID)
            .collect();

        if devices.is_empty() {
            return Err(HsmError::DeviceNotFound(
                "No Ledger device found. Please connect your Ledger and unlock it.".to_string(),
            ));
        }

        let device = devices.get(index as usize).ok_or_else(|| {
            HsmError::DeviceNotFound(format!(
                "Ledger device index {index} not found. {} device(s) available.",
                devices.len()
            ))
        })?;

        Ok(HsmDeviceInfo {
            device_type: HsmDeviceType::Ledger,
            // hidapi's manufacturer_string()/product_string() return Option<&str>;
            // unwrap_or takes the inner &str directly (the previous double
            // unwrap_or(Some(..)) did not compile - this module is
            // feature-gated behind `ledger` and had never been compiled).
            manufacturer: device.manufacturer_string().unwrap_or("Ledger").to_string(),
            model: device.product_string().unwrap_or("Unknown").to_string(),
            serial_number: device.serial_number().map(std::string::ToString::to_string),
            firmware_version: None,
            is_connected: true,
            requires_pin: true,
        })
    }
}

impl LedgerInner {
    /// Send an APDU command to the Ledger.
    ///
    /// Implements the Ledger HID chunked transport: requests longer than one
    /// report are split across continuation frames with increasing sequence
    /// numbers, and responses are reassembled the same way. (R17: the
    /// previous single-report write truncated real signing payloads — the
    /// 36-byte network+hash input plus the 21-byte path exceeds the 57-byte
    /// first-frame capacity — and only the first response report was read,
    /// although DER signatures usually span several.)
    fn send_apdu(&self, cla: u8, ins: u8, p1: u8, p2: u8, data: &[u8]) -> HsmResult<Vec<u8>> {
        /// HID report channel used by the Ledger transport.
        const CHANNEL: [u8; 2] = [0x01, 0x01];
        /// Framing tag for U2F-style HID messages.
        const TAG: u8 = 0x05;
        /// Payload capacity of the first frame (7-byte header + payload).
        const FIRST_FRAME_PAYLOAD: usize = 57;
        /// Payload capacity of continuation frames (64-byte HID payload minus 5-byte header).
        const CONT_FRAME_PAYLOAD: usize = 59;
        /// Maximum accepted APDU response payload size.
        const MAX_APDU_RESPONSE_LEN: usize = 4096;

        if data.len() > u8::MAX as usize {
            return Err(HsmError::DeviceError(format!(
                "APDU data too long: {} bytes (max 255)",
                data.len()
            )));
        }

        // Serialize HID transport framing across concurrent callers and cap the
        // entire APDU exchange by a single wall-clock deadline.
        let hid_api = self.hid_api.lock();
        let overall_deadline = Instant::now()
            .checked_add(Duration::from_millis(self.timeout_ms as u64))
            .ok_or_else(|| HsmError::DeviceError("Ledger HID timeout overflow".to_string()))?;

        let devices: Vec<_> = hid_api
            .device_list()
            .filter(|d| d.vendor_id() == LEDGER_VENDOR_ID)
            .collect();

        let device_info = devices
            .get(self.device_index as usize)
            .ok_or_else(|| HsmError::DeviceNotFound("Ledger device disconnected".to_string()))?;

        let device = device_info
            .open_device(&hid_api)
            .map_err(|e| HsmError::DeviceError(format!("Failed to open device: {e}")))?;

        // Build APDU
        let mut apdu = vec![cla, ins, p1, p2];
        if !data.is_empty() {
            apdu.push(data.len() as u8);
            apdu.extend_from_slice(data);
        }

        // Send with chunking
        let mut offset = 0usize;
        let mut sequence: u16 = 0;
        while offset < apdu.len() || sequence == 0 {
            let mut report = vec![0x00]; // Report ID
            report.extend_from_slice(&CHANNEL);
            report.push(TAG);
            report.extend_from_slice(&sequence.to_be_bytes());
            if sequence == 0 {
                report.extend_from_slice(&(apdu.len() as u16).to_be_bytes());
                let take = apdu.len().min(FIRST_FRAME_PAYLOAD);
                report.extend_from_slice(&apdu[..take]);
                offset += take;
            } else {
                let take = (apdu.len() - offset).min(CONT_FRAME_PAYLOAD);
                report.extend_from_slice(&apdu[offset..offset + take]);
                offset += take;
            }
            report.resize(65, 0x00);

            device
                .write(&report)
                .map_err(|e| HsmError::DeviceError(format!("Write failed: {e}")))?;
            sequence = sequence.wrapping_add(1);
        }

        // Read and reassemble the response
        let mut payload: Vec<u8> = Vec::new();
        let mut expected_len: Option<usize> = None;
        let mut expected_sequence: u16 = 0;
        let mut buf = [0u8; 65];
        loop {
            let Some(remaining) = overall_deadline.checked_duration_since(Instant::now()) else {
                return Err(HsmError::DeviceError(
                    "Timed out reading Ledger HID response".to_string(),
                ));
            };
            let step_timeout_ms = remaining.as_millis().min(self.timeout_ms as u128).max(1) as i32;
            let read_len = device
                .read_timeout(&mut buf, step_timeout_ms)
                .map_err(|e| HsmError::DeviceError(format!("Read failed: {e}")))?;
            if read_len == 0 {
                return Err(HsmError::DeviceError(
                    "Timed out reading Ledger HID response".to_string(),
                ));
            }
            let raw_frame = &buf[..read_len.min(buf.len())];

            // Platform-dependent layouts: some hidapi backends deliver the
            // report-id slot, others start directly with the channel bytes.
            let header_start = if raw_frame.get(0..2) == Some(&CHANNEL[..]) {
                0usize
            } else if raw_frame.get(1..3) == Some(&CHANNEL[..]) {
                1usize
            } else {
                return Err(HsmError::DeviceError(
                    "Invalid response framing".to_string(),
                ));
            };
            let frame = &raw_frame[header_start..];
            if frame.len() < 5 || frame[2] != TAG {
                return Err(HsmError::DeviceError(
                    "Invalid response framing".to_string(),
                ));
            }
            let seq = ((frame[3] as u16) << 8) | frame[4] as u16;
            if seq != expected_sequence {
                return Err(HsmError::DeviceError(format!(
                    "Unexpected response sequence {seq} (expected {expected_sequence})"
                )));
            }

            let header_end = if expected_sequence == 0 {
                if frame.len() < 7 {
                    return Err(HsmError::DeviceError("Invalid response length".to_string()));
                }
                let total = ((frame[5] as usize) << 8) | frame[6] as usize;
                if total > MAX_APDU_RESPONSE_LEN {
                    return Err(HsmError::DeviceError(format!(
                        "Response payload length {total} exceeds maximum {MAX_APDU_RESPONSE_LEN}"
                    )));
                }
                expected_len = Some(total);
                7
            } else {
                5
            };

            let mut chunk = &frame[header_end.min(frame.len())..];
            if let Some(total) = expected_len {
                let remaining = total.saturating_sub(payload.len());
                if chunk.len() > remaining {
                    chunk = &chunk[..remaining];
                }
                if chunk.is_empty() && remaining > 0 {
                    return Err(HsmError::DeviceError(
                        "Empty Ledger HID continuation chunk".to_string(),
                    ));
                }
            }
            payload.extend_from_slice(chunk);
            expected_sequence = expected_sequence.checked_add(1).ok_or_else(|| {
                HsmError::DeviceError("Ledger response sequence overflow".to_string())
            })?;

            if expected_len.is_none_or(|total| payload.len() >= total) {
                break;
            }
        }
        if let Some(total) = expected_len {
            payload.truncate(total);
        }

        // Check status word (last 2 bytes)
        if payload.len() < 2 {
            return Err(HsmError::DeviceError("Response too short".to_string()));
        }
        let sw = ((payload[payload.len() - 2] as u16) << 8) | payload[payload.len() - 1] as u16;
        match sw {
            0x9000 => Ok(payload[..payload.len() - 2].to_vec()),
            0x6985 => Err(HsmError::UserRejected),
            0x6982 => Err(HsmError::PinLocked),
            0x6700 => Err(HsmError::LedgerError("Invalid data length".to_string())),
            0x6E00 => Err(HsmError::LedgerError("Neo app not open".to_string())),
            _ => Err(HsmError::LedgerError(format!("Status: 0x{sw:04X}"))),
        }
    }

    /// Get public key from derivation path
    fn get_public_key_internal(&self, path: &str) -> HsmResult<Vec<u8>> {
        let path_bytes = self.encode_derivation_path(path)?;

        let response = self.send_apdu(
            NEO_CLA,
            NeoInstruction::GetPublicKey as u8,
            0x00, // Don't display on device
            0x00,
            &path_bytes,
        )?;

        // Response format: [pubkey_len, pubkey..., address_len, address...]
        if response.is_empty() {
            return Err(HsmError::LedgerError("Empty response".to_string()));
        }

        let pubkey_len = response[0] as usize;
        if response.len() < 1 + pubkey_len {
            return Err(HsmError::LedgerError(
                "Invalid public key response".to_string(),
            ));
        }

        let public_key = response[1..1 + pubkey_len].to_vec();
        normalize_public_key(&public_key)
    }

    /// Encode derivation path for APDU
    fn encode_derivation_path(&self, path: &str) -> HsmResult<Vec<u8>> {
        let components = super::parse_derivation_path(path)
            .ok_or_else(|| HsmError::InvalidDerivationPath(path.to_string()))?;

        let mut data = vec![5u8]; // 5 path components

        // Encode each component (hardened paths have 0x80000000 added)
        let encode = |val: u32, hardened: bool| -> [u8; 4] {
            let v = if hardened { val | 0x80000000 } else { val };
            v.to_be_bytes()
        };

        data.extend_from_slice(&encode(components.0, true)); // purpose (44')
        data.extend_from_slice(&encode(components.1, true)); // coin_type (888')
        data.extend_from_slice(&encode(components.2, true)); // account'
        data.extend_from_slice(&encode(components.3, false)); // change
        data.extend_from_slice(&encode(components.4, false)); // index

        Ok(data)
    }
}

#[async_trait]
impl HsmSigner for LedgerSigner {
    fn device_info(&self) -> &HsmDeviceInfo {
        &self.inner.device_info
    }

    fn is_ready(&self) -> bool {
        self.inner.state.is_ready()
    }

    async fn unlock(&self, _pin: &str) -> HsmResult<()> {
        let inner = Arc::clone(&self.inner);
        crate::hsm::runtime::spawn_hardware_blocking(move || {
            // Ledger handles PIN on-device; verify Neo app is open via GetVersion.
            let _ = inner.send_apdu(NEO_CLA, NeoInstruction::GetVersion as u8, 0, 0, &[])?;
            inner.state.activated("Ledger", &inner.device_info);
            Ok(())
        })
        .await
    }

    async fn verify_pin(&self, _pin: &str) -> HsmResult<()> {
        Err(HsmError::LedgerError(
            "Ledger PIN verification must be performed on the physical device".to_string(),
        ))
    }

    fn lock(&self) {
        self.inner.state.lock();
    }

    fn is_locked(&self) -> bool {
        self.inner.state.is_locked()
    }

    async fn list_keys(&self) -> HsmResult<Vec<HsmKeyInfo>> {
        // Ledger has no key-enumeration APDU. Probe the conventional account-0
        // paths, but never turn transport/device failures into an empty wallet.
        let mut keys = Vec::new();
        for index in 0..5 {
            let path = super::neo_derivation_path(0, index);
            keys.push(self.get_key(&path).await?);
        }
        Ok(keys)
    }

    async fn get_key(&self, key_id: &str) -> HsmResult<HsmKeyInfo> {
        let inner = Arc::clone(&self.inner);
        let key_id = key_id.to_string();
        crate::hsm::runtime::spawn_hardware_blocking(move || {
            let public_key = inner.get_public_key_internal(&key_id)?;
            let script_hash = script_hash_from_public_key(&public_key)?;
            Ok(HsmKeyInfo::new(&key_id, public_key, script_hash).with_derivation_path(&key_id))
        })
        .await
    }

    async fn sign(&self, key_id: &str, data: &[u8]) -> HsmResult<Vec<u8>> {
        if self.is_locked() {
            return Err(HsmError::PinRequired);
        }

        let inner = Arc::clone(&self.inner);
        let key_id = key_id.to_string();
        let data = data.to_vec();
        crate::hsm::runtime::spawn_hardware_blocking(move || {
            let path_bytes = inner.encode_derivation_path(&key_id)?;

            // Build sign request: path + data
            let mut payload = path_bytes;
            payload.extend_from_slice(&data);

            let signature = inner.send_apdu(
                NEO_CLA,
                NeoInstruction::SignTransaction as u8,
                0x00,
                0x00,
                &payload,
            )?;

            // Ledger returns a DER signature; Neo uses the 64-byte r || s form.
            crate::hsm::der::signature_to_raw(&signature)
        })
        .await
    }

    async fn get_public_key(&self, key_id: &str) -> HsmResult<Vec<u8>> {
        let inner = Arc::clone(&self.inner);
        let key_id = key_id.to_string();
        crate::hsm::runtime::spawn_hardware_blocking(move || inner.get_public_key_internal(&key_id))
            .await
    }

    async fn verify_device(&self) -> HsmResult<bool> {
        let inner = Arc::clone(&self.inner);
        crate::hsm::runtime::spawn_hardware_blocking(move || {
            match inner.send_apdu(NEO_CLA, NeoInstruction::GetVersion as u8, 0, 0, &[]) {
                Ok(_) => Ok(true),
                Err(_) => Ok(false),
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ledger_verify_pin_fails_closed() {
        let Ok(hid_api) = HidApi::new() else {
            return;
        };
        let signer = LedgerSigner {
            inner: Arc::new(LedgerInner {
                device_info: HsmDeviceInfo {
                    device_type: HsmDeviceType::Ledger,
                    manufacturer: "Ledger".to_string(),
                    model: "Nano".to_string(),
                    serial_number: None,
                    firmware_version: None,
                    is_connected: true,
                    requires_pin: true,
                },
                hid_api: Mutex::new(hid_api),
                device_index: 0,
                timeout_ms: 1_000,
                state: DeviceState::new(),
            }),
        };
        let err = signer
            .verify_pin("1234")
            .await
            .expect_err("Ledger verify_pin must fail closed");
        assert!(matches!(err, HsmError::LedgerError(_)));
    }
}
