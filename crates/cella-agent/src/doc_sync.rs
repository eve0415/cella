//! In-container side of Claude Code document sync.
//!
//! Three documents ride the same machinery: `~/.claude.json` and the two plugin
//! manifests (`installed_plugins.json`, `known_marketplaces.json`), each with a
//! watcher/writer pair sharing one content hash for loop suppression.
//!
//! - **watcher** (container → daemon): on a debounced change, reads the file,
//!   converts it to canonical (host-shaped, and normalized for
//!   `installed_plugins`), diffs it against this container's persisted baseline,
//!   and sends only the resulting [`AgentMessage::ConfigDocPatch`].
//! - **writer** (daemon → container): converts inbound canonical back to this
//!   container's on-disk form and applies it via an atomic `0o600` write.
//!
//! Sending a *patch* rather than the document is what stops a container holding
//! a create-time snapshot from reverting a peer's change: a key it never touched
//! is absent from the patch. The baseline lives in the container
//! ([`BASELINE_DIR`]) rather than in the daemon, so it shares a lifecycle with
//! the manifest the container was seeded with and survives a daemon restart.
//!
//! Agents never write the host mount. The daemon is the sole writer of the host
//! files; with no daemon connection an agent buffers and re-announces on
//! reconnect.
//!
//! The shared `last_hash` records what each half last wrote or sent: the writer
//! updates it after a successful write, the watcher only after a successful send
//! (so a failed send isn't mistaken for already-synced). A matching hash marks
//! the agent's own write and is dropped, preventing a loop.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cella_env::claude_code::{PathMap, to_canonical, to_local};
use cella_port::CellaPortError;
use cella_protocol::{AgentMessage, SyncDoc};
use tokio::sync::{Mutex, mpsc};
use tracing::{debug, warn};

use crate::reconnecting_client::ReconnectingClient;

mod user_file;

use user_file::{Lookup, Ownership, UserFile};

/// Debounce for coalescing rapid editor writes.
///
/// Shared by all three documents. The plugin manifests previously used 5s to
/// limit whole-file pushes to the host; with patches there is nothing to limit —
/// an unchanged document yields an empty patch that is never sent, and the
/// content hash absorbs the agent's own writes — so one short interval keeps
/// propagation prompt for every document.
const DEBOUNCE: Duration = Duration::from_millis(300);

/// Where each document's last successfully-synced baseline is persisted.
///
/// Container-local: it must share a lifecycle with the seeded manifest, so that
/// a container recreated from the host starts with a baseline matching what was
/// seeded. `/tmp/.cella/` is not on the shared `/cella` volume and not a
/// cella-declared tmpfs (see `state.rs` for the same reasoning).
const BASELINE_DIR: &str = "/tmp/.cella/doc-sync";

/// Canonical content pushed by the daemon, tagged with the document it belongs
/// to. Carried on one channel from the control reader to the writer task.
pub type ApplyMessage = (SyncDoc, u64, String);

/// One document's watcher/writer state.
pub struct DocState {
    doc: SyncDoc,
    /// The container-side file this agent reads and writes.
    file: UserFile,
    /// Container↔host path translation, `None` for `~/.claude.json` (whose codec
    /// is the identity) and for documents with no resolvable mapping.
    map: Option<PathMap>,
    /// Where [`Self::baseline`] is persisted across agent restarts.
    baseline_path: PathBuf,
    /// Last canonical content this container is known to have contributed or
    /// received. Patches are derived against it.
    baseline: Mutex<serde_json::Value>,
    /// Hash of the raw bytes last written to / read from the container file.
    last_hash: Mutex<String>,
    /// Whether this container's whole document has been announced on the
    /// current connection.
    ///
    /// The announce is skipped when the file cannot be read at that moment, and
    /// the daemon is then left with no copy of this document at all — a delta
    /// against a baseline it may not hold is not something it can seed from. So
    /// the next forwarded edit carries the whole document again instead of only
    /// the patch. Cleared at every (re)connect.
    announced: AtomicBool,
    /// Highest canonical revision applied for this document.
    ///
    /// The daemon serializes its transactions but fans out after releasing the
    /// document lock, so a newer push can overtake an older one; applying the
    /// older one last would record stale content as the baseline and hash, with
    /// nothing to repair it. Reset on every (re)connect, because revisions
    /// restart with the daemon.
    last_rev: Mutex<u64>,
}

impl DocState {
    /// Build a document's state, seeding the baseline from disk.
    ///
    /// An absent persisted baseline falls back to the file's *current* content.
    /// That is deliberately conservative: `diff_merge_patch` only emits `null`
    /// for a key present in the base, so a narrower baseline can never fabricate
    /// a deletion. The worst case of a lost baseline is a local edit that fails
    /// to propagate — never a peer's state being reverted.
    fn new(doc: SyncDoc, file: UserFile, map: Option<PathMap>, baseline_dir: &Path) -> Self {
        let baseline_path = baseline_dir.join(format!("{}.json", doc.as_str()));
        let baseline = load_baseline(&baseline_path)
            .or_else(|| read_canonical(doc, &file, map.as_ref()))
            .unwrap_or_else(|| serde_json::json!({}));
        Self {
            doc,
            baseline_path,
            baseline: Mutex::new(baseline),
            last_hash: Mutex::new(initial_hash(&file)),
            announced: AtomicBool::new(false),
            last_rev: Mutex::new(0),
            file,
            map,
        }
    }

    /// Record `canonical` as the new baseline, persisting it best-effort.
    async fn set_baseline(&self, canonical: serde_json::Value) {
        if let Some(parent) = self.baseline_path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            warn!("doc sync: cannot create {}: {e}", parent.display());
        }
        let bytes = serde_json::to_vec(&canonical).unwrap_or_else(|_| b"{}".to_vec());
        if let Err(e) = cella_filesync::atomic_write(&self.baseline_path, &bytes, 0o600) {
            warn!(
                "doc sync: cannot persist baseline {}: {e}",
                self.baseline_path.display()
            );
        }
        *self.baseline.lock().await = canonical;
    }
}

/// Read a persisted baseline, or `None` when absent or unparseable.
fn load_baseline(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Read a container file straight into canonical form.
fn read_canonical(
    doc: SyncDoc,
    file: &UserFile,
    map: Option<&PathMap>,
) -> Option<serde_json::Value> {
    to_canonical(doc, &read_text(file)?, map)
}

/// Hash of the file's current content, or empty if it doesn't exist yet.
fn initial_hash(file: &UserFile) -> String {
    contents(file, file.read()).map_or_default(|b| cella_filesync::sha256_hex(&b))
}

/// The bytes a read of `file` found. A refused read is warned about and, like
/// a missing file, yields no document.
fn contents(file: &UserFile, lookup: Lookup) -> Option<Vec<u8>> {
    match lookup {
        Lookup::Found(contents) => Some(contents),
        Lookup::Absent => None,
        Lookup::Refused(e) => {
            warn!("doc sync: not reading {}: {e}", file.path().display());
            None
        }
    }
}

/// The UTF-8 text of `file`, read as [`contents`] does.
fn read_text(file: &UserFile) -> Option<String> {
    String::from_utf8(contents(file, file.read())?).ok()
}

/// [`read_text`] on a blocking thread.
async fn read_text_async(file: &UserFile) -> Option<String> {
    String::from_utf8(contents(file, file.read_async().await)?).ok()
}

/// Whether this agent participates in Claude Code config sync, per the
/// `CELLA_SYNC_CLAUDE_CONFIG` env var set by the orchestrator at create time.
pub fn sync_enabled() -> bool {
    std::env::var("CELLA_SYNC_CLAUDE_CONFIG").as_deref() == Ok("1")
}

/// Read an env var, treating an empty value as unset.
fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// The exact `~/.claude.json` path to sync (reads process env).
fn config_path() -> Option<PathBuf> {
    resolve_config_path(env_value("CELLA_CLAUDE_JSON_PATH"), env_value("HOME"))
}

/// Resolve the path to sync from the pinned env var and `$HOME`.
///
/// Prefers `pinned` (`CELLA_CLAUDE_JSON_PATH`, set by the orchestrator to the
/// remote user's home) so the agent and the seed agree even when the agent
/// daemon runs as a different user than `remote_user`. Falls back to
/// `$HOME/.claude.json`. Empty strings are treated as unset.
fn resolve_config_path(pinned: Option<String>, home: Option<String>) -> Option<PathBuf> {
    if let Some(p) = pinned.filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    home.filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".claude.json"))
}

/// Build the container↔host [`PathMap`] from the values pinned at create time,
/// naming whichever required one is missing.
///
/// There is deliberately no `$HOME` fallback: for the root-owned agent daemon it
/// resolves to `/root/.claude/plugins`, which is precisely the path that made
/// this sync a silent no-op for four months. The workspace pair is optional — a
/// container whose workspace is not bind-mounted from the host simply gets no
/// `projectPath` translation.
fn resolve_path_map(
    plugins_dir: Option<String>,
    host_home: Option<String>,
    container_workspace: Option<String>,
    host_workspace: Option<String>,
) -> Result<PathMap, &'static str> {
    let plugins_dir = PathBuf::from(plugins_dir.ok_or("CELLA_PLUGINS_DIR")?);
    let host_home = host_home.ok_or("CELLA_HOST_HOME")?;
    let container_claude = plugins_dir
        .parent()
        .ok_or("CELLA_PLUGINS_DIR")?
        .to_string_lossy()
        .into_owned();
    Ok(PathMap {
        claude: (container_claude, format!("{host_home}/.claude")),
        workspace: container_workspace.zip(host_workspace),
    })
}

/// Every document this agent syncs, built once from the process environment.
///
/// Process-global so the watcher/writer tasks and the reconnect re-announce all
/// share one baseline per document rather than racing on the persisted copy.
fn states() -> &'static Vec<Arc<DocState>> {
    static STATES: OnceLock<Vec<Arc<DocState>>> = OnceLock::new();
    STATES.get_or_init(|| build_states(Path::new(BASELINE_DIR)))
}

/// Assemble the per-document states, skipping any whose paths don't resolve.
fn build_states(baseline_dir: &Path) -> Vec<Arc<DocState>> {
    if !sync_enabled() {
        return Vec::new();
    }
    let mut out = Vec::new();
    match config_path().map(|path| UserFile::in_parent(&path).ok_or(path)) {
        Some(Ok(file)) => out.push(Arc::new(DocState::new(
            SyncDoc::ClaudeJson,
            file,
            None,
            baseline_dir,
        ))),
        Some(Err(path)) => warn!("doc sync: {} is not a file path", path.display()),
        None => warn!("doc sync: cannot resolve ~/.claude.json path ($HOME unset)"),
    }
    out.extend(plugin_states(baseline_dir));
    out
}

/// The two plugin manifest states, or none when plugin forwarding is off.
fn plugin_states(baseline_dir: &Path) -> Vec<Arc<DocState>> {
    let plugins_dir = env_value("CELLA_PLUGINS_DIR");
    let host_home = env_value("CELLA_HOST_HOME");
    if plugins_dir.is_none() && host_home.is_none() {
        debug!("doc sync: plugin manifests not configured, skipping");
        return Vec::new();
    }
    let dir = plugins_dir.clone().map(PathBuf::from);
    match resolve_path_map(
        plugins_dir,
        host_home,
        env_value("CELLA_CONTAINER_WORKSPACE"),
        env_value("CELLA_HOST_WORKSPACE"),
    ) {
        // `dir` is `Some` whenever `resolve_path_map` succeeded — it is built from
        // the same `CELLA_PLUGINS_DIR` that call requires.
        Ok(map) => dir.map_or_else(Vec::new, |dir| {
            [SyncDoc::InstalledPlugins, SyncDoc::KnownMarketplaces]
                .into_iter()
                .filter_map(|doc| {
                    let Some(file) = plugin_manifest(&dir, doc) else {
                        warn!(
                            "doc sync: {} is not a `<home>/.claude/plugins` path",
                            dir.display()
                        );
                        return None;
                    };
                    Some(Arc::new(DocState::new(
                        doc,
                        file,
                        Some(map.clone()),
                        baseline_dir,
                    )))
                })
                .collect()
        }),
        Err(missing) => {
            warn!(
                "doc sync: {missing} is unset; not falling back to $HOME because the agent daemon \
                 runs as root while the manifests live under the remote user's home"
            );
            Vec::new()
        }
    }
}

/// `doc`'s manifest in `plugins_dir` (`<home>/.claude/plugins`), anchored at
/// the home two levels up, as `~/.claude.json` is.
fn plugin_manifest(plugins_dir: &Path, doc: SyncDoc) -> Option<UserFile> {
    let home = plugins_dir.parent()?.parent()?;
    UserFile::new(
        home,
        plugins_dir.strip_prefix(home).ok()?.join(doc.file_name()),
    )
}

/// What to re-announce to the daemon on every (re)connect: this container's
/// whole document, then the patch against its baseline, per document.
///
/// Sent *before* the connection reader starts, so the read happens before any
/// inbound push can clobber local edits. An empty patch is still sent: with no
/// per-container document the daemon cannot tell whether this container is up to
/// date, and its reply carrying canonical is the only way a container that
/// changed nothing while disconnected learns what it missed.
///
/// The snapshot is what a daemon that came up without a readable host file
/// seeds from. The baseline below outlives the daemon, so against such a daemon
/// the patch is a delta against state it does not have — a fragment it must not
/// push, since an agent applies a push wholesale. A daemon that did read the
/// host file ignores the snapshot and uses the patch, which is what keeps a
/// reconnecting container from re-asserting a stale document over a peer.
pub async fn reannounce_messages() -> Vec<AgentMessage> {
    let mut out = Vec::new();
    for st in states() {
        // Revisions restart with the daemon, so a reconnect may be talking to a
        // fresh one whose numbering is lower than what we last applied.
        *st.last_rev.lock().await = 0;
        // Likewise, a fresh daemon has never been told what this container
        // holds. Set again below only if the document could actually be read.
        st.announced.store(false, Ordering::Relaxed);
        // Clone the baseline and drop the guard before the await: a temporary
        // guard in argument position lives to the end of the `let` statement,
        // so passing `&*lock().await` inline would hold the mutex across
        // `derive_patch`'s own file read.
        let baseline = st.baseline.lock().await.clone();
        // An unreadable or mid-write document is *skipped*, not announced as an
        // empty patch. An empty patch draws an unconditional canonical reply,
        // and the same failed read would leave `pending_local_patch` empty too —
        // so the push would overwrite the local content instead of preserving
        // it. Nothing is lost by waiting: the next watcher event re-derives it.
        let Some(canonical) = current_canonical(st.doc, &st.file, st.map.as_ref()).await else {
            debug!(
                "doc sync: {:?} unreadable at (re)connect; not announcing it",
                st.doc
            );
            continue;
        };
        out.extend(announce(st.doc, &canonical, &baseline));
        st.announced.store(true, Ordering::Relaxed);
    }
    out
}

/// The pair that announces one document: the whole thing, then the patch.
///
/// In that order, so that a hub with no state of its own has been seeded by the
/// time the patch it cannot interpret arrives.
fn announce(
    doc: SyncDoc,
    canonical: &serde_json::Value,
    baseline: &serde_json::Value,
) -> [AgentMessage; 2] {
    [
        AgentMessage::ConfigDocSnapshot {
            doc,
            content: canonical.to_string(),
        },
        AgentMessage::ConfigDocPatch {
            doc,
            patch: cella_env::claude_code::diff_documents(doc, baseline, canonical).to_string(),
        },
    ]
}

/// Read `file` and derive the merge patch taking `baseline` to its current
/// content, in canonical form. `None` when the file is unreadable or not JSON —
/// the caller must not treat that as an empty document.
async fn derive_patch(
    doc: SyncDoc,
    file: &UserFile,
    baseline: &serde_json::Value,
    map: Option<&PathMap>,
) -> Option<serde_json::Value> {
    let canonical = current_canonical(doc, file, map).await?;
    Some(cella_env::claude_code::diff_documents(
        doc, baseline, &canonical,
    ))
}

/// This container's document as it stands, in canonical form. `None` when the
/// file is unreadable or not JSON — never an empty document.
async fn current_canonical(
    doc: SyncDoc,
    file: &UserFile,
    map: Option<&PathMap>,
) -> Option<serde_json::Value> {
    to_canonical(doc, &read_text_async(file).await?, map)
}

/// Spawn a watcher per document plus the shared writer task. `apply_rx` receives
/// canonical content pushed by the daemon (via the control reader).
pub fn spawn(control: &Arc<Mutex<ReconnectingClient>>, apply_rx: mpsc::Receiver<ApplyMessage>) {
    let all = states();
    if all.is_empty() {
        warn!("doc sync: no documents resolved; sync disabled");
        return;
    }
    tokio::spawn(run_writer(apply_rx));
    for st in all {
        tokio::spawn(run_watcher(Arc::clone(st), control.clone()));
    }
}

/// Apply daemon-pushed canonical documents to their container files.
async fn run_writer(mut apply_rx: mpsc::Receiver<ApplyMessage>) {
    while let Some((doc, rev, content)) = apply_rx.recv().await {
        let Some(st) = states().iter().find(|s| s.doc == doc) else {
            debug!("doc sync: dropping {doc:?} push, no state for it");
            continue;
        };
        {
            let mut last = st.last_rev.lock().await;
            if rev < *last {
                debug!("doc sync: dropping {doc:?} rev {rev}, already applied {last}");
                continue;
            }
            *last = rev;
        }
        apply_canonical(st, &content).await;
    }
}

/// Write one inbound canonical document, converted to this container's form.
///
/// A local edit made inside the watcher's debounce window has not been sent yet,
/// and a plain overwrite would destroy it *and* hide it: the write advances
/// `last_hash`, so the coalesced watcher event is then dropped as the agent's
/// own write. The pending local patch is therefore folded on top of the inbound
/// document before writing.
///
/// When something was folded in, `last_hash` is deliberately left stale so the
/// watcher still fires on the write and forwards that patch, and the baseline is
/// set to the *daemon's* view rather than the merged result — the difference
/// between them is exactly what still needs sending.
async fn apply_canonical(st: &DocState, content: &str) {
    let Ok(incoming) = serde_json::from_str::<serde_json::Value>(content) else {
        warn!(
            "doc sync: daemon sent invalid JSON for {:?}; skipping",
            st.doc
        );
        return;
    };
    let pending = pending_local_patch(st).await;
    let has_pending = !pending.as_object().is_some_and(serde_json::Map::is_empty);
    let patched;
    let effective = if has_pending {
        let mut merged = incoming.clone();
        cella_env::claude_code::merge_patch_in_place(&mut merged, &pending);
        patched = merged;
        &patched
    } else {
        &incoming
    };

    let local = to_local(st.doc, effective, st.map.as_ref());
    let hash = cella_filesync::sha256_hex(local.as_bytes());
    if *st.last_hash.lock().await == hash {
        // Already have this content — but still record the baseline, so a later
        // local edit is diffed against what the daemon believes we hold.
        st.set_baseline(incoming).await;
        return;
    }
    let path = st.file.path();
    match st.file.write(local.as_bytes(), 0o600) {
        Ok(ownership) => {
            if let Ownership::Failed(e) = ownership {
                warn!(
                    "doc sync: cannot hand {} to its directory's owner: {e}",
                    path.display()
                );
            }
            if has_pending {
                debug!(
                    "doc sync: kept a pending local {:?} edit across a daemon push",
                    st.doc
                );
            } else {
                // Record the hash only after a successful write so a transient
                // failure doesn't suppress the retry of identical content.
                *st.last_hash.lock().await = hash;
            }
            st.set_baseline(incoming).await;
            debug!(
                "doc sync: applied daemon {:?} to {}",
                st.doc,
                path.display()
            );
        }
        Err(e) => warn!("doc sync: failed to write {}: {e}", path.display()),
    }
}

/// The patch this container has made locally but not yet had acknowledged.
///
/// An empty object when the file matches the baseline, is unreadable, or is not
/// valid JSON — in every one of those cases there is nothing safe to preserve.
async fn pending_local_patch(st: &DocState) -> serde_json::Value {
    let baseline = st.baseline.lock().await.clone();
    derive_patch(st.doc, &st.file, &baseline, st.map.as_ref())
        .await
        .unwrap_or_else(|| serde_json::json!({}))
}

/// Watch one container file and forward its edits to the daemon.
async fn run_watcher(st: Arc<DocState>, control: Arc<Mutex<ReconnectingClient>>) {
    let path = st.file.path();
    let mut handle = match cella_filesync::watch_file(path, DEBOUNCE) {
        Ok(h) => h,
        Err(e) => {
            warn!("doc sync: cannot watch {}: {e}", path.display());
            return;
        }
    };
    debug!("doc sync: watching {}", path.display());

    let control = &control;
    while handle.changes.recv().await.is_some() {
        // One lock for the whole announcement: a snapshot and the patch that
        // follows it must not be split by another document's send.
        forward_change(&st, |msgs| async move {
            let mut client = control.lock().await;
            let mut sent = Ok(());
            for msg in &msgs {
                sent = client.send(msg).await;
                if sent.is_err() {
                    break;
                }
            }
            drop(client);
            sent
        })
        .await;
    }
}

/// Forward a container-side edit to the daemon as a merge patch, advancing
/// `last_hash` only on a successful send.
///
/// Recording it *after* a successful send (not before) is the fix for a silent
/// data-loss bug: if the daemon is unreachable, a failed send leaves it
/// unchanged so the edit is re-sent on the next watcher event or on reconnect,
/// instead of being marked already-synced and later clobbered by a stale daemon
/// push. Content whose hash already matches `last_hash` is the agent's own
/// (daemon-applied) write and is skipped without sending.
///
/// The baseline deliberately does **not** advance here. A successful `send`
/// only means the bytes reached the socket, not that the daemon applied them —
/// so the baseline advances in [`apply_canonical`], when the daemon's canonical
/// reply comes back. That reply is unconditional, which makes it a de facto
/// acknowledgment: if the daemon dies in the window, the baseline stays put and
/// the reconnect re-announce re-derives the same patch.
async fn forward_change<F, Fut>(st: &DocState, send: F)
where
    F: FnOnce(Vec<AgentMessage>) -> Fut,
    Fut: Future<Output = Result<(), CellaPortError>>,
{
    // Snapshot the baseline *before* reading the file. Taken afterwards, a peer
    // push landing in between advances the baseline to include the peer's keys
    // while `raw` still predates them — and diffing a newer baseline against an
    // older document fabricates a tombstone for every one of those keys, which
    // the daemon would then apply as a deletion. Captured first, the file is
    // always at or after the baseline, so the diff can only add.
    let baseline = st.baseline.lock().await.clone();
    let Some(raw) = read_text_async(&st.file).await else {
        return; // mid-rename, transiently unreadable, or refused; next event covers it
    };
    let hash = cella_filesync::sha256_hex(raw.as_bytes());
    if *st.last_hash.lock().await == hash {
        return; // our own (daemon-applied) write — don't echo it back
    }
    let Some(canonical) = to_canonical(st.doc, &raw, st.map.as_ref()) else {
        warn!(
            "doc sync: {} is not valid JSON; skipping",
            st.file.path().display()
        );
        return;
    };
    let patch = cella_env::claude_code::diff_documents(st.doc, &baseline, &canonical);
    let announced = st.announced.load(Ordering::Relaxed);
    if announced && patch.as_object().is_some_and(serde_json::Map::is_empty) {
        // Reformatted but semantically identical; nothing to send.
        *st.last_hash.lock().await = hash;
        return;
    }
    // An announce that could not read the file left this connection's daemon
    // with nothing for this document, and it cannot seed from a delta — so the
    // whole document goes with this edit rather than waiting for a reconnect.
    let msgs: Vec<AgentMessage> = if announced {
        vec![AgentMessage::ConfigDocPatch {
            doc: st.doc,
            patch: patch.to_string(),
        }]
    } else {
        announce(st.doc, &canonical, &baseline)
            .into_iter()
            .collect()
    };
    match send(msgs).await {
        Ok(()) => {
            *st.last_hash.lock().await = hash;
            st.announced.store(true, Ordering::Relaxed);
        }
        Err(e) => warn!(
            "doc sync: failed to send {:?} change to daemon: {e}",
            st.doc
        ),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn test_map() -> PathMap {
        PathMap {
            claude: (
                "/home/vscode/.claude".to_string(),
                "/Users/alice/.claude".to_string(),
            ),
            workspace: None,
        }
    }

    fn doc_state(dir: &Path, doc: SyncDoc, file: &str, map: Option<PathMap>) -> DocState {
        DocState::new(
            doc,
            UserFile::new(dir, file).expect("plain name"),
            map,
            &dir.join("baselines"),
        )
    }

    /// Retargeted from the deleted `plugin_sync`: a container-side manifest
    /// change must produce a patch containing only what changed, in host-shaped
    /// paths. The old code pushed the whole file, which is the bug.
    #[tokio::test]
    async fn container_edit_produces_a_minimal_host_shaped_patch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest = UserFile::new(tmp.path(), "known_marketplaces.json").expect("plain name");
        let baseline: serde_json::Value =
            serde_json::from_str(r#"{"a":{"lastUpdated":"1"},"b":{"lastUpdated":"1"}}"#)
                .expect("valid json");

        std::fs::write(
            manifest.path(),
            r#"{"a":{"lastUpdated":"2"},"b":{"lastUpdated":"1"}}"#,
        )
        .expect("edit");
        let patch = derive_patch(
            SyncDoc::KnownMarketplaces,
            &manifest,
            &baseline,
            Some(&test_map()),
        )
        .await
        .expect("patch derived");
        assert_eq!(
            patch,
            json!({"a":{"lastUpdated":"2"}}),
            "only the changed key is sent"
        );
    }

    /// Container paths in the manifest must reach the daemon host-shaped.
    #[tokio::test]
    async fn derived_patch_carries_host_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest = UserFile::new(tmp.path(), "known_marketplaces.json").expect("plain name");
        std::fs::write(
            manifest.path(),
            r#"{"m":{"installLocation":"/home/vscode/.claude/plugins/marketplaces/m"}}"#,
        )
        .expect("seed");
        let patch = derive_patch(
            SyncDoc::KnownMarketplaces,
            &manifest,
            &json!({}),
            Some(&test_map()),
        )
        .await
        .expect("patch derived");
        assert_eq!(
            patch["m"]["installLocation"],
            json!("/Users/alice/.claude/plugins/marketplaces/m")
        );
    }

    /// The create-time seed writes into the directory this watcher watches, so
    /// identical content must produce nothing to send.
    #[tokio::test]
    async fn identical_content_produces_no_patch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest = UserFile::new(tmp.path(), "known_marketplaces.json").expect("plain name");
        std::fs::write(manifest.path(), r#"{"a":{"lastUpdated":"1"}}"#).expect("seed");
        let patch = derive_patch(
            SyncDoc::KnownMarketplaces,
            &manifest,
            &json!({"a":{"lastUpdated":"1"}}),
            Some(&test_map()),
        )
        .await
        .expect("patch derived");
        assert_eq!(patch, json!({}), "an unchanged file yields an empty patch");
    }

    /// A lost or absent baseline may fail to propagate a local edit, but must
    /// never fabricate a deletion — that is what keeps the degraded case safe
    /// for peers.
    #[tokio::test]
    async fn absent_baseline_patch_contains_no_deletions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest = UserFile::new(tmp.path(), "known_marketplaces.json").expect("plain name");
        std::fs::write(manifest.path(), r#"{"a":{"lastUpdated":"1"}}"#).expect("seed");
        let patch = derive_patch(SyncDoc::KnownMarketplaces, &manifest, &json!({}), None)
            .await
            .expect("patch derived");
        assert!(
            !patch.to_string().contains("null"),
            "an empty baseline must emit additions only: {patch}"
        );
    }

    #[tokio::test]
    async fn unparseable_file_yields_no_patch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest = UserFile::new(tmp.path(), "known_marketplaces.json").expect("plain name");
        std::fs::write(manifest.path(), "{not json").expect("seed");
        assert!(
            derive_patch(SyncDoc::KnownMarketplaces, &manifest, &json!({}), None)
                .await
                .is_none(),
            "a corrupt manifest must not be pushed as an empty document"
        );
    }

    #[tokio::test]
    async fn baseline_survives_a_restart() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("known_marketplaces.json"),
            r#"{"a":{"lastUpdated":"1"}}"#,
        )
        .expect("seed");

        // First "run": the agent records a baseline, then goes away.
        let st = doc_state(
            tmp.path(),
            SyncDoc::KnownMarketplaces,
            "known_marketplaces.json",
            None,
        );
        st.set_baseline(json!({"a":{"lastUpdated":"1"}})).await;
        drop(st);

        // Second "run": rebuilt from the persisted baseline, not from `{}`.
        std::fs::write(
            tmp.path().join("known_marketplaces.json"),
            r#"{"a":{"lastUpdated":"2"}}"#,
        )
        .expect("edit");
        let st = doc_state(
            tmp.path(),
            SyncDoc::KnownMarketplaces,
            "known_marketplaces.json",
            None,
        );
        let patch = derive_patch(st.doc, &st.file, &*st.baseline.lock().await, None)
            .await
            .expect("patch derived");
        assert_eq!(
            patch,
            json!({"a":{"lastUpdated":"2"}}),
            "the persisted baseline must be diffed against, not an empty document"
        );
    }

    /// Without a persisted baseline the current file content is used, so a fresh
    /// agent in a seeded container has nothing to announce.
    #[tokio::test]
    async fn absent_baseline_falls_back_to_current_content() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("known_marketplaces.json"),
            r#"{"a":{"lastUpdated":"1"}}"#,
        )
        .expect("seed");
        let st = doc_state(
            tmp.path(),
            SyncDoc::KnownMarketplaces,
            "known_marketplaces.json",
            None,
        );
        assert_eq!(*st.baseline.lock().await, json!({"a":{"lastUpdated":"1"}}));
    }

    /// A `projectPath` belonging to a *different* container's workspace matches
    /// neither mapping. It must pass through untouched in both directions —
    /// corrupting it would be worse than leaving it inert — and, crucially, an
    /// entry this container never edits must not appear in its patch at all.
    #[tokio::test]
    async fn foreign_workspace_project_path_passes_through_and_is_not_pushed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest = UserFile::new(tmp.path(), "installed_plugins.json").expect("plain name");
        let seeded = r#"{"version":2,"plugins":{"p@m":[
            {"scope":"project","projectPath":"/workspaces/other-repo","version":"1.0"},
            {"scope":"user","version":"1.0"}
        ]}}"#;
        std::fs::write(manifest.path(), seeded).expect("seed");
        let map = PathMap {
            claude: (
                "/home/vscode/.claude".to_string(),
                "/Users/alice/.claude".to_string(),
            ),
            workspace: Some((
                "/workspaces/cella".to_string(),
                "/Users/alice/src/cella".to_string(),
            )),
        };
        let st = DocState::new(
            SyncDoc::InstalledPlugins,
            manifest.clone(),
            Some(map.clone()),
            &tmp.path().join("baselines"),
        );

        // The seed is the baseline, so a subsequent edit to the *user* entry
        // alone must not carry the foreign project entry along.
        std::fs::write(
            manifest.path(),
            r#"{"version":2,"plugins":{"p@m":[
                {"scope":"project","projectPath":"/workspaces/other-repo","version":"1.0"},
                {"scope":"user","version":"2.0"}
            ]}}"#,
        )
        .expect("edit");
        let patch = derive_patch(st.doc, &st.file, &*st.baseline.lock().await, Some(&map))
            .await
            .expect("patch derived");
        assert_eq!(
            patch,
            json!({"plugins":{"p@m":{"user":{"version":"2.0"}}}}),
            "an untouched foreign-workspace entry must not be pushed: {patch}"
        );
    }

    /// A peer push landing inside the watcher debounce must not swallow an
    /// unsent local edit to a different key — a plain overwrite loses it
    /// silently, because the write also advances the hash the watcher checks.
    #[tokio::test]
    async fn push_preserves_a_pending_local_edit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("known_marketplaces.json");
        std::fs::write(&path, r#"{"a":{"lastUpdated":"1"}}"#).expect("seed");
        let st = doc_state(
            tmp.path(),
            SyncDoc::KnownMarketplaces,
            "known_marketplaces.json",
            None,
        );
        // Baseline is the seed; the container then edits `a` (not yet sent).
        std::fs::write(&path, r#"{"a":{"lastUpdated":"2"}}"#).expect("local edit");

        // A peer's refresh of `b` arrives before the watcher fires.
        apply_canonical(&st, r#"{"a":{"lastUpdated":"1"},"b":{"lastUpdated":"9"}}"#).await;

        let on_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("written"))
                .expect("valid json");
        assert_eq!(
            on_disk["a"]["lastUpdated"],
            json!("2"),
            "the unsent local edit must survive the push"
        );
        assert_eq!(
            on_disk["b"]["lastUpdated"],
            json!("9"),
            "the peer's change must also land"
        );

        // The baseline is the daemon's view, so the local edit is still pending
        // and the watcher is not suppressed for it.
        assert_eq!(
            *st.baseline.lock().await,
            json!({"a":{"lastUpdated":"1"},"b":{"lastUpdated":"9"}})
        );
        let still_pending = pending_local_patch(&st).await;
        assert_eq!(still_pending, json!({"a":{"lastUpdated":"2"}}));
        assert_ne!(
            *st.last_hash.lock().await,
            cella_filesync::sha256_hex(
                to_local(SyncDoc::KnownMarketplaces, &json!({}), None).as_bytes()
            ),
        );
    }

    /// A (re)connect whose announce could not read the file leaves the daemon
    /// holding nothing for this document — and it cannot seed from a delta. The
    /// next edit therefore carries the whole document, and only once.
    #[tokio::test]
    async fn an_unannounced_document_is_forwarded_whole() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("known_marketplaces.json");
        std::fs::write(&path, r#"{"a":{"lastUpdated":"1"}}"#).expect("seed");
        let st = doc_state(
            tmp.path(),
            SyncDoc::KnownMarketplaces,
            "known_marketplaces.json",
            None,
        );
        // The baseline is the seed, as it would be after a create-time sync.
        std::fs::write(
            &path,
            r#"{"a":{"lastUpdated":"1"},"b":{"lastUpdated":"2"}}"#,
        )
        .expect("local edit");
        assert!(
            !st.announced.load(Ordering::Relaxed),
            "precondition: this connection's announce never went out"
        );

        let mut sent = Vec::new();
        forward_change(&st, |msgs| {
            sent = msgs;
            async { Ok(()) }
        })
        .await;
        let [
            AgentMessage::ConfigDocSnapshot { content, .. },
            AgentMessage::ConfigDocPatch { .. },
        ] = sent.as_slice()
        else {
            panic!("expected the whole document and then the patch");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(content).expect("valid json"),
            json!({"a":{"lastUpdated":"1"},"b":{"lastUpdated":"2"}}),
            "the daemon must receive everything this container holds"
        );

        // It is announced now, so a further edit is a patch alone.
        std::fs::write(
            &path,
            r#"{"a":{"lastUpdated":"1"},"b":{"lastUpdated":"3"}}"#,
        )
        .expect("second local edit");
        let mut sent = Vec::new();
        forward_change(&st, |msgs| {
            sent = msgs;
            async { Ok(()) }
        })
        .await;
        assert!(
            matches!(sent.as_slice(), [AgentMessage::ConfigDocPatch { .. }]),
            "the whole document is announced once per connection, not per edit"
        );
    }

    /// A (re)connect announces the document twice over, and the two carry
    /// different things: the snapshot is everything this container holds, the
    /// patch only what moved since the baseline. A daemon that lost its state
    /// has nothing to apply the patch to, which is why the snapshot goes first.
    #[test]
    fn a_reconnect_announces_the_whole_document_before_the_patch() {
        let baseline = json!({"a":{"lastUpdated":"1"}});
        let canonical = json!({"a":{"lastUpdated":"1"},"b":{"lastUpdated":"2"}});
        let [first, second] = announce(SyncDoc::KnownMarketplaces, &canonical, &baseline);

        let AgentMessage::ConfigDocSnapshot { content, .. } = first else {
            panic!("the whole document must be announced first");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&content).expect("valid json"),
            canonical,
            "the snapshot is the whole document, not a delta"
        );

        let AgentMessage::ConfigDocPatch { patch, .. } = second else {
            panic!("the patch must follow");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&patch).expect("valid json"),
            json!({"b":{"lastUpdated":"2"}}),
            "the patch stays a delta against the baseline"
        );
    }

    /// Why the hub may only push a document it knows to be complete: a push is
    /// applied *wholesale*, so any key canonical omits is deleted here. This
    /// container holds `{a, b}` and edits `b`; the patch it sends carries `b`
    /// alone, because a patch is a delta against the baseline. Feeding that
    /// delta back as canonical — which is what a hub seeded from it would do —
    /// destroys `a`.
    #[tokio::test]
    async fn a_push_is_applied_wholesale_so_a_partial_canonical_deletes_keys() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("known_marketplaces.json");
        std::fs::write(
            &path,
            r#"{"a":{"lastUpdated":"1"},"b":{"lastUpdated":"1"}}"#,
        )
        .expect("seed");
        let st = doc_state(
            tmp.path(),
            SyncDoc::KnownMarketplaces,
            "known_marketplaces.json",
            None,
        );
        // The baseline is what the daemon last acknowledged; it survives a
        // daemon restart, so a fresh hub knows less than this container assumes.
        std::fs::write(
            &path,
            r#"{"a":{"lastUpdated":"1"},"b":{"lastUpdated":"2"}}"#,
        )
        .expect("local edit to b");

        // This connection's announce landed, so the wire carries the patch alone.
        st.announced.store(true, Ordering::Relaxed);
        let mut sent = Vec::new();
        forward_change(&st, |msgs| {
            sent = msgs;
            async { Ok(()) }
        })
        .await;
        let [AgentMessage::ConfigDocPatch { patch, .. }] = sent.as_slice() else {
            panic!("expected one patch");
        };
        let patch: serde_json::Value = serde_json::from_str(patch).expect("valid json");
        assert_eq!(
            patch,
            json!({"b":{"lastUpdated":"2"}}),
            "the wire carries a delta, not the document"
        );

        // What a hub with no host file makes of that delta: `{}` + patch.
        let mut canonical = json!({});
        cella_env::claude_code::merge_patch_in_place(&mut canonical, &patch);
        apply_canonical(&st, &canonical.to_string()).await;

        let on_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("written"))
                .expect("valid json");
        assert_eq!(
            on_disk,
            json!({"b":{"lastUpdated":"2"}}),
            "the push replaced the document: `a` is gone"
        );
    }

    /// The daemon fans out after releasing its document lock, so a newer push
    /// can overtake an older one. Applying the older one last would record stale
    /// content as this container's baseline and hash, with nothing to repair it.
    #[tokio::test]
    async fn a_stale_revision_is_dropped() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let st = doc_state(
            tmp.path(),
            SyncDoc::KnownMarketplaces,
            "known_marketplaces.json",
            None,
        );
        let states = [Arc::new(st)];

        // Simulate the writer loop's watermark check over an out-of-order pair.
        let apply = |rev: u64, content: &'static str| {
            let st = Arc::clone(&states[0]);
            async move {
                {
                    let mut last = st.last_rev.lock().await;
                    if rev < *last {
                        return;
                    }
                    *last = rev;
                }
                apply_canonical(&st, content).await;
            }
        };
        apply(2, r#"{"a":{"lastUpdated":"2"}}"#).await;
        apply(1, r#"{"a":{"lastUpdated":"1"}}"#).await;

        let on_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(states[0].file.path()).expect("written"))
                .expect("valid json");
        assert_eq!(
            on_disk["a"]["lastUpdated"],
            json!("2"),
            "the newer revision must win regardless of arrival order"
        );
    }

    #[tokio::test]
    async fn forward_change_keeps_hash_when_send_fails() {
        // The fix for silent offline-edit loss: a failed send must NOT advance
        // the hash, so the edit stays eligible for re-send on the next event or
        // on reconnect (rather than being marked synced and later clobbered).
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join(".claude.json"), r#"{"a":1}"#).expect("seed");
        let st = doc_state(tmp.path(), SyncDoc::ClaudeJson, ".claude.json", None);
        *st.baseline.lock().await = json!({});
        *st.last_hash.lock().await = String::new();

        forward_change(&st, |_msg| async {
            Err(CellaPortError::ControlSocket {
                message: "daemon down".to_string(),
            })
        })
        .await;
        assert!(
            st.last_hash.lock().await.is_empty(),
            "a failed send must not advance last_hash"
        );
    }

    /// A successful send advances the hash but NOT the baseline: the bytes
    /// reaching the socket is not proof the daemon applied them, so the baseline
    /// waits for the canonical reply.
    #[tokio::test]
    async fn forward_change_advances_hash_but_not_baseline_on_success() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join(".claude.json"), r#"{"a":1}"#).expect("seed");
        let st = doc_state(tmp.path(), SyncDoc::ClaudeJson, ".claude.json", None);
        *st.baseline.lock().await = json!({});
        *st.last_hash.lock().await = String::new();

        forward_change(&st, |_msg| async { Ok(()) }).await;
        assert_eq!(
            *st.last_hash.lock().await,
            cella_filesync::sha256_hex(br#"{"a":1}"#)
        );
        assert_eq!(
            *st.baseline.lock().await,
            json!({}),
            "an unacknowledged send must leave the baseline alone"
        );
    }

    /// The daemon's canonical reply is the acknowledgment: it is what advances
    /// the baseline, so an edit lost between the socket and the daemon is
    /// re-derived on the next event or reconnect instead of vanishing.
    #[tokio::test]
    async fn daemon_reply_advances_the_baseline() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join(".claude.json"), r#"{"a":1}"#).expect("seed");
        let st = doc_state(tmp.path(), SyncDoc::ClaudeJson, ".claude.json", None);
        *st.baseline.lock().await = json!({});
        *st.last_hash.lock().await = String::new();

        forward_change(&st, |_msg| async { Ok(()) }).await;
        assert_eq!(*st.baseline.lock().await, json!({}), "not yet acknowledged");

        apply_canonical(&st, r#"{"a":1}"#).await;
        assert_eq!(
            *st.baseline.lock().await,
            json!({"a":1}),
            "the canonical reply acknowledges the patch"
        );
    }

    #[tokio::test]
    async fn forward_change_skips_unchanged_content() {
        // Content whose hash already matches is the agent's own daemon-applied
        // write; it must not be sent back, preventing an echo loop.
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join(".claude.json"), r#"{"a":1}"#).expect("seed");
        let st = doc_state(tmp.path(), SyncDoc::ClaudeJson, ".claude.json", None);
        let hash = cella_filesync::sha256_hex(br#"{"a":1}"#);
        *st.last_hash.lock().await = hash.clone();

        let sent = Arc::new(AtomicBool::new(false));
        let sent_in_closure = sent.clone();
        forward_change(&st, |_msg| {
            sent_in_closure.store(true, Ordering::SeqCst);
            async { Ok(()) }
        })
        .await;
        assert!(
            !sent.load(Ordering::SeqCst),
            "matching content must not be sent"
        );
        assert_eq!(*st.last_hash.lock().await, hash, "hash must stay unchanged");
    }

    /// Root reading through a `~/.claude.json` symlink would ship whatever it
    /// points at (the root-only proxy config, say) to the daemon and back.
    #[tokio::test]
    async fn a_symlinked_document_is_not_forwarded() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("secret.json"), r#"{"caKey":"SECRET"}"#).expect("seed");
        std::os::unix::fs::symlink(
            tmp.path().join("secret.json"),
            tmp.path().join(".claude.json"),
        )
        .expect("symlink");
        let st = doc_state(tmp.path(), SyncDoc::ClaudeJson, ".claude.json", None);
        assert_eq!(
            *st.baseline.lock().await,
            json!({}),
            "nothing seeded from it"
        );

        let mut sent = Vec::new();
        forward_change(&st, |msgs| {
            sent = msgs;
            async { Ok(()) }
        })
        .await;
        assert!(sent.is_empty(), "{sent:?}");
    }

    /// A user who swaps `~/.claude` for a symlink must not steer root's write
    /// into the directory it points at.
    #[tokio::test]
    async fn a_push_is_not_written_through_a_symlinked_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(tmp.path().join("elsewhere")).expect("mkdir");
        std::os::unix::fs::symlink(tmp.path().join("elsewhere"), tmp.path().join(".claude"))
            .expect("symlink");
        let st = DocState::new(
            SyncDoc::KnownMarketplaces,
            UserFile::new(tmp.path(), ".claude/known_marketplaces.json").expect("plain names"),
            None,
            &tmp.path().join("baselines"),
        );

        apply_canonical(&st, r#"{"a":{"lastUpdated":"1"}}"#).await;

        assert!(
            !tmp.path()
                .join("elsewhere/known_marketplaces.json")
                .exists(),
            "the write must be skipped"
        );
    }

    /// A corrupt container manifest must be skipped, not pushed as an empty
    /// document that would wipe canonical for every peer.
    #[tokio::test]
    async fn forward_change_skips_invalid_json() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join(".claude.json"), "{not json").expect("seed");
        let st = doc_state(tmp.path(), SyncDoc::ClaudeJson, ".claude.json", None);
        *st.last_hash.lock().await = String::new();

        let sent = Arc::new(AtomicBool::new(false));
        let sent_in_closure = sent.clone();
        forward_change(&st, |_msg| {
            sent_in_closure.store(true, Ordering::SeqCst);
            async { Ok(()) }
        })
        .await;
        assert!(
            !sent.load(Ordering::SeqCst),
            "invalid JSON must not be forwarded"
        );
    }

    #[tokio::test]
    async fn apply_canonical_writes_container_shaped_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let st = doc_state(
            tmp.path(),
            SyncDoc::KnownMarketplaces,
            "known_marketplaces.json",
            Some(test_map()),
        );
        apply_canonical(
            &st,
            r#"{"m":{"installLocation":"/Users/alice/.claude/plugins/marketplaces/m"}}"#,
        )
        .await;

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(st.file.path()).expect("written"))
                .expect("valid json");
        assert_eq!(
            written["m"]["installLocation"],
            json!("/home/vscode/.claude/plugins/marketplaces/m"),
            "the container's copy must carry paths literally correct for it"
        );
    }

    /// `installed_plugins.json` must land on disk in its real entry-array
    /// schema; the context-keyed form is wire-only.
    #[tokio::test]
    async fn apply_canonical_restores_entry_arrays() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let st = doc_state(
            tmp.path(),
            SyncDoc::InstalledPlugins,
            "installed_plugins.json",
            Some(test_map()),
        );
        apply_canonical(
            &st,
            r#"{"version":2,"plugins":{"p@m":{"user":{"scope":"user","installPath":"/Users/alice/.claude/plugins/cache/p"}}}}"#,
        )
        .await;

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(st.file.path()).expect("written"))
                .expect("valid json");
        let entries = written["plugins"]["p@m"]
            .as_array()
            .expect("on-disk form is an array");
        assert_eq!(
            entries[0]["installPath"],
            json!("/home/vscode/.claude/plugins/cache/p")
        );
    }

    #[test]
    fn path_map_uses_pinned_values_verbatim() {
        let map = resolve_path_map(
            Some("/home/vscode/.claude/plugins".into()),
            Some("/Users/alice".into()),
            Some("/workspaces/cella".into()),
            Some("/Users/alice/src/cella".into()),
        )
        .expect("both pinned values present");
        assert_eq!(
            map.claude,
            (
                "/home/vscode/.claude".to_string(),
                "/Users/alice/.claude".to_string()
            )
        );
        assert_eq!(
            map.workspace,
            Some((
                "/workspaces/cella".to_string(),
                "/Users/alice/src/cella".to_string()
            ))
        );
    }

    #[test]
    fn missing_workspace_vars_leave_the_map_partial_not_absent() {
        let map = resolve_path_map(
            Some("/home/vscode/.claude/plugins".into()),
            Some("/Users/alice".into()),
            None,
            None,
        )
        .expect("claude mapping still resolvable");
        assert!(map.workspace.is_none());
    }

    #[test]
    fn missing_plugins_dir_is_named_not_guessed() {
        assert_eq!(
            resolve_path_map(None, Some("/Users/alice".into()), None, None).err(),
            Some("CELLA_PLUGINS_DIR")
        );
    }

    #[test]
    fn missing_host_home_is_named() {
        assert_eq!(
            resolve_path_map(
                Some("/home/vscode/.claude/plugins".into()),
                None,
                None,
                None
            )
            .err(),
            Some("CELLA_HOST_HOME")
        );
    }

    #[test]
    fn resolve_config_path_prefers_pinned_over_home() {
        // The pinned path wins even when $HOME points elsewhere (agent running
        // as root vs remote_user vscode) — this is the bug guard.
        let got = resolve_config_path(
            Some("/home/vscode/.claude.json".to_string()),
            Some("/root".to_string()),
        );
        assert_eq!(got, Some(PathBuf::from("/home/vscode/.claude.json")));
    }

    #[test]
    fn resolve_config_path_falls_back_to_home() {
        let got = resolve_config_path(None, Some("/home/vscode".to_string()));
        assert_eq!(got, Some(PathBuf::from("/home/vscode/.claude.json")));
    }

    #[test]
    fn resolve_config_path_treats_empty_as_unset() {
        let got = resolve_config_path(Some(String::new()), Some("/home/vscode".to_string()));
        assert_eq!(got, Some(PathBuf::from("/home/vscode/.claude.json")));
        assert_eq!(resolve_config_path(None, Some(String::new())), None);
        assert_eq!(resolve_config_path(None, None), None);
    }

    #[test]
    fn initial_hash_empty_for_absent_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            initial_hash(&UserFile::new(dir.path(), "nope.json").expect("plain name")).is_empty()
        );
    }

    #[test]
    fn initial_hash_matches_content() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = UserFile::new(dir.path(), ".claude.json").expect("plain name");
        std::fs::write(file.path(), b"{\"a\":1}").expect("seed");
        assert_eq!(
            initial_hash(&file),
            cella_filesync::sha256_hex(b"{\"a\":1}")
        );
    }

    #[tokio::test]
    async fn writer_skips_when_hash_already_matches() {
        // Guards the loop: content the agent already has (same hash) is not
        // re-written, so a daemon echo of our own edit is a no-op.
        let tmp = tempfile::tempdir().expect("tempdir");
        let st = doc_state(tmp.path(), SyncDoc::ClaudeJson, ".claude.json", None);
        let content = to_local(SyncDoc::ClaudeJson, &json!({"a":1}), None);
        *st.last_hash.lock().await = cella_filesync::sha256_hex(content.as_bytes());

        apply_canonical(&st, r#"{"a":1}"#).await;
        assert!(
            !st.file.path().exists(),
            "writer must skip a write whose hash already matches"
        );
        assert_eq!(
            *st.baseline.lock().await,
            json!({"a":1}),
            "a suppressed write must still record the baseline"
        );
    }
}
