use super::*;

/// Cryptographic content hashes binding the components of a [`ProbeJob`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeBindings {
    /// Content hash of the target transaction payload.
    pub transaction: String,
    /// Content hash of the observed chain context.
    pub context: String,
    /// Content hash of the probe build metadata.
    pub build: String,
    /// Content hash of the admitted execution budget.
    pub budget: String,
}

impl ProbeBindings {
    /// Computes content-hash bindings for all components of `job`.
    pub fn calculate(job: &ProbeJob) -> Result<Self, WorkerError> {
        Ok(Self {
            transaction: job.transaction.content_hash()?,
            context: job.context.content_hash()?,
            build: job.build.content_hash()?,
            budget: job.budget.content_hash()?,
        })
    }
}

/// Single storage key-value entry included in a detached state snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotEntry {
    /// Raw serialized storage key bytes.
    pub key: Vec<u8>,
    /// Raw serialized storage item bytes.
    pub value: Vec<u8>,
    /// Whether the storage entry is marked constant/read-only.
    pub constant: bool,
}

/// Detached chain storage snapshot supplied to the probe worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotInput {
    /// State root or block tip hash associated with the snapshot.
    pub root_hash: String,
    /// Block height at which the snapshot was captured.
    pub height: u32,
    /// Storage entries populating the detached snapshot.
    pub entries: Vec<SnapshotEntry>,
}

impl SnapshotInput {
    /// Constructs a [`SnapshotInput`] anchored to `job`'s observed tip hash and height.
    #[must_use]
    pub fn from_job(job: &ProbeJob, entries: Vec<SnapshotEntry>) -> Self {
        Self {
            root_hash: job.context.tip_hash.clone(),
            height: job.context.observed_height,
            entries,
        }
    }
}

/// Wire request frame sent to the `neo-probe` worker containing job, bindings, and snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeRequestFrame {
    /// Probe job specification and execution budget.
    pub job: ProbeJob,
    /// Precomputed cryptographic bindings for the job components.
    pub bindings: ProbeBindings,
    /// Detached state snapshot for isolated pre-execution.
    pub snapshot: SnapshotInput,
}

impl ProbeRequestFrame {
    /// Creates a [`ProbeRequestFrame`] and computes cryptographic bindings for `job`.
    pub fn new(job: ProbeJob, snapshot: SnapshotInput) -> Result<Self, WorkerError> {
        let bindings = ProbeBindings::calculate(&job)?;
        Ok(Self {
            job,
            bindings,
            snapshot,
        })
    }
}

/// Errors produced during probe framing, validation, or isolated execution.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum WorkerError {
    /// Received or encoded an empty zero-byte payload frame.
    #[error("probe frame length must be non-zero")]
    ZeroLengthFrame,
    /// Payload size exceeded [`MAX_FRAME_BYTES`].
    #[error("probe frame exceeds 512 KiB")]
    FrameTooLarge,
    /// Frame header was truncated or trailing bytes remained after the payload.
    #[error("probe frame is truncated or has trailing bytes")]
    FrameBoundary,
    /// JSON payload contained unconsumed trailing bytes.
    #[error("probe JSON contains trailing bytes")]
    TrailingBytes,
    /// JSON serialization or deserialization failed.
    #[error("probe JSON serialization failed")]
    Serialization(#[from] serde_json::Error),
    /// Underlying stream read, write, or flush failed.
    #[error("probe I/O failed")]
    Io(#[from] std::io::Error),
    /// Probe job contract validation or hashing failed.
    #[error("probe job is invalid")]
    Contract(#[from] ProbeContractError),
    /// A request component's hash did not match its declared binding.
    #[error("probe {0} binding is zero or mismatched")]
    BindingMismatch(&'static str),
    /// Job requested an action other than transaction preflight.
    #[error("only transaction preflight jobs are accepted")]
    UnsupportedAction,
    /// Snapshot root hash was invalid or differed from the job context tip hash.
    #[error("detached snapshot root is invalid or mismatched")]
    SnapshotRootMismatch,
    /// Snapshot height differed from the job context observed height.
    #[error("detached snapshot height is mismatched")]
    SnapshotHeightMismatch,
    /// Constructing the detached storage snapshot failed.
    #[error("detached snapshot is invalid")]
    Snapshot(#[from] DetachedSnapshotError),
    /// Writing to the disposable storage overlay failed.
    #[error("disposable overlay rejected the deterministic write")]
    Overlay,
    /// Mutating the disposable overlay unexpectedly altered detached backing state.
    #[error("disposable overlay changed detached backing state")]
    IsolationViolation,
    /// Serialized probe observations exceeded the admitted count or byte budget.
    #[error("probe outcome exceeds its admitted budget")]
    BudgetViolation,
}

/// Serializes `value` as JSON and prefixes it with a big-endian 4-byte length header.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, WorkerError> {
    let payload = serde_json::to_vec(value)?;
    if payload.is_empty() {
        return Err(WorkerError::ZeroLengthFrame);
    }
    if payload.len() > MAX_FRAME_BYTES {
        return Err(WorkerError::FrameTooLarge);
    }
    let length = u32::try_from(payload.len()).map_err(|_| WorkerError::FrameTooLarge)?;
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&length.to_be_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// Validates a length-prefixed JSON frame and deserializes its payload into `T`.
pub fn decode_frame<T: DeserializeOwned>(framed: &[u8]) -> Result<T, WorkerError> {
    let header: [u8; 4] = framed
        .get(..4)
        .ok_or(WorkerError::FrameBoundary)?
        .try_into()
        .map_err(|_| WorkerError::FrameBoundary)?;
    let length =
        usize::try_from(u32::from_be_bytes(header)).map_err(|_| WorkerError::FrameTooLarge)?;
    validate_frame_length(length)?;
    if framed.len() != 4 + length {
        return Err(WorkerError::FrameBoundary);
    }
    decode_payload(&framed[4..])
}
pub(super) fn read_frame(reader: &mut impl Read) -> Result<Vec<u8>, WorkerError> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header)?;
    let length =
        usize::try_from(u32::from_be_bytes(header)).map_err(|_| WorkerError::FrameTooLarge)?;
    validate_frame_length(length)?;
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload)?;
    Ok(payload)
}

pub(super) fn write_frame(
    writer: &mut impl Write,
    value: &impl Serialize,
) -> Result<(), WorkerError> {
    let frame = encode_frame(value)?;
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

fn validate_frame_length(length: usize) -> Result<(), WorkerError> {
    if length == 0 {
        return Err(WorkerError::ZeroLengthFrame);
    }
    if length > MAX_FRAME_BYTES {
        return Err(WorkerError::FrameTooLarge);
    }
    Ok(())
}

pub(super) fn decode_payload<T: DeserializeOwned>(payload: &[u8]) -> Result<T, WorkerError> {
    let mut stream = serde_json::Deserializer::from_slice(payload).into_iter::<T>();
    let value = stream.next().ok_or(WorkerError::ZeroLengthFrame)??;
    if stream.byte_offset() != payload.len() {
        return Err(WorkerError::TrailingBytes);
    }
    Ok(value)
}

pub(super) fn verify_binding(
    name: &'static str,
    supplied: &str,
    expected: &str,
) -> Result<(), WorkerError> {
    if !valid_hash(supplied) || supplied != expected {
        return Err(WorkerError::BindingMismatch(name));
    }
    Ok(())
}
