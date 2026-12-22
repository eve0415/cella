//! Management server: handles CLI requests on `~/.cella/daemon.sock`.
//!
//! Accepts `ManagementRequest` messages and manages container registration,
//! port/status queries, and the unified TCP control server.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cella_protocol::{
    ContainerSummary, ForwardedPortDetail, ManagementRequest, ManagementResponse, PortAttributes,
    SshProxyRefreshAction,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{Mutex, mpsc};
use tracing::{info, warn};

use crate::CellaDaemonError;
use crate::browser::BrowserHandler;
use crate::control_server::{AgentConnectionState, ContainerHandle, current_time_secs};
use crate::port_manager::{ContainerTransport, PortManager};
use crate::proxy::ProxyCommand;

/// Shared context for the management server and its connection handlers.
pub(crate) struct ManagementContext {
    pub last_activity: Arc<AtomicU64>,
    pub port_manager: Arc<Mutex<PortManager>>,
    pub browser_handler: Arc<BrowserHandler>,
    pub clipboard_handler: Arc<crate::clipboard::ClipboardHandler>,
    pub proxy_cmd_tx: mpsc::Sender<ProxyCommand>,
    pub forward_health: crate::proxy::ForwardHealthTable,
    pub start_time: std::time::Instant,
    pub is_orbstack: bool,
    pub daemon_started_at: u64,
    pub shutdown_tx: tokio::sync::watch::Sender<bool>,
    pub auth_token: String,
    pub control_port: u16,
    pub ssh_proxy_manager: crate::ssh_proxy::SharedSshProxyManager,
    pub container_handles: Arc<Mutex<HashMap<String, ContainerHandle>>>,
    pub tunnel_broker: Arc<crate::tunnel::TunnelBroker>,
    pub hostname_route_table: cella_proxy::server::SharedRouteTable,
    pub hostname_proxy: Option<cella_protocol::HostnameProxyStatus>,
    pub phantom_registry: Arc<Mutex<crate::phantom_registry::PhantomRegistry>>,
    /// Reachability verdicts already reached, so a host that denies this
    /// process the container bridge is discovered once rather than per
    /// container.
    pub probe_memo: crate::reachability::SharedProbeMemo,
}

/// Bind the management Unix socket, cleaning up stale sockets and setting permissions.
fn bind_management_socket(socket_path: &Path) -> Result<UnixListener, CellaDaemonError> {
    let _ = std::fs::remove_file(socket_path);

    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| CellaDaemonError::Socket {
            message: format!("failed to create directory {}: {e}", parent.display()),
        })?;
    }

    let listener = UnixListener::bind(socket_path).map_err(|e| CellaDaemonError::Socket {
        message: format!(
            "failed to bind management socket {}: {e}",
            socket_path.display()
        ),
    })?;

    crate::shared::set_socket_permissions(socket_path);

    info!("Management server listening on {}", socket_path.display());
    Ok(listener)
}

/// Run the management server on the given Unix socket.
///
/// Also spawns the unified TCP control server for agent connections.
///
/// # Errors
///
/// Returns error if socket binding fails.
pub(crate) async fn run_management_server(
    socket_path: &Path,
    ctx: ManagementContext,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    control_listener: tokio::net::TcpListener,
) -> Result<(), CellaDaemonError> {
    let listener = bind_management_socket(socket_path)?;

    let container_handles = ctx.container_handles.clone();
    let ctx = Arc::new(ctx);

    // Spawn the unified TCP control server for agent connections
    let ctrl_shutdown_rx = ctx.shutdown_tx.subscribe();
    {
        let activity = ctx.last_activity.clone();
        let ctrl_ctx = crate::control_server::ControlContext {
            auth_token: ctx.auth_token.clone(),
            port_manager: ctx.port_manager.clone(),
            browser_handler: ctx.browser_handler.clone(),
            clipboard_handler: ctx.clipboard_handler.clone(),
            container_handles: container_handles.clone(),
            proxy_cmd_tx: ctx.proxy_cmd_tx.clone(),
            task_manager: crate::task_manager::new_shared(),
            cella_bin: crate::control_server::resolve_cella_binary(),
            tunnel_broker: ctx.tunnel_broker.clone(),
            phantom_registry: ctx.phantom_registry.clone(),
            hostname_route_table: ctx.hostname_route_table.clone(),
            doc_sync: crate::control_server::build_doc_sync_hubs(),
        };
        tokio::spawn(async move {
            crate::control_server::run_control_server(
                control_listener,
                ctrl_ctx,
                activity,
                ctrl_shutdown_rx,
            )
            .await;
        });
    }

    loop {
        tokio::select! {
            result = listener.accept() => {
                match result {
                    Ok((stream, _)) => {
                        ctx.last_activity.store(current_time_secs(), Ordering::Relaxed);
                        let ctx = ctx.clone();
                        let handles = container_handles.clone();

                        tokio::spawn(async move {
                            if let Err(e) = handle_management_connection(stream, &ctx, handles).await
                            {
                                warn!("Management connection error: {e}");
                            }
                        });
                    }
                    Err(e) => {
                        warn!("Management server accept error: {e}");
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    info!("Shutdown signal received, stopping management server");
                    break;
                }
            }
        }
    }

    Ok(())
}

/// Handle a single management connection (newline-delimited JSON).
async fn handle_management_connection(
    stream: tokio::net::UnixStream,
    ctx: &ManagementContext,
    container_handles: Arc<Mutex<HashMap<String, ContainerHandle>>>,
) -> Result<(), CellaDaemonError> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| CellaDaemonError::Socket {
                message: format!("management read error: {e}"),
            })?;

        if n == 0 {
            break;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: ManagementRequest =
            serde_json::from_str(trimmed).map_err(|e| CellaDaemonError::Protocol {
                message: format!("invalid management request: {e}"),
            })?;

        let response = handle_management_request(req, ctx, &container_handles).await;

        let mut json =
            serde_json::to_string(&response).map_err(|e| CellaDaemonError::Protocol {
                message: format!("serialize error: {e}"),
            })?;
        json.push('\n');
        writer
            .write_all(json.as_bytes())
            .await
            .map_err(|e| CellaDaemonError::Socket {
                message: format!("management write error: {e}"),
            })?;
        writer.flush().await.map_err(|e| CellaDaemonError::Socket {
            message: format!("management flush error: {e}"),
        })?;
    }

    Ok(())
}

/// Require a real direct-path failure before calling a container unreachable.
///
/// The probe dials a port the workspace does not use, so a filter that rejects
/// that port while permitting the ones it does use produces the same answer as
/// a genuinely broken path. Traffic through the forwards themselves separates
/// the two, but only a direct dial that failed at the path says anything about
/// reaching the container's address: a service that is not running, and a
/// tunnel that could not be established, are failures of something else.
async fn corroborate(
    probed: cella_protocol::ContainerProbeResult,
    host_ports: &[u16],
    forward_health: &crate::proxy::ForwardHealthTable,
) -> cella_protocol::ContainerProbeResult {
    let cella_protocol::ContainerProbeResult::Unreachable { error } = probed else {
        return probed;
    };

    let health = forward_health.lock().await;
    let any_path_broken = host_ports.iter().any(|port| {
        health
            .get(port)
            .is_some_and(|state| state.direct_path_is_broken())
    });
    drop(health);

    if any_path_broken {
        cella_protocol::ContainerProbeResult::Unreachable { error }
    } else {
        cella_protocol::ContainerProbeResult::Unknown {
            reason: format!(
                "{error}, but no direct forward for this container has failed at the network \
                 path, so the probe port may simply be filtered"
            ),
        }
    }
}

/// Answer a reachability probe for one container.
///
/// Only meaningful where the daemon reaches containers by IP. Where forwards
/// run through the agent tunnel there is no direct path to test, and the
/// agent's own connection state is the signal that matters instead.
async fn handle_probe_container(
    container_id: String,
    ctx: &ManagementContext,
) -> ManagementResponse {
    // A cross-service forward carries a `target_host` and is tunnelled whatever
    // the runtime, so a container whose every forward is cross-service does not
    // depend on the direct path and must not be judged by it.
    let pm = ctx.port_manager.lock().await;
    let ip = pm.container_ip(&container_id).map(str::to_string);
    let transport = pm.transport(&container_id);
    let has_direct_forward = pm.has_direct_forward(&container_id);
    let host_ports = pm.forward_host_ports(&container_id);
    drop(pm);

    let result = match transport {
        Some(ContainerTransport::Tunnel) => tunnelled_verdict(&ctx.probe_memo, ip.as_deref()).await,
        _ if !has_direct_forward => no_direct_path_to_test(),
        _ => match ip {
            Some(ip) => {
                let probed = crate::reachability::probe_ip(&ip).await;
                if any_detoured(&host_ports, &ctx.forward_health).await {
                    detoured_verdict(&ip, probed)
                } else {
                    let corroborated = corroborate(probed, &host_ports, &ctx.forward_health).await;
                    name_the_path(corroborated)
                }
            }
            None => cella_protocol::ContainerProbeResult::Unknown {
                reason: format!("the daemon has no recorded address for {container_id}"),
            },
        },
    };

    ManagementResponse::ContainerProbe {
        container_id,
        result,
    }
}

/// Whether any of these forwards had to leave the direct path for the tunnel.
async fn any_detoured(
    host_ports: &[u16],
    forward_health: &crate::proxy::ForwardHealthTable,
) -> bool {
    let health = forward_health.lock().await;
    host_ports
        .iter()
        .any(|port| health.get(port).is_some_and(|state| state.is_detoured()))
}

/// Report a container whose forwards left the direct path after registration,
/// with what the probe sees now.
fn detoured_verdict(
    ip: &str,
    probed: cella_protocol::ContainerProbeResult,
) -> cella_protocol::ContainerProbeResult {
    use cella_protocol::ContainerProbeResult;
    let observed = match probed {
        ContainerProbeResult::Unreachable { error } => error,
        ContainerProbeResult::Unknown { reason } => reason,
        _ => format!("a connection to {ip} failed, although it answers now"),
    };
    ContainerProbeResult::SwitchedToTunnel { observed }
}

fn no_direct_path_to_test() -> cella_protocol::ContainerProbeResult {
    cella_protocol::ContainerProbeResult::NotApplicable {
        reason: "forwards for this container run through the agent tunnel, so there is no direct \
                 connection to test"
            .to_string(),
    }
}

/// Report a container whose forwards the daemon does not dial by address.
///
/// Where the runtime never offered that path, saying so is the whole answer.
/// Where it did and the probe was refused, the forwards still work but the
/// host is denying this process a route it advertises, so the verdict carries
/// what was seen rather than reading as a normal tunnelled container.
async fn tunnelled_verdict(
    memo: &crate::reachability::SharedProbeMemo,
    ip: Option<&str>,
) -> cella_protocol::ContainerProbeResult {
    let recalled = match ip {
        Some(ip) => memo.lock().await.recall(ip).cloned(),
        None => None,
    };
    match recalled {
        Some(cella_protocol::ContainerProbeResult::Unreachable { error }) => {
            cella_protocol::ContainerProbeResult::SwitchedToTunnel { observed: error }
        }
        _ => no_direct_path_to_test(),
    }
}

/// Name the path a healthy verdict is about, since reaching a container's
/// address and reaching it through the agent are different facts and the
/// report has to say which one it tested.
fn name_the_path(
    result: cella_protocol::ContainerProbeResult,
) -> cella_protocol::ContainerProbeResult {
    match result {
        cella_protocol::ContainerProbeResult::Reachable { detail } => {
            cella_protocol::ContainerProbeResult::Reachable {
                detail: format!("{detail}, and its forwards are dialled at that address"),
            }
        }
        other => other,
    }
}

/// Route a management request to the appropriate handler.
async fn handle_management_request(
    req: ManagementRequest,
    ctx: &ManagementContext,
    container_handles: &Arc<Mutex<HashMap<String, ContainerHandle>>>,
) -> ManagementResponse {
    match req {
        ManagementRequest::RegisterContainer(data) => {
            handle_register(ContainerRegistration::from(*data), ctx, container_handles).await
        }
        ManagementRequest::DeregisterContainer { container_name } => {
            ctx.phantom_registry
                .lock()
                .await
                .remove_container(&container_name);
            handle_deregister(
                &container_name,
                &ctx.port_manager,
                container_handles,
                &ctx.hostname_route_table,
            )
            .await
        }
        ManagementRequest::QueryPorts => handle_query_ports(ctx).await,
        ManagementRequest::QueryStatus => handle_query_status(ctx, container_handles).await,
        ManagementRequest::ProbeContainer { container_id } => {
            handle_probe_container(container_id, ctx).await
        }
        ManagementRequest::UpdateContainerIp {
            container_id,
            container_ip,
        } => {
            let found = ctx
                .port_manager
                .lock()
                .await
                .update_container_ip(&container_id, container_ip);
            if found {
                info!("Updated container IP for {container_id}");
                ManagementResponse::ContainerIpUpdated { container_id }
            } else {
                warn!("UpdateContainerIp: unknown container {container_id}");
                ManagementResponse::Error {
                    message: format!("unknown container: {container_id}"),
                }
            }
        }
        ManagementRequest::Ping => ManagementResponse::Pong,
        ManagementRequest::RegisterSshAgentProxy {
            workspace,
            upstream_socket,
        } => {
            handle_register_ssh_agent_proxy(&workspace, &upstream_socket, &ctx.ssh_proxy_manager)
                .await
        }
        ManagementRequest::ReleaseSshAgentProxy { workspace } => {
            handle_release_ssh_agent_proxy(&workspace, &ctx.ssh_proxy_manager).await
        }
        ManagementRequest::RefreshSshAgentProxy {
            workspace,
            upstream_socket,
        } => {
            handle_refresh_ssh_agent_proxy(&workspace, &upstream_socket, &ctx.ssh_proxy_manager)
                .await
        }
        ManagementRequest::RegisterPhantomTokens {
            container_name,
            tokens,
        } => {
            let nonce = ctx
                .phantom_registry
                .lock()
                .await
                .register(&container_name, &tokens);
            info!(
                "Registered {} phantom tokens for {container_name}",
                tokens.len()
            );
            ManagementResponse::PhantomTokensRegistered {
                container_name,
                container_nonce: Some(nonce),
            }
        }
        ManagementRequest::GetPhantomTokens { container_name } => {
            let tokens = ctx
                .phantom_registry
                .lock()
                .await
                .get_tokens_for_container(&container_name);
            ManagementResponse::PhantomTokenValues { tokens }
        }
        ManagementRequest::Shutdown => {
            let pid = std::process::id();
            info!("Shutdown requested, sending signal");
            let _ = ctx.shutdown_tx.send(true);
            ManagementResponse::ShuttingDown { pid }
        }
    }
}

async fn handle_register_ssh_agent_proxy(
    workspace: &str,
    upstream_socket: &str,
    manager: &crate::ssh_proxy::SharedSshProxyManager,
) -> ManagementResponse {
    let workspace_path = std::path::PathBuf::from(workspace);
    let upstream_path = std::path::PathBuf::from(upstream_socket);
    let result: Result<(u16, usize), CellaDaemonError> = {
        let mut mgr = manager.lock().await;
        match mgr.register(workspace_path.clone(), upstream_path).await {
            Ok(port) => Ok((port, mgr.refcount_for(&workspace_path))),
            Err(e) => Err(e),
        }
    };
    match result {
        Ok((bridge_port, refcount)) => {
            info!(
                "Registered ssh-agent bridge for {workspace} (refcount={refcount}, port={bridge_port})"
            );
            ManagementResponse::SshAgentProxyRegistered {
                bridge_port,
                refcount,
            }
        }
        Err(e) => {
            warn!("ssh-agent bridge register failed for {workspace}: {e}");
            ManagementResponse::Error {
                message: format!("ssh-agent bridge register failed: {e}"),
            }
        }
    }
}

async fn handle_release_ssh_agent_proxy(
    workspace: &str,
    manager: &crate::ssh_proxy::SharedSshProxyManager,
) -> ManagementResponse {
    let workspace_path = std::path::PathBuf::from(workspace);
    let torn_down = manager.lock().await.release(&workspace_path);
    if torn_down {
        info!("Released ssh-agent bridge for {workspace} (torn down)");
    }
    ManagementResponse::SshAgentProxyReleased { torn_down }
}

async fn handle_refresh_ssh_agent_proxy(
    workspace: &str,
    upstream_socket: &str,
    manager: &crate::ssh_proxy::SharedSshProxyManager,
) -> ManagementResponse {
    let workspace_path = std::path::PathBuf::from(workspace);
    let upstream_path = std::path::PathBuf::from(upstream_socket);
    // Probe BEFORE taking the manager lock — the probe can take up to
    // 500ms and would otherwise stall every other proxy operation.
    let upstream_reachable = crate::ssh_proxy::probe_upstream(&upstream_path).await;
    let result = manager
        .lock()
        .await
        .refresh(workspace_path, upstream_path)
        .await;
    match result {
        Ok(refreshed) => {
            let action = match refreshed.action {
                crate::ssh_proxy::RefreshAction::Unchanged => SshProxyRefreshAction::Unchanged,
                crate::ssh_proxy::RefreshAction::Rebridged => SshProxyRefreshAction::Rebridged,
                crate::ssh_proxy::RefreshAction::Created => SshProxyRefreshAction::Created,
            };
            if action != SshProxyRefreshAction::Unchanged {
                info!(
                    "Refreshed ssh-agent bridge for {workspace} ({action:?}, port={})",
                    refreshed.bridge_port
                );
            }
            ManagementResponse::SshAgentProxyRefreshed {
                bridge_port: refreshed.bridge_port,
                refcount: refreshed.refcount,
                action,
                upstream_reachable: Some(upstream_reachable),
                port_changed: refreshed.port_changed,
            }
        }
        Err(e) => {
            warn!("ssh-agent bridge refresh failed for {workspace}: {e}");
            ManagementResponse::Error {
                message: format!("ssh-agent bridge refresh failed: {e}"),
            }
        }
    }
}

/// Data for a container registration request.
struct ContainerRegistration {
    container_id: String,
    container_name: String,
    container_ip: Option<String>,
    ports_attributes: Vec<PortAttributes>,
    other_ports_attributes: Option<PortAttributes>,
    forward_ports: Vec<u16>,
    forward_host_ports: Vec<cella_protocol::HostForwardPort>,
    backend_kind: Option<String>,
    docker_host: Option<String>,
    project_name: Option<String>,
    branch: Option<String>,
}

impl From<cella_protocol::ContainerRegistrationData> for ContainerRegistration {
    fn from(data: cella_protocol::ContainerRegistrationData) -> Self {
        Self {
            container_id: data.container_id,
            container_name: data.container_name,
            container_ip: data.container_ip,
            ports_attributes: data.ports_attributes,
            other_ports_attributes: data.other_ports_attributes,
            forward_ports: data.forward_ports,
            forward_host_ports: data.forward_host_ports,
            backend_kind: data.backend_kind,
            docker_host: data.docker_host,
            project_name: data.project_name,
            branch: data.branch,
        }
    }
}

/// Handle container registration.
async fn handle_register(
    reg: ContainerRegistration,
    ctx: &ManagementContext,
    container_handles: &Arc<Mutex<HashMap<String, ContainerHandle>>>,
) -> ManagementResponse {
    // Register with port manager
    let container_id = reg.container_id.clone();
    let container_name = reg.container_name.clone();
    let container_ip_clone = reg.container_ip.clone();

    // Decided here, once, and read everywhere after: a host that routes to
    // containers does not necessarily let this process dial them, and every
    // forward for the container has to agree on which path it takes.
    let transport = crate::reachability::decide_transport(
        &ctx.probe_memo,
        crate::orbstack::uses_direct_ip(ctx.is_orbstack),
        reg.container_ip.as_deref(),
        async |ip| crate::reachability::probe_ip(ip).await,
    )
    .await;

    let released = {
        use crate::port_manager::ContainerRegistrationInfo;
        ctx.port_manager
            .lock()
            .await
            .register_container(ContainerRegistrationInfo {
                transport,
                container_id: reg.container_id,
                container_name: reg.container_name,
                container_ip: reg.container_ip,
                ports_attributes: reg.ports_attributes,
                other_ports_attributes: reg.other_ports_attributes,
                project_name: reg.project_name,
                branch: reg.branch,
            })
    };

    // Stop coordinator-owned proxies for ports released by re-registration.
    for hp in released {
        let _ = ctx
            .proxy_cmd_tx
            .send(ProxyCommand::Stop { host_port: hp })
            .await;
    }

    // Store handle before starting tunnel-mode forwardPorts so those proxies
    // can resolve the agent channel once it connects.
    container_handles.lock().await.insert(
        container_name.clone(),
        ContainerHandle {
            container_id: container_id.clone(),
            agent_state: Arc::new(AgentConnectionState::new()),
            backend_kind: reg.backend_kind,
            docker_host: reg.docker_host,
            agent_tx: None,
            claude_config_sync: false,
            agent_tx_generation: 0,
        },
    );

    preload_forward_ports(
        ctx,
        &container_id,
        &container_name,
        container_ip_clone.as_deref(),
        &reg.forward_ports,
        &reg.forward_host_ports,
    )
    .await;

    info!("Registered container {container_name}");

    ManagementResponse::ContainerRegistered { container_name }
}

async fn preload_forward_ports(
    ctx: &ManagementContext,
    container_id: &str,
    container_name: &str,
    container_ip: Option<&str>,
    forward_ports: &[u16],
    forward_host_ports: &[cella_protocol::HostForwardPort],
) {
    ctx.hostname_route_table
        .write()
        .await
        .remove_container(container_id);

    for &port in forward_ports {
        preload_numeric_forward(ctx, container_id, container_name, container_ip, port).await;
    }

    // host:port entries always use AgentTunnel — DNS names like "db" are only
    // resolvable inside the workspace container, so DirectIp cannot work here.
    // Each (host, port) is a distinct forward with its own host port: `db:5432`
    // and `analytics-db:5432` must not collapse into one mapping.
    for hfp in forward_host_ports {
        preload_host_forward(ctx, container_id, container_name, hfp).await;
    }
}

/// Preload a single numeric `forwardPorts` entry: allocate a host port, start
/// its proxy, and register the hostname route.
async fn preload_numeric_forward(
    ctx: &ManagementContext,
    container_id: &str,
    container_name: &str,
    container_ip: Option<&str>,
    port: u16,
) {
    let (host_port, transport) = {
        let mut pm = ctx.port_manager.lock().await;
        let host_port =
            pm.handle_port_open(container_id, port, cella_protocol::PortProtocol::Tcp, None);
        // A container that is not registered has no transport of its own, and
        // no host port either, so this pairing never reaches the fork below.
        (
            host_port,
            pm.transport(container_id)
                .unwrap_or(ContainerTransport::Tunnel),
        )
    };
    let Some(host_port) = host_port else {
        return;
    };

    let target = if transport == ContainerTransport::Direct {
        if let Some(ip) = container_ip {
            crate::proxy::ProxyStartTarget::DirectIp {
                ip: ip.to_string(),
                port,
                container_name: Some(container_name.to_string()),
            }
        } else {
            warn!("No container IP for direct proxy, skipping forwardPort {port}");
            ctx.port_manager
                .lock()
                .await
                .handle_port_closed(container_id, port);
            return;
        }
    } else {
        crate::proxy::ProxyStartTarget::AgentTunnel {
            container_name: container_name.to_string(),
            port,
            target_host: None,
        }
    };

    if !crate::control_server::start_port_proxy(host_port, target, &ctx.proxy_cmd_tx).await {
        ctx.port_manager
            .lock()
            .await
            .handle_port_closed(container_id, port);
        return;
    }

    let route = ctx
        .port_manager
        .lock()
        .await
        .hostname_route_for(container_id, port);
    if let Some(route) = route {
        let mut rt = ctx.hostname_route_table.write().await;
        rt.insert(
            cella_proxy::router::RouteKey {
                project: route.project.clone(),
                branch: route.branch.clone(),
                port: route.container_port,
            },
            cella_proxy::router::BackendTarget {
                container_id: container_id.to_string(),
                container_name: container_name.to_string(),
                target_port: route.host_port,
                mode: cella_proxy::router::ProxyMode::Localhost,
            },
        );
        rt.set_default_port_if_absent(&route.project, &route.branch, route.container_port);
    }
}

/// Preload a single `host:port` cross-service forward through the agent tunnel.
async fn preload_host_forward(
    ctx: &ManagementContext,
    container_id: &str,
    container_name: &str,
    hfp: &cella_protocol::HostForwardPort,
) {
    let (host_port, route) = {
        let mut pm = ctx.port_manager.lock().await;
        let host_port = pm.handle_forward_open(
            container_id,
            hfp.port,
            Some(&hfp.host),
            cella_protocol::PortProtocol::Tcp,
            None,
        );
        (host_port, pm.hostname_route_for(container_id, hfp.port))
    };
    let Some(host_port) = host_port else { return };

    let target = crate::proxy::ProxyStartTarget::AgentTunnel {
        container_name: container_name.to_string(),
        port: hfp.port,
        target_host: Some(hfp.host.clone()),
    };

    if !crate::control_server::start_port_proxy(host_port, target, &ctx.proxy_cmd_tx).await {
        ctx.port_manager.lock().await.handle_forward_closed(
            container_id,
            hfp.port,
            Some(&hfp.host),
        );
        return;
    }

    // Advertise a hostname route so `<port>.<branch>.<project>.localhost`
    // resolves to this forward's localhost proxy. The hostname scheme keys on
    // the container port alone and cannot encode the cross-service host, so
    // register only if the key is still free — a numeric forward (or an earlier
    // host:port forward) on the same port keeps ownership, and this forward
    // stays reachable at `localhost:<host_port>` regardless.
    let Some(route) = route else { return };
    let mut rt = ctx.hostname_route_table.write().await;
    if rt
        .lookup(&route.project, &route.branch, route.container_port)
        .is_some()
    {
        return;
    }
    rt.insert(
        cella_proxy::router::RouteKey {
            project: route.project.clone(),
            branch: route.branch.clone(),
            port: route.container_port,
        },
        cella_proxy::router::BackendTarget {
            container_id: container_id.to_string(),
            container_name: container_name.to_string(),
            target_port: host_port,
            mode: cella_proxy::router::ProxyMode::Localhost,
        },
    );
    rt.set_default_port_if_absent(&route.project, &route.branch, route.container_port);
}

/// Handle container deregistration.
async fn handle_deregister(
    container_name: &str,
    port_manager: &Arc<Mutex<PortManager>>,
    container_handles: &Arc<Mutex<HashMap<String, ContainerHandle>>>,
    route_table: &cella_proxy::server::SharedRouteTable,
) -> ManagementResponse {
    let mut ports_released = 0;

    // Remove from container handles
    let removed = {
        let mut handles = container_handles.lock().await;
        handles.remove(container_name)
    };

    if let Some(handle) = removed {
        // Unregister from port manager
        let mut pm = port_manager.lock().await;
        let ports_before = pm.all_forwarded_ports().len();
        pm.unregister_container(&handle.container_id);
        let ports_after = pm.all_forwarded_ports().len();
        drop(pm);
        ports_released = ports_before.saturating_sub(ports_after);

        // Remove hostname routes
        route_table
            .write()
            .await
            .remove_container(&handle.container_id);
    }

    info!("Deregistered container {container_name} ({ports_released} ports released)");

    ManagementResponse::ContainerDeregistered {
        container_name: container_name.to_string(),
        ports_released,
    }
}

/// Handle port query.
async fn handle_query_ports(ctx: &ManagementContext) -> ManagementResponse {
    let hostname_proxy_port = ctx
        .hostname_proxy
        .as_ref()
        .and_then(|status| if status.enabled { status.port } else { None });

    let forwards = ctx.port_manager.lock().await.all_forwarded_ports();

    // What each forward last did, rather than merely that its host port is
    // bound: binding succeeds whether or not the container can be reached.
    let health = ctx.forward_health.lock().await;
    let ports = forwards
        .into_iter()
        .map(|p| {
            let hostname = p.hostname_url(hostname_proxy_port);
            ForwardedPortDetail {
                container_name: p.container_name.clone(),
                container_port: p.container_port,
                host_port: p.host_port,
                protocol: p.protocol,
                process: p.process.clone(),
                url: p.url(),
                hostname,
                health: health
                    .get(&p.host_port)
                    .map_or(cella_protocol::ForwardHealth::Unknown, |state| {
                        state.health()
                    }),
            }
        })
        .collect();
    drop(health);

    ManagementResponse::Ports { ports }
}

/// Handle status query.
async fn handle_query_status(
    ctx: &ManagementContext,
    container_handles: &Arc<Mutex<HashMap<String, ContainerHandle>>>,
) -> ManagementResponse {
    let handles = container_handles.lock().await;
    let pm = ctx.port_manager.lock().await;

    let containers: Vec<ContainerSummary> = handles
        .iter()
        .map(|(name, handle)| {
            let port_count = pm
                .all_forwarded_ports()
                .iter()
                .filter(|p| p.container_name == *name)
                .count();
            ContainerSummary {
                container_name: name.clone(),
                container_id: handle.container_id.clone(),
                forwarded_port_count: port_count,
                agent_connected: handle.agent_state.connected.load(Ordering::Relaxed),
                last_seen_secs: handle.agent_state.last_seen_secs.load(Ordering::Relaxed),
                agent_version: handle
                    .agent_state
                    .agent_version
                    .lock()
                    .ok()
                    .and_then(|v| v.clone()),
            }
        })
        .collect();
    let container_count = containers.len();
    drop(pm);
    drop(handles);

    ManagementResponse::Status {
        pid: std::process::id(),
        uptime_secs: ctx.start_time.elapsed().as_secs(),
        container_count,
        containers,
        is_orbstack: ctx.is_orbstack,
        daemon_version: env!("CARGO_PKG_VERSION").to_string(),
        daemon_started_at: ctx.daemon_started_at,
        control_port: ctx.control_port,
        control_token: ctx.auth_token.clone(),
        hostname_proxy: ctx.hostname_proxy.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cella_daemon_client::send_management_request;

    fn test_management_context(
        ctrl_port: u16,
    ) -> (ManagementContext, tokio::sync::watch::Receiver<bool>) {
        let (stx, srx) = tokio::sync::watch::channel(false);
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ManagementContext {
            last_activity: Arc::new(AtomicU64::new(0)),
            port_manager: Arc::new(Mutex::new(PortManager::new(false))),
            browser_handler: Arc::new(BrowserHandler::new()),
            clipboard_handler: Arc::new(crate::clipboard::ClipboardHandler::null()),
            proxy_cmd_tx: mpsc::channel(16).0,
            forward_health: crate::proxy::new_health_table(),
            start_time: std::time::Instant::now(),
            is_orbstack: false,
            daemon_started_at: 0,
            shutdown_tx: stx,
            auth_token: "test-token".to_string(),
            control_port: ctrl_port,
            ssh_proxy_manager: crate::ssh_proxy::new_shared(tmp.keep(), "test-token".to_string()),
            container_handles: Arc::new(Mutex::new(HashMap::new())),
            tunnel_broker: Arc::new(crate::tunnel::TunnelBroker::new()),
            hostname_route_table: Arc::new(tokio::sync::RwLock::new(
                cella_proxy::router::RouteTable::new(),
            )),
            hostname_proxy: Some(cella_protocol::HostnameProxyStatus {
                enabled: true,
                address: Some("127.0.0.1:80".to_string()),
                port: Some(80),
                using_fallback_port: false,
            }),
            phantom_registry: Arc::new(Mutex::new(crate::phantom_registry::PhantomRegistry::new())),
            probe_memo: crate::reachability::new_shared_memo(),
        };
        (ctx, srx)
    }

    #[tokio::test]
    async fn management_ping_pong() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("mgmt.sock");

        // Create a TCP listener for the control server
        let ctrl_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ctrl_port = ctrl_listener.local_addr().unwrap().port();

        let sock = socket_path.clone();
        let server_handle = tokio::spawn({
            let (ctx, srx) = test_management_context(ctrl_port);
            async move {
                let _ = run_management_server(&sock, ctx, srx, ctrl_listener).await;
            }
        });

        // Wait for socket to appear
        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let resp = send_management_request(&socket_path, &ManagementRequest::Ping)
            .await
            .unwrap();
        assert!(matches!(resp, ManagementResponse::Pong));

        server_handle.abort();
    }

    #[tokio::test]
    async fn management_register_and_query() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("mgmt.sock");

        let ctrl_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ctrl_port = ctrl_listener.local_addr().unwrap().port();

        let sock = socket_path.clone();
        let server_handle = tokio::spawn({
            let (ctx, srx) = test_management_context(ctrl_port);
            async move {
                let _ = run_management_server(&sock, ctx, srx, ctrl_listener).await;
            }
        });

        // Wait for socket
        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // Register container
        let resp = send_management_request(
            &socket_path,
            &ManagementRequest::RegisterContainer(Box::new(
                cella_protocol::ContainerRegistrationData {
                    container_id: "abc123".to_string(),
                    container_name: "test-container".to_string(),
                    container_ip: Some("172.20.0.5".to_string()),
                    ports_attributes: vec![],
                    other_ports_attributes: None,
                    forward_ports: vec![],
                    forward_host_ports: vec![],
                    shutdown_action: None,
                    backend_kind: Some("docker".to_string()),
                    docker_host: None,
                    project_name: None,
                    branch: None,
                },
            )),
        )
        .await
        .unwrap();

        assert!(
            matches!(resp, ManagementResponse::ContainerRegistered { container_name, .. } if container_name == "test-container")
        );

        // Query status
        let resp = send_management_request(&socket_path, &ManagementRequest::QueryStatus)
            .await
            .unwrap();

        if let ManagementResponse::Status {
            container_count,
            control_port: cp,
            ..
        } = resp
        {
            assert_eq!(container_count, 1);
            assert_eq!(cp, ctrl_port);
        } else {
            panic!("Expected Status response");
        }

        // Query ports (none forwarded yet)
        let resp = send_management_request(&socket_path, &ManagementRequest::QueryPorts)
            .await
            .unwrap();

        assert!(matches!(resp, ManagementResponse::Ports { ports } if ports.is_empty()));

        // Probing a container that was never registered must not claim a verdict.
        let resp = send_management_request(
            &socket_path,
            &ManagementRequest::ProbeContainer {
                container_id: "no-such-container".to_string(),
            },
        )
        .await
        .unwrap();

        match resp {
            ManagementResponse::ContainerProbe {
                container_id,
                result,
            } => {
                assert_eq!(container_id, "no-such-container");
                assert!(matches!(
                    result,
                    cella_protocol::ContainerProbeResult::Unknown { .. }
                        | cella_protocol::ContainerProbeResult::NotApplicable { .. }
                ));
            }
            other => panic!("Expected ContainerProbe response, got {other:?}"),
        }

        // Deregister
        let resp = send_management_request(
            &socket_path,
            &ManagementRequest::DeregisterContainer {
                container_name: "test-container".to_string(),
            },
        )
        .await
        .unwrap();

        assert!(
            matches!(resp, ManagementResponse::ContainerDeregistered { container_name, .. } if container_name == "test-container")
        );

        server_handle.abort();
    }

    #[tokio::test]
    async fn an_unreachable_probe_needs_a_real_failure_behind_it() {
        let health = crate::proxy::new_health_table();
        let probed = cella_protocol::ContainerProbeResult::Unreachable {
            error: "no route".to_string(),
        };

        // Nothing has failed to deliver, so the probe alone is not a verdict.
        let result = corroborate(probed.clone(), &[3000], &health).await;
        assert!(
            matches!(result, cella_protocol::ContainerProbeResult::Unknown { .. }),
            "a filtered probe port must not condemn a working workspace, got {result:?}"
        );
    }

    #[tokio::test]
    async fn a_reachable_probe_is_passed_through_unchanged() {
        let health = crate::proxy::new_health_table();
        let probed = cella_protocol::ContainerProbeResult::Reachable {
            detail: "answered".to_string(),
        };

        let result = corroborate(probed, &[3000], &health).await;
        assert!(matches!(
            result,
            cella_protocol::ContainerProbeResult::Reachable { .. }
        ));
    }

    #[test]
    fn a_detoured_container_reports_what_the_probe_saw() {
        use cella_protocol::ContainerProbeResult;
        let silent = ContainerProbeResult::Unknown {
            reason: "did not answer".to_string(),
        };
        let ContainerProbeResult::SwitchedToTunnel { observed } =
            detoured_verdict("172.20.0.5", silent)
        else {
            panic!("a silent probe must not hide forwards that left the direct path");
        };
        assert_eq!(observed, "did not answer");
    }

    /// Register one container and answer a probe for it, without going near a
    /// network: every case here is decided by what registration recorded.
    async fn probe_after_registering(
        ctx: &ManagementContext,
        transport: ContainerTransport,
        recalled: Option<cella_protocol::ContainerProbeResult>,
    ) -> cella_protocol::ContainerProbeResult {
        ctx.port_manager.lock().await.register_container(
            crate::port_manager::ContainerRegistrationInfo {
                transport,
                container_id: "c1".to_string(),
                container_name: "test-container".to_string(),
                container_ip: Some("172.20.0.5".to_string()),
                ports_attributes: vec![],
                other_ports_attributes: None,
                project_name: None,
                branch: None,
            },
        );
        if let Some(verdict) = recalled {
            ctx.probe_memo.lock().await.remember("172.20.0.5", verdict);
        }

        let resp = handle_probe_container("c1".to_string(), ctx).await;
        let ManagementResponse::ContainerProbe { result, .. } = resp else {
            panic!("expected a container probe response");
        };
        result
    }

    #[tokio::test]
    async fn a_container_switched_by_the_probe_is_worth_reporting() {
        let (ctx, _srx) = test_management_context(0);
        let result = probe_after_registering(
            &ctx,
            ContainerTransport::Tunnel,
            Some(cella_protocol::ContainerProbeResult::Unreachable {
                error: "connecting to 172.20.0.5 failed: No route to host (os error 65)"
                    .to_string(),
            }),
        )
        .await;

        let cella_protocol::ContainerProbeResult::SwitchedToTunnel { observed } = result else {
            panic!("a host that refused the direct path must not report as ordinary: {result:?}");
        };
        assert!(observed.contains("No route to host"), "{observed}");
    }

    #[tokio::test]
    async fn a_container_that_was_always_tunnelled_is_not_a_finding() {
        // No probe was ever refused for it, so there is nothing to warn about:
        // this is a runtime that does not route container addresses at all.
        let (ctx, _srx) = test_management_context(0);
        let result = probe_after_registering(&ctx, ContainerTransport::Tunnel, None).await;
        assert!(
            matches!(
                result,
                cella_protocol::ContainerProbeResult::NotApplicable { .. }
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_cross_service_only_container_is_not_a_finding() {
        // Its forwards carry a target host and take the tunnel whatever the
        // transport, so the direct path is not what it depends on.
        let (ctx, _srx) = test_management_context(0);
        {
            let mut pm = ctx.port_manager.lock().await;
            pm.register_container(crate::port_manager::ContainerRegistrationInfo {
                transport: ContainerTransport::Direct,
                container_id: "c1".to_string(),
                container_name: "test-container".to_string(),
                container_ip: Some("172.20.0.5".to_string()),
                ports_attributes: vec![],
                other_ports_attributes: None,
                project_name: None,
                branch: None,
            });
            pm.handle_forward_open(
                "c1",
                5432,
                Some("db"),
                cella_protocol::PortProtocol::Tcp,
                None,
            );
        }

        let resp = handle_probe_container("c1".to_string(), &ctx).await;
        let ManagementResponse::ContainerProbe { result, .. } = resp else {
            panic!("expected a container probe response");
        };
        assert!(
            matches!(
                result,
                cella_protocol::ContainerProbeResult::NotApplicable { .. }
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn query_ports_includes_hostname_proxy_fallback_port() {
        let (mut ctx, _srx) = test_management_context(0);
        {
            let mut guard = ctx.port_manager.lock().await;
            guard.register_container(crate::port_manager::ContainerRegistrationInfo {
                transport: ContainerTransport::Direct,
                container_id: "c1".to_string(),
                container_name: "test-container".to_string(),
                container_ip: Some("172.20.0.5".to_string()),
                ports_attributes: vec![],
                other_ports_attributes: None,
                project_name: Some("myapp".to_string()),
                branch: Some("feature/auth".to_string()),
            });
            guard.handle_port_open("c1", 3000, cella_protocol::PortProtocol::Tcp, None);
        }
        ctx.hostname_proxy = Some(cella_protocol::HostnameProxyStatus {
            enabled: true,
            address: Some("127.0.0.1:49180".to_string()),
            port: Some(49180),
            using_fallback_port: true,
        });

        let resp = handle_query_ports(&ctx).await;

        let ManagementResponse::Ports { ports } = resp else {
            panic!("expected ports response");
        };
        assert_eq!(
            ports[0].hostname.as_deref(),
            Some("http://3000.feature-auth.myapp.localhost:49180")
        );
        assert_eq!(
            ports[0].health,
            cella_protocol::ForwardHealth::Unknown,
            "a forward nothing has used yet has nothing to report"
        );
    }

    #[tokio::test]
    async fn host_forward_registers_hostname_route() {
        // Regression: a host:port forward (web:3000) must register a hostname
        // route so `3000.<branch>.<project>.localhost` resolves instead of
        // returning the no-route page.
        let (ctx, _srx) = test_management_context(0);
        ctx.port_manager.lock().await.register_container(
            crate::port_manager::ContainerRegistrationInfo {
                transport: ContainerTransport::Direct,
                container_id: "c1".to_string(),
                container_name: "test-container".to_string(),
                container_ip: Some("172.20.0.5".to_string()),
                ports_attributes: vec![],
                other_ports_attributes: None,
                project_name: Some("myapp".to_string()),
                branch: Some("main".to_string()),
            },
        );

        preload_forward_ports(
            &ctx,
            "c1",
            "test-container",
            Some("172.20.0.5"),
            &[],
            &[cella_protocol::HostForwardPort {
                host: "web".to_string(),
                port: 3000,
            }],
        )
        .await;

        let is_localhost_route = {
            let rt = ctx.hostname_route_table.read().await;
            rt.lookup("myapp", "main", 3000)
                .map(|target| matches!(target.mode, cella_proxy::router::ProxyMode::Localhost))
        };
        assert_eq!(
            is_localhost_route,
            Some(true),
            "host:port forward must register a localhost hostname route"
        );
    }

    #[tokio::test]
    async fn host_forward_does_not_clobber_numeric_route() {
        // A bare numeric forward owns the hostname route for its port; a
        // host:port forward sharing that port must not overwrite it (the
        // hostname scheme cannot disambiguate the cross-service host).
        let (ctx, _srx) = test_management_context(0);
        ctx.port_manager.lock().await.register_container(
            crate::port_manager::ContainerRegistrationInfo {
                transport: ContainerTransport::Direct,
                container_id: "c1".to_string(),
                container_name: "test-container".to_string(),
                container_ip: Some("172.20.0.5".to_string()),
                ports_attributes: vec![],
                other_ports_attributes: None,
                project_name: Some("myapp".to_string()),
                branch: Some("main".to_string()),
            },
        );

        // A numeric 3000 forward and a host:port web:3000 forward share the
        // container port. The numeric forward is processed first and owns the
        // route; the host:port forward gets its own (distinct) host port and
        // must not overwrite the route.
        preload_forward_ports(
            &ctx,
            "c1",
            "test-container",
            Some("172.20.0.5"),
            &[3000],
            &[cella_protocol::HostForwardPort {
                host: "web".to_string(),
                port: 3000,
            }],
        )
        .await;

        // The host:port forward received its own distinct host port.
        let forward_count = ctx.port_manager.lock().await.all_forwarded_ports().len();
        assert_eq!(forward_count, 2, "two distinct forwards expected");

        let route_target_port = {
            let rt = ctx.hostname_route_table.read().await;
            rt.lookup("myapp", "main", 3000).map(|t| t.target_port)
        };
        assert_eq!(
            route_target_port,
            Some(3000),
            "numeric forward (native host port 3000) must keep route ownership"
        );
    }

    /// Stand up an echo server on `path` to mimic an upstream ssh-agent.
    fn spawn_echo_upstream(path: &Path) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;
        let listener = UnixListener::bind(path).expect("bind upstream");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        if stream.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        })
    }

    /// Spawn a management server bound to `socket_path`, returning a join
    /// handle to abort. Blocks until the socket file appears so the caller
    /// can immediately send requests.
    async fn spawn_management_server(socket_path: &Path) -> tokio::task::JoinHandle<()> {
        let ctrl_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ctrl_port = ctrl_listener.local_addr().unwrap().port();
        let sock = socket_path.to_path_buf();
        let handle = tokio::spawn({
            let (ctx, srx) = test_management_context(ctrl_port);
            async move {
                let _ = run_management_server(&sock, ctx, srx, ctrl_listener).await;
            }
        });
        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        handle
    }

    #[tokio::test]
    async fn ssh_agent_proxy_register_returns_socket_with_refcount_1() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("mgmt.sock");
        let upstream_path = dir.path().join("upstream.sock");
        let _upstream = spawn_echo_upstream(&upstream_path);
        let server = spawn_management_server(&socket_path).await;

        let resp = send_management_request(
            &socket_path,
            &ManagementRequest::RegisterSshAgentProxy {
                workspace: "/Users/me/proj".to_string(),
                upstream_socket: upstream_path.to_string_lossy().into_owned(),
            },
        )
        .await
        .unwrap();

        match resp {
            ManagementResponse::SshAgentProxyRegistered {
                bridge_port,
                refcount,
            } => {
                assert_eq!(refcount, 1);
                // Returned port must accept TCP connections from the
                // would-be in-container agent.
                let _client = tokio::net::TcpStream::connect(("127.0.0.1", bridge_port))
                    .await
                    .unwrap();
            }
            other => panic!("expected SshAgentProxyRegistered, got {other:?}"),
        }

        server.abort();
    }

    #[tokio::test]
    async fn ssh_agent_proxy_second_register_reuses_port_and_bumps_refcount() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("mgmt.sock");
        let upstream_path = dir.path().join("upstream.sock");
        let _upstream = spawn_echo_upstream(&upstream_path);
        let server = spawn_management_server(&socket_path).await;

        let workspace = "/Users/me/proj".to_string();
        let upstream = upstream_path.to_string_lossy().into_owned();

        let req = ManagementRequest::RegisterSshAgentProxy {
            workspace: workspace.clone(),
            upstream_socket: upstream,
        };
        let first = send_management_request(&socket_path, &req).await.unwrap();
        let second = send_management_request(&socket_path, &req).await.unwrap();

        let (p1, _) = match first {
            ManagementResponse::SshAgentProxyRegistered {
                bridge_port,
                refcount,
            } => (bridge_port, refcount),
            other => panic!("expected SshAgentProxyRegistered, got {other:?}"),
        };
        match second {
            ManagementResponse::SshAgentProxyRegistered {
                bridge_port: p2,
                refcount,
            } => {
                assert_eq!(refcount, 2);
                assert_eq!(p2, p1);
            }
            other => panic!("expected SshAgentProxyRegistered, got {other:?}"),
        }

        server.abort();
    }

    #[tokio::test]
    async fn ssh_agent_proxy_tcp_bridge_forwards_bytes_to_upstream() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("mgmt.sock");
        let upstream_path = dir.path().join("upstream.sock");
        let _upstream = spawn_echo_upstream(&upstream_path);
        let server = spawn_management_server(&socket_path).await;

        let resp = send_management_request(
            &socket_path,
            &ManagementRequest::RegisterSshAgentProxy {
                workspace: "/Users/me/proj".to_string(),
                upstream_socket: upstream_path.to_string_lossy().into_owned(),
            },
        )
        .await
        .unwrap();
        let bridge_port = match resp {
            ManagementResponse::SshAgentProxyRegistered { bridge_port, .. } => bridge_port,
            other => panic!("expected SshAgentProxyRegistered, got {other:?}"),
        };

        // The TCP bridge requires an auth-token handshake on the first
        // line — `test_management_context` uses "test-token".
        let mut client = TcpStream::connect(("127.0.0.1", bridge_port))
            .await
            .unwrap();
        client.write_all(b"test-token\n").await.unwrap();
        client.write_all(b"hi").await.unwrap();
        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hi");

        server.abort();
    }

    #[tokio::test]
    async fn ssh_agent_proxy_refresh_rebridges_stale_upstream_over_rpc() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("mgmt.sock");
        let upstream_old = dir.path().join("upstream-old.sock");
        let upstream_new = dir.path().join("upstream-new.sock");
        let _up_old = spawn_echo_upstream(&upstream_old);
        let _up_new = spawn_echo_upstream(&upstream_new);
        let server = spawn_management_server(&socket_path).await;

        let workspace = "/Users/me/proj".to_string();
        send_management_request(
            &socket_path,
            &ManagementRequest::RegisterSshAgentProxy {
                workspace: workspace.clone(),
                upstream_socket: upstream_old.to_string_lossy().into_owned(),
            },
        )
        .await
        .unwrap();

        // Same upstream → unchanged, refcount untouched.
        let resp = send_management_request(
            &socket_path,
            &ManagementRequest::RefreshSshAgentProxy {
                workspace: workspace.clone(),
                upstream_socket: upstream_old.to_string_lossy().into_owned(),
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(
                resp,
                ManagementResponse::SshAgentProxyRefreshed {
                    refcount: 1,
                    action: SshProxyRefreshAction::Unchanged,
                    ..
                }
            ),
            "expected unchanged refresh, got {resp:?}"
        );

        // Stale upstream → rebridged, refcount still untouched.
        let resp = send_management_request(
            &socket_path,
            &ManagementRequest::RefreshSshAgentProxy {
                workspace,
                upstream_socket: upstream_new.to_string_lossy().into_owned(),
            },
        )
        .await
        .unwrap();
        match resp {
            ManagementResponse::SshAgentProxyRefreshed {
                bridge_port,
                refcount,
                action,
                upstream_reachable,
                // `port_changed` is best-effort, not asserted: reclaiming the
                // exact preferred port on rebind is racy under parallel tests
                // (a concurrent ephemeral bind can grab the just-freed port),
                // and the implementation deliberately falls back to a random
                // port when reclaim fails. The invariant that matters is that
                // the rebridged port accepts connections, checked below.
                ..
            } => {
                assert_eq!(action, SshProxyRefreshAction::Rebridged);
                assert_eq!(refcount, 1);
                assert_eq!(
                    upstream_reachable,
                    Some(true),
                    "live upstream must probe reachable over RPC"
                );
                let _client = tokio::net::TcpStream::connect(("127.0.0.1", bridge_port))
                    .await
                    .expect("rebridged port must accept connections");
            }
            other => panic!("expected SshAgentProxyRefreshed, got {other:?}"),
        }

        server.abort();
    }

    #[tokio::test]
    async fn ssh_agent_proxy_release_decrements_then_tears_down() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("mgmt.sock");
        let upstream_path = dir.path().join("upstream.sock");
        let _upstream = spawn_echo_upstream(&upstream_path);
        let server = spawn_management_server(&socket_path).await;

        let workspace = "/Users/me/proj".to_string();
        let upstream = upstream_path.to_string_lossy().into_owned();
        let register = ManagementRequest::RegisterSshAgentProxy {
            workspace: workspace.clone(),
            upstream_socket: upstream,
        };
        let release = ManagementRequest::ReleaseSshAgentProxy {
            workspace: workspace.clone(),
        };

        send_management_request(&socket_path, &register)
            .await
            .unwrap();
        send_management_request(&socket_path, &register)
            .await
            .unwrap();

        let resp = send_management_request(&socket_path, &release)
            .await
            .unwrap();
        assert!(matches!(
            resp,
            ManagementResponse::SshAgentProxyReleased { torn_down: false }
        ));
        let resp = send_management_request(&socket_path, &release)
            .await
            .unwrap();
        assert!(matches!(
            resp,
            ManagementResponse::SshAgentProxyReleased { torn_down: true }
        ));

        server.abort();
    }

    #[tokio::test]
    async fn ssh_agent_proxy_release_unknown_workspace_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("mgmt.sock");
        let server = spawn_management_server(&socket_path).await;

        let resp = send_management_request(
            &socket_path,
            &ManagementRequest::ReleaseSshAgentProxy {
                workspace: "/never/registered".to_string(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            resp,
            ManagementResponse::SshAgentProxyReleased { torn_down: false }
        ));

        server.abort();
    }

    #[tokio::test]
    async fn query_status_reports_connected_after_bare_handshake() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("mgmt.sock");

        let ctrl_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ctrl_port = ctrl_listener.local_addr().unwrap().port();

        let sock = socket_path.clone();
        let server_handle = tokio::spawn({
            let (ctx, srx) = test_management_context(ctrl_port);
            async move {
                let _ = run_management_server(&sock, ctx, srx, ctrl_listener).await;
            }
        });

        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        send_management_request(
            &socket_path,
            &ManagementRequest::RegisterContainer(Box::new(
                cella_protocol::ContainerRegistrationData {
                    container_id: "hs-container-id".to_string(),
                    container_name: "hs-container".to_string(),
                    container_ip: Some("172.20.0.5".to_string()),
                    ports_attributes: vec![],
                    other_ports_attributes: None,
                    forward_ports: vec![],
                    forward_host_ports: vec![],
                    shutdown_action: None,
                    backend_kind: Some("docker".to_string()),
                    docker_host: None,
                    project_name: None,
                    branch: None,
                },
            )),
        )
        .await
        .unwrap();

        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", ctrl_port))
            .await
            .unwrap();
        let hello = cella_protocol::AgentHello {
            protocol_version: cella_protocol::PROTOCOL_VERSION,
            agent_version: "0.0.28".to_string(),
            container_name: "hs-container".to_string(),
            auth_token: "test-token".to_string(),
            claude_config_sync: false,
            transient: false,
        };
        let mut json = serde_json::to_string(&hello).unwrap();
        json.push('\n');
        stream.write_all(json.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let start = std::time::Instant::now();
        let mut observed = None;
        while start.elapsed() < std::time::Duration::from_secs(1) {
            let resp = send_management_request(&socket_path, &ManagementRequest::QueryStatus)
                .await
                .unwrap();
            if let ManagementResponse::Status { containers, .. } = resp
                && let Some(c) = containers
                    .into_iter()
                    .find(|c| c.container_name == "hs-container")
                && c.agent_connected
            {
                observed = Some(c);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let summary =
            observed.expect("QueryStatus should show agent_connected=true within 1s of handshake");
        assert!(summary.agent_connected);
        assert_eq!(summary.agent_version.as_deref(), Some("0.0.28"));

        drop(stream);
        server_handle.abort();
    }
}
