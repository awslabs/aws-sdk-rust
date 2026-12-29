/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use http::header::{InvalidHeaderName, InvalidHeaderValue};
use http::uri::InvalidUri;
use std::error::Error;
use std::fmt;

#[derive(Debug)]
enum SigningErrorKind {
    FailedToCreateCanonicalRequest {
        source: CanonicalRequestError,
    },
    FailedToPerformCryptographicOperation {
        source: crate::crypto::Error,
    },
    UnsupportedIdentityType,
    #[cfg(feature = "sign-eventstream")]
    FailedToEncodeMessage {
        source: aws_smithy_eventstream::error::Error,
    },
}

/// Error signing request
#[derive(Debug)]
pub struct SigningError {
    kind: SigningErrorKind,
}

impl SigningError {
    pub(crate) fn unsupported_identity_type() -> Self {
        Self {
            kind: SigningErrorKind::UnsupportedIdentityType,
        }
    }

    pub(crate) fn failed_to_perform_cryptographic_operation(source: crate::crypto::Error) -> Self {
        Self {
            kind: SigningErrorKind::FailedToPerformCryptographicOperation { source },
        }
    }

    #[cfg(feature = "sign-eventstream")]
    pub(crate) fn failed_to_encode_message(source: aws_smithy_eventstream::error::Error) -> Self {
        Self {
            kind: SigningErrorKind::FailedToEncodeMessage { source },
        }
    }
}

impl fmt::Display for SigningError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            SigningErrorKind::FailedToCreateCanonicalRequest { .. } => {
                write!(f, "failed to create canonical request")
            }
            SigningErrorKind::FailedToPerformCryptographicOperation { .. } => {
                write!(f, "failed to perform cryptographic operation")
            }
            SigningErrorKind::UnsupportedIdentityType => {
                write!(f, "only 'AWS credentials' are supported for signing")
            }
            #[cfg(feature = "sign-eventstream")]
            SigningErrorKind::FailedToEncodeMessage { .. } => {
                write!(f, "failed to encode the event stream message to sign")
            }
        }
    }
}

impl Error for SigningError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.kind {
            SigningErrorKind::FailedToCreateCanonicalRequest { source } => Some(source),
            SigningErrorKind::FailedToPerformCryptographicOperation { source } => Some(source),
            SigningErrorKind::UnsupportedIdentityType => None,
            #[cfg(feature = "sign-eventstream")]
            SigningErrorKind::FailedToEncodeMessage { source } => Some(source),
        }
    }
}

impl From<CanonicalRequestError> for SigningError {
    fn from(source: CanonicalRequestError) -> Self {
        Self {
            kind: SigningErrorKind::FailedToCreateCanonicalRequest { source },
        }
    }
}

impl From<crate::crypto::Error> for SigningError {
    fn from(source: crate::crypto::Error) -> Self {
        Self::failed_to_perform_cryptographic_operation(source)
    }
}

#[derive(Debug)]
enum CanonicalRequestErrorKind {
    InvalidHeaderName { source: InvalidHeaderName },
    InvalidHeaderValue { source: InvalidHeaderValue },
    InvalidUri { source: InvalidUri },
    FailedToPerformCryptographicOperation { source: crate::crypto::Error },
    UnsupportedIdentityType,
}

#[derive(Debug)]
pub(crate) struct CanonicalRequestError {
    kind: CanonicalRequestErrorKind,
}

impl fmt::Display for CanonicalRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use CanonicalRequestErrorKind::*;
        match self.kind {
            InvalidHeaderName { .. } => write!(f, "invalid header name"),
            InvalidHeaderValue { .. } => write!(f, "invalid header value"),
            InvalidUri { .. } => write!(f, "the uri was invalid"),
            FailedToPerformCryptographicOperation { .. } => {
                write!(f, "failed to perform cryptographic operation")
            }
            UnsupportedIdentityType => {
                write!(f, "only AWS credentials are supported for signing")
            }
        }
    }
}

impl Error for CanonicalRequestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        use CanonicalRequestErrorKind::*;
        match &self.kind {
            InvalidHeaderName { source } => Some(source),
            InvalidHeaderValue { source } => Some(source),
            InvalidUri { source } => Some(source),
            FailedToPerformCryptographicOperation { source } => Some(source),
            UnsupportedIdentityType => None,
        }
    }
}

impl CanonicalRequestError {
    pub(crate) fn unsupported_identity_type() -> Self {
        Self {
            kind: CanonicalRequestErrorKind::UnsupportedIdentityType,
        }
    }
}

impl From<InvalidHeaderName> for CanonicalRequestError {
    fn from(source: InvalidHeaderName) -> Self {
        Self {
            kind: CanonicalRequestErrorKind::InvalidHeaderName { source },
        }
    }
}

impl From<InvalidHeaderValue> for CanonicalRequestError {
    fn from(source: InvalidHeaderValue) -> Self {
        Self {
            kind: CanonicalRequestErrorKind::InvalidHeaderValue { source },
        }
    }
}

impl From<InvalidUri> for CanonicalRequestError {
    fn from(source: InvalidUri) -> Self {
        Self {
            kind: CanonicalRequestErrorKind::InvalidUri { source },
        }
    }
}

impl From<crate::crypto::Error> for CanonicalRequestError {
    fn from(source: crate::crypto::Error) -> Self {
        Self {
            kind: CanonicalRequestErrorKind::FailedToPerformCryptographicOperation { source },
        }
    }
}
