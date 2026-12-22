//! A build without the Internal service cannot reach another host. It uses no
//! remote source and withholds a stored turn that did.

use std::sync::Arc;

use harw_runtime::model::PersonalWorkAdmission;

use super::*;

pub(in crate::personal_uia_memory::spaces) enum Approved {}

pub(in crate::personal_uia_memory::spaces) enum Fetched {}

impl State {
    pub(in crate::personal_uia_memory::spaces) fn approved_sources(
        &self,
        _context: &Context<'_>,
        _names: &[String],
        _processor: &Destination,
    ) -> Result<Vec<RemoteSource>, HostError> {
        Err(HostError::Denied(UNSUPPORTED.into()))
    }

    pub(in crate::personal_uia_memory::spaces) fn approve_sources(
        &self,
        _context: &Context<'_>,
        _requested: Option<&str>,
        _names: &[String],
        _processor: &Destination,
        _expires_at: Timestamp,
    ) -> Result<Approved, HostError> {
        Err(HostError::Denied(UNSUPPORTED.into()))
    }
}

impl Approved {
    pub(in crate::personal_uia_memory::spaces) fn fetch(
        self,
        _route: Arc<inference::Resolved>,
    ) -> Result<Fetched, String> {
        match self {}
    }
}

impl Fetched {
    pub(in crate::personal_uia_memory::spaces) fn evidence(&self) -> &[Value] {
        match *self {}
    }

    pub(in crate::personal_uia_memory::spaces) fn admission(&self) -> PersonalWorkAdmission {
        match *self {}
    }

    pub(in crate::personal_uia_memory::spaces) fn current(&self) -> bool {
        match *self {}
    }
}
