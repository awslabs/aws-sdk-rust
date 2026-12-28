# aws-sdk-kiroadmin

Use the Kiro Admin API to manage Kiro subscriptions and credit pools for the users and groups in your organization. With the Kiro Admin API, you can: - Create, update, delete, and list your Kiro profiles, and find the identifiers you need for other calls, such as the profile ARN and the credit pool ARN. - Subscribe users and groups to a Kiro subscription tier, change their tier, unsubscribe them, and list who is subscribed. - Add users and groups to a credit pool and list its members, and set and list credit usage limits for the pool, a group, or a user. - Look up the users and groups in the external identity provider connected to your Kiro profile. - Check whether your account can use a prepaid or postpaid credit pool, and list your credit purchases. Users and groups must already exist in IAM Identity Center or in your external identity provider. To manage users and groups in IAM Identity Center, use the Identity Store API. For more information, see [Subscription management](https://kiro.dev/docs/enterprise/subscription-management/) in the Kiro documentation.

## Getting Started

> Examples are available for many services and operations, check out the
> [usage examples](https://github.com/awsdocs/aws-doc-sdk-examples/tree/main/rustv1).

The SDK provides one crate per AWS service. You must add [Tokio](https://crates.io/crates/tokio)
as a dependency within your Rust project to execute asynchronous code. To add `aws-sdk-kiroadmin` to
your project, add the following to your **Cargo.toml** file:

```toml
[dependencies]
aws-config = { version = "1.1.7", features = ["behavior-version-latest"] }
aws-sdk-kiroadmin = "1.0.0"
tokio = { version = "1", features = ["full"] }
```

Then in code, a client can be created with the following:

```rust,no_run
use aws_sdk_kiroadmin as kiroadmin;

#[::tokio::main]
async fn main() -> Result<(), kiroadmin::Error> {
    let config = aws_config::load_from_env().await;
    let client = aws_sdk_kiroadmin::Client::new(&config);

    // ... make some calls with the client

    Ok(())
}
```

See the [client documentation](https://docs.rs/aws-sdk-kiroadmin/latest/aws_sdk_kiroadmin/client/struct.Client.html)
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

