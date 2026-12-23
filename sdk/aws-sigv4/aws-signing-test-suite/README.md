# AWS SigV4 and SigV4A Signing Test Suite

This test suite is taken from the [CRT test suite](https://github.com/awslabs/aws-c-auth/tree/v0.9.0/tests/aws-signing-test-suite).

We added the following changes:

* Migrated old format tests `double-url-encode` and `double-encode-path` not in the new suite as we use these in many tests.
* Added `get-header-value-tab` (v4 and v4a): header values with runs of tabs and spaces, which canonicalize to a single space. The fixtures were generated with the aws-c-auth suite harness (`GENERATE_TEST_CASES`) at aws-c-auth commit `c50c3410368aa21180c8c55a94572a11898a9d69`.