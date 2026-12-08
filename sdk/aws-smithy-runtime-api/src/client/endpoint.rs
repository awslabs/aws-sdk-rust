/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! APIs needed to configure endpoint resolution for clients.

use crate::box_error::BoxError;
use crate::client::runtime_components::sealed::ValidateConfig;
use crate::impl_shared_conversions;
use aws_smithy_types::config_bag::{Storable, StoreReplace};
use aws_smithy_types::endpoint::Endpoint;
use aws_smithy_types::type_erasure::TypeErasedBox;
use error::InvalidEndpointError;
use http_1x::uri::Authority;
use std::any::TypeId;
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

new_type_future! {
    #[doc = "Future for [`ResolveEndpoint::resolve_endpoint`]."]
    pub struct EndpointFuture<'a, Endpoint, BoxError>;
}

/// Parameters originating from the Smithy endpoint ruleset required for endpoint resolution.
///
/// The actual endpoint parameters are code generated from the Smithy model, and thus,
/// are not known to the runtime crates. Hence, this struct is really a new-type around
/// a [`TypeErasedBox`] that holds the actual concrete parameters in it.
///
/// This struct allows the caller to store and retrieve properties of arbitrary types.
/// These arbitrary properties are intended to be incorporated into the concrete parameters
/// by [`ResolveEndpoint::finalize_params`].
#[derive(Debug)]
pub struct EndpointResolverParams {
    inner: TypeErasedBox,
    property: HashMap<TypeId, TypeErasedBox>,
}

impl EndpointResolverParams {
    /// Creates a new [`EndpointResolverParams`] from a concrete parameters instance.
    pub fn new<T: fmt::Debug + Send + Sync + 'static>(params: T) -> Self {
        Self {
            inner: TypeErasedBox::new(params),
            property: HashMap::new(),
        }
    }

    /// Attempts to downcast the underlying concrete parameters to `T` and return it as a reference.
    pub fn get<T: fmt::Debug + Send + Sync + 'static>(&self) -> Option<&T> {
        self.inner.downcast_ref()
    }

    /// Attempts to downcast the underlying concrete parameters to `T` and return it as a mutable reference.
    pub fn get_mut<T: fmt::Debug + Send + Sync + 'static>(&mut self) -> Option<&mut T> {
        self.inner.downcast_mut()
    }

    /// Sets property of an arbitrary type `T` for the endpoint resolver params.
    pub fn set_property<T: fmt::Debug + Send + Sync + 'static>(&mut self, t: T) {
        self.property
            .insert(TypeId::of::<T>(), TypeErasedBox::new(t));
    }

    /// Attempts to retrieve a reference to property of a given type `T`.
    pub fn get_property<T: fmt::Debug + Send + Sync + 'static>(&self) -> Option<&T> {
        self.property
            .get(&TypeId::of::<T>())
            .and_then(|b| b.downcast_ref())
    }

    /// Attempts to retrieve a mutable reference to property of a given type `T`.
    pub fn get_property_mut<T: fmt::Debug + Send + Sync + 'static>(&mut self) -> Option<&mut T> {
        self.property
            .get_mut(&TypeId::of::<T>())
            .and_then(|b| b.downcast_mut())
    }
}

impl Storable for EndpointResolverParams {
    type Storer = StoreReplace<Self>;
}

/// Configurable endpoint resolver implementation.
pub trait ResolveEndpoint: Send + Sync + fmt::Debug {
    /// Asynchronously resolves an endpoint to use from the given endpoint parameters.
    fn resolve_endpoint<'a>(&'a self, params: &'a EndpointResolverParams) -> EndpointFuture<'a>;

    /// Finalize the service-specific concrete parameters in `_params`.
    ///
    /// The `EndpointResolverParams` may need to include additional data at a later point,
    /// after its creation in the `read_before_execution` method of an endpoint parameters interceptor.
    /// Modifying it directly within the [`ResolveEndpoint::resolve_endpoint`] method is not feasible,
    /// as `params` is passed by reference. This means that incorporating extra data would require
    /// cloning `params` within the method. However, the return type `EndpointFuture` has a lifetime
    /// tied to the input argument, making it impossible to return the cloned `params`, as its lifetime
    /// is scoped to the method.
    fn finalize_params<'a>(
        &'a self,
        _params: &'a mut EndpointResolverParams,
    ) -> Result<(), BoxError> {
        Ok(())
    }
}

/// Shared endpoint resolver.
///
/// This is a simple shared ownership wrapper type for the [`ResolveEndpoint`] trait.
#[derive(Clone, Debug)]
pub struct SharedEndpointResolver(Arc<dyn ResolveEndpoint>);

impl SharedEndpointResolver {
    /// Creates a new [`SharedEndpointResolver`].
    pub fn new(endpoint_resolver: impl ResolveEndpoint + 'static) -> Self {
        Self(Arc::new(endpoint_resolver))
    }
}

impl ResolveEndpoint for SharedEndpointResolver {
    fn resolve_endpoint<'a>(&'a self, params: &'a EndpointResolverParams) -> EndpointFuture<'a> {
        self.0.resolve_endpoint(params)
    }

    fn finalize_params<'a>(
        &'a self,
        params: &'a mut EndpointResolverParams,
    ) -> Result<(), BoxError> {
        self.0.finalize_params(params)
    }
}

impl ValidateConfig for SharedEndpointResolver {}

impl_shared_conversions!(convert SharedEndpointResolver from ResolveEndpoint using SharedEndpointResolver::new);

/// A special type that adds support for services that have special URL-prefixing rules.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EndpointPrefix(String);
impl EndpointPrefix {
    /// Create a new endpoint prefix from an `impl Into<String>`. If the prefix argument is invalid,
    /// a [`InvalidEndpointError`] will be returned.
    ///
    /// The prefix is written in front of the endpoint's host, so it may only contain ASCII letters,
    /// digits, `-`, and `.`.
    pub fn new(prefix: impl Into<String>) -> Result<Self, InvalidEndpointError> {
        let prefix = prefix.into();
        // `Authority::from_str` also accepts `:`, `@`, `[`, and `]`, any of which can change the
        // request's host once the prefix is joined to the endpoint's authority.
        if !prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        {
            return Err(error::InvalidEndpointErrorKind::InvalidEndpointPrefix { prefix }.into());
        }
        match Authority::from_str(&prefix) {
            Ok(_) => Ok(EndpointPrefix(prefix)),
            Err(err) => Err(InvalidEndpointError::failed_to_construct_authority(
                prefix, err,
            )),
        }
    }

    /// Get the `str` representation of this `EndpointPrefix`.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Storable for EndpointPrefix {
    type Storer = StoreReplace<Self>;
}

/// Errors related to endpoint resolution and validation
pub mod error {
    use crate::box_error::BoxError;
    use std::error::Error as StdError;
    use std::fmt;

    /// Endpoint resolution failed
    #[derive(Debug)]
    pub struct ResolveEndpointError {
        message: String,
        source: Option<BoxError>,
    }

    impl ResolveEndpointError {
        /// Create an [`ResolveEndpointError`] with a message
        pub fn message(message: impl Into<String>) -> Self {
            Self {
                message: message.into(),
                source: None,
            }
        }

        /// Add a source to the error
        pub fn with_source(self, source: Option<BoxError>) -> Self {
            Self { source, ..self }
        }

        /// Create a [`ResolveEndpointError`] from a message and a source
        pub fn from_source(message: impl Into<String>, source: impl Into<BoxError>) -> Self {
            Self::message(message).with_source(Some(source.into()))
        }
    }

    impl fmt::Display for ResolveEndpointError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.message)
        }
    }

    impl StdError for ResolveEndpointError {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            self.source.as_ref().map(|err| err.as_ref() as _)
        }
    }

    #[derive(Debug)]
    pub(super) enum InvalidEndpointErrorKind {
        EndpointMustHaveScheme,
        FailedToConstructAuthority { authority: String, source: BoxError },
        FailedToConstructUri { source: BoxError },
        InvalidEndpointPrefix { prefix: String },
    }

    /// An error that occurs when an endpoint is found to be invalid. This usually occurs due to an
    /// incomplete URI.
    #[derive(Debug)]
    pub struct InvalidEndpointError {
        pub(super) kind: InvalidEndpointErrorKind,
    }

    impl InvalidEndpointError {
        /// Construct a build error for a missing scheme
        pub fn endpoint_must_have_scheme() -> Self {
            Self {
                kind: InvalidEndpointErrorKind::EndpointMustHaveScheme,
            }
        }

        /// Construct a build error for an invalid authority
        pub fn failed_to_construct_authority(
            authority: impl Into<String>,
            source: impl Into<Box<dyn StdError + Send + Sync + 'static>>,
        ) -> Self {
            Self {
                kind: InvalidEndpointErrorKind::FailedToConstructAuthority {
                    authority: authority.into(),
                    source: source.into(),
                },
            }
        }

        /// Construct a build error for an invalid URI
        pub fn failed_to_construct_uri(
            source: impl Into<Box<dyn StdError + Send + Sync + 'static>>,
        ) -> Self {
            Self {
                kind: InvalidEndpointErrorKind::FailedToConstructUri {
                    source: source.into(),
                },
            }
        }
    }

    impl From<InvalidEndpointErrorKind> for InvalidEndpointError {
        fn from(kind: InvalidEndpointErrorKind) -> Self {
            Self { kind }
        }
    }

    impl fmt::Display for InvalidEndpointError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            use InvalidEndpointErrorKind as ErrorKind;
            match &self.kind {
            ErrorKind::EndpointMustHaveScheme => write!(f, "endpoint must contain a valid scheme"),
            ErrorKind::FailedToConstructAuthority { authority, source: _ } => write!(
                f,
                "endpoint must contain a valid authority when combined with endpoint prefix: {authority}"
            ),
            ErrorKind::FailedToConstructUri { .. } => write!(f, "failed to construct URI"),
            ErrorKind::InvalidEndpointPrefix { prefix } => write!(
                f,
                "endpoint prefix may only contain ASCII letters, digits, `-`, and `.`, but was `{prefix}`"
            ),
        }
        }
    }

    impl StdError for InvalidEndpointError {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            use InvalidEndpointErrorKind as ErrorKind;
            match &self.kind {
                ErrorKind::FailedToConstructUri { source } => Some(source.as_ref()),
                ErrorKind::FailedToConstructAuthority {
                    authority: _,
                    source,
                } => Some(source.as_ref()),
                ErrorKind::EndpointMustHaveScheme => None,
                ErrorKind::InvalidEndpointPrefix { .. } => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::EndpointPrefix;

    #[test]
    fn endpoint_prefix_accepts_host_name_prefixes() {
        for prefix in [
            "data.",
            "123456789012.",
            "stream-",
            "test123.hello.",
            "Mixed-Case.",
        ] {
            let endpoint_prefix = EndpointPrefix::new(prefix).expect("valid endpoint prefix");
            assert_eq!(prefix, endpoint_prefix.as_str());
        }
    }

    #[test]
    fn endpoint_prefix_rejects_characters_outside_a_host_name() {
        for prefix in [
            "[2001:db8::1].",
            "[::ffff:192.0.2.1].",
            "[example].",
            "example.com:443.",
            "example.com:.",
            "user@example.com.",
            "under_score.",
        ] {
            assert!(
                EndpointPrefix::new(prefix).is_err(),
                "`{prefix}` should not be accepted as an endpoint prefix"
            );
        }
    }

    #[test]
    fn only_host_name_characters_are_accepted() {
        for c in (0..=127u8).map(char::from).chain(['ü']) {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '.') {
                assert!(EndpointPrefix::new(format!("data{c}1.")).is_ok(), "{c:?}");
                continue;
            }
            // At the start, in the middle, and at the end of the prefix.
            for prefix in [
                format!("{c}data."),
                format!("data{c}1."),
                format!("data.{c}"),
            ] {
                let err = EndpointPrefix::new(&prefix).expect_err(&prefix);
                assert_eq!(
                    format!("endpoint prefix may only contain ASCII letters, digits, `-`, and `.`, but was `{prefix}`"),
                    err.to_string()
                );
            }
        }
    }

    #[test]
    fn empty_endpoint_prefix_is_rejected() {
        assert!(EndpointPrefix::new("").is_err());
    }

    #[test]
    fn endpoint_prefix_error_names_the_allowed_characters() {
        let err = EndpointPrefix::new("example.com:443.").expect_err("`:` is not allowed");
        assert_eq!(
            "endpoint prefix may only contain ASCII letters, digits, `-`, and `.`, but was `example.com:443.`",
            err.to_string()
        );
    }

    proptest::proptest! {
        // Endpoints apply a prefix by writing it directly in front of the endpoint's authority,
        // so an accepted prefix must end up entirely in the host.
        #[test]
        fn accepted_prefix_stays_part_of_the_host(prefix in "[a-zA-Z0-9.:@_%\\[\\]-]{1,16}") {
            if let Ok(prefix) = EndpointPrefix::new(prefix) {
                let host = format!("{}service.example.com", prefix.as_str());
                let uri = format!("https://{host}/").parse::<http_1x::Uri>();
                proptest::prop_assert!(uri.is_ok(), "{host} should form a valid URI");
                let uri = uri.unwrap();
                proptest::prop_assert_eq!(uri.host(), Some(host.as_str()));
                proptest::prop_assert!(uri.port().is_none());
            }
        }
    }
}
