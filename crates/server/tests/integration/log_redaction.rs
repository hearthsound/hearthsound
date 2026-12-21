//! Confirms that no credential reaches the logs.
//!
//! `/rest` takes its credentials from the query string and the native API takes
//! them from the JSON body, so a request log that recorded the URI or the body
//! would print them. The request span records the method and the path only, and
//! this test holds the server to that: every credential the test sends is
//! absent from everything the server logs, from the fixture's own setup to the
//! last request.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Write;
use std::sync::{Arc, Mutex, MutexGuard};

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use tracing_subscriber::fmt::MakeWriter;

use crate::common::{ACCOUNT_PASSWORD, Fixture, USERNAME};

/// A writer that appends everything written to a shared buffer.
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

/// Locks the capture buffer, ignoring poisoning.
fn buffer(capture: &Capture) -> MutexGuard<'_, Vec<u8>> {
    match capture.0.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        buffer(self).extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Capture {
    type Writer = Capture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// The lowercase hexadecimal MD5 of the secret followed by the salt, which is
/// the token a client computes for the salted-token login.
fn token(secret: &str, salt: &str) -> String {
    use md5::{Digest, Md5};
    Md5::digest(format!("{secret}{salt}"))
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// No credential the test sends appears in the server's logs.
#[tokio::test]
async fn credentials_never_reach_the_logs() {
    // One subscriber per test process; a second install in the same process is
    // harmless and its error is ignored.
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_env_filter(tracing_subscriber::EnvFilter::new("trace"))
        .finish();
    let _ = tracing::subscriber::set_global_default(subscriber);

    let fixture = Fixture::new().await;
    let base = fixture.base_url();

    // The three `/rest` credential shapes: password, API key and salted token.
    let salt = "redactionsalt";
    let hashed = token(&fixture.app_password, salt);
    for query in [
        format!("u={USERNAME}&p={ACCOUNT_PASSWORD}&v=1.16.1&c=redaction&f=json"),
        format!("apiKey={}&v=1.16.1&c=redaction&f=json", fixture.api_key),
        format!("u={USERNAME}&t={hashed}&s={salt}&v=1.16.1&c=redaction&f=json"),
    ] {
        let response = fixture
            .client
            .get(format!("{base}/rest/ping?{query}"))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
    }

    // A native login with a wrong password: the body holds the credential.
    let wrong = "wrong-password-xyz";
    let response = fixture
        .client
        .post(format!("{base}/api/v1/auth/login"))
        .header(CONTENT_TYPE, "application/json")
        .body(
            serde_json::json!({ "username": USERNAME, "password": wrong }).to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Creating an API key answers its secret once; the response body and the
    // bearer credential of the request must stay out of the logs.
    let response = fixture
        .client
        .post(format!("{base}/api/v1/me/api-keys"))
        .header(AUTHORIZATION, format!("Bearer {}", fixture.api_key))
        .header(CONTENT_TYPE, "application/json")
        .body(serde_json::json!({ "name": "redaction" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let created: serde_json::Value =
        serde_json::from_str(&response.text().await.unwrap()).unwrap();
    let secret = created["secret"].as_str().unwrap();

    let logs = String::from_utf8_lossy(&buffer(&capture)).into_owned();
    for leaked in [
        ACCOUNT_PASSWORD,
        fixture.api_key.as_str(),
        fixture.app_password.as_str(),
        hashed.as_str(),
        wrong,
        secret,
    ] {
        assert!(
            !logs.contains(leaked),
            "the logs leaked a credential: {leaked}"
        );
    }
    fixture.stop().await;
}