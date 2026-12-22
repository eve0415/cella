//! TCP proxy implementation for forwarding host ports to container ports.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use cella_protocol::{DaemonMessage, ForwardHealth};
use tokio::io::{AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::control_server::ContainerHandle;
use crate::tunnel::{TunnelBroker, TunnelStream};

/// How long a direct dial may go unanswered before the path counts as broken.
///
/// A container on a local bridge answers within milliseconds, so this leaves
/// room for one retransmitted SYN. Without a bound of its own the dial waits
/// for the operating system's, 75 seconds on macOS, while the client sees an
/// accepted connection that says nothing.
const DIRECT_DIAL_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the agent has to deliver a requested tunnel.
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(5);

/// Commands for the proxy coordinator.
pub enum ProxyCommand {
    /// Start a new TCP proxy.
    Start {
        host_port: u16,
        target: ProxyStartTarget,
        /// Receives `Ok(())` if proxy bound successfully, or the bind error.
        result_tx: Option<tokio::sync::oneshot::Sender<Result<(), io::Error>>>,
    },
    /// Stop a running TCP proxy.
    Stop { host_port: u16 },
}

/// Target specification for starting a proxy.
#[derive(Debug, Clone)]
pub enum ProxyStartTarget {
    /// Connect directly to an `IP:port` (`OrbStack`, Linux native).
    ///
    /// `container_name` names the container whose agent carries the connection
    /// when the address turns out not to be reachable. `None` means there is no
    /// agent to fall back to.
    DirectIp {
        ip: String,
        port: u16,
        container_name: Option<String>,
    },
    /// Tunnel through the agent via a reverse TCP connection.
    ///
    /// `target_host` overrides the hostname the agent connects to inside the
    /// container. `None` means `localhost` (the existing numeric-port path).
    /// Set to a Compose service name (e.g. `"db"`) for cross-service forwarding.
    AgentTunnel {
        container_name: String,
        port: u16,
        target_host: Option<String>,
    },
}

/// Handle to a running TCP proxy task.
pub struct ProxyHandle {
    handle: tokio::task::JoinHandle<()>,
    dial_state: Arc<DialFailureState>,
}

impl ProxyHandle {
    /// Abort the proxy task.
    pub fn abort(self) {
        self.handle.abort();
    }
}

/// Shared state needed by the proxy coordinator for tunnel mode.
#[derive(Clone)]
pub struct ProxyCoordinatorContext {
    pub tunnel_broker: Arc<TunnelBroker>,
    pub container_handles: Arc<Mutex<HashMap<String, ContainerHandle>>>,
}

/// Container addresses a direct dial could not reach while the agent tunnel
/// could, shared by every forward so that only the first connection to an
/// address waits out [`DIRECT_DIAL_TIMEOUT`].
type DetouredAddrs = Arc<Mutex<HashSet<String>>>;

/// The agent tunnel a direct forward falls back to.
#[derive(Clone)]
struct Detour {
    container_name: String,
    ctx: ProxyCoordinatorContext,
    addrs: DetouredAddrs,
}

/// How a forward reaches the container.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum DialPath {
    /// Straight to the container's own address.
    #[default]
    Direct,
    /// Over the reverse tunnel the agent holds open.
    Tunnel,
}

/// Last observed delivery state of every running forward, keyed by host port.
pub type ForwardHealthTable = Arc<Mutex<HashMap<u16, Arc<DialFailureState>>>>;

/// Create an empty forward-health table.
#[must_use]
pub fn new_health_table() -> ForwardHealthTable {
    Arc::new(Mutex::new(HashMap::new()))
}

/// What the last connection through a forward did.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum LastOutcome {
    /// Nothing has used the forward yet.
    Untried = 0,
    /// The connection reached the container at its own address.
    Delivered = 1,
    /// The path carried the attempt, but nothing was listening behind it.
    NotListening = 2,
    /// The path itself could not carry the attempt.
    PathBroken = 3,
    /// The agent tunnel carried the connection, which does not say whether a
    /// service answered behind it.
    Tunnelled = 4,
}

impl LastOutcome {
    const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Delivered,
            2 => Self::NotListening,
            3 => Self::PathBroken,
            4 => Self::Tunnelled,
            _ => Self::Untried,
        }
    }
}

/// Per-proxy record of what connections through a forward actually did.
pub struct DialFailureState {
    /// How this forward reaches the container.
    path: DialPath,
    /// A failure of any kind has been logged since the last success.
    reported: AtomicBool,
    /// A broken path has been explained since the last success.
    diagnosed: AtomicBool,
    /// The most recent outcome, as a [`LastOutcome`] discriminant.
    last_outcome: AtomicU8,
}

/// What a failure is worth saying, given what has already been said.
enum DialReport {
    /// Explain a broken path, once per run of failures.
    Diagnose,
    /// Report an ordinary failure, once per run of failures.
    Failure,
    /// Say nothing new.
    Repeat,
}

impl DialFailureState {
    /// Track a forward that reaches the container by `path`.
    const fn new(path: DialPath) -> Self {
        Self {
            path,
            reported: AtomicBool::new(false),
            diagnosed: AtomicBool::new(false),
            last_outcome: AtomicU8::new(LastOutcome::Untried as u8),
        }
    }

    /// The most recent outcome for this forward.
    fn last_outcome(&self) -> LastOutcome {
        LastOutcome::from_u8(self.last_outcome.load(Ordering::Relaxed))
    }

    /// Whether a direct dial for this forward is failing at the path itself.
    ///
    /// This is the only evidence that says anything about reaching the
    /// container's address. A service that is simply not running, and a tunnel
    /// that could not be established, are both failures of something else.
    pub fn direct_path_is_broken(&self) -> bool {
        matches!(self.path, DialPath::Direct) && self.last_outcome() == LastOutcome::PathBroken
    }

    /// Whether the agent tunnel carried the last connection of this direct
    /// forward, because the container's address could not be reached.
    pub fn is_detoured(&self) -> bool {
        self.path == DialPath::Direct && self.last_outcome() == LastOutcome::Tunnelled
    }

    /// What connections through this forward last did.
    ///
    /// Only a direct dial can report delivery. On the tunnel the agent opens
    /// the connection to the service itself and says nothing when that fails,
    /// so the daemon sees a clean end-of-stream either way and can honestly
    /// report a tunnel failure but never a tunnel success.
    pub fn health(&self) -> ForwardHealth {
        match self.last_outcome() {
            // A service that is not running is not a broken forward, so it is
            // reported as neither delivering nor failing.
            LastOutcome::PathBroken => ForwardHealth::Failing,
            LastOutcome::Delivered => ForwardHealth::Delivering,
            _ => ForwardHealth::Unknown,
        }
    }

    /// Record a connection that `via` carried, and re-arm so that a relapse is
    /// explained again.
    fn delivered(&self, via: DialPath) {
        let outcome = match via {
            DialPath::Direct => LastOutcome::Delivered,
            DialPath::Tunnel => LastOutcome::Tunnelled,
        };
        self.last_outcome.store(outcome as u8, Ordering::Relaxed);
        self.reported.store(false, Ordering::Relaxed);
        self.diagnosed.store(false, Ordering::Relaxed);
    }

    /// Claim the right to report this failure, latching what it reports.
    ///
    /// A broken path latches separately from ordinary failures, so a refusal
    /// while a service is still starting cannot swallow the explanation of a
    /// path that later stops working.
    fn next_report(&self, path: DialPath, kind: io::ErrorKind) -> DialReport {
        let broken = breaks_path(path, kind);
        self.last_outcome.store(
            if broken {
                LastOutcome::PathBroken as u8
            } else {
                LastOutcome::NotListening as u8
            },
            Ordering::Relaxed,
        );
        if broken {
            if self.diagnosed.swap(true, Ordering::Relaxed) {
                return DialReport::Repeat;
            }
            self.reported.store(true, Ordering::Relaxed);
            return DialReport::Diagnose;
        }
        if self.reported.swap(true, Ordering::Relaxed) {
            return DialReport::Repeat;
        }
        DialReport::Failure
    }
}

/// Whether an error kind means the path itself is broken, rather than the
/// service behind it being absent.
///
/// A direct dial adds `TimedOut` to what the reachability probe treats as
/// unreachable, because the probe bounds its own connect while this one does
/// not: a connection dropped silently by host policy surfaces here only as the
/// operating system's own timeout.
const fn breaks_path(path: DialPath, kind: io::ErrorKind) -> bool {
    match path {
        DialPath::Direct => {
            crate::reachability::is_unreachable(kind) || matches!(kind, io::ErrorKind::TimedOut)
        }
        DialPath::Tunnel => matches!(
            kind,
            io::ErrorKind::NotConnected | io::ErrorKind::BrokenPipe | io::ErrorKind::TimedOut
        ),
    }
}

/// Describe a failed upstream dial, collapsing repeats for the same proxy.
///
/// A broken path is latched separately from ordinary failures. A refused
/// connection while a dev server is still starting is the common case, and
/// latching on it would otherwise swallow the explanation of a path that later
/// stops working altogether.
fn report_dial_failure(
    state: &DialFailureState,
    path: DialPath,
    target: &str,
    port: u16,
    e: &io::Error,
) {
    match state.next_report(path, e.kind()) {
        DialReport::Diagnose => match path {
            DialPath::Direct => warn!(
                "Proxy connect to {target}:{port} failed: {e}. This host cannot open a \
                 connection to the container's address, so its forwards depend on the agent \
                 tunnel. Check that the container runtime still routes to it, and that no \
                 firewall or network policy blocks the cella daemon specifically."
            ),
            DialPath::Tunnel => warn!(
                "Forward to {target}:{port} failed: {e}. The agent tunnel could not carry \
                 the connection, so forwards for that container will fail the same way until \
                 its agent reconnects."
            ),
        },
        DialReport::Failure => warn!("Proxy connect to {target}:{port} failed: {e}"),
        DialReport::Repeat => debug!("Proxy connect to {target}:{port} failed again: {e}"),
    }
}

/// Bound a direct dial by [`DIRECT_DIAL_TIMEOUT`].
async fn bounded_dial<T>(dial: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(DIRECT_DIAL_TIMEOUT, dial)
        .await
        .unwrap_or_else(|_| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no answer within {}s", DIRECT_DIAL_TIMEOUT.as_secs()),
            ))
        })
}

/// Relay one connection to the container's address, or through its agent when
/// that address cannot be reached.
///
/// Registration probes the address once and keeps the direct path unless the
/// probe is refused outright, so a host policy that drops the daemon's packets
/// in silence, or an address the container has since lost, only shows here.
///
/// `dial` connects to `ip:port` and is not polled when the tunnel is taken
/// without trying the address.
async fn relay_direct(
    inbound: &mut TcpStream,
    ip: &str,
    port: u16,
    detour: Option<&Detour>,
    state: &DialFailureState,
    dial: impl Future<Output = io::Result<TcpStream>>,
) {
    if let Some(detour) = detour
        && detour.addrs.lock().await.contains(ip)
    {
        relay_detoured(inbound, ip, port, detour, state).await;
        return;
    }

    match bounded_dial(dial).await {
        Ok(mut outbound) => {
            state.delivered(DialPath::Direct);
            let _ = copy_bidirectional(inbound, &mut outbound).await;
        }
        Err(e) => {
            report_dial_failure(state, DialPath::Direct, ip, port, &e);
            match detour {
                Some(detour) if breaks_path(DialPath::Direct, e.kind()) => {
                    relay_detoured(inbound, ip, port, detour, state).await;
                }
                _ => {
                    let _ = inbound.shutdown().await;
                }
            }
        }
    }
}

/// Relay one connection of a direct forward through the container's agent.
///
/// The address is remembered only once the tunnel has carried a connection, and
/// forgotten when the tunnel fails, so a container whose agent is gone has its
/// address tried again.
async fn relay_detoured(
    inbound: &mut TcpStream,
    ip: &str,
    port: u16,
    detour: &Detour,
    state: &DialFailureState,
) {
    match open_tunnel(&detour.container_name, port, None, &detour.ctx).await {
        Ok(mut tunnel) => {
            state.delivered(DialPath::Tunnel);
            detour.addrs.lock().await.insert(ip.to_string());
            let _ = copy_bidirectional(inbound, &mut tunnel).await;
        }
        Err(e) => {
            detour.addrs.lock().await.remove(ip);
            report_dial_failure(state, DialPath::Tunnel, &detour.container_name, port, &e);
            let _ = inbound.shutdown().await;
        }
    }
}

/// Start a direct-IP TCP proxy from `host_port` to the given `IP:port`.
async fn start_direct_proxy(
    host_port: u16,
    ip: String,
    port: u16,
    detour: Option<Detour>,
) -> Result<ProxyHandle, io::Error> {
    let listener = TcpListener::bind(("127.0.0.1", host_port)).await?;
    debug!("Direct proxy listening on 127.0.0.1:{host_port} -> {ip}:{port}");

    let dial_state = Arc::new(DialFailureState::new(DialPath::Direct));
    let published = Arc::clone(&dial_state);
    let handle = tokio::spawn(async move {
        loop {
            let (mut inbound, peer) = match listener.accept().await {
                Ok(conn) => conn,
                Err(e) => {
                    warn!("Proxy accept error on port {host_port}: {e}");
                    continue;
                }
            };

            let ip = ip.clone();
            let detour = detour.clone();
            let dial_state = Arc::clone(&dial_state);
            debug!("Proxy connection from {peer} on port {host_port}");

            tokio::spawn(async move {
                let dial = TcpStream::connect((ip.as_str(), port));
                relay_direct(&mut inbound, &ip, port, detour.as_ref(), &dial_state, dial).await;
            });
        }
    });

    Ok(ProxyHandle {
        handle,
        dial_state: published,
    })
}

/// Start an agent-tunnel TCP proxy from `host_port` through the agent.
async fn start_tunnel_proxy(
    host_port: u16,
    container_name: String,
    target_port: u16,
    target_host: Option<String>,
    ctx: ProxyCoordinatorContext,
) -> Result<ProxyHandle, io::Error> {
    let listener = TcpListener::bind(("127.0.0.1", host_port)).await?;
    let host_label = target_host.as_deref().unwrap_or("localhost");
    debug!(
        "Tunnel proxy listening on 127.0.0.1:{host_port} -> agent:{container_name}:{host_label}:{target_port}"
    );

    let tunnel_state = Arc::new(DialFailureState::new(DialPath::Tunnel));
    let published = Arc::clone(&tunnel_state);
    let handle = tokio::spawn(async move {
        loop {
            let (mut inbound, peer) = match listener.accept().await {
                Ok(conn) => conn,
                Err(e) => {
                    warn!("Tunnel proxy accept error on port {host_port}: {e}");
                    continue;
                }
            };

            let ctx = ctx.clone();
            let name = container_name.clone();
            let host = target_host.clone();
            let tunnel_state = Arc::clone(&tunnel_state);
            debug!("Tunnel proxy connection from {peer} on port {host_port}");

            tokio::spawn(async move {
                match open_tunnel(&name, target_port, host, &ctx).await {
                    Ok(mut tunnel) => {
                        // The tunnel carried this connection, which is all the
                        // daemon can see; recording it here rather than after
                        // relaying means a forward that recovers stops reading
                        // as failing straight away.
                        tunnel_state.delivered(DialPath::Tunnel);
                        let _ = copy_bidirectional(&mut inbound, &mut tunnel).await;
                    }
                    Err(e) => {
                        report_dial_failure(
                            &tunnel_state,
                            DialPath::Tunnel,
                            &name,
                            target_port,
                            &e,
                        );
                        let _ = inbound.shutdown().await;
                    }
                }
            });
        }
    });

    Ok(ProxyHandle {
        handle,
        dial_state: published,
    })
}

/// Ask a container's agent for a tunnel to `target_port` and wait for it.
async fn open_tunnel(
    container_name: &str,
    target_port: u16,
    target_host: Option<String>,
    ctx: &ProxyCoordinatorContext,
) -> Result<TunnelStream, io::Error> {
    let broker = &ctx.tunnel_broker;
    let (connection_id, rx) = broker.request_tunnel().await;

    let agent_tx = {
        let handles = ctx.container_handles.lock().await;
        handles.get(container_name).and_then(|h| h.agent_tx.clone())
    };

    let Some(agent_tx) = agent_tx else {
        broker.cancel(connection_id).await;
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "agent not connected",
        ));
    };

    let request = DaemonMessage::TunnelRequest {
        connection_id,
        target_port,
        target_host,
    };
    // Queueing counts against the deadline too: the queue is bounded, and an
    // agent connection that stopped draining it would otherwise hold the client
    // open for good.
    let delivered = tokio::time::timeout(TUNNEL_TIMEOUT, async {
        agent_tx
            .send(request)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "agent channel closed"))?;
        rx.await
            .map_err(|_| io::Error::new(io::ErrorKind::ConnectionRefused, "tunnel delivery failed"))
    })
    .await
    .unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "tunnel request timed out",
        ))
    });
    if delivered.is_err() {
        broker.cancel(connection_id).await;
    }
    delivered
}

/// Start the proxy `target` asks for on `host_port`.
async fn start_proxy(
    host_port: u16,
    target: ProxyStartTarget,
    ctx: Option<&ProxyCoordinatorContext>,
    detoured: &DetouredAddrs,
) -> Result<ProxyHandle, io::Error> {
    match target {
        ProxyStartTarget::DirectIp {
            ip,
            port,
            container_name,
        } => {
            let detour = ctx.zip(container_name).map(|(ctx, container_name)| Detour {
                container_name,
                ctx: ctx.clone(),
                addrs: Arc::clone(detoured),
            });
            start_direct_proxy(host_port, ip, port, detour).await
        }
        ProxyStartTarget::AgentTunnel {
            container_name,
            port,
            target_host,
        } => {
            let Some(ctx) = ctx else {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "tunnel proxy not available",
                ));
            };
            start_tunnel_proxy(host_port, container_name, port, target_host, ctx.clone()).await
        }
    }
}

/// Run the proxy coordinator that manages TCP proxy lifecycle.
///
/// Receives `ProxyCommand` messages and starts/stops TCP proxies accordingly.
pub async fn run_proxy_coordinator(
    mut rx: tokio::sync::mpsc::Receiver<ProxyCommand>,
    ctx: Option<ProxyCoordinatorContext>,
    health: ForwardHealthTable,
) {
    let mut proxies: HashMap<u16, ProxyHandle> = HashMap::new();
    let detoured = DetouredAddrs::default();

    while let Some(cmd) = rx.recv().await {
        match cmd {
            ProxyCommand::Start {
                host_port,
                target,
                result_tx,
            } => {
                let result = start_proxy(host_port, target, ctx.as_ref(), &detoured).await;
                match result {
                    Ok(handle) => {
                        debug!("Started proxy on localhost:{host_port}");
                        health
                            .lock()
                            .await
                            .insert(host_port, Arc::clone(&handle.dial_state));
                        proxies.insert(host_port, handle);
                        if let Some(tx) = result_tx {
                            let _ = tx.send(Ok(()));
                        }
                    }
                    Err(e) => {
                        warn!("Failed to start proxy on port {host_port}: {e}");
                        if let Some(tx) = result_tx {
                            let _ = tx.send(Err(e));
                        }
                    }
                }
            }
            ProxyCommand::Stop { host_port } => {
                health.lock().await.remove(&host_port);
                if let Some(handle) = proxies.remove(&host_port) {
                    handle.abort();
                    debug!("Stopped proxy on port {host_port}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_proxy_starts_and_stops() {
        let handle = start_direct_proxy(0, "127.0.0.1".to_string(), 9999, None)
            .await
            .unwrap();
        handle.abort();
    }

    // -- ProxyStartTarget --

    #[test]
    fn proxy_start_target_debug_contains_ip_and_port() {
        let target = ProxyStartTarget::DirectIp {
            ip: "10.0.0.5".into(),
            port: 8080,
            container_name: None,
        };
        let dbg = format!("{target:?}");
        assert!(dbg.contains("10.0.0.5"));
        assert!(dbg.contains("8080"));
    }

    #[test]
    fn proxy_start_target_clone() {
        let original = ProxyStartTarget::DirectIp {
            ip: "1.2.3.4".into(),
            port: 443,
            container_name: None,
        };
        let cloned = clone_target(&original);
        assert!(matches!(
            cloned,
            ProxyStartTarget::DirectIp { ref ip, port: 443, .. } if ip == "1.2.3.4"
        ));
    }

    fn clone_target(t: &ProxyStartTarget) -> ProxyStartTarget {
        t.clone()
    }

    #[test]
    fn proxy_start_target_agent_tunnel_debug() {
        let target = ProxyStartTarget::AgentTunnel {
            container_name: "cella-test".into(),
            port: 3000,
            target_host: None,
        };
        let dbg = format!("{target:?}");
        assert!(dbg.contains("cella-test"));
        assert!(dbg.contains("3000"));
    }

    #[test]
    fn proxy_start_target_agent_tunnel_with_host() {
        let target = ProxyStartTarget::AgentTunnel {
            container_name: "cella-test".into(),
            port: 5432,
            target_host: Some("db".to_string()),
        };
        let dbg = format!("{target:?}");
        assert!(dbg.contains("cella-test"));
        assert!(dbg.contains("5432"));
        assert!(dbg.contains("db"));
        // target_host is carried through clone correctly.
        assert!(matches!(
            target,
            ProxyStartTarget::AgentTunnel {
                ref target_host,
                port: 5432,
                ..
            } if target_host.as_deref() == Some("db")
        ));
    }

    // -- ProxyCommand construction --

    #[test]
    fn proxy_command_start_fields() {
        let cmd = ProxyCommand::Start {
            host_port: 3000,
            target: ProxyStartTarget::DirectIp {
                ip: "172.17.0.2".into(),
                port: 8080,
                container_name: None,
            },
            result_tx: None,
        };
        match cmd {
            ProxyCommand::Start {
                host_port, target, ..
            } => {
                assert_eq!(host_port, 3000);
                assert!(matches!(
                    target,
                    ProxyStartTarget::DirectIp { ref ip, port: 8080, .. } if ip == "172.17.0.2"
                ));
            }
            ProxyCommand::Stop { .. } => panic!("expected Start"),
        }
    }

    #[test]
    fn proxy_command_stop_fields() {
        let cmd = ProxyCommand::Stop { host_port: 5000 };
        match cmd {
            ProxyCommand::Stop { host_port } => assert_eq!(host_port, 5000),
            ProxyCommand::Start { .. } => panic!("expected Stop"),
        }
    }

    // -- ProxyHandle::abort --

    #[tokio::test]
    async fn proxy_handle_abort_is_idempotent() {
        let handle = start_direct_proxy(0, "127.0.0.1".into(), 1, None)
            .await
            .unwrap();
        handle.abort();
    }

    // -- start_direct_proxy binding --

    #[tokio::test]
    async fn start_direct_proxy_port_zero_binds_random() {
        let handle = start_direct_proxy(0, "127.0.0.1".into(), 1234, None)
            .await
            .unwrap();
        handle.abort();
    }

    // -- relay_direct --

    const CONTAINER_IP: &str = "172.20.0.5";

    async fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        (client.unwrap(), accepted.unwrap().0)
    }

    /// A detour through container `c1`, and the requests its agent receives.
    fn detour_through_agent() -> (Detour, tokio::sync::mpsc::Receiver<DaemonMessage>) {
        let (agent_tx, agent_rx) = tokio::sync::mpsc::channel(8);
        let handle = ContainerHandle {
            container_id: "id1".to_string(),
            agent_state: Arc::new(crate::control_server::AgentConnectionState::new()),
            backend_kind: None,
            docker_host: None,
            agent_tx: Some(agent_tx),
            claude_config_sync: false,
            agent_tx_generation: 1,
        };
        let detour = Detour {
            container_name: "c1".to_string(),
            ctx: ProxyCoordinatorContext {
                tunnel_broker: Arc::new(TunnelBroker::new()),
                container_handles: Arc::new(Mutex::new(HashMap::from([(
                    "c1".to_string(),
                    handle,
                )]))),
            },
            addrs: DetouredAddrs::default(),
        };
        (detour, agent_rx)
    }

    /// Answer one tunnel request the way an agent does, with a service that
    /// sends `reply` and closes. Returns the port it was asked for.
    async fn serve_one_tunnel(
        broker: &TunnelBroker,
        agent_rx: &mut tokio::sync::mpsc::Receiver<DaemonMessage>,
        reply: &[u8],
    ) -> u16 {
        let (mut service, daemon_side) = tcp_pair().await;
        let Some(DaemonMessage::TunnelRequest {
            connection_id,
            target_port,
            target_host: None,
        }) = tokio::time::timeout(Duration::from_secs(10), agent_rx.recv())
            .await
            .expect("no tunnel was requested")
        else {
            panic!("the agent must be asked for a tunnel to its own localhost");
        };
        let (reader, writer) = tokio::io::split(daemon_side);
        let stream = tokio::io::join(tokio::io::BufReader::new(reader), writer);
        assert!(broker.deliver(connection_id, stream).await);
        service.write_all(reply).await.unwrap();
        target_port
    }

    async fn read_all(mut client: TcpStream) -> Vec<u8> {
        use tokio::io::AsyncReadExt;
        client.shutdown().await.unwrap();
        let mut received = Vec::new();
        client.read_to_end(&mut received).await.unwrap();
        received
    }

    /// Relay one connection whose dial ends as `dial` does, with an agent that
    /// serves `hello`, and check that the client got it from the agent.
    async fn assert_carried_by_the_agent(dial: impl Future<Output = io::Result<TcpStream>>) {
        let (detour, mut agent_rx) = detour_through_agent();
        let state = DialFailureState::new(DialPath::Direct);
        let (client, mut inbound) = tcp_pair().await;

        let ((), port, received) = tokio::join!(
            async {
                relay_direct(
                    &mut inbound,
                    CONTAINER_IP,
                    3000,
                    Some(&detour),
                    &state,
                    dial,
                )
                .await;
                drop(inbound);
            },
            serve_one_tunnel(&detour.ctx.tunnel_broker, &mut agent_rx, b"hello"),
            read_all(client),
        );

        assert_eq!(port, 3000);
        assert_eq!(received, b"hello");
        assert!(state.is_detoured());
        assert_eq!(
            state.health(),
            ForwardHealth::Unknown,
            "a tunnel cannot vouch for delivery, whatever the forward started as"
        );
        assert!(detour.addrs.lock().await.contains(CONTAINER_IP));
    }

    #[tokio::test]
    async fn a_connection_denied_a_route_goes_through_the_agent() {
        let denied = io::Error::from(io::ErrorKind::HostUnreachable);
        assert_carried_by_the_agent(std::future::ready(Err(denied))).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_dial_nobody_answers_goes_through_the_agent_within_its_bound() {
        let started = tokio::time::Instant::now();
        assert_carried_by_the_agent(std::future::pending()).await;
        assert_eq!(started.elapsed(), DIRECT_DIAL_TIMEOUT);
    }

    #[tokio::test]
    async fn a_detoured_address_is_not_dialled_again() {
        let (detour, mut agent_rx) = detour_through_agent();
        detour.addrs.lock().await.insert(CONTAINER_IP.to_string());
        let state = DialFailureState::new(DialPath::Direct);
        let (client, mut inbound) = tcp_pair().await;

        let ((), _, received) = tokio::join!(
            async {
                let dial = async { panic!("the address was dialled") };
                relay_direct(
                    &mut inbound,
                    CONTAINER_IP,
                    3000,
                    Some(&detour),
                    &state,
                    dial,
                )
                .await;
                drop(inbound);
            },
            serve_one_tunnel(&detour.ctx.tunnel_broker, &mut agent_rx, b"tunnel"),
            read_all(client),
        );

        assert_eq!(received, b"tunnel");
    }

    #[tokio::test]
    async fn a_detour_whose_agent_is_gone_is_failing_and_tried_directly_again() {
        let (detour, _) = detour_through_agent();
        detour.ctx.container_handles.lock().await.clear();
        detour.addrs.lock().await.insert(CONTAINER_IP.to_string());
        let state = DialFailureState::new(DialPath::Direct);
        state.delivered(DialPath::Tunnel);
        let (_client, mut inbound) = tcp_pair().await;

        let dial = std::future::pending();
        relay_direct(
            &mut inbound,
            CONTAINER_IP,
            3000,
            Some(&detour),
            &state,
            dial,
        )
        .await;

        assert_eq!(state.health(), ForwardHealth::Failing);
        assert!(!state.is_detoured(), "nothing is carrying this forward");
        assert!(detour.addrs.lock().await.is_empty());
    }

    #[tokio::test]
    async fn a_refused_connection_is_not_sent_to_the_agent() {
        let (detour, mut agent_rx) = detour_through_agent();
        let state = DialFailureState::new(DialPath::Direct);
        let (_client, mut inbound) = tcp_pair().await;

        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        let dial = std::future::ready(Err(refused));
        relay_direct(
            &mut inbound,
            CONTAINER_IP,
            3000,
            Some(&detour),
            &state,
            dial,
        )
        .await;

        assert!(
            agent_rx.try_recv().is_err(),
            "the address answered, so only the service is missing"
        );
        assert!(!state.is_detoured());
    }

    #[tokio::test(start_paused = true)]
    async fn a_tunnel_request_the_agent_never_takes_times_out() {
        let (detour, _agent_rx) = detour_through_agent();
        let handles = detour.ctx.container_handles.lock().await;
        let agent_tx = handles["c1"].agent_tx.clone().unwrap();
        drop(handles);
        while agent_tx.try_send(DaemonMessage::Ack { id: None }).is_ok() {}

        let opened = tokio::time::timeout(
            TUNNEL_TIMEOUT * 2,
            open_tunnel("c1", 3000, None, &detour.ctx),
        )
        .await
        .expect("a full queue must not outlast the tunnel deadline");

        assert_eq!(opened.err().unwrap().kind(), io::ErrorKind::TimedOut);
    }

    // -- report_dial_failure --

    #[test]
    fn health_starts_unknown_and_follows_the_last_outcome() {
        let state = DialFailureState::new(DialPath::Direct);
        assert_eq!(
            state.health(),
            ForwardHealth::Unknown,
            "a forward nothing has used yet has nothing to report"
        );

        let err = io::Error::from(io::ErrorKind::HostUnreachable);
        report_dial_failure(&state, DialPath::Direct, "192.168.97.3", 37479, &err);
        assert_eq!(state.health(), ForwardHealth::Failing);

        state.delivered(DialPath::Direct);
        assert_eq!(state.health(), ForwardHealth::Delivering);
    }

    #[test]
    fn a_service_that_is_not_running_is_not_a_failing_forward() {
        let state = DialFailureState::new(DialPath::Direct);
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        report_dial_failure(&state, DialPath::Direct, "192.168.97.3", 3000, &refused);

        assert_eq!(
            state.health(),
            ForwardHealth::Unknown,
            "the path carried the attempt; nothing was listening behind it"
        );
        assert!(!state.direct_path_is_broken());

        let unreachable = io::Error::from(io::ErrorKind::HostUnreachable);
        report_dial_failure(&state, DialPath::Direct, "192.168.97.3", 3000, &unreachable);
        assert_eq!(state.health(), ForwardHealth::Failing);
        assert!(state.direct_path_is_broken());
    }

    #[test]
    fn a_tunnel_failure_says_nothing_about_the_direct_path() {
        let state = DialFailureState::new(DialPath::Tunnel);
        let err = io::Error::from(io::ErrorKind::NotConnected);
        report_dial_failure(&state, DialPath::Tunnel, "c1", 5432, &err);

        assert_eq!(state.health(), ForwardHealth::Failing);
        assert!(
            !state.direct_path_is_broken(),
            "a tunnel that could not be established is a failure of something else"
        );
    }

    #[test]
    fn a_tunnel_never_claims_delivery_it_cannot_observe() {
        let state = DialFailureState::new(DialPath::Tunnel);
        assert_eq!(state.health(), ForwardHealth::Unknown);

        // Establishing the tunnel proves only that the tunnel carried the
        // connection; the agent dials the service itself and says nothing.
        state.delivered(DialPath::Tunnel);
        assert_eq!(state.health(), ForwardHealth::Unknown);

        let err = io::Error::from(io::ErrorKind::NotConnected);
        report_dial_failure(&state, DialPath::Tunnel, "c1", 5432, &err);
        assert_eq!(
            state.health(),
            ForwardHealth::Failing,
            "a tunnel failure is observable even though a tunnel success is not"
        );
    }

    #[test]
    fn a_broken_path_is_diagnosed_once() {
        let state = DialFailureState::new(DialPath::Direct);
        let err = io::Error::from(io::ErrorKind::HostUnreachable);

        report_dial_failure(&state, DialPath::Direct, "192.168.97.3", 37479, &err);
        assert!(state.diagnosed.load(Ordering::Relaxed));

        // Repeats stay latched, so the explanation is not re-emitted per connection.
        report_dial_failure(&state, DialPath::Direct, "192.168.97.3", 37479, &err);
        assert!(state.diagnosed.load(Ordering::Relaxed));
    }

    #[test]
    fn a_refused_connection_does_not_swallow_a_later_diagnosis() {
        let state = DialFailureState::new(DialPath::Direct);

        // The everyday case: the workspace's server has not bound yet.
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        report_dial_failure(&state, DialPath::Direct, "192.168.97.3", 37479, &refused);
        assert!(state.reported.load(Ordering::Relaxed));
        assert!(
            !state.diagnosed.load(Ordering::Relaxed),
            "a refusal says nothing about the path and must not latch the diagnosis"
        );

        // The path then breaks: the explanation must still be emitted.
        let unreachable = io::Error::from(io::ErrorKind::HostUnreachable);
        report_dial_failure(
            &state,
            DialPath::Direct,
            "192.168.97.3",
            37479,
            &unreachable,
        );
        assert!(state.diagnosed.load(Ordering::Relaxed));
    }

    #[test]
    fn a_success_re_arms_both_latches() {
        let state = DialFailureState::new(DialPath::Direct);
        let err = io::Error::from(io::ErrorKind::HostUnreachable);

        report_dial_failure(&state, DialPath::Direct, "192.168.97.3", 37479, &err);
        state.delivered(DialPath::Direct);

        assert!(!state.reported.load(Ordering::Relaxed));
        assert!(!state.diagnosed.load(Ordering::Relaxed));
    }

    #[test]
    fn each_path_diagnoses_its_own_failure_kinds() {
        // A timeout breaks either path.
        assert!(breaks_path(DialPath::Direct, io::ErrorKind::TimedOut));
        assert!(breaks_path(DialPath::Tunnel, io::ErrorKind::TimedOut));

        // A missing agent breaks the tunnel, and says nothing about a direct dial.
        assert!(breaks_path(DialPath::Tunnel, io::ErrorKind::NotConnected));
        assert!(!breaks_path(DialPath::Direct, io::ErrorKind::NotConnected));

        // An unroutable host breaks a direct dial; the tunnel never dials it.
        assert!(breaks_path(
            DialPath::Direct,
            io::ErrorKind::HostUnreachable
        ));
        assert!(!breaks_path(
            DialPath::Tunnel,
            io::ErrorKind::HostUnreachable
        ));

        // A refusal means the path worked and nothing was listening.
        assert!(!breaks_path(
            DialPath::Direct,
            io::ErrorKind::ConnectionRefused
        ));
        assert!(!breaks_path(
            DialPath::Tunnel,
            io::ErrorKind::ConnectionRefused
        ));
    }

    // -- run_proxy_coordinator --

    #[tokio::test]
    async fn coordinator_stop_unknown_port_is_harmless() {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let coordinator = tokio::spawn(run_proxy_coordinator(rx, None, new_health_table()));

        tx.send(ProxyCommand::Stop { host_port: 9999 })
            .await
            .unwrap();
        drop(tx);
        coordinator.await.unwrap();
    }

    #[tokio::test]
    async fn coordinator_start_and_stop_lifecycle() {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let coordinator = tokio::spawn(run_proxy_coordinator(rx, None, new_health_table()));

        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        tx.send(ProxyCommand::Start {
            host_port: 0,
            target: ProxyStartTarget::DirectIp {
                ip: "127.0.0.1".into(),
                port: 1,
                container_name: None,
            },
            result_tx: Some(result_tx),
        })
        .await
        .unwrap();

        result_rx.await.unwrap().unwrap();

        drop(tx);
        coordinator.await.unwrap();
    }
}
