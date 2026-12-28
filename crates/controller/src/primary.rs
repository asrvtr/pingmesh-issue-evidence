//! The Primary role (ADR-0003).
//!
//! Two Controllers run side by side, each collecting every Agent into its
//! own ClickHouse and serving its own Matrix. They never coordinate. Exactly
//! one of them, chosen by hand with `primary = true` in its config, is the
//! Primary: the only Controller that may change things. Today that is
//! recording Transitions
//! ([`crate::Controller::record_transitions`]); later it is the Cloud
//! interface's mutating operations (creating Probes, the firewall group),
//! pushing config to Agents with `apply-config`, and upgrading them.
//!
//! Every such operation takes a [`PrimaryRole`], which only
//! [`crate::Controller::primary_role`] hands out, and only when the config
//! says this Controller is the Primary. So code that changes things cannot
//! be reached on a Controller that is not the Primary, and a test can check
//! that by running the same input through a Controller without the flag.

use crate::config::ControllerConfig;

/// Proof that this Controller is the Primary. Take one (`&PrimaryRole`) as
/// an argument in anything that changes the outside world or writes
/// Primary-only records.
#[derive(Debug)]
pub struct PrimaryRole {
    _only_from_config: (),
}

impl PrimaryRole {
    /// The role, if `config` makes this Controller the Primary.
    pub(crate) fn from_config(config: &ControllerConfig) -> Option<Self> {
        config.primary.then_some(Self {
            _only_from_config: (),
        })
    }
}
