//! Integration tests for NEO token native contract.

mod common;

#[path = "neo_token_integration_tests/basic_and_callbacks.rs"]
mod basic_and_callbacks;
#[path = "neo_token_integration_tests/callbacks_and_governance.rs"]
mod callbacks_and_governance;
