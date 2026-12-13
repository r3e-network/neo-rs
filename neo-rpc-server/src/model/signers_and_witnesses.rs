use neo_protocol::payloads::{Signer, Witness};

/// Mirrors `Neo.Plugins.RpcServer.Model.SignersAndWitnesses`, bundling a set of
/// signers together with their optional witness scripts supplied via RPC.
#[derive(Clone, Debug)]
pub struct SignersAndWitnesses {
    /// Transaction signers.
    pub signers: Vec<Signer>,
    /// Optional witnesses matching the signers.
    pub witnesses: Vec<Witness>,
}

impl SignersAndWitnesses {
    /// Creates a new [`SignersAndWitnesses`] bundle.
    #[must_use]
    pub const fn new(signers: Vec<Signer>, witnesses: Vec<Witness>) -> Self {
        Self { signers, witnesses }
    }

    /// Returns the signers slice.
    #[must_use]
    pub fn signers(&self) -> &[Signer] {
        &self.signers
    }

    /// Returns the witnesses slice.
    #[must_use]
    pub fn witnesses(&self) -> &[Witness] {
        &self.witnesses
    }
}
