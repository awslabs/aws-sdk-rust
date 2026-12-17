# aws-sdk-continuum

AWS Continuum finds, validates, prioritizes, and remediates code vulnerabilities across the source repositories and AWS resources in your environments. Continuum ingests security findings, confirms which ones are genuinely exploitable, ranks them by risk, and produces patches you can review and apply.

An _environment_ is the unit of analysis in AWS Continuum. It brings together the code sources you select from your integrations, an operating policy that governs scanning and patch creation, and the state of the work Continuum performs. An _integration_ connects an environment to an external source provider, such as GitHub or Amazon S3. A _collector_ registers AWS Config in your account and forwards infrastructure state to the environments it is associated with.

As Continuum processes an environment, it records _scans_, _findings_, and _issues_. A scan builds the selected source and analyzes it. A finding is a single reported vulnerability, which Continuum validates for exploitability. A confirmed finding is promoted into an issue, a remediation work item that carries severity, validation evidence, and the patches Continuum produces to resolve it.

This API reference describes the operations and data types for AWS Continuum.

For more information, see the [AWS Continuum User Guide](https://docs.aws.amazon.com/continuum/latest/userguide/what-is-continuum.html). For information about service quotas, see [Quotas](https://docs.aws.amazon.com/continuum/latest/userguide/quotas.html).

## Getting Started

> Examples are available for many services and operations, check out the
> [usage examples](https://github.com/awsdocs/aws-doc-sdk-examples/tree/main/rustv1).

The SDK provides one crate per AWS service. You must add [Tokio](https://crates.io/crates/tokio)
as a dependency within your Rust project to execute asynchronous code. To add `aws-sdk-continuum` to
your project, add the following to your **Cargo.toml** file:

```toml
[dependencies]
aws-config = { version = "1.1.7", features = ["behavior-version-latest"] }
aws-sdk-continuum = "1.11.0"
tokio = { version = "1", features = ["full"] }
```

Then in code, a client can be created with the following:

```rust,no_run
use aws_sdk_continuum as continuum;

#[::tokio::main]
async fn main() -> Result<(), continuum::Error> {
    let config = aws_config::load_from_env().await;
    let client = aws_sdk_continuum::Client::new(&config);

    // ... make some calls with the client

    Ok(())
}
```

See the [client documentation](https://docs.rs/aws-sdk-continuum/latest/aws_sdk_continuum/client/struct.Client.html)
for information on what calls can be made, and the inputs and outputs for each of those calls.

## Using the SDK

Until the SDK is released, we will be adding information about using the SDK to the
[Developer Guide](https://docs.aws.amazon.com/sdk-for-rust/latest/dg/welcome.html). Feel free to suggest
additional sections for the guide by opening an issue and describing what you are trying to do.

## Getting Help

* [GitHub discussions](https://github.com/awslabs/aws-sdk-rust/discussions) - For ideas, RFCs & general questions
* [GitHub issues](https://github.com/awslabs/aws-sdk-rust/issues/new/choose) - For bug reports & feature requests
* [Generated Docs (latest version)](https://awslabs.github.io/aws-sdk-rust/)
* [Usage examples](https://github.com/awsdocs/aws-doc-sdk-examples/tree/main/rustv1)

## License

This project is licensed under the Apache-2.0 License.

