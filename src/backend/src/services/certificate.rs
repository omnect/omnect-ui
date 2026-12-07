//! Certificate management service
//!
//! Handles module certificate creation and persistence for `IoT` Edge modules.

#![cfg_attr(feature = "mock", allow(dead_code, unused_imports))]

use crate::{
    config::AppConfig,
    http_client::{send_with_timeout, unix_socket_client},
};
use anyhow::{Context, Result};
use log::info;
use serde::{Deserialize, Serialize};
use std::{fs::File, io::Write, time::Duration};

// aziot-edged loads the edge CA key from aziot-keyd and then creates the certificate with
// aziot-certd. It tries each of these requests again after a pause when it fails.
const EDGED_REQUESTS: u32 = 2;
const KEYD_CERTD_TRIES: u32 = 2;
const KEYD_CERTD_TIMEOUT: Duration = Duration::from_secs(30);
const KEYD_CERTD_RETRY_PAUSE: Duration = Duration::from_secs(3);
const KEYD_CERTD_REQUEST_MAX: Duration = KEYD_CERTD_TIMEOUT
    .saturating_mul(KEYD_CERTD_TRIES)
    .saturating_add(KEYD_CERTD_RETRY_PAUSE.saturating_mul(KEYD_CERTD_TRIES - 1));
const REQUEST_TIMEOUT_MARGIN: Duration = Duration::from_secs(30);
const CERTIFICATE_REQUEST_TIMEOUT: Duration = KEYD_CERTD_REQUEST_MAX
    .saturating_mul(EDGED_REQUESTS)
    .saturating_add(REQUEST_TIMEOUT_MARGIN);

// Public payload for passing to certificate creation
#[derive(Debug, Serialize)]
pub struct CreateCertPayload {
    #[serde(rename = "commonName")]
    pub common_name: String,
}

#[derive(Debug, Deserialize)]
struct PrivateKey {
    #[serde(rename = "type")]
    #[allow(dead_code)]
    type_name: String,
    bytes: String,
}

#[derive(Debug, Deserialize)]
struct CreateCertResponse {
    #[serde(rename = "privateKey")]
    private_key: PrivateKey,
    certificate: String,
    #[allow(dead_code)]
    expiration: String,
}

/// Service for certificate management operations
pub struct CertificateService;

impl CertificateService {
    /// Create a module certificate from IoT Edge workload API
    ///
    /// # Arguments
    /// * `service_client` - Device service client for retrieving IP address
    ///
    /// # Returns
    /// Result indicating success or failure
    #[cfg(feature = "mock")]
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)] // signature must match non-mock async version
    pub async fn create_module_certificate(_payload: CreateCertPayload) -> Result<()> {
        Ok(())
    }

    /// Create a module certificate from `IoT` Edge workload API
    ///
    /// # Arguments
    /// * `service_client` - Device service client for retrieving IP address
    ///
    /// # Returns
    /// Result indicating success or failure
    #[cfg(not(feature = "mock"))]
    pub async fn create_module_certificate(payload: CreateCertPayload) -> Result<()> {
        info!("create module certificate");

        let iot_edge = &AppConfig::get().iot_edge;
        let path = format!(
            "/modules/{}/genid/{}/certificate/server?api-version={}",
            iot_edge.module_id, iot_edge.module_generation_id, iot_edge.api_version
        );
        let response = Self::request_certificate(
            &iot_edge.workload_uri,
            &path,
            &payload,
            CERTIFICATE_REQUEST_TIMEOUT,
        )
        .await?;

        let paths = &AppConfig::get().certificate;
        let mut cert_file =
            File::create(&paths.cert_path).context("failed to create certificate file")?;
        let mut key_file = File::create(&paths.key_path).context("failed to create key file")?;

        cert_file
            .write_all(response.certificate.as_bytes())
            .context("failed to write certificate")?;

        key_file
            .write_all(response.private_key.bytes.as_bytes())
            .context("failed to write private key")
    }

    /// Request a server certificate from the `IoT` Edge workload API
    async fn request_certificate(
        workload_uri: &str,
        path: &str,
        payload: &CreateCertPayload,
        timeout: Duration,
    ) -> Result<CreateCertResponse> {
        let client = unix_socket_client(workload_uri)?;
        let url = format!("http://localhost{path}");

        info!("POST {url} with payload: {payload:?}");

        let body = send_with_timeout(
            client.post(&url).json(payload),
            "certificate request",
            "IoT Edge workload API",
            timeout,
        )
        .await?;

        serde_json::from_str(&body).context("failed to parse certificate response")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_client::{is_timeout, silent_socket};

    #[tokio::test]
    async fn certificate_request_times_out() {
        const SHORT: Duration = Duration::from_millis(100);
        const TEST_GUARD: Duration = Duration::from_secs(5);

        let (_dir, path) = silent_socket::bind();
        let payload = CreateCertPayload {
            common_name: "192.168.0.1".to_string(),
        };
        let request = CertificateService::request_certificate(
            path.to_str().expect("invalid socket path"),
            "/modules/omnect-ui/genid/1/certificate/server?api-version=2019-01-30",
            &payload,
            SHORT,
        );

        let e = tokio::time::timeout(TEST_GUARD, request)
            .await
            .expect("request did not use the timeout")
            .expect_err("request to a silent workload API must fail");
        assert!(is_timeout(&e), "expected a timeout, got: {e:#}");
        assert_eq!(
            e.to_string(),
            "IoT Edge workload API did not answer within 0 s"
        );
    }
}
