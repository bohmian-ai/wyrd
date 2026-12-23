//! Static GitHub App RSA test keypair for configuration and mock tests.
//!
//! These keys are strictly non-production fixtures checked in for unit and
//! loopback integration tests.

/// RSA PKCS#8 private key PEM for the test GitHub App.
pub const APP_PRIVATE_KEY_PEM: &str = include_str!("github_test_app_key.pem");

/// Public half of [`APP_PRIVATE_KEY_PEM`], used to verify App JWTs in mocks
/// and to test key-format rejection in configuration parsing.
pub const APP_PUBLIC_KEY_PEM: &str = include_str!("github_test_app_key.pub.pem");
