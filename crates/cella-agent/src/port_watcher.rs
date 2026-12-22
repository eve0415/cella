//! Port watcher: polls /proc/net/tcp for new/closed listeners.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cella_port::detection::{DetectedListener, scan_listeners};
use cella_protocol::{AgentMessage, BindAddress, DaemonMessage, PortProtocol};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::port_proxy;
use crate::reconnecting_client::{self, ReconnectingClient};

/// Port mappings from daemon (`container_port` → `host_port`).
pub type PortMap = Arc<Mutex<HashMap<u16, u16>>>;

/// Path where port mappings are written as JSON for child processes.
const PORT_MAP_PATH: &str = "/tmp/cella-port-map";

/// Write the current port map to disk as JSON.
async fn write_port_map(port_map: &PortMap) {
    let map = port_map.lock().await;
    if map.is_empty() {
        let _ = tokio::fs::remove_file(PORT_MAP_PATH).await;
        return;
    }
    match serde_json::to_string(&*map) {
        Ok(json) => {
            if let Err(e) = tokio::fs::write(PORT_MAP_PATH, json).await {
                warn!("Failed to write port map: {e}");
            }
        }
        Err(e) => warn!("Failed to serialize port map: {e}"),
    }
}

/// Start reconnecting as soon as the daemon has gone away. Returns whether the
/// connection is up.
///
/// Until the agent is connected again the daemon cannot ask it for a tunnel,
/// and waiting for the next message to fail would leave every tunnelled forward
/// down for up to two health intervals.
async fn reconnect_if_lost(ctx: &PortWatcherCtx<'_>) -> bool {
    let lost = ctx.control.lock().await.is_disconnected();
    if lost {
        reconnecting_client::spawn_background_reconnect(
            ctx.control.clone(),
            ctx.reconnecting.clone(),
            ctx.state_writer.cloned(),
        );
    }
    !lost
}

/// Re-report all known listeners after a reconnect so the daemon has an accurate picture.
///
/// Each report is answered, and the answer has to be taken before the next one
/// goes out: unread answers fill the reader's channel, and a reader waiting on
/// a full channel no longer sees the daemon's tunnel requests.
async fn re_report_known_listeners(
    control: &Mutex<ReconnectingClient>,
    port_map: &PortMap,
    known: &HashMap<(u16, PortProtocol), DetectedListener>,
    proxy_ports: &HashMap<u16, u16>,
) {
    let mut ctrl = control.lock().await;
    if !ctrl.take_reconnected() {
        return;
    }
    info!(
        "Reconnected to daemon, re-reporting {} known listeners",
        known.len()
    );
    for listener in known.values() {
        let process = cella_port::detection::process_name_for_inode(listener.inode);
        let msg = AgentMessage::PortOpen {
            port: listener.port,
            protocol: listener.protocol,
            process,
            bind: listener.bind,
            proxy_port: proxy_ports.get(&listener.port).copied(),
        };
        match ctrl.request(&msg).await {
            Ok(answer) => {
                process_port_open_response(answer, listener.port, port_map).await;
            }
            Err(e) => {
                warn!("Failed to re-report port {}: {e}", listener.port);
                return;
            }
        }
    }
    drop(ctrl);
}

/// Start a localhost proxy for a listener bound to localhost only.
///
/// Returns the proxy port, or `None` if not needed. A listener whose report
/// failed is offered again, and keeps the proxy it already has.
async fn maybe_start_localhost_proxy(
    listener: &DetectedListener,
    proxy_handles: &mut HashMap<u16, tokio::task::JoinHandle<()>>,
    proxy_ports: &mut HashMap<u16, u16>,
) -> Option<u16> {
    let port = listener.port;
    if listener.bind != BindAddress::Localhost {
        return None;
    }
    if let Some(&relay) = proxy_ports.get(&port) {
        return Some(relay);
    }

    match port_proxy::proxy_localhost_to_all(port).await {
        Ok((pp, handle)) => {
            debug!("Agent proxy for port {port} on 0.0.0.0:{pp}");
            proxy_ports.insert(port, pp);
            proxy_handles.insert(port, handle);
            Some(pp)
        }
        Err(e) => {
            warn!("Localhost proxy for port {port} failed: {e}");
            None
        }
    }
}

/// Whether `port` is a relay this agent opened rather than a service to forward.
///
/// `proxy_localhost_to_all` binds `0.0.0.0`, so the next scan finds the relay
/// itself and would forward it a second time alongside the loopback service it
/// exists to serve. The service's own report already carries the relay port as
/// its target, so the relay never needs a forward of its own.
fn is_own_relay(port: u16, proxy_ports: &HashMap<u16, u16>) -> bool {
    proxy_ports.values().any(|&relay| relay == port)
}

/// Record a port mapping received from the daemon.
async fn record_port_mapping(port_map: &PortMap, container_port: u16, host_port: u16) {
    debug!("Port mapping: container:{container_port} -> host:{host_port}");
    port_map.lock().await.insert(container_port, host_port);
    write_port_map(port_map).await;
}

/// Process the daemon's response to a `PortOpen` message for `port`.
async fn process_port_open_response(
    response: DaemonMessage,
    port: u16,
    port_map: &PortMap,
) -> bool {
    match response {
        DaemonMessage::PortMapping {
            container_port,
            host_port,
        } => {
            record_port_mapping(port_map, container_port, host_port).await;
            true
        }
        DaemonMessage::Ack { .. } => {
            debug!("PortOpen acknowledged without host port mapping");
            // A mapping from before a daemon restart may be someone else's now.
            let stale = port_map.lock().await.remove(&port);
            if stale.is_some() {
                write_port_map(port_map).await;
            }
            true
        }
        _ => {
            debug!("Unexpected response to PortOpen (no mapping allocated)");
            false
        }
    }
}

/// Shared immutable context for port event handlers. Groups references so
/// the inner functions stay under the clippy argument limit.
struct PortWatcherCtx<'a> {
    control: &'a Arc<Mutex<ReconnectingClient>>,
    port_map: &'a PortMap,
    reconnecting: &'a Arc<std::sync::atomic::AtomicBool>,
    state_writer: Option<&'a crate::state::StateWriter>,
}

/// Send a `PortOpen` message to the daemon and process the port mapping response.
async fn send_port_open_and_record(
    listener: &DetectedListener,
    process: Option<String>,
    agent_proxy_port: Option<u16>,
    ctx: &PortWatcherCtx<'_>,
) -> bool {
    let msg = AgentMessage::PortOpen {
        port: listener.port,
        protocol: listener.protocol,
        process,
        bind: listener.bind,
        proxy_port: agent_proxy_port,
    };

    let answer = ctx.control.lock().await.request(&msg).await;
    let Ok(answer) = answer.inspect_err(|e| warn!("Failed to report port open: {e}")) else {
        reconnecting_client::spawn_background_reconnect(
            ctx.control.clone(),
            ctx.reconnecting.clone(),
            ctx.state_writer.cloned(),
        );
        return false;
    };
    process_port_open_response(answer, listener.port, ctx.port_map).await
}

/// Handle a single newly-detected listener: start proxy if needed, report to daemon,
/// and read the port mapping response.
///
/// Returns `true` if the listener was successfully reported and should be tracked.
async fn handle_new_listener(
    listener: &DetectedListener,
    ctx: &PortWatcherCtx<'_>,
    proxy_handles: &mut HashMap<u16, tokio::task::JoinHandle<()>>,
    proxy_ports: &mut HashMap<u16, u16>,
) -> bool {
    let process = cella_port::detection::process_name_for_inode(listener.inode);
    info!(
        "New listener detected: port {} ({:?}) process={:?}",
        listener.port, listener.bind, process
    );

    let agent_proxy_port = maybe_start_localhost_proxy(listener, proxy_handles, proxy_ports).await;

    send_port_open_and_record(listener, process, agent_proxy_port, ctx).await
}

/// Handle a single closed listener: report to daemon and clean up proxies.
///
/// Returns `false`, leaving everything in place, if the daemon could not be
/// told, so that the caller keeps tracking the listener and reports it again.
async fn handle_closed_listener(
    key: (u16, PortProtocol),
    ctx: &PortWatcherCtx<'_>,
    ports_detected: &AtomicUsize,
    proxy_handles: &mut HashMap<u16, tokio::task::JoinHandle<()>>,
    proxy_ports: &mut HashMap<u16, u16>,
) -> bool {
    info!("Listener closed: port {} ({:?})", key.0, key.1);

    let msg = AgentMessage::PortClosed {
        port: key.0,
        protocol: key.1,
    };
    let sent = ctx.control.lock().await.send(&msg).await;
    if let Err(e) = sent {
        warn!("Failed to report port closed: {e}");
        reconnecting_client::spawn_background_reconnect(
            ctx.control.clone(),
            ctx.reconnecting.clone(),
            ctx.state_writer.cloned(),
        );
        return false;
    }
    ports_detected.fetch_sub(1, Ordering::Relaxed);
    ctx.port_map.lock().await.remove(&key.0);
    write_port_map(ctx.port_map).await;

    if let Some(handle) = proxy_handles.remove(&key.0) {
        handle.abort();
    }
    proxy_ports.remove(&key.0);
    true
}

/// Collect keys from `known` that are no longer present in `current` listeners.
fn collect_closed_keys(
    known: &HashMap<(u16, PortProtocol), DetectedListener>,
    current: &std::collections::HashSet<DetectedListener>,
) -> Vec<(u16, PortProtocol)> {
    known
        .keys()
        .filter(|key| !current.iter().any(|l| (l.port, l.protocol) == **key))
        .copied()
        .collect()
}

/// Run the port watcher loop with control socket connection.
pub async fn run(
    poll_interval: Duration,
    control: Arc<Mutex<ReconnectingClient>>,
    ports_detected: Arc<AtomicUsize>,
    port_map: PortMap,
    reconnecting: Arc<std::sync::atomic::AtomicBool>,
    state_writer: Option<crate::state::StateWriter>,
) {
    let proc_path = Path::new("/proc");
    let mut known: HashMap<(u16, PortProtocol), DetectedListener> = HashMap::new();
    let mut proxy_handles: HashMap<u16, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut proxy_ports: HashMap<u16, u16> = HashMap::new();

    loop {
        tokio::time::sleep(poll_interval).await;

        let ctx = PortWatcherCtx {
            control: &control,
            port_map: &port_map,
            reconnecting: &reconnecting,
            state_writer: state_writer.as_ref(),
        };

        // What changes meanwhile is found by the first scan after reconnecting.
        if !reconnect_if_lost(&ctx).await {
            continue;
        }
        re_report_known_listeners(&control, &port_map, &known, &proxy_ports).await;

        let Ok(current) = scan_listeners(proc_path) else {
            warn!("Failed to scan /proc/net/tcp, retrying");
            continue;
        };

        // Detect new listeners
        for listener in &current {
            let key = (listener.port, listener.protocol);
            if known.contains_key(&key) {
                continue;
            }
            if is_own_relay(listener.port, &proxy_ports) {
                continue;
            }

            let send_ok =
                handle_new_listener(listener, &ctx, &mut proxy_handles, &mut proxy_ports).await;

            if send_ok {
                ports_detected.fetch_add(1, Ordering::Relaxed);
                known.insert(key, listener.clone());
            }
        }

        // Detect closed listeners
        let closed_keys = collect_closed_keys(&known, &current);

        for key in closed_keys {
            let reported = handle_closed_listener(
                key,
                &ctx,
                &ports_detected,
                &mut proxy_handles,
                &mut proxy_ports,
            )
            .await;
            if reported {
                known.remove(&key);
            }
        }
    }
}

/// Run in standalone mode without control socket (just localhost proxying).
pub async fn run_standalone(poll_interval: Duration) {
    let proc_path = Path::new("/proc");
    let mut known: HashMap<(u16, PortProtocol), DetectedListener> = HashMap::new();
    let mut proxy_handles: HashMap<u16, tokio::task::JoinHandle<()>> = HashMap::new();

    loop {
        tokio::time::sleep(poll_interval).await;

        let Ok(current) = scan_listeners(proc_path) else {
            continue;
        };

        for listener in &current {
            let key = (listener.port, listener.protocol);
            if known.contains_key(&key) {
                continue;
            }

            if listener.bind == BindAddress::Localhost
                && !proxy_handles.contains_key(&listener.port)
            {
                let port = listener.port;
                match port_proxy::proxy_localhost_to_all(port).await {
                    Ok((pp, handle)) => {
                        info!("Standalone: proxying 0.0.0.0:{pp} -> localhost:{port}");
                        proxy_handles.insert(port, handle);
                    }
                    Err(e) => {
                        warn!("Standalone proxy for port {port} failed: {e}");
                    }
                }
            }

            known.insert(key, listener.clone());
        }

        // Clean up closed
        let closed = collect_closed_keys(&known, &current);

        for key in closed {
            known.remove(&key);
            if let Some(handle) = proxy_handles.remove(&key.0) {
                handle.abort();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use cella_protocol::BindAddress;
    use std::collections::HashSet;

    fn make_listener(port: u16, protocol: PortProtocol) -> DetectedListener {
        DetectedListener {
            port,
            protocol,
            bind: BindAddress::All,
            inode: u64::from(port),
        }
    }

    /// The daemon's end of one agent connection, past the handshake.
    async fn accept_agent(
        daemon: &tokio::net::TcpListener,
    ) -> tokio::io::BufReader<tokio::net::TcpStream> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (stream, _) = daemon.accept().await.unwrap();
        let mut stream = tokio::io::BufReader::new(stream);
        stream.read_line(&mut String::new()).await.unwrap();
        let hello = cella_protocol::DaemonHello {
            protocol_version: cella_protocol::PROTOCOL_VERSION,
            daemon_version: "test".to_string(),
            error: None,
            workspace_path: None,
            parent_repo: None,
            is_worktree: false,
        };
        let line = format!("{}\n", serde_json::to_string(&hello).unwrap());
        stream.write_all(line.as_bytes()).await.unwrap();
        stream
    }

    #[tokio::test]
    async fn re_reporting_many_listeners_leaves_tunnel_requests_answered() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        const LISTENERS: u16 = 100;
        const WAIT: Duration = Duration::from_secs(10);

        let daemon = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = daemon.local_addr().unwrap().to_string();
        let (mut client, first) = tokio::join!(
            ReconnectingClient::connect_with_retry(&addr, "c1", "token", None),
            accept_agent(&daemon),
        );
        drop(first);
        let (second, mut daemon_side) = tokio::join!(
            crate::control::ControlClient::connect(&addr, "c1", "token", false),
            accept_agent(&daemon),
        );
        let (connection, hello) = second.unwrap();
        client
            .install_connection(connection, hello, addr, "token".to_string())
            .await;
        let control = Mutex::new(client);
        let known = (0..LISTENERS)
            .map(|i| make_listener(10_000 + i, PortProtocol::Tcp))
            .map(|l| ((l.port, l.protocol), l))
            .collect();
        let port_map: PortMap = Arc::default();
        let no_relays = HashMap::new();

        let ask_for_tunnel = async {
            let send = async |stream: &mut tokio::io::BufReader<_>, msg: &DaemonMessage| {
                let line = format!("{}\n", serde_json::to_string(msg).unwrap());
                stream.write_all(line.as_bytes()).await.unwrap();
            };
            for _ in 0..LISTENERS {
                daemon_side.read_line(&mut String::new()).await.unwrap();
                send(&mut daemon_side, &DaemonMessage::Ack { id: None }).await;
            }
            let request = DaemonMessage::TunnelRequest {
                connection_id: 7,
                target_port: 10_000,
                target_host: None,
            };
            send(&mut daemon_side, &request).await;
        };
        let tunnel = tokio::time::timeout(WAIT, async {
            tokio::join!(
                re_report_known_listeners(&control, &port_map, &known, &no_relays),
                ask_for_tunnel,
            );
            daemon.accept().await
        })
        .await;
        assert!(tunnel.is_ok(), "the agent never answered a tunnel request");
    }

    #[tokio::test]
    async fn a_listener_reported_again_keeps_its_relay() {
        let service = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut listener = make_listener(service.local_addr().unwrap().port(), PortProtocol::Tcp);
        listener.bind = BindAddress::Localhost;
        let (mut handles, mut relays) = (HashMap::new(), HashMap::new());

        let first = maybe_start_localhost_proxy(&listener, &mut handles, &mut relays).await;
        let again = maybe_start_localhost_proxy(&listener, &mut handles, &mut relays).await;

        assert!(first.is_some());
        assert_eq!(again, first, "the daemon can only reach it by its relay");
    }

    #[tokio::test(start_paused = true)]
    async fn a_port_report_the_daemon_never_answers_drops_the_connection() {
        let daemon = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = daemon.local_addr().unwrap().to_string();
        let (mut client, _daemon_side) = tokio::join!(
            ReconnectingClient::connect_with_retry(&addr, "c1", "token", None),
            accept_agent(&daemon),
        );
        let report = AgentMessage::PortOpen {
            port: 3000,
            protocol: PortProtocol::Tcp,
            process: None,
            bind: BindAddress::All,
            proxy_port: None,
        };

        let answer = tokio::time::timeout(
            crate::control::DAEMON_REPLY_TIMEOUT * 2,
            client.request(&report),
        )
        .await
        .expect("the wait must end by itself, because it holds the control lock");

        assert!(answer.is_err());
        assert!(
            client.is_disconnected(),
            "a late answer must not reach the next request"
        );
    }

    #[tokio::test]
    async fn a_closed_daemon_connection_starts_a_reconnect() {
        let daemon = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = daemon.local_addr().unwrap().to_string();
        let (client, daemon_side) = tokio::join!(
            ReconnectingClient::connect_with_retry(&addr, "c1", "token", None),
            accept_agent(&daemon),
        );
        let control = Arc::new(Mutex::new(client));
        let reconnecting = Arc::default();
        let port_map = PortMap::default();
        let ctx = PortWatcherCtx {
            control: &control,
            port_map: &port_map,
            reconnecting: &reconnecting,
            state_writer: None,
        };

        assert!(reconnect_if_lost(&ctx).await);
        assert!(!reconnecting.load(Ordering::SeqCst), "nothing was lost yet");

        drop(daemon_side);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !reconnecting.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
                reconnect_if_lost(&ctx).await;
            }
        })
        .await
        .expect("a connection the daemon closed must be replaced without waiting for a send");
    }

    #[test]
    fn collect_closed_keys_empty_known() {
        let known = HashMap::new();
        let current = HashSet::new();
        let closed = collect_closed_keys(&known, &current);
        assert!(closed.is_empty());
    }

    #[test]
    fn collect_closed_keys_nothing_closed() {
        let l1 = make_listener(8080, PortProtocol::Tcp);
        let l2 = make_listener(3000, PortProtocol::Tcp);
        let mut known = HashMap::new();
        known.insert((l1.port, l1.protocol), l1.clone());
        known.insert((l2.port, l2.protocol), l2.clone());

        let mut current = HashSet::new();
        current.insert(l1);
        current.insert(l2);

        let closed = collect_closed_keys(&known, &current);
        assert!(closed.is_empty());
    }

    #[test]
    fn collect_closed_keys_one_closed() {
        let l1 = make_listener(8080, PortProtocol::Tcp);
        let l2 = make_listener(3000, PortProtocol::Tcp);
        let mut known = HashMap::new();
        known.insert((l1.port, l1.protocol), l1.clone());
        known.insert((l2.port, l2.protocol), l2);

        // Only l1 remains in current.
        let mut current = HashSet::new();
        current.insert(l1);

        let closed = collect_closed_keys(&known, &current);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0], (3000, PortProtocol::Tcp));
    }

    #[test]
    fn collect_closed_keys_all_closed() {
        let l1 = make_listener(8080, PortProtocol::Tcp);
        let l2 = make_listener(9090, PortProtocol::Tcp);
        let mut known = HashMap::new();
        known.insert((l1.port, l1.protocol), l1);
        known.insert((l2.port, l2.protocol), l2);

        let current = HashSet::new();
        let closed = collect_closed_keys(&known, &current);
        assert_eq!(closed.len(), 2);
        assert!(closed.contains(&(8080, PortProtocol::Tcp)));
        assert!(closed.contains(&(9090, PortProtocol::Tcp)));
    }

    #[test]
    fn collect_closed_keys_different_protocols() {
        let tcp = make_listener(8080, PortProtocol::Tcp);
        let udp = DetectedListener {
            port: 8080,
            protocol: PortProtocol::Udp,
            bind: BindAddress::All,
            inode: 8081,
        };
        let mut known = HashMap::new();
        known.insert((tcp.port, tcp.protocol), tcp.clone());
        known.insert((udp.port, udp.protocol), udp);

        // Only TCP remains, UDP should be closed.
        let mut current = HashSet::new();
        current.insert(tcp);

        let closed = collect_closed_keys(&known, &current);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0], (8080, PortProtocol::Udp));
    }

    #[tokio::test]
    async fn process_port_open_response_ack_is_success_and_clears_the_mapping() {
        let port_map = Arc::new(Mutex::new(HashMap::from([(8080, 8081)])));

        let handled =
            process_port_open_response(DaemonMessage::Ack { id: None }, 8080, &port_map).await;

        assert!(handled, "Ack means the daemon handled the port report");
        assert!(
            port_map.lock().await.is_empty(),
            "a mapping from before the Ack must not outlive it"
        );
    }

    #[tokio::test]
    async fn process_port_open_response_unrelated_message_is_not_success() {
        let port_map = Arc::new(Mutex::new(HashMap::new()));

        let handled = process_port_open_response(
            DaemonMessage::Config {
                poll_interval_ms: 1000,
                proxy_localhost: true,
            },
            8080,
            &port_map,
        )
        .await;

        assert!(
            !handled,
            "unrelated daemon messages should not mark the listener as reported"
        );
    }

    /// The relay is forwarded once, as the service's target, never on its own.
    #[test]
    fn an_agent_relay_is_not_a_service() {
        let mut proxy_ports = HashMap::new();
        // A loopback service on 5173 relayed through an OS-assigned 41869.
        proxy_ports.insert(5173u16, 41869u16);

        assert!(
            is_own_relay(41869, &proxy_ports),
            "the relay this agent opened must not be forwarded a second time"
        );
        assert!(
            !is_own_relay(5173, &proxy_ports),
            "the service the relay serves is still a service"
        );
        assert!(!is_own_relay(8787, &proxy_ports));
    }

    #[test]
    fn nothing_is_a_relay_before_one_is_started() {
        assert!(!is_own_relay(41869, &HashMap::new()));
    }
}
