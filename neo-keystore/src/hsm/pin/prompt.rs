//! Interactive PIN prompt using rpassword

use crate::hsm::error::{HsmError, HsmResult};
use std::io::{self, Write};
use zeroize::Zeroizing;

/// Prompt user for HSM PIN at startup.
///
/// Returns a `Zeroizing<String>` so PIN material is cleared on drop.
pub fn prompt_pin(device_name: &str) -> HsmResult<Zeroizing<String>> {
    print!("Enter PIN for HSM device '{device_name}': ");
    io::stdout().flush()?;

    let pin = rpassword::read_password()
        .map_err(|e| HsmError::Other(format!("Failed to read PIN: {e}")))?;

    if pin.is_empty() {
        return Err(HsmError::PinRequired);
    }

    Ok(Zeroizing::new(pin))
}
