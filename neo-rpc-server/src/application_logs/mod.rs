//! Application logs plugin support (parity with Neo.Plugins.ApplicationLogs).

mod service;
mod settings;

pub use service::{
    AcceptedFlush, ApplicationLogsService, ApplicationLogsTip, DEFAULT_ACCEPTED_BYTE_CAP,
    ImportSessionOutcome, LogsFlushTelemetry, PersistenceUnitOutcome,
};
pub(crate) use service::{csharp_fault_exception_message, unwrap_interop_service_error};
pub use settings::ApplicationLogsSettings;
