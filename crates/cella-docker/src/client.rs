//! Docker daemon connection management.

use bollard::Docker;
use cella_backend::BackendEndpoint;
use tracing::debug;

use crate::CellaDockerError;

/// Normalize a `--docker-host` value to a full URI string.
///
/// Bare socket paths (starting with `/`) are prefixed with `unix://`.
/// Values that already carry a scheme (`unix://`, `tcp://`, etc.) pass through unchanged.
fn normalize_host_endpoint(host: &str) -> String {
    if host.starts_with('/') {
        format!("unix://{host}")
    } else {
        host.to_string()
    }
}

/// The URI `Docker::connect_with_host` takes for a `--docker-host` value.
///
/// A scheme-less `host:port` is TCP, as it was when cella called `connect_with_http` directly.
fn connection_uri(host: &str) -> String {
    let uri = normalize_host_endpoint(host);
    if uri.contains("://") {
        uri
    } else {
        format!("tcp://{uri}")
    }
}

const DEFAULT_SOCKET: &str = "unix:///var/run/docker.sock";

/// The socket to connect to for a host resolved the way the docker CLI resolves it: a non-empty `DOCKER_HOST`, else the current context.
///
/// Only a `unix://` host is used and anything else falls back to the default socket, as `Docker::connect_with_local_defaults` does.
/// A context that no longer exists falls back to it too: bollard gives up there before trying any socket, but the documented discovery order tries the default socket first.
fn local_socket(
    resolved: Result<String, bollard::errors::Error>,
) -> Result<String, bollard::errors::Error> {
    match resolved {
        Ok(host) if host.starts_with("unix://") => Ok(host),
        Ok(_) => Ok(DEFAULT_SOCKET.to_string()),
        Err(bollard::errors::Error::DockerContextNotFoundError { name }) => {
            debug!("Docker context {name} does not exist, trying the default socket");
            Ok(DEFAULT_SOCKET.to_string())
        }
        Err(e) => Err(e),
    }
}

/// The endpoint to record for the local socket `host`: a context's own socket by context name, as the discovery fallback does, anything else by its URI.
fn local_socket_endpoint(host: String, context: Option<String>) -> BackendEndpoint {
    match context {
        Some(name) if host != DEFAULT_SOCKET => BackendEndpoint::NamedContext(name),
        _ => BackendEndpoint::HostUri(host),
    }
}

/// Connect to the local socket bollard's defaults would use, recording the endpoint it reached.
fn connect_local_defaults() -> Result<(Docker, BackendEndpoint), bollard::errors::Error> {
    let host = local_socket(bollard::context::resolve_host(DEFAULT_SOCKET))?;
    let docker = Docker::connect_with_host(&host)?;
    // The host came from the current context only when `DOCKER_HOST` did not supply it.
    let context = std::env::var("DOCKER_HOST")
        .ok()
        .is_none_or(|h| h.is_empty())
        .then(bollard::context::current_context_name)
        .flatten();
    Ok((docker, local_socket_endpoint(host, context)))
}

/// Wrapper around the bollard Docker client.
pub struct DockerClient {
    inner: Docker,
    /// Resolved daemon endpoint recorded at connect time.
    pub(crate) endpoint: BackendEndpoint,
}

impl DockerClient {
    /// Connect using auto-detect with fallback discovery.
    ///
    /// Strategy:
    /// 1. Try bollard defaults (`DOCKER_HOST` env var / `/var/run/docker.sock`)
    /// 2. On failure, discover alternative sockets (docker context, known paths)
    /// 3. If all fail, return a detailed error listing everything tried
    ///
    /// # Errors
    ///
    /// Returns `CellaDockerError::RuntimeNotFound` if no reachable socket is found.
    pub fn connect() -> Result<Self, CellaDockerError> {
        // Fast path: bollard defaults (DOCKER_HOST or /var/run/docker.sock)
        match connect_local_defaults() {
            Ok((docker, endpoint)) => {
                debug!("Connected to Docker via default socket");
                return Ok(Self {
                    inner: docker,
                    endpoint,
                });
            }
            Err(e) => {
                debug!("Default Docker connection failed: {e}, trying alternative sockets");
            }
        }

        // Fallback: discover alternative sockets
        if let Some(discovered) = crate::discovery::discover_socket() {
            let path_str = discovered.path.to_string_lossy().to_string();
            let docker = Docker::connect_with_host(&format!("unix://{path_str}")).map_err(|e| {
                CellaDockerError::RuntimeNotFound {
                    message: format!(
                        "found socket at {path_str} (via {}) but failed to connect: {e}",
                        discovered.method,
                    ),
                }
            })?;
            tracing::info!("Connected to Docker via discovered socket: {path_str}");
            // Prefer the context name: the editor-side docker CLI resolves it to
            // the same daemon while inheriting the context's TLS/auth config.
            let endpoint = discovered.context_name.map_or_else(
                || BackendEndpoint::HostUri(format!("unix://{}", discovered.path.display())),
                BackendEndpoint::NamedContext,
            );
            return Ok(Self {
                inner: docker,
                endpoint,
            });
        }

        // All methods failed
        Err(CellaDockerError::RuntimeNotFound {
            message: crate::discovery::discovery_failure_message(),
        })
    }

    /// Connect with an explicit docker host URL.
    ///
    /// # Errors
    ///
    /// Returns `CellaDockerError::RuntimeNotFound` if connection fails.
    pub fn connect_with_host(host: &str) -> Result<Self, CellaDockerError> {
        // `connect_with_host` leaves requests unversioned, as the defaults constructors do.
        // A client built with an explicit version sends it on every request, which daemons
        // older than that API version reject.
        let docker = Docker::connect_with_host(&connection_uri(host)).map_err(|e| {
            CellaDockerError::RuntimeNotFound {
                message: format!("failed to connect to Docker at {host}: {e}"),
            }
        })?;
        let endpoint = BackendEndpoint::HostUri(normalize_host_endpoint(host));
        Ok(Self {
            inner: docker,
            endpoint,
        })
    }

    /// Ping the daemon to verify connection.
    ///
    /// # Errors
    ///
    /// Returns `CellaDockerError::DockerApi` if ping fails.
    pub async fn ping(&self) -> Result<(), CellaDockerError> {
        self.inner.ping().await?;
        debug!("Docker daemon is reachable");
        Ok(())
    }

    /// Access the inner bollard client.
    pub const fn inner(&self) -> &Docker {
        &self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BackendEndpoint, DockerClient, connect_local_defaults, connection_uri, local_socket,
        local_socket_endpoint, normalize_host_endpoint,
    };

    const STALE_CONTEXT_CHILD: &str = "CELLA_TEST_STALE_CONTEXT_CHILD";

    /// Runs `stale_context_child` in a child process whose docker config names a context that does
    /// not exist, so no test has to mutate this process's environment.
    #[test]
    fn stale_context_still_tries_the_default_socket() {
        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("config.json"),
            r#"{"currentContext":"removed-context"}"#,
        )
        .unwrap();

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "client::tests::stale_context_child",
                "--include-ignored",
            ])
            .env("DOCKER_CONFIG", config.path())
            .env(STALE_CONTEXT_CHILD, "1")
            .env_remove("DOCKER_HOST")
            .env_remove("DOCKER_CONTEXT")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);

        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    #[test]
    #[ignore = "run in a child process by stale_context_still_tries_the_default_socket"]
    fn stale_context_child() {
        if std::env::var_os(STALE_CONTEXT_CHILD).is_none() {
            return;
        }
        match connect_local_defaults() {
            Ok((_, endpoint)) => assert_eq!(endpoint, default_socket()),
            Err(e) => assert!(
                matches!(e, bollard::errors::Error::SocketNotFoundError(_)),
                "expected the default socket to be tried, got {e:?}"
            ),
        }
    }

    #[test]
    fn bare_path_gets_unix_prefix() {
        assert_eq!(
            normalize_host_endpoint("/var/run/docker.sock"),
            "unix:///var/run/docker.sock"
        );
    }

    #[test]
    fn unix_scheme_passes_through() {
        assert_eq!(
            normalize_host_endpoint("unix:///var/run/docker.sock"),
            "unix:///var/run/docker.sock"
        );
    }

    #[test]
    fn tcp_scheme_passes_through() {
        assert_eq!(
            normalize_host_endpoint("tcp://localhost:2375"),
            "tcp://localhost:2375"
        );
    }

    #[test]
    fn connection_uri_adds_the_scheme_bollard_needs() {
        assert_eq!(connection_uri("/tmp/d.sock"), "unix:///tmp/d.sock");
        assert_eq!(connection_uri("localhost:2375"), "tcp://localhost:2375");
        assert_eq!(connection_uri("unix:///tmp/d.sock"), "unix:///tmp/d.sock");
        assert_eq!(
            connection_uri("tcp://localhost:2375"),
            "tcp://localhost:2375"
        );
        assert_eq!(
            connection_uri("http://localhost:2375"),
            "http://localhost:2375"
        );
    }

    fn default_socket() -> BackendEndpoint {
        BackendEndpoint::HostUri("unix:///var/run/docker.sock".to_string())
    }

    #[test]
    fn local_socket_uses_a_unix_host() {
        let socket = local_socket(Ok("unix:///tmp/custom.sock".to_string())).unwrap();
        assert_eq!(socket, "unix:///tmp/custom.sock");
    }

    #[test]
    fn local_socket_falls_back_to_the_default_socket_for_a_non_unix_host() {
        let socket = local_socket(Ok("tcp://localhost:2375".to_string())).unwrap();
        assert_eq!(socket, "unix:///var/run/docker.sock");
    }

    #[test]
    fn local_socket_falls_back_to_the_default_socket_for_a_missing_context() {
        let missing = bollard::errors::Error::DockerContextNotFoundError {
            name: "removed-context".to_string(),
        };
        assert_eq!(
            local_socket(Err(missing)).unwrap(),
            "unix:///var/run/docker.sock"
        );
    }

    #[test]
    fn local_socket_passes_other_errors_through() {
        let other = bollard::errors::Error::SocketNotFoundError("/missing.sock".to_string());
        assert!(matches!(
            local_socket(Err(other)),
            Err(bollard::errors::Error::SocketNotFoundError(_))
        ));
    }

    #[test]
    fn local_socket_endpoint_records_a_host_by_uri() {
        assert_eq!(
            local_socket_endpoint("unix:///tmp/custom.sock".to_string(), None),
            BackendEndpoint::HostUri("unix:///tmp/custom.sock".to_string())
        );
        assert_eq!(
            local_socket_endpoint("unix:///var/run/docker.sock".to_string(), None),
            default_socket()
        );
    }

    #[test]
    fn local_socket_endpoint_records_a_context_socket_by_name() {
        assert_eq!(
            local_socket_endpoint(
                "unix:///home/u/.colima/docker.sock".to_string(),
                Some("colima".to_string())
            ),
            BackendEndpoint::NamedContext("colima".to_string())
        );
    }

    #[test]
    fn local_socket_endpoint_records_the_default_socket_by_uri_even_with_a_context() {
        // A context resolving to the default socket, a non-unix context and a missing context
        // all end up on the default socket.
        assert_eq!(
            local_socket_endpoint(
                "unix:///var/run/docker.sock".to_string(),
                Some("default".to_string())
            ),
            default_socket()
        );
    }

    /// Serves one request on a Unix socket and returns its request line.
    #[cfg(unix)]
    async fn request_line_of_ping(host: impl FnOnce(&std::path::Path) -> String) -> String {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docker.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).await.unwrap();
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap() > 2 {
                line.clear();
            }
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
                .await
                .unwrap();
            request_line
        });

        let client = DockerClient::connect_with_host(&host(&path)).unwrap();
        client.ping().await.unwrap();
        server.await.unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_unix_host_sends_unversioned_requests() {
        let line = request_line_of_ping(|p| format!("unix://{}", p.display())).await;
        assert_eq!(line, "GET /_ping HTTP/1.1\r\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bare_socket_path_sends_unversioned_requests() {
        let line = request_line_of_ping(|p| p.display().to_string()).await;
        assert_eq!(line, "GET /_ping HTTP/1.1\r\n");
    }
}

// ---------------------------------------------------------------------------
// MockDockerClient (test-only)
// ---------------------------------------------------------------------------

#[cfg(test)]
pub mod mock {
    use std::collections::VecDeque;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use cella_backend::{
        BackendCapabilities, BackendError, BackendKind, BoxFuture, BuildOptions, ContainerBackend,
        ContainerInfo, CreateContainerOptions, ExecOptions, ExecResult, FileToUpload, ImageDetails,
        InteractiveExecOptions,
    };

    /// Recorded call to the mock.
    #[derive(Debug, Clone)]
    pub enum MockCall {
        FindContainer {
            workspace_root: PathBuf,
        },
        CreateContainer {
            name: String,
        },
        StartContainer {
            id: String,
        },
        StopContainer {
            id: String,
        },
        RemoveContainer {
            id: String,
            remove_volumes: bool,
        },
        InspectContainer {
            id: String,
        },
        ListCellaContainers {
            running_only: bool,
        },
        FindComposeContainer {
            project_name: String,
            service_name: String,
        },
        ListComposeContainers {
            project_name: String,
        },
        ContainerLogs {
            id: String,
            tail: u32,
        },
        ExecCommand {
            container_id: String,
            cmd: Vec<String>,
        },
        ExecStream {
            container_id: String,
            cmd: Vec<String>,
        },
        ExecInteractive {
            container_id: String,
            cmd: Vec<String>,
        },
        ExecDetached {
            container_id: String,
            cmd: Vec<String>,
        },
        PullImage {
            image: String,
        },
        BuildImage {
            image_name: String,
        },
        ImageExists {
            image: String,
        },
        TagImage {
            source: String,
            target: String,
        },
        InspectImageDetails {
            image: String,
        },
        UploadFiles {
            container_id: String,
            count: usize,
        },
    }

    /// Hand-rolled mock with FIFO response queues per method and call recording.
    #[derive(Default)]
    pub struct MockDockerClient {
        pub calls: Mutex<Vec<MockCall>>,
        pub find_container_responses: Mutex<VecDeque<Result<Option<ContainerInfo>, BackendError>>>,
        pub create_container_responses: Mutex<VecDeque<Result<String, BackendError>>>,
        pub start_container_responses: Mutex<VecDeque<Result<(), BackendError>>>,
        pub stop_container_responses: Mutex<VecDeque<Result<(), BackendError>>>,
        pub remove_container_responses: Mutex<VecDeque<Result<(), BackendError>>>,
        pub inspect_container_responses: Mutex<VecDeque<Result<ContainerInfo, BackendError>>>,
        pub list_cella_containers_responses:
            Mutex<VecDeque<Result<Vec<ContainerInfo>, BackendError>>>,
        pub find_compose_container_responses:
            Mutex<VecDeque<Result<Option<ContainerInfo>, BackendError>>>,
        pub list_compose_containers_responses:
            Mutex<VecDeque<Result<Vec<ContainerInfo>, BackendError>>>,
        pub container_logs_responses: Mutex<VecDeque<Result<String, BackendError>>>,
        pub exec_command_responses: Mutex<VecDeque<Result<ExecResult, BackendError>>>,
        pub exec_stream_responses: Mutex<VecDeque<Result<ExecResult, BackendError>>>,
        pub exec_interactive_responses: Mutex<VecDeque<Result<i64, BackendError>>>,
        pub exec_detached_responses: Mutex<VecDeque<Result<String, BackendError>>>,
        pub pull_image_responses: Mutex<VecDeque<Result<(), BackendError>>>,
        pub build_image_responses: Mutex<VecDeque<Result<String, BackendError>>>,
        pub image_exists_responses: Mutex<VecDeque<Result<bool, BackendError>>>,
        pub tag_image_responses: Mutex<VecDeque<Result<(), BackendError>>>,
        pub inspect_image_details_responses: Mutex<VecDeque<Result<ImageDetails, BackendError>>>,
        pub upload_files_responses: Mutex<VecDeque<Result<(), BackendError>>>,
    }

    impl MockDockerClient {
        pub fn new() -> Self {
            Self::default()
        }

        fn record(&self, call: MockCall) {
            self.calls.lock().unwrap().push(call);
        }

        /// # Panics
        ///
        /// Panics if the internal mutex is poisoned.
        pub fn get_calls(&self) -> Vec<MockCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ContainerBackend for MockDockerClient {
        fn kind(&self) -> BackendKind {
            BackendKind::Docker
        }

        fn capabilities(&self) -> BackendCapabilities {
            BackendCapabilities {
                compose: true,
                managed_agent: true,
                ssh_agent: cella_backend::SshAgentTransport::BindMount,
            }
        }

        fn find_container<'a>(
            &'a self,
            workspace_root: &'a Path,
        ) -> BoxFuture<'a, Result<Option<ContainerInfo>, BackendError>> {
            self.record(MockCall::FindContainer {
                workspace_root: workspace_root.to_path_buf(),
            });
            let result = self
                .find_container_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no find_container response configured");
            Box::pin(async move { result })
        }

        fn create_container<'a>(
            &'a self,
            opts: &'a CreateContainerOptions,
        ) -> BoxFuture<'a, Result<String, BackendError>> {
            self.record(MockCall::CreateContainer {
                name: opts.name.clone(),
            });
            let result = self
                .create_container_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no create_container response configured");
            Box::pin(async move { result })
        }

        fn start_container<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
            self.record(MockCall::StartContainer { id: id.to_string() });
            let result = self
                .start_container_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no start_container response configured");
            Box::pin(async move { result })
        }

        fn stop_container<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
            self.record(MockCall::StopContainer { id: id.to_string() });
            let result = self
                .stop_container_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no stop_container response configured");
            Box::pin(async move { result })
        }

        fn remove_container<'a>(
            &'a self,
            id: &'a str,
            remove_volumes: bool,
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            self.record(MockCall::RemoveContainer {
                id: id.to_string(),
                remove_volumes,
            });
            let result = self
                .remove_container_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no remove_container response configured");
            Box::pin(async move { result })
        }

        fn inspect_container<'a>(
            &'a self,
            id: &'a str,
        ) -> BoxFuture<'a, Result<ContainerInfo, BackendError>> {
            self.record(MockCall::InspectContainer { id: id.to_string() });
            let result = self
                .inspect_container_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no inspect_container response configured");
            Box::pin(async move { result })
        }

        fn list_cella_containers(
            &self,
            running_only: bool,
        ) -> BoxFuture<'_, Result<Vec<ContainerInfo>, BackendError>> {
            self.record(MockCall::ListCellaContainers { running_only });
            let result = self
                .list_cella_containers_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no list_cella_containers response configured");
            Box::pin(async move { result })
        }

        fn find_compose_service<'a>(
            &'a self,
            project: &'a str,
            service: &'a str,
        ) -> BoxFuture<'a, Result<Option<ContainerInfo>, BackendError>> {
            Box::pin(async move { self.find_compose_container(project, service) })
        }

        fn find_container_by_label<'a>(
            &'a self,
            _label: &'a str,
        ) -> BoxFuture<'a, Result<Option<ContainerInfo>, BackendError>> {
            Box::pin(async { Ok(None) })
        }

        fn container_logs<'a>(
            &'a self,
            id: &'a str,
            tail: u32,
        ) -> BoxFuture<'a, Result<String, BackendError>> {
            self.record(MockCall::ContainerLogs {
                id: id.to_string(),
                tail,
            });
            let result = self
                .container_logs_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no container_logs response configured");
            Box::pin(async move { result })
        }

        fn exec_command<'a>(
            &'a self,
            container_id: &'a str,
            opts: &'a ExecOptions,
        ) -> BoxFuture<'a, Result<ExecResult, BackendError>> {
            self.record(MockCall::ExecCommand {
                container_id: container_id.to_string(),
                cmd: opts.cmd.clone(),
            });
            let result = self
                .exec_command_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no exec_command response configured");
            Box::pin(async move { result })
        }

        fn exec_stream<'a>(
            &'a self,
            container_id: &'a str,
            opts: &'a ExecOptions,
            _stdout_writer: Box<dyn Write + Send + 'a>,
            _stderr_writer: Box<dyn Write + Send + 'a>,
        ) -> BoxFuture<'a, Result<ExecResult, BackendError>> {
            self.record(MockCall::ExecStream {
                container_id: container_id.to_string(),
                cmd: opts.cmd.clone(),
            });
            let result = self
                .exec_stream_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no exec_stream response configured");
            Box::pin(async move { result })
        }

        fn exec_interactive<'a>(
            &'a self,
            container_id: &'a str,
            opts: &'a InteractiveExecOptions,
        ) -> BoxFuture<'a, Result<i64, BackendError>> {
            self.record(MockCall::ExecInteractive {
                container_id: container_id.to_string(),
                cmd: opts.cmd.clone(),
            });
            let result = self
                .exec_interactive_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no exec_interactive response configured");
            Box::pin(async move { result })
        }

        fn exec_detached<'a>(
            &'a self,
            container_id: &'a str,
            opts: &'a ExecOptions,
        ) -> BoxFuture<'a, Result<String, BackendError>> {
            self.record(MockCall::ExecDetached {
                container_id: container_id.to_string(),
                cmd: opts.cmd.clone(),
            });
            let result = self
                .exec_detached_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no exec_detached response configured");
            Box::pin(async move { result })
        }

        fn pull_image<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
            self.record(MockCall::PullImage {
                image: image.to_string(),
            });
            let result = self
                .pull_image_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no pull_image response configured");
            Box::pin(async move { result })
        }

        fn build_image<'a>(
            &'a self,
            opts: &'a BuildOptions,
        ) -> BoxFuture<'a, Result<String, BackendError>> {
            self.record(MockCall::BuildImage {
                image_name: opts.image_name.clone(),
            });
            let result = self
                .build_image_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no build_image response configured");
            Box::pin(async move { result })
        }

        fn image_exists<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<bool, BackendError>> {
            self.record(MockCall::ImageExists {
                image: image.to_string(),
            });
            let result = self
                .image_exists_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no image_exists response configured");
            Box::pin(async move { result })
        }

        fn tag_image<'a>(
            &'a self,
            source: &'a str,
            target: &'a str,
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            self.record(MockCall::TagImage {
                source: source.to_string(),
                target: target.to_string(),
            });
            let result = self
                .tag_image_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no tag_image response configured");
            Box::pin(async move { result })
        }

        fn inspect_image_details<'a>(
            &'a self,
            image: &'a str,
        ) -> BoxFuture<'a, Result<ImageDetails, BackendError>> {
            self.record(MockCall::InspectImageDetails {
                image: image.to_string(),
            });
            let result = self
                .inspect_image_details_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no inspect_image_details response configured");
            Box::pin(async move { result })
        }

        fn upload_files<'a>(
            &'a self,
            container_id: &'a str,
            files: &'a [FileToUpload],
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            self.record(MockCall::UploadFiles {
                container_id: container_id.to_string(),
                count: files.len(),
            });
            let result = self
                .upload_files_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no upload_files response configured");
            Box::pin(async move { result })
        }

        fn ping(&self) -> BoxFuture<'_, Result<(), BackendError>> {
            Box::pin(async { Ok(()) })
        }

        fn host_gateway(&self) -> &'static str {
            "host.docker.internal"
        }

        fn detect_platform(&self) -> BoxFuture<'_, Result<cella_backend::Platform, BackendError>> {
            Box::pin(async {
                Ok(cella_backend::Platform {
                    os: "linux".to_string(),
                    arch: "amd64".to_string(),
                })
            })
        }

        fn detect_container_arch(&self) -> BoxFuture<'_, Result<String, BackendError>> {
            Box::pin(async { Ok("x86_64".to_string()) })
        }

        fn inspect_container_env<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Vec<String>, BackendError>> {
            Box::pin(async { Ok(vec![]) })
        }

        fn inspect_image_env<'a>(
            &'a self,
            _image: &'a str,
        ) -> BoxFuture<'a, Result<Vec<String>, BackendError>> {
            Box::pin(async { Ok(vec![]) })
        }

        fn inspect_image_user<'a>(
            &'a self,
            _image: &'a str,
        ) -> BoxFuture<'a, Result<String, BackendError>> {
            Box::pin(async { Ok("root".to_string()) })
        }

        fn ensure_network(&self) -> BoxFuture<'_, Result<(), BackendError>> {
            Box::pin(async { Ok(()) })
        }

        fn ensure_container_network<'a>(
            &'a self,
            _container_id: &'a str,
            _repo_path: &'a Path,
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            Box::pin(async { Ok(()) })
        }

        fn get_container_ip<'a>(
            &'a self,
            _container_id: &'a str,
        ) -> BoxFuture<'a, Result<Option<String>, BackendError>> {
            Box::pin(async { Ok(None) })
        }

        fn ensure_agent_provisioned<'a>(
            &'a self,
            _version: &'a str,
            _arch: &'a str,
            _skip_checksum: bool,
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            Box::pin(async { Ok(()) })
        }

        fn write_agent_addr<'a>(
            &'a self,
            _container_id: &'a str,
            _addr: &'a str,
            _token: &'a str,
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            Box::pin(async { Ok(()) })
        }

        fn agent_volume_mount(&self) -> (String, String, bool) {
            ("cella-agent".to_string(), "/cella".to_string(), true)
        }

        fn prune_old_agent_versions<'a>(
            &'a self,
            _current_version: &'a str,
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            Box::pin(async { Ok(()) })
        }
    }

    impl MockDockerClient {
        /// Find a compose container by project and service name.
        ///
        /// # Errors
        ///
        /// Returns `BackendError` from the pre-configured response queue.
        ///
        /// # Panics
        ///
        /// Panics if no response has been configured for this call.
        pub fn find_compose_container(
            &self,
            project_name: &str,
            service_name: &str,
        ) -> Result<Option<ContainerInfo>, BackendError> {
            self.record(MockCall::FindComposeContainer {
                project_name: project_name.to_string(),
                service_name: service_name.to_string(),
            });
            self.find_compose_container_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no find_compose_container response configured")
        }

        /// List compose containers by project name.
        ///
        /// # Errors
        ///
        /// Returns `BackendError` from the pre-configured response queue.
        ///
        /// # Panics
        ///
        /// Panics if no response has been configured for this call.
        pub fn list_compose_containers(
            &self,
            project_name: &str,
        ) -> Result<Vec<ContainerInfo>, BackendError> {
            self.record(MockCall::ListComposeContainers {
                project_name: project_name.to_string(),
            });
            self.list_compose_containers_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockDockerClient: no list_compose_containers response configured")
        }
    }
}
