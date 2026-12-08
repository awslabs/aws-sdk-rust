/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use aws_smithy_runtime_api::client::orchestrator::Metadata;
use aws_smithy_runtime_api::http::{Request, Response};
use aws_smithy_schema::codec::Codec;
use aws_smithy_schema::protocol::{apply_http_endpoint, ClientProtocolInner, ServiceVersion};
use aws_smithy_schema::serde::{
    SerdeError, SerializableStruct, ShapeDeserializer, ShapeSerializer,
};
use aws_smithy_schema::{shape_id, Schema, ShapeId, ShapeType};
use aws_smithy_types::body::SdkBody;
use aws_smithy_types::config_bag::ConfigBag;
use aws_smithy_types::error::metadata::Builder as ErrorMetadataBuilder;
use aws_smithy_xml::codec::{find_wrapped_depth2_element_slice_by, XmlCodec, XmlCodecSettings};
use aws_smithy_xml::protocol::aws_rest_xml::{
    find_error_element_slice, parse_wrapped_error_metadata,
};

use crate::codec::serializer::QueryShapeSerializer;

#[derive(Debug)]
pub struct AwsQueryProtocol {
    protocol_id: ShapeId<'static>,
    /// The `Version=` form parameter. `None` means "resolve from the config bag", which is the
    /// normal case — see [`Self::with_service_version`].
    service_version: Option<String>,
}

impl AwsQueryProtocol {
    /// Creates an awsQuery protocol instance.
    ///
    /// The `Version=` form parameter defaults to the Smithy service shape's version from the
    /// config bag; use [`Self::with_service_version`] to override it.
    pub fn new() -> Self {
        Self {
            protocol_id: shape_id!("aws.protocols", "awsQuery"),
            service_version: None,
        }
    }

    /// Overrides the `Version=` form parameter.
    ///
    /// By default it comes from the [`ServiceVersion`] config-bag entry that generated clients
    /// store regardless of which protocol they were generated for. That default exists because a
    /// customer selecting awsQuery through `Config::builder().protocol(..)` has no way to know the
    /// model's version, and awsQuery requires the parameter on every request.
    pub fn with_service_version(mut self, version: impl Into<String>) -> Self {
        self.service_version = Some(version.into());
        self
    }
}

impl Default for AwsQueryProtocol {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientProtocolInner for AwsQueryProtocol {
    type Request = Request;
    type Response = Response;

    fn protocol_id(&self) -> &ShapeId<'static> {
        &self.protocol_id
    }

    /// Serializes an awsQuery request.
    ///
    /// `_endpoint` is deliberately ignored: awsQuery fixes the request path at `/` (its
    /// `StaticHttpBindingResolver` uses `@http(method: "POST", uri: "/")`), so the route is a
    /// function of the protocol rather than of the operation, and a path computed by codegen for a
    /// different protocol must not leak through when this protocol is selected at runtime via
    /// `Config::builder().protocol(..)`. `apply_http_endpoint` merges the scheme and authority
    /// afterwards.
    fn serialize_request(
        &self,
        input: &dyn SerializableStruct,
        input_schema: &Schema<'_>,
        _endpoint: &str,
        cfg: &ConfigBag,
    ) -> Result<Request, SerdeError> {
        let op_name = cfg
            .load::<Metadata>()
            .map(|m| m.name().to_string())
            .ok_or_else(|| {
                SerdeError::custom(
                    "operation Metadata is required to serialize an awsQuery request (Action=)",
                )
            })?;

        let service_version = self
            .service_version
            .as_deref()
            .or_else(|| cfg.load::<ServiceVersion>().map(ServiceVersion::as_str))
            .ok_or_else(|| {
                SerdeError::custom(
                    "a service version is required to serialize an awsQuery request (Version=); \
                     it is normally read from the ServiceVersion config-bag entry stored by \
                     generated clients, or can be set with AwsQueryProtocol::with_service_version",
                )
            })?;

        let mut serializer = QueryShapeSerializer::new(&op_name, service_version);
        serializer.write_struct(input_schema, input)?;
        let body = aws_smithy_schema::codec::FinishSerializer::finish(serializer);

        let uri = "/";
        let mut request = Request::new(SdkBody::from(body));
        request
            .set_method("POST")
            .map_err(|e| SerdeError::custom(format!("{e}")))?;
        request
            .set_uri(uri)
            .map_err(|e| SerdeError::custom(format!("{e}")))?;
        request
            .headers_mut()
            .insert("Content-Type", "application/x-www-form-urlencoded");
        if let Some(len) = request.body().content_length() {
            request
                .headers_mut()
                .insert("Content-Length", len.to_string());
        }
        Ok(request)
    }

    fn deserialize_response<'a>(
        &self,
        response: &'a Response,
        output_schema: &Schema<'_>,
        cfg: &'a ConfigBag,
    ) -> Result<Box<dyn ShapeDeserializer + 'a>, SerdeError> {
        // An output with no members has nothing to read, so its body is never parsed. The
        // legacy awsQuery parser behaves the same way, and services may send an empty body for
        // such an output, which the strict XML codec would otherwise reject as having no root
        // element. A structure check keeps member-less placeholders such as
        // `prelude::DOCUMENT` on the normal path.
        if output_schema.shape_type() == ShapeType::Structure && output_schema.members().is_empty()
        {
            return Ok(Box::new(xml_codec().create_deserializer(EMPTY_RESULT)));
        }

        let operation_name = cfg.load::<Metadata>().map(Metadata::name).ok_or_else(|| {
            SerdeError::custom("operation Metadata is required to deserialize an awsQuery response")
        })?;
        let body = response
            .body()
            .bytes()
            .ok_or_else(|| SerdeError::custom("response body not available"))?;
        let body_str =
            std::str::from_utf8(body).map_err(|e| SerdeError::invalid_input(e.to_string()))?;

        // Strip the AWS Query success envelope down to the operation's exact
        // `<...Result>` element, inclusive of its tags, so the XML deserializer
        // can treat it as the output struct's root wrapper element (the merged
        // `XmlDeserializer::read_struct` reads members from the root element's
        // children).
        let inner = strip_aws_query_envelope(body_str, operation_name)?;

        // `XmlCodec` is stateless; the returned deserializer borrows `inner`
        // (and therefore `response`), not the local codec —
        // `create_deserializer` clones the shared settings `Arc` into the
        // deserializer.
        Ok(Box::new(xml_codec().create_deserializer(inner.as_bytes())))
    }

    /// Extracts `Code` and `Message` from the `<ErrorResponse><Error>` envelope, the same
    /// envelope wrapped restXml errors use.
    fn parse_error_metadata(
        &self,
        response: &Response,
        _cfg: &ConfigBag,
    ) -> Result<ErrorMetadataBuilder, SerdeError> {
        parse_wrapped_error_metadata(response.body().bytes().unwrap_or(&[]))
    }

    /// Returns a deserializer positioned on the `<Error>` element, whose children are the
    /// modeled error's members.
    ///
    /// Overridden because the default forwards to [`Self::deserialize_response`] with
    /// `prelude::DOCUMENT`, which would tie error reads to the success path's envelope
    /// handling. awsQuery ignores HTTP bindings, so the body is all there is.
    fn deserialize_error_response<'a>(
        &self,
        response: &'a Response,
        _cfg: &'a ConfigBag,
    ) -> Result<Box<dyn ShapeDeserializer + 'a>, SerdeError> {
        let body = response.body().bytes().unwrap_or(&[]);
        Ok(Box::new(
            xml_codec().create_deserializer(find_error_element_slice(body)),
        ))
    }

    fn update_endpoint(
        &self,
        request: &mut Request,
        endpoint: &aws_smithy_types::endpoint::Endpoint,
        cfg: &ConfigBag,
    ) -> Result<(), SerdeError> {
        apply_http_endpoint(request, endpoint, cfg)
    }
}

/// Stands in for the body of an output with no members: an element with no children, which
/// `read_struct` reads as a structure with no members set.
const EMPTY_RESULT: &[u8] = b"<Result/>";

/// The XML codec for awsQuery responses. awsQuery reads timestamps as `date-time` by default,
/// per the protocol spec.
fn xml_codec() -> XmlCodec {
    XmlCodec::new(
        XmlCodecSettings::builder()
            .default_timestamp_format(aws_smithy_types::date_time::Format::DateTime)
            .build(),
    )
}

/// Extracts the operation result element from an AWS Query XML success
/// envelope, returning the element *inclusive of its tags*.
///
/// AWS Query success responses are shaped like:
/// ```xml
/// <OperationNameResponse>
///   <OperationNameResult> ... </OperationNameResult>
///   <ResponseMetadata>...</ResponseMetadata>
/// </OperationNameResponse>
/// ```
/// Both wrapper names are operation-specific. Requiring the exact pair keeps
/// schema-based deserialization aligned with the legacy generated parser and
/// prevents an unrelated document from being accepted as a successful output.
fn strip_aws_query_envelope<'a>(xml: &'a str, operation_name: &str) -> Result<&'a str, SerdeError> {
    let response_name = format!("{operation_name}Response");
    let result_name = format!("{operation_name}Result");
    let slice = find_wrapped_depth2_element_slice_by(
        xml.as_bytes(),
        |name| name == response_name,
        |name| name == result_name,
    )
    .ok_or_else(|| {
        SerdeError::invalid_input(format!(
            "expected awsQuery response envelope <{response_name}><{result_name}>"
        ))
    })?;
    // The returned slice is bounded by tags from the original UTF-8 `xml`, so
    // it is also valid UTF-8.
    std::str::from_utf8(slice).map_err(|e| SerdeError::invalid_input(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_smithy_schema::protocol::ClientProtocolInner;
    use aws_smithy_schema::serde::ShapeSerializer;
    use aws_smithy_schema::ShapeType;
    use aws_smithy_types::config_bag::Layer;

    struct EmptyInput;
    impl SerializableStruct for EmptyInput {
        fn schema(&self) -> &Schema<'_> {
            &SCHEMA
        }

        fn serialize_members(&self, _: &mut dyn ShapeSerializer) -> Result<(), SerdeError> {
            Ok(())
        }
    }

    static SCHEMA: Schema<'static> = Schema::new(shape_id!("test", "Input"), ShapeType::Structure);

    fn cfg_with_metadata() -> ConfigBag {
        let mut layer = Layer::new("test");
        layer.store_put(Metadata::new("GetUser", "MyService"));
        ConfigBag::of_layers(vec![layer])
    }

    /// The bag a schema-serde generated client actually builds: operation `Metadata` plus the
    /// model's service version.
    fn cfg_with_service_version(version: &'static str) -> ConfigBag {
        let mut layer = Layer::new("test");
        layer.store_put(Metadata::new("GetUser", "MyService"));
        layer.store_put(aws_smithy_schema::protocol::ServiceVersion::new(version));
        ConfigBag::of_layers(vec![layer])
    }

    /// awsQuery puts the service version on the wire as `Version=`, and a customer selecting this
    /// protocol through `Config::builder().protocol(..)` has no way to know it, so it defaults
    /// from the config-bag entry generated clients store regardless of their protocol.
    #[test]
    fn service_version_defaults_from_config_bag() {
        let cfg = cfg_with_service_version("2012-11-05");
        let request = AwsQueryProtocol::new()
            .serialize_request(&EmptyInput, &SCHEMA, "/", &cfg)
            .unwrap();
        let body = std::str::from_utf8(request.body().bytes().unwrap()).unwrap();
        assert!(
            body.contains("Version=2012-11-05"),
            "expected Version= from the config bag, got {body}"
        );
    }

    /// An explicit version still wins over the bag.
    #[test]
    fn with_service_version_overrides_config_bag() {
        let cfg = cfg_with_service_version("2012-11-05");
        let request = AwsQueryProtocol::new()
            .with_service_version("1999-01-01")
            .serialize_request(&EmptyInput, &SCHEMA, "/", &cfg)
            .unwrap();
        let body = std::str::from_utf8(request.body().bytes().unwrap()).unwrap();
        assert!(
            body.contains("Version=1999-01-01"),
            "explicit version must win, got {body}"
        );
    }

    /// `Version=` is required by the protocol, so with neither an override nor a bag entry there is
    /// no correct request to send. Fail loudly rather than emit one the service will reject —
    /// mirroring how absent `Metadata` is handled for `Action=`.
    #[test]
    fn missing_service_version_is_an_error() {
        let cfg = cfg_with_metadata();
        let err = AwsQueryProtocol::new()
            .serialize_request(&EmptyInput, &SCHEMA, "/", &cfg)
            .expect_err("no version is available");
        assert!(
            err.to_string().contains("version"),
            "error should name the missing version, got: {err}"
        );
    }

    #[test]
    fn request_has_correct_content_type() {
        let cfg = cfg_with_metadata();
        let request = AwsQueryProtocol::new()
            .with_service_version("2012-11-05")
            .serialize_request(&EmptyInput, &SCHEMA, "https://example.com", &cfg)
            .unwrap();
        assert_eq!(
            request.headers().get("Content-Type").unwrap(),
            "application/x-www-form-urlencoded"
        );
    }

    #[test]
    fn request_has_action_and_version() {
        let cfg = cfg_with_metadata();
        let request = AwsQueryProtocol::new()
            .with_service_version("2012-11-05")
            .serialize_request(&EmptyInput, &SCHEMA, "https://example.com", &cfg)
            .unwrap();
        let body = std::str::from_utf8(request.body().bytes().unwrap()).unwrap();
        assert!(body.contains("Action=GetUser"));
        assert!(body.contains("Version=2012-11-05"));
    }

    /// awsQuery fixes the request path at `/` (its `StaticHttpBindingResolver` uses
    /// `@http(method: "POST", uri: "/")`), so a path computed by codegen for a *different*
    /// protocol must not win when this protocol is selected at runtime via
    /// `Config::builder().protocol(..)`. That is the only way this method is reached today,
    /// since awsQuery is not yet on the schema-serde allowlist — so the path it is handed
    /// was always computed for some other protocol.
    ///
    /// This is the mirror image of https://github.com/smithy-lang/smithy-rs/issues/4801,
    /// where the CBOR protocol failed to apply its own route.
    ///
    /// Note the `endpoint` argument is a *path*, not a host: `apply_http_endpoint` merges the
    /// scheme and authority later. An earlier version of this test passed a host and asserted
    /// it was echoed back, which documented the pass-through rather than the protocol's rule.
    #[test]
    fn request_ignores_a_route_computed_for_another_protocol() {
        let cfg = cfg_with_metadata();
        for foreign_route in ["/service/MyService/operation/GetUser", "/stats"] {
            let request = AwsQueryProtocol::new()
                .with_service_version("1.0")
                .serialize_request(&EmptyInput, &SCHEMA, foreign_route, &cfg)
                .unwrap();
            assert_eq!(
                request.uri(),
                "/",
                "awsQuery must POST to / regardless of the path it is handed"
            );
            assert_eq!(request.method(), "POST");
        }
    }

    #[test]
    fn request_defaults_to_slash() {
        let cfg = cfg_with_metadata();
        let request = AwsQueryProtocol::new()
            .with_service_version("1.0")
            .serialize_request(&EmptyInput, &SCHEMA, "", &cfg)
            .unwrap();
        assert_eq!(request.uri(), "/");
    }

    #[test]
    fn deserialize_response_strips_envelope() {
        let xml = "<GetUserResponse><GetUserResult><Name>Alice</Name><Age>30</Age></GetUserResult></GetUserResponse>";
        let response = Response::new(200u16.try_into().unwrap(), SdkBody::from(xml));

        static NAME: Schema<'static> =
            Schema::new_member(shape_id!("t", "S"), ShapeType::String, "Name", 0);
        static AGE: Schema<'static> =
            Schema::new_member(shape_id!("t", "S"), ShapeType::Integer, "Age", 1);
        static OUT_SCHEMA: Schema<'static> =
            Schema::new_struct(shape_id!("t", "S"), ShapeType::Structure, &[&NAME, &AGE]);

        let cfg = cfg_with_metadata();
        let mut deser = AwsQueryProtocol::new()
            .with_service_version("1.0")
            .deserialize_response(&response, &OUT_SCHEMA, &cfg)
            .unwrap();
        let mut name = String::new();
        let mut age = 0i32;
        deser
            .read_struct(&OUT_SCHEMA, &mut |member, d| {
                match member.member_name() {
                    Some("Name") => name = d.read_string(member)?,
                    Some("Age") => age = d.read_integer(member)?,
                    _ => {}
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(name, "Alice");
        assert_eq!(age, 30);
    }

    /// awsQuery must ignore HTTP response bindings, reading every member from the XML envelope.
    ///
    /// This protocol builds its own deserializer over the stripped `<...Result>` element rather
    /// than delegating to [`HttpRpcProtocol`](aws_smithy_schema::http_protocol::HttpRpcProtocol),
    /// so it does not inherit that type's body-only guarantee and needs its own guard. Envelope
    /// positioning and binding applicability are independent concerns: restXml positions its
    /// error deserializer the same way *and* reads bindings, whereas this protocol positions and
    /// reads nothing from the transport.
    #[test]
    fn deserialize_response_ignores_http_response_bindings() {
        let xml = "<GetUserResponse><GetUserResult><Name>from-body</Name></GetUserResult></GetUserResponse>";
        let mut response = Response::new(418u16.try_into().unwrap(), SdkBody::from(xml));
        response
            .headers_mut()
            .insert("x-name", "from-header".to_string());

        static BOUND_NAME: Schema<'static> =
            Schema::new_member(shape_id!("t", "S"), ShapeType::String, "Name", 0)
                .with_http_header("x-name");
        static BOUND_STATUS: Schema<'static> =
            Schema::new_member(shape_id!("t", "S"), ShapeType::Integer, "Status", 1)
                .with_http_response_code();
        static BOUND_SCHEMA: Schema<'static> = Schema::new_struct(
            shape_id!("t", "S"),
            ShapeType::Structure,
            &[&BOUND_NAME, &BOUND_STATUS],
        );

        let mut name = None;
        let mut status = None;
        let cfg = cfg_with_metadata();
        AwsQueryProtocol::new()
            .with_service_version("1.0")
            .deserialize_response(&response, &BOUND_SCHEMA, &cfg)
            .unwrap()
            .read_struct(&BOUND_SCHEMA, &mut |member, d| {
                match member.member_name() {
                    Some("Name") => name = Some(d.read_string(member)?),
                    Some("Status") => status = Some(d.read_integer(member)?),
                    _ => {}
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(
            name.as_deref(),
            Some("from-body"),
            "a bound member must come from the XML body, never from the header"
        );
        assert_eq!(
            status, None,
            "an `@httpResponseCode` member has no body representation here, so it stays absent"
        );
    }

    #[test]
    fn strip_envelope_returns_self_closing_result_element() {
        // A self-closing result element (empty output) must still be returned
        // inclusive of its tags, not fall through to the whole-document root.
        let xml = "<GetUserResponse><GetUserResult/><ResponseMetadata><RequestId>r</RequestId></ResponseMetadata></GetUserResponse>";
        assert_eq!(
            strip_aws_query_envelope(xml, "GetUser").unwrap(),
            "<GetUserResult/>"
        );
    }

    #[test]
    fn strip_envelope_rejects_error_element() {
        let xml = "<ErrorResponse><Error><Code>Boom</Code></Error></ErrorResponse>";
        assert!(strip_aws_query_envelope(xml, "GetUser").is_err());
    }

    #[test]
    fn deserialize_response_rejects_unrecognized_success_envelopes() {
        static NAME: Schema<'static> =
            Schema::new_member(shape_id!("t", "S"), ShapeType::String, "Name", 0);
        static OUTPUT: Schema<'static> =
            Schema::new_struct(shape_id!("t", "S"), ShapeType::Structure, &[&NAME]);

        let cfg = cfg_with_metadata();
        let protocol = AwsQueryProtocol::new();
        for xml in [
            "<Other><Thing/></Other>",
            "<ErrorResponse><Error><Code>Boom</Code></Error></ErrorResponse>",
            "<Other><GetUserResult><Name>Alice</Name></GetUserResult></Other>",
            "<GetUserResponse><OtherResult><Name>Alice</Name></OtherResult></GetUserResponse>",
            "<GetUserResponse><ResponseMetadata/><GetUserResult><Name>Alice</Name></GetUserResult></GetUserResponse>",
        ] {
            let response = Response::new(200u16.try_into().unwrap(), SdkBody::from(xml));
            assert!(
                protocol
                    .deserialize_response(&response, &OUTPUT, &cfg)
                    .is_err(),
                "an unrecognized awsQuery envelope must not parse as a successful output: {xml}"
            );
        }
    }

    #[test]
    fn nonempty_output_requires_operation_metadata() {
        static NAME: Schema<'static> =
            Schema::new_member(shape_id!("t", "S"), ShapeType::String, "Name", 0);
        static OUTPUT: Schema<'static> =
            Schema::new_struct(shape_id!("t", "S"), ShapeType::Structure, &[&NAME]);
        let response = Response::new(
            200u16.try_into().unwrap(),
            SdkBody::from(
                "<GetUserResponse><GetUserResult><Name>Alice</Name></GetUserResult></GetUserResponse>",
            ),
        );

        assert!(AwsQueryProtocol::new()
            .deserialize_response(&response, &OUTPUT, &ConfigBag::base())
            .is_err());
    }

    #[test]
    fn protocol_id() {
        assert_eq!(
            AwsQueryProtocol::new()
                .with_service_version("1.0")
                .protocol_id()
                .as_str(),
            "aws.protocols#awsQuery"
        );
    }

    /// An error's code and message come from the `<ErrorResponse><Error>` envelope, and its
    /// members are read from inside `<Error>`.
    #[test]
    fn error_response_metadata_and_members() {
        let xml = "<ErrorResponse><Error><Type>Sender</Type><Code>Customized</Code>\
                   <Message>Hi</Message><Detail>d</Detail></Error>\
                   <RequestId>req-1</RequestId></ErrorResponse>";
        let response = Response::new(400u16.try_into().unwrap(), SdkBody::from(xml));
        let cfg = ConfigBag::base();
        let protocol = AwsQueryProtocol::new();

        let metadata = protocol
            .parse_error_metadata(&response, &cfg)
            .unwrap()
            .build();
        assert_eq!(metadata.code(), Some("Customized"));
        assert_eq!(metadata.message(), Some("Hi"));

        static DETAIL: Schema<'static> =
            Schema::new_member(shape_id!("t", "E"), ShapeType::String, "Detail", 0);
        static ERROR_SCHEMA: Schema<'static> =
            Schema::new_struct(shape_id!("t", "E"), ShapeType::Structure, &[&DETAIL]);
        let mut detail = None;
        protocol
            .deserialize_error_response(&response, &cfg)
            .unwrap()
            .read_struct(&ERROR_SCHEMA, &mut |member, d| {
                if member.member_name() == Some("Detail") {
                    detail = Some(d.read_string(member)?);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(detail.as_deref(), Some("d"));
    }

    /// An output with no members never reads its body, so an empty body succeeds, as it does
    /// on the legacy path. An output with members still rejects one.
    #[test]
    fn empty_body_is_read_only_for_outputs_with_members() {
        let response = Response::new(200u16.try_into().unwrap(), SdkBody::from(""));
        let empty_cfg = ConfigBag::base();

        static EMPTY_OUTPUT: Schema<'static> =
            Schema::new_struct(shape_id!("t", "Empty"), ShapeType::Structure, &[]);
        AwsQueryProtocol::new()
            .deserialize_response(&response, &EMPTY_OUTPUT, &empty_cfg)
            .unwrap()
            .read_struct(&EMPTY_OUTPUT, &mut |_, _| {
                panic!("an output with no members has nothing to read")
            })
            .unwrap();

        static NAME: Schema<'static> =
            Schema::new_member(shape_id!("t", "S"), ShapeType::String, "Name", 0);
        static OUTPUT: Schema<'static> =
            Schema::new_struct(shape_id!("t", "S"), ShapeType::Structure, &[&NAME]);
        let cfg = cfg_with_metadata();
        assert!(
            AwsQueryProtocol::new()
                .deserialize_response(&response, &OUTPUT, &cfg)
                .is_err(),
            "an empty body is malformed for an output with members"
        );
    }
}
