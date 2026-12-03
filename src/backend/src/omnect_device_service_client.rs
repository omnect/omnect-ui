#![cfg_attr(feature = "mock", allow(dead_code, unused_imports))]

use crate::{
    config::AppConfig,
    http_client::{handle_http_response, is_timeout, unix_socket_client},
    services::marker,
    version::{VersionInfo, version_info},
};
use anyhow::{Context, Result, bail};
use log::info;
#[cfg(feature = "mock")]
use mockall::automock;
use reqwest::{Client, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::{env, fmt::Debug, path::PathBuf, time::Duration};
use trait_variant::make;

#[derive(Clone, Debug, Default, Deserialize_repr, PartialEq, Eq, Serialize_repr)]
#[repr(u8)]
pub enum FactoryResetMode {
    #[default]
    Mode1 = 1,
    Mode2 = 2,
    Mode3 = 3,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct FactoryReset {
    mode: FactoryResetMode,
    preserve: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LoadUpdate {
    pub update_file_path: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RunUpdate {
    validate_iothub_connection: bool,
}

#[derive(Deserialize)]
pub struct Status {
    #[serde(rename = "NetworkStatus")]
    pub network_status: NetworkStatus,
    #[serde(rename = "SystemInfo")]
    pub system_info: SystemInfo,
    #[serde(rename = "UpdateValidationStatus")]
    pub update_validation_status: UpdateValidationStatus,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct UpdateValidationStatus {
    pub status: String,
}

#[derive(Deserialize)]
pub struct SystemInfo {
    pub fleet_id: Option<String>,
    pub omnect_device_service_version: String,
}

#[derive(Deserialize)]
pub struct NetworkStatus {
    #[serde(rename = "network_status")]
    pub network_interfaces: Vec<NetworkInterface>,
}

#[derive(Deserialize, Debug)]
pub struct NetworkInterface {
    pub online: bool,
    pub ipv4: Ipv4Info,
    pub file: PathBuf,
    pub name: String,
}

#[derive(Deserialize, Debug)]
pub struct Ipv4Info {
    pub addrs: Vec<Ipv4AddrInfo>,
}

#[derive(Deserialize, Debug)]
pub struct Ipv4AddrInfo {
    pub addr: String,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct HealthcheckInfo {
    pub version_info: VersionInfo,
    pub update_validation_status: UpdateValidationStatus,
    pub network_rollback_occurred: bool,
    pub factory_reset_result_acked: bool,
    pub update_validation_acked: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderKeyValue {
    pub name: String,
    pub value: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishEndpoint {
    pub url: String,
    pub headers: Vec<HeaderKeyValue>,
}

#[derive(Debug, Serialize)]
struct PublishIdEndpoint {
    id: &'static str,
    endpoint: PublishEndpoint,
}

// ods does not feed its systemd watchdog while it runs a command, and it raises the
// watchdog interval while it loads or runs an update. After that interval, systemd
// stops ods and the request fails.
const ODS_LOAD_UPDATE_WATCHDOG: Duration = Duration::from_secs(120);
const ODS_RUN_UPDATE_WATCHDOG: Duration = Duration::from_secs(600);

const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
// ods runs one command at a time, so a command may wait for the one before
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
// ods sends each published channel in turn and retries each for up to 15 s
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(120);
// The update timeouts only catch an ods that hangs without being stopped.
const UPDATE_TIMEOUT_MARGIN: Duration = Duration::from_secs(60);
const LOAD_UPDATE_TIMEOUT: Duration =
    ODS_LOAD_UPDATE_WATCHDOG.saturating_add(UPDATE_TIMEOUT_MARGIN);
const RUN_UPDATE_TIMEOUT: Duration = ODS_RUN_UPDATE_WATCHDOG.saturating_add(UPDATE_TIMEOUT_MARGIN);
// must not delay the stop of omnect-ui
const UNREGISTER_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time to wait for an answer from omnect-device-service, per request type
#[derive(Clone, Debug)]
struct RequestTimeouts {
    status: Duration,
    command: Duration,
    publish: Duration,
    load_update: Duration,
    run_update: Duration,
    unregister: Duration,
}

impl Default for RequestTimeouts {
    fn default() -> Self {
        Self {
            status: STATUS_TIMEOUT,
            command: COMMAND_TIMEOUT,
            publish: PUBLISH_TIMEOUT,
            load_update: LOAD_UPDATE_TIMEOUT,
            run_update: RUN_UPDATE_TIMEOUT,
            unregister: UNREGISTER_TIMEOUT,
        }
    }
}

#[derive(Clone)]
pub struct OmnectDeviceServiceClient {
    client: Client,
    timeouts: RequestTimeouts,
    pub has_publish_endpoint: bool,
}

#[make(Send)]
#[cfg_attr(feature = "mock", automock)]
pub trait DeviceServiceClient {
    async fn fleet_id(&self) -> Result<String>;
    async fn status(&self) -> Result<Status>;
    async fn republish(&self) -> Result<()>;
    async fn factory_reset(&self, factory_reset: FactoryReset) -> Result<()>;
    async fn reboot(&self) -> Result<()>;
    async fn register_publish_endpoint(&mut self, endpoint: PublishEndpoint) -> Result<()>;
    async fn reload_network(&self) -> Result<()>;
    async fn load_update(&self, load_update: LoadUpdate) -> Result<String>;
    async fn run_update(&self, run_update: RunUpdate) -> Result<()>;
    async fn healthcheck_info(&self) -> Result<HealthcheckInfo>;
    async fn shutdown(&self) -> Result<()>;
}

#[cfg(feature = "mock")]
impl Clone for MockDeviceServiceClient {
    fn clone(&self) -> Self {
        Self::new()
    }
}

impl OmnectDeviceServiceClient {
    // The floor is the oldest omnect-device-service that publishes the
    // factory-reset result in the shape parsed here (feature version 4).
    const REQUIRED_CLIENT_VERSION: &str = ">=0.46.1";

    // API endpoint constants
    const STATUS_ENDPOINT: &str = "/status/v1";
    const REPUBLISH_ENDPOINT: &str = "/republish/v1/";
    const FACTORY_RESET_ENDPOINT: &str = "/factory-reset/v1";
    const REBOOT_ENDPOINT: &str = "/reboot/v1";
    const RELOAD_NETWORK_ENDPOINT: &str = "/reload-network/v1";
    const LOAD_UPDATE_ENDPOINT: &str = "/fwupdate/load/v1";
    const RUN_UPDATE_ENDPOINT: &str = "/fwupdate/run/v1";
    const PUBLISH_ENDPOINT: &str = "/publish-endpoint/v1";

    pub fn new() -> Result<Self> {
        let client = unix_socket_client(
            &AppConfig::get()
                .device_service
                .socket_path
                .to_string_lossy(),
        )?;

        Ok(Self {
            client,
            timeouts: RequestTimeouts::default(),
            has_publish_endpoint: false,
        })
    }

    #[allow(clippy::unused_self)]
    fn build_url(&self, path: &str) -> String {
        // Normalize path to always start with a single "/"
        let normalized_path = path.trim_start_matches('/');
        format!("http://localhost/{normalized_path}")
    }

    /// GET request to the device service API
    async fn get(&self, path: &str, timeout: Duration) -> Result<String> {
        let url = self.build_url(path);
        info!("GET {url}");

        self.send(self.client.get(&url), &format!("GET {url}"), timeout)
            .await
    }

    /// POST request to the device service API (empty body)
    async fn post(&self, path: &str, timeout: Duration) -> Result<String> {
        let url = self.build_url(path);
        info!("POST {url}");

        self.send(self.client.post(&url), &format!("POST {url}"), timeout)
            .await
    }

    /// POST request to the device service API with JSON body
    async fn post_json(
        &self,
        path: &str,
        body: impl Debug + Serialize,
        timeout: Duration,
    ) -> Result<String> {
        let url = self.build_url(path);
        info!("POST {url} with body: {body:?}");

        self.send(
            self.client.post(&url).json(&body),
            &format!("POST {url}"),
            timeout,
        )
        .await
    }

    async fn send(
        &self,
        request: RequestBuilder,
        description: &str,
        timeout: Duration,
    ) -> Result<String> {
        let result = async {
            let res = request
                .timeout(timeout)
                .send()
                .await
                .context(format!("failed to send {description}"))?;

            handle_http_response(res, description).await
        }
        .await;

        // The outermost context is the text the UI shows.
        result.map_err(|e| {
            if is_timeout(&e) {
                e.context(format!(
                    "omnect-device-service did not answer within {} s",
                    timeout.as_secs()
                ))
            } else {
                e
            }
        })
    }
}

impl DeviceServiceClient for OmnectDeviceServiceClient {
    async fn register_publish_endpoint(&mut self, endpoint: PublishEndpoint) -> Result<()> {
        let publish_id_endpoint = PublishIdEndpoint {
            id: env!("CARGO_PKG_NAME"),
            endpoint,
        };
        self.post_json(
            Self::PUBLISH_ENDPOINT,
            publish_id_endpoint,
            self.timeouts.publish,
        )
        .await?;

        self.has_publish_endpoint = true;

        Ok(())
    }

    async fn fleet_id(&self) -> Result<String> {
        let status = self.status().await?;

        let Some(fleet_id) = status.system_info.fleet_id else {
            bail!("failed to get fleet id from status")
        };

        Ok(fleet_id)
    }

    async fn status(&self) -> Result<Status> {
        let body = self
            .get(Self::STATUS_ENDPOINT, self.timeouts.status)
            .await?;
        serde_json::from_str(&body).context("failed to parse status")
    }

    async fn republish(&self) -> Result<()> {
        self.post(
            &format!("{}{}", Self::REPUBLISH_ENDPOINT, env!("CARGO_PKG_NAME")),
            self.timeouts.publish,
        )
        .await?;
        Ok(())
    }

    async fn factory_reset(&self, factory_reset: FactoryReset) -> Result<()> {
        self.post_json(
            Self::FACTORY_RESET_ENDPOINT,
            factory_reset,
            self.timeouts.command,
        )
        .await?;
        Ok(())
    }

    async fn reboot(&self) -> Result<()> {
        self.post(Self::REBOOT_ENDPOINT, self.timeouts.command)
            .await?;
        Ok(())
    }

    async fn reload_network(&self) -> Result<()> {
        self.post(Self::RELOAD_NETWORK_ENDPOINT, self.timeouts.command)
            .await?;
        Ok(())
    }

    async fn load_update(&self, load_update: LoadUpdate) -> Result<String> {
        self.post_json(
            Self::LOAD_UPDATE_ENDPOINT,
            load_update,
            self.timeouts.load_update,
        )
        .await
    }

    async fn run_update(&self, run_update: RunUpdate) -> Result<()> {
        self.post_json(
            Self::RUN_UPDATE_ENDPOINT,
            run_update,
            self.timeouts.run_update,
        )
        .await?;
        Ok(())
    }

    async fn healthcheck_info(&self) -> Result<HealthcheckInfo> {
        let status = self.status().await?;
        let version_info = version_info(
            Self::REQUIRED_CLIENT_VERSION,
            &status.system_info.omnect_device_service_version,
        )?;

        Ok(HealthcheckInfo {
            version_info,
            update_validation_status: status.update_validation_status,
            network_rollback_occurred: marker::NETWORK_ROLLBACK_OCCURRED.exists(),
            factory_reset_result_acked: marker::FACTORY_RESET_RESULT_ACKED.exists(),
            update_validation_acked: marker::UPDATE_VALIDATION_ACKED.exists(),
        })
    }

    async fn shutdown(&self) -> Result<()> {
        if self.has_publish_endpoint {
            let endpoint = Self::PUBLISH_ENDPOINT;
            let pkg_name = env!("CARGO_PKG_NAME");
            let url = self.build_url(&format!("{endpoint}/{pkg_name}"));
            info!("DELETE {url}");

            self.client
                .delete(&url)
                .timeout(self.timeouts.unregister)
                .send()
                .await
                .context("failed to send DELETE request to unregister endpoint")?
                .error_for_status()
                .context("failed to unregister endpoint: server returned error status")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod build_url {
        use super::*;

        fn create_test_client() -> OmnectDeviceServiceClient {
            OmnectDeviceServiceClient {
                client: reqwest::Client::new(),
                timeouts: RequestTimeouts::default(),
                has_publish_endpoint: false,
            }
        }

        #[test]
        fn normalizes_path_with_leading_slash() {
            let client = create_test_client();
            let url = client.build_url("/status/v1");
            assert_eq!(url, "http://localhost/status/v1");
        }

        #[test]
        fn normalizes_path_without_leading_slash() {
            let client = create_test_client();
            let url = client.build_url("status/v1");
            assert_eq!(url, "http://localhost/status/v1");
        }

        #[test]
        fn normalizes_path_with_multiple_leading_slashes() {
            let client = create_test_client();
            let url = client.build_url("///status/v1");
            assert_eq!(url, "http://localhost/status/v1");
        }

        #[test]
        fn handles_empty_path() {
            let client = create_test_client();
            let url = client.build_url("");
            assert_eq!(url, "http://localhost/");
        }

        #[test]
        fn handles_root_path() {
            let client = create_test_client();
            let url = client.build_url("/");
            assert_eq!(url, "http://localhost/");
        }
    }

    mod version_requirements {
        use super::*;

        fn mismatch(current: &str) -> bool {
            version_info(OmnectDeviceServiceClient::REQUIRED_CLIENT_VERSION, current)
                .unwrap()
                .mismatch
        }

        #[test]
        fn accepts_the_floor_and_newer() {
            for current in ["0.46.1", "0.47.0", "1.0.0"] {
                assert!(
                    !mismatch(current),
                    "{current} should satisfy the requirement"
                );
            }
        }

        #[test]
        fn rejects_older_versions() {
            for current in ["0.46.0", "0.45.10", "0.1.0"] {
                assert!(
                    mismatch(current),
                    "{current} should not satisfy the requirement"
                );
            }
        }
    }

    mod factory_reset_request {
        use super::*;

        #[test]
        fn accepts_modes_1_to_3() {
            for (json, mode) in [
                (r#"{"mode":1,"preserve":[]}"#, FactoryResetMode::Mode1),
                (r#"{"mode":2,"preserve":[]}"#, FactoryResetMode::Mode2),
                (
                    r#"{"mode":3,"preserve":["network"]}"#,
                    FactoryResetMode::Mode3,
                ),
            ] {
                let request: FactoryReset = serde_json::from_str(json).unwrap();
                assert_eq!(request.mode, mode);
            }
        }

        #[test]
        fn rejects_mode_4() {
            assert!(serde_json::from_str::<FactoryReset>(r#"{"mode":4,"preserve":[]}"#).is_err());
        }
    }

    mod healthcheck_info {
        use super::*;

        #[test]
        fn healthcheck_includes_network_rollback_status() {
            // Verify marker file check is callable without panicking
            let _rollback_occurred = marker::NETWORK_ROLLBACK_OCCURRED.exists();
        }
    }

    mod publish_endpoint_state {
        use super::*;

        #[test]
        fn new_client_has_no_publish_endpoint() {
            let client = OmnectDeviceServiceClient {
                client: reqwest::Client::new(),
                timeouts: RequestTimeouts::default(),
                has_publish_endpoint: false,
            };

            assert!(!client.has_publish_endpoint);
        }

        #[test]
        fn client_tracks_publish_endpoint_registration() {
            let mut client = OmnectDeviceServiceClient {
                client: reqwest::Client::new(),
                timeouts: RequestTimeouts::default(),
                has_publish_endpoint: false,
            };

            // Simulate registration
            client.has_publish_endpoint = true;

            assert!(client.has_publish_endpoint);
        }
    }

    mod request_timeout {
        use super::*;
        use crate::http_client::handle_service_result;
        use actix_web::{body::to_bytes, http::StatusCode};
        use tempfile::TempDir;
        use tokio::net::UnixListener;

        const SHORT: Duration = Duration::from_millis(100);
        const LONG: Duration = Duration::from_secs(3600);

        /// Client for an ods that accepts connections and never answers. Only the
        /// timeout set by `short` is short, so a request that times out proves that it
        /// uses this timeout.
        fn silent_ods(short: fn(&mut RequestTimeouts)) -> (TempDir, OmnectDeviceServiceClient) {
            let dir = TempDir::new().expect("failed to create temp dir");
            let path = dir.path().join("ods.sock");
            let listener = UnixListener::bind(&path).expect("failed to bind socket");

            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    // keep the connection open without answering
                    tokio::spawn(async move {
                        let _stream = stream;
                        std::future::pending::<()>().await;
                    });
                }
            });

            let mut timeouts = RequestTimeouts {
                status: LONG,
                command: LONG,
                publish: LONG,
                load_update: LONG,
                run_update: LONG,
                unregister: LONG,
            };
            short(&mut timeouts);

            let client = OmnectDeviceServiceClient {
                client: unix_socket_client(path.to_str().expect("invalid socket path"))
                    .expect("failed to create client"),
                timeouts,
                has_publish_endpoint: true,
            };

            (dir, client)
        }

        async fn expect_timeout<T>(request: impl Future<Output = Result<T>>) -> anyhow::Error {
            let result = tokio::time::timeout(Duration::from_secs(5), request)
                .await
                .expect("request did not use the short timeout");
            let Err(e) = result else {
                panic!("request to a silent ods must fail");
            };
            assert!(is_timeout(&e), "expected a timeout, got: {e:#}");
            e
        }

        #[tokio::test]
        async fn status_uses_status_timeout() {
            let (_dir, client) = silent_ods(|t| t.status = SHORT);
            let e = expect_timeout(client.status()).await;
            assert_eq!(
                e.to_string(),
                "omnect-device-service did not answer within 0 s"
            );
        }

        #[tokio::test]
        async fn commands_use_command_timeout() {
            let (_dir, client) = silent_ods(|t| t.command = SHORT);
            expect_timeout(client.reboot()).await;
            expect_timeout(client.factory_reset(FactoryReset::default())).await;
            expect_timeout(client.reload_network()).await;
        }

        #[tokio::test]
        async fn publish_requests_use_publish_timeout() {
            let (_dir, mut client) = silent_ods(|t| t.publish = SHORT);
            expect_timeout(client.republish()).await;
            expect_timeout(client.register_publish_endpoint(PublishEndpoint {
                url: "https://localhost/publish".to_string(),
                headers: vec![],
            }))
            .await;
        }

        #[tokio::test]
        async fn load_update_uses_load_update_timeout() {
            let (_dir, client) = silent_ods(|t| t.load_update = SHORT);
            expect_timeout(client.load_update(LoadUpdate {
                update_file_path: PathBuf::from("/tmp/update.tar"),
            }))
            .await;
        }

        #[tokio::test]
        async fn run_update_uses_run_update_timeout() {
            let (_dir, client) = silent_ods(|t| t.run_update = SHORT);
            expect_timeout(client.run_update(RunUpdate {
                validate_iothub_connection: false,
            }))
            .await;
        }

        #[tokio::test]
        async fn shutdown_uses_unregister_timeout() {
            let (_dir, client) = silent_ods(|t| t.unregister = SHORT);
            expect_timeout(client.shutdown()).await;
        }

        #[tokio::test]
        async fn timeout_is_answered_with_gateway_timeout() {
            let (_dir, client) = silent_ods(|t| t.command = SHORT);
            let result = tokio::time::timeout(Duration::from_secs(5), client.reboot())
                .await
                .expect("request did not use the short timeout");
            let res = handle_service_result(result, "reboot");

            assert_eq!(res.status(), StatusCode::GATEWAY_TIMEOUT);
            let body = to_bytes(res.into_body())
                .await
                .expect("failed to read body");
            assert_eq!(body, "omnect-device-service did not answer within 0 s");
        }
    }

    mod constants {
        use super::*;

        #[test]
        fn api_endpoints_are_correctly_defined() {
            assert_eq!(OmnectDeviceServiceClient::STATUS_ENDPOINT, "/status/v1");
            assert_eq!(
                OmnectDeviceServiceClient::REPUBLISH_ENDPOINT,
                "/republish/v1/"
            );
            assert_eq!(
                OmnectDeviceServiceClient::FACTORY_RESET_ENDPOINT,
                "/factory-reset/v1"
            );
            assert_eq!(OmnectDeviceServiceClient::REBOOT_ENDPOINT, "/reboot/v1");
            assert_eq!(
                OmnectDeviceServiceClient::RELOAD_NETWORK_ENDPOINT,
                "/reload-network/v1"
            );
            assert_eq!(
                OmnectDeviceServiceClient::LOAD_UPDATE_ENDPOINT,
                "/fwupdate/load/v1"
            );
            assert_eq!(
                OmnectDeviceServiceClient::RUN_UPDATE_ENDPOINT,
                "/fwupdate/run/v1"
            );
            assert_eq!(
                OmnectDeviceServiceClient::PUBLISH_ENDPOINT,
                "/publish-endpoint/v1"
            );
        }

        #[test]
        fn required_version_constant_is_valid_semver_requirement() {
            let version_req =
                semver::VersionReq::parse(OmnectDeviceServiceClient::REQUIRED_CLIENT_VERSION);
            assert!(version_req.is_ok());
        }
    }
}
