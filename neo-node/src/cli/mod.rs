//! Command-line interface definitions for neo-node.

mod args;
mod commands;
mod normalize;
#[cfg(test)]
mod tests;

pub(crate) use args::NodeCli;
pub(crate) use commands::{InspectPins, InspectTarget, NcspCommand, StageArgs, UpgradeCommand};
