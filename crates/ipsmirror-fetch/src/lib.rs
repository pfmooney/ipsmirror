// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Upstream fetch engine for ipsmirror
//!
//! A [`Client`] holds what all repos share: the connection pool and the limit
//! on parallel requests. Each repo has an [`Upstream`], made of the sources it
//! can be fetched from. [`Upstream::fetch`] starts a [`Fetch`], which gets one
//! [`Response`] after the other, each from the best source left, until the
//! caller is satisfied with what it received.

mod fetch;
mod request;
mod source;

pub use reqwest::StatusCode;
pub use reqwest::header::HeaderValue;

pub use fetch::{Client, Fetch, Response, Upstream};
pub use request::{Priority, Request, Size};
pub use source::{SourceConfig, parse_source_url};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot set up the HTTP client")]
    Client(#[source] reqwest::Error),
    #[error(
        "invalid source URL {0:?}, expected http:// or https:// without user, query or fragment"
    )]
    SourceUrl(String),
    #[error("invalid request path {0:?}")]
    RequestPath(String),
    #[error("{url} responded with status {status}")]
    Status { url: String, status: StatusCode },
    #[error("request for {url} failed")]
    Http {
        url: String,
        #[source]
        error: reqwest::Error,
    },
    #[error("nothing received from {url} for too long")]
    Timeout { url: String },
    #[error("{url} has the wrong size, expected {expected}")]
    WrongSize { url: String, expected: Size },
    /// Every source is either down, or was tried already.
    #[error("no source is available for {0}: all are down, disabled or have failed")]
    NoSource(String),
}

impl Error {
    /// Whether the main source answered that it does not have what was
    /// requested, or does not want to give it out (a 4xx status).
    ///
    /// All other errors are failures to get an answer. In particular, a file
    /// missing on a mirror is not reported as such while the main source is
    /// down.
    pub fn is_refusal(&self) -> bool {
        // These do not depend on what was requested.
        const TEMPORARY: [StatusCode; 4] = [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::MISDIRECTED_REQUEST,
            StatusCode::TOO_EARLY,
            StatusCode::TOO_MANY_REQUESTS,
        ];
        matches!(self, Self::Status { status, .. }
            if status.is_client_error() && !TEMPORARY.contains(status))
    }

    fn is_timeout(&self) -> bool {
        match self {
            Self::Timeout { .. } => true,
            Self::Http { error, .. } => error.is_timeout(),
            _ => false,
        }
    }
}
