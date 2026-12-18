# aws-sdk-coda

Amazon Web Services IAM CODA lets a service provider obtain scoped access to a customer's Amazon Web Services accounts with the customer's approval. A service provider uses this API to define capabilities (permission templates, or entitlements that provision no IAM role), bundle them into packages, and offer a package as a delegation to a customer account, or to an organization or organizational units (OUs) in Organizations. The customer uses the same API to accept or reject the delegation. After acceptance, IAM CODA creates a capability grant for each capability in the package in each account that the delegation covers (a linked account), and associates the grants with an access group. An operator is a principal that the access group's resource policy allows to use the grants. To use a grant, an operator calls the IssueGrantContext operation of IAM CODA Access and presents the returned grant context to the STS AssumeRole operation. IAM CODA does not issue credentials.

## Getting Started

> Examples are available for many services and operations, check out the
> [usage examples](https://github.com/awsdocs/aws-doc-sdk-examples/tree/main/rustv1).

The SDK provides one crate per AWS service. You must add [Tokio](https://crates.io/crates/tokio)
as a dependency within your Rust project to execute asynchronous code. To add `aws-sdk-coda` to
your project, add the following to your **Cargo.toml** file:

```toml
[dependencies]
aws-config = { version = "1.1.7", features = ["behavior-version-latest"] }
aws-sdk-coda = "1.1.0"
tokio = { version = "1", features = ["full"] }
```

Then in code, a client can be created with the following:

```rust,no_run
use aws_sdk_coda as coda;

#[::tokio::main]
async fn main() -> Result<(), coda::Error> {
    let config = aws_config::load_from_env().await;
    let client = aws_sdk_coda::Client::new(&config);

    // ... make some calls with the client

    Ok(())
}
```

See the [client documentation](https://docs.rs/aws-sdk-coda/latest/aws_sdk_coda/client/struct.Client.html)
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

