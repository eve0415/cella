//! Tool installation helpers for dev container tools.
//!
//! Centralizes install logic so both `cella up` and `cella install` share the same code paths.

mod pkg;

pub use pkg::PackageManager;

use std::collections::HashMap;
use std::future::Future;

use cella_backend::container_setup::chown_path_in_container;
use cella_backend::progress::{PhaseChildHandle, ProgressSender};
use cella_backend::{
    BackendError, ContainerBackend, ExecOptions, ExecResult, FileToUpload, MountSpec,
};
use cella_protocol::SyncDoc;
use tracing::{debug, warn};

/// Probed user environment (e.g. from `userEnvProbe`).
///
/// Concrete type alias avoids generic hasher parameters on every helper function.
type ProbedEnv = HashMap<String, String>;

// ── ToolName ────────────────────────────────────────────────────────────────

/// Identifies an installable tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolName {
    Antigravity,
    ClaudeCode,
    Codex,
    Gemini,
    GeminiApi,
    Nvim,
    Tmux,
}

impl ToolName {
    pub const ALL: &[Self] = &[
        Self::Antigravity,
        Self::ClaudeCode,
        Self::Codex,
        Self::Gemini,
        Self::GeminiApi,
        Self::Nvim,
        Self::Tmux,
    ];

    pub fn from_config_name(name: &str) -> Option<Self> {
        match name {
            "antigravity" => Some(Self::Antigravity),
            "claude-code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "gemini" => Some(Self::Gemini),
            "gemini-api" => Some(Self::GeminiApi),
            "nvim" => Some(Self::Nvim),
            "tmux" => Some(Self::Tmux),
            _ => None,
        }
    }

    pub const fn config_name(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::GeminiApi => "gemini-api",
            Self::Nvim => "nvim",
            Self::Tmux => "tmux",
        }
    }

    pub const fn binary_name(self) -> &'static str {
        match self {
            Self::Antigravity => "agy",
            Self::ClaudeCode => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::GeminiApi => "gemini-api",
            Self::Nvim => "nvim",
            Self::Tmux => "tmux",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity CLI",
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Gemini => "Gemini CLI",
            Self::GeminiApi => "Gemini API CLI",
            Self::Nvim => "nvim",
            Self::Tmux => "tmux",
        }
    }

    /// Why the tool cannot be pinned to a version, or `None` when it can.
    pub const fn version_pin_unsupported(self) -> Option<&'static str> {
        match self {
            Self::Antigravity => Some("the CLI updates itself"),
            Self::Tmux => Some("installed via system package manager"),
            Self::ClaudeCode | Self::Codex | Self::Gemini | Self::GeminiApi | Self::Nvim => None,
        }
    }

    /// Map a binary name (as typed by the user) to a `ToolName`.
    pub fn from_binary_name(name: &str) -> Option<Self> {
        match name {
            "agy" => Some(Self::Antigravity),
            "claude" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "gemini" => Some(Self::Gemini),
            "gemini-api" => Some(Self::GeminiApi),
            "nvim" => Some(Self::Nvim),
            "tmux" => Some(Self::Tmux),
            _ => None,
        }
    }
}

impl std::fmt::Display for ToolName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Parse config names into `ToolName`s, warning on unrecognized entries.
pub fn resolve_tool_names(names: &[String]) -> Vec<ToolName> {
    names
        .iter()
        .filter_map(|name| {
            ToolName::from_config_name(name).or_else(|| {
                warn!("Unknown tool name in install list: {name:?} (valid: antigravity, claude-code, codex, gemini, gemini-api, nvim, tmux)");
                None
            })
        })
        .collect()
}

/// Check if a named tool is installed in a container.
pub async fn is_tool_installed(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    tool: ToolName,
    probed_env: Option<&ProbedEnv>,
) -> bool {
    match tool {
        ToolName::Antigravity => probe_native_tool_version(
            client,
            container_id,
            remote_user,
            tool.binary_name(),
            probed_env,
        )
        .await
        .is_ok_and(|result| result.exit_code == 0),
        ToolName::ClaudeCode => {
            is_claude_code_installed(client, container_id, remote_user, "latest", probed_env).await
        }
        ToolName::Codex => {
            is_npm_tool_installed(
                client,
                container_id,
                remote_user,
                "codex",
                "latest",
                probed_env,
            )
            .await
        }
        ToolName::Gemini => {
            is_npm_tool_installed(
                client,
                container_id,
                remote_user,
                "gemini",
                "latest",
                probed_env,
            )
            .await
        }
        ToolName::GeminiApi => {
            is_gemini_api_installed(client, container_id, remote_user, "latest", probed_env).await
        }
        ToolName::Nvim => is_nvim_installed(client, container_id, remote_user).await,
        ToolName::Tmux => is_tmux_installed(client, container_id, remote_user).await,
    }
}

/// Check if nvim is installed in the container.
pub async fn is_nvim_installed(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
) -> bool {
    client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec!["which".to_string(), "nvim".to_string()],
                user: Some(remote_user.to_string()),
                env: None,
                working_dir: None,
            },
        )
        .await
        .is_ok_and(|r| r.exit_code == 0)
}

/// Check if tmux is installed in the container.
pub async fn is_tmux_installed(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
) -> bool {
    client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec!["which".to_string(), "tmux".to_string()],
                user: Some(remote_user.to_string()),
                env: None,
                working_dir: None,
            },
        )
        .await
        .is_ok_and(|r| r.exit_code == 0)
}

// ── Nvim ────────────────────────────────────────────────────────────────────

/// Normalize a version string into a GitHub release tag.
///
/// Bare semver versions (e.g. `"0.10.3"`) get a `v` prefix (`"v0.10.3"`).
/// Special tags like `"stable"` and `"nightly"` are returned as-is.
pub fn normalize_nvim_version_tag(version: &str) -> String {
    if version.starts_with(|c: char| c.is_ascii_digit()) {
        format!("v{version}")
    } else {
        version.to_string()
    }
}

/// Install nvim from GitHub releases into the container.
///
/// # Errors
///
/// Returns an error string if the architecture is unsupported, the download
/// fails, or post-install verification fails.
pub async fn install_nvim(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    version: &str,
) -> Result<ExecResult, String> {
    let arch_result = client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec!["uname".to_string(), "-m".to_string()],
                user: Some(remote_user.to_string()),
                env: None,
                working_dir: None,
            },
        )
        .await
        .map_err(|e| format!("failed to detect architecture: {e}"))?;

    let arch = arch_result.stdout.trim().to_string();
    debug!("Container architecture: {arch}");

    let version_tag = normalize_nvim_version_tag(version);

    let (url, extract_cmd) = match arch.as_str() {
        "x86_64" | "amd64" => {
            let url = format!(
                "https://github.com/neovim/neovim/releases/download/{version_tag}/nvim-linux-x86_64.tar.gz"
            );
            (
                url,
                "tar xzf /tmp/nvim.tar.gz -C /usr/local --strip-components=1",
            )
        }
        "aarch64" | "arm64" => {
            let url = format!(
                "https://github.com/neovim/neovim/releases/download/{version_tag}/nvim-linux-arm64.tar.gz"
            );
            (
                url,
                "tar xzf /tmp/nvim.tar.gz -C /usr/local --strip-components=1",
            )
        }
        other => {
            return Err(format!(
                "Unsupported architecture for nvim installation: {other}. \
                 Install nvim manually in your container image."
            ));
        }
    };

    debug!("Downloading nvim from: {url}");

    let install_script = format!(
        "curl -fsSL -o /tmp/nvim.tar.gz '{url}' && {extract_cmd} && rm -f /tmp/nvim.tar.gz"
    );

    let install_result = client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec!["sh".to_string(), "-c".to_string(), install_script],
                user: Some("root".to_string()),
                env: None,
                working_dir: None,
            },
        )
        .await
        .map_err(|e| format!("failed to run nvim installer: {e}"))?;

    if install_result.exit_code != 0 {
        return Err(format!(
            "Failed to install nvim (exit {}): tried {url} (arch: {arch}). {}",
            install_result.exit_code,
            install_result.stderr.trim()
        ));
    }

    let verify = client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec!["nvim".to_string(), "--version".to_string()],
                user: Some(remote_user.to_string()),
                env: None,
                working_dir: None,
            },
        )
        .await
        .map_err(|e| format!("nvim verification failed: {e}"))?;

    if verify.exit_code != 0 {
        return Err("nvim installed but verification failed".to_string());
    }

    Ok(install_result)
}

// ── Tmux ────────────────────────────────────────────────────────────────────

/// Verify tmux is available after the batch package install step.
///
/// # Errors
///
/// Returns an error string if tmux is not reachable.
pub async fn verify_tmux(
    client: &dyn ContainerBackend,
    container_id: &str,
) -> Result<ExecResult, String> {
    let check = client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "command -v tmux".to_string(),
                ],
                user: Some("root".to_string()),
                env: None,
                working_dir: None,
            },
        )
        .await
        .map_err(|e| format!("failed to check tmux: {e}"))?;

    if check.exit_code == 0 {
        return Ok(check);
    }

    Err("tmux not available after package installation. \
         Install tmux manually in your container image."
        .to_string())
}

// ── Tool exec helpers ────────────────────────────────────────────────────────

/// Extract forwarded values from the probed user environment for tool exec calls.
///
/// `PATH`, `HOME`, and `NPM_CONFIG_PREFIX` are emitted in that order when
/// present. `HOME` is forwarded because `docker exec -u` can retain the
/// image's home even when the command runs as a different remote user.
/// Returns `None` when none of the three values is available.
pub fn tool_exec_env(probed_env: Option<&ProbedEnv>) -> Option<Vec<String>> {
    let env = probed_env?;
    let mut forwarded = Vec::with_capacity(3);
    if let Some(path) = env.get("PATH") {
        forwarded.push(format!("PATH={path}"));
    }
    if let Some(home) = env.get("HOME") {
        forwarded.push(format!("HOME={home}"));
    }
    if let Some(prefix) = env.get("NPM_CONFIG_PREFIX") {
        forwarded.push(format!("NPM_CONFIG_PREFIX={prefix}"));
    }
    (!forwarded.is_empty()).then_some(forwarded)
}

/// Build the shell command prefix for a tool exec call.
///
/// When the probed env is available (and thus PATH will be passed via `env`),
/// uses a plain `sh -c`. Otherwise falls back to a login shell (`sh -l -c`)
/// so that `/etc/profile.d/` scripts (e.g. nvm) are sourced.
pub fn tool_shell_cmd(probed_env: Option<&ProbedEnv>, inner_cmd: &str) -> Vec<String> {
    if probed_env.and_then(|e| e.get("PATH")).is_some() {
        vec!["sh".to_string(), "-c".to_string(), inner_cmd.to_string()]
    } else {
        vec![
            "sh".to_string(),
            "-l".to_string(),
            "-c".to_string(),
            inner_cmd.to_string(),
        ]
    }
}

// ── Node.js / npm ────────────────────────────────────────────────────────────

/// Check whether npm is available on the container's PATH.
///
/// Runs as the remote user because that user also runs the npm install. Uses
/// the probed user environment PATH (from `userEnvProbe`) to detect npm
/// installed by devcontainer features (e.g. nvm). Falls back to a login shell
/// when no probed env is available.
async fn npm_available_on_path(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    probed_env: Option<&ProbedEnv>,
) -> bool {
    client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: tool_shell_cmd(probed_env, "command -v npm"),
                user: Some(remote_user.to_string()),
                env: tool_exec_env(probed_env),
                working_dir: None,
            },
        )
        .await
        .is_ok_and(|r| r.exit_code == 0)
}

async fn probe_native_tool_version(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    binary: &str,
    probed_env: Option<&ProbedEnv>,
) -> Result<ExecResult, BackendError> {
    probe_as_remote_user(
        client,
        container_id,
        remote_user,
        &format!("{binary} --version"),
        probed_env,
    )
    .await
}

async fn probe_as_remote_user(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    command: &str,
    probed_env: Option<&ProbedEnv>,
) -> Result<ExecResult, BackendError> {
    client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: tool_shell_cmd(probed_env, command),
                user: Some(remote_user.to_string()),
                env: tool_exec_env(probed_env),
                working_dir: None,
            },
        )
        .await
}

// ── Claude Code ──────────────────────────────────────────────────────────────

/// Check if Claude Code is already installed at the desired version.
/// Returns `true` if already installed and no (re)install is needed.
pub async fn is_claude_code_installed(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    version: &str,
    probed_env: Option<&ProbedEnv>,
) -> bool {
    let version_check = probe_native_tool_version(
        client,
        container_id,
        remote_user,
        ToolName::ClaudeCode.binary_name(),
        probed_env,
    )
    .await;

    if let Ok(result) = &version_check
        && result.exit_code == 0
    {
        let installed = result.stdout.trim();
        if version == "latest" || version == "stable" {
            debug!("Claude Code already installed: {installed}");
            return true;
        }
        if installed.contains(version) {
            debug!("Claude Code already at version {version}: {installed}");
            return true;
        }
    }
    debug!("Claude Code not found or version mismatch, will install");
    false
}

/// Install Claude Code inside the container.
///
/// Checks if already installed at the desired version, then runs the native
/// installer. Alpine dependencies (libgcc, libstdc++, ripgrep) must be
/// installed by the caller via the batch package step before this function.
///
/// Returns `Some(ExecResult)` when the native installer was invoked (whether
/// or not it succeeded), and `None` when the idempotency guard short-circuited
/// because the requested version is already installed. Backend errors during
/// exec are flattened into a synthetic `ExecResult` with exit code `-1` so
/// callers can treat all failure modes uniformly.
pub async fn install_claude_code(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    settings: &cella_config::settings::ClaudeCode,
    is_alpine: bool,
    probed_env: Option<&ProbedEnv>,
) -> Option<ExecResult> {
    if is_claude_code_installed(
        client,
        container_id,
        remote_user,
        &settings.version,
        probed_env,
    )
    .await
    {
        debug!("Claude Code install skipped (already at requested version)");
        return None;
    }

    Some(
        run_claude_install(
            client,
            container_id,
            remote_user,
            &settings.version,
            is_alpine,
            probed_env,
        )
        .await,
    )
}

/// Execute the Claude Code install script inside the container.
///
/// Backend errors are converted into a synthetic `ExecResult` with exit code
/// `-1` and the error string placed in `stderr`, so the caller can surface
/// the cause without a separate error path.
pub async fn run_claude_install(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    version: &str,
    is_alpine: bool,
    probed_env: Option<&ProbedEnv>,
) -> ExecResult {
    if version != "latest" && version != "stable" {
        debug!("Installing Claude Code v{version} (native installer will attempt version pinning)");
    }

    let install_cmd = format!("curl -fsSL https://claude.ai/install.sh | bash -s {version}");
    debug!("Installing Claude Code ({version})...");

    let mut env = tool_exec_env(probed_env).unwrap_or_default();
    if is_alpine {
        env.push("USE_BUILTIN_RIPGREP=0".to_string());
    }
    let env = if env.is_empty() { None } else { Some(env) };

    client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec!["sh".to_string(), "-c".to_string(), install_cmd],
                user: Some(remote_user.to_string()),
                env,
                working_dir: None,
            },
        )
        .await
        .unwrap_or_else(|e| ExecResult {
            exit_code: -1,
            stdout: String::new(),
            stderr: e.to_string(),
        })
}

// ── Antigravity CLI ──────────────────────────────────────────────────────────

async fn install_antigravity(ctx: &InstallCtx<'_>) -> Option<ExecResult> {
    if probe_native_tool_version(
        ctx.client,
        ctx.container_id,
        ctx.remote_user,
        "agy",
        ctx.probed_env,
    )
    .await
    .is_ok_and(|result| result.exit_code == 0)
    {
        debug!("Antigravity CLI install skipped (already installed)");
        return None;
    }

    let result = ctx
        .client
        .exec_command(
            ctx.container_id,
            &ExecOptions {
                cmd: piped_installer_cmd(
                    "curl -fsSL https://antigravity.google/cli/install.sh | bash",
                ),
                user: Some(ctx.remote_user.to_string()),
                env: tool_exec_env(ctx.probed_env),
                working_dir: None,
            },
        )
        .await
        .unwrap_or_else(|error| failed_exec(error.to_string()));

    // The vendor installer exits 0 without reinstalling when the binary already exists.
    // Probe that file directly: the probed PATH predates the install and may lack ~/.local/bin.
    if result.exit_code == 0
        && !probe_as_remote_user(
            ctx.client,
            ctx.container_id,
            ctx.remote_user,
            r#""$HOME/.local/bin/agy" --version"#,
            ctx.probed_env,
        )
        .await
        .is_ok_and(|probe| probe.exit_code == 0)
    {
        return Some(failed_exec(
            "~/.local/bin/agy --version fails, and the vendor installer skips an existing binary; delete ~/.local/bin/agy and retry"
                .to_string(),
        ));
    }
    Some(result)
}

// ── Gemini API CLI ───────────────────────────────────────────────────────────

const GEMINI_API_INSTALL_SCRIPT: &str =
    "https://raw.githubusercontent.com/google-gemini/gemini-api-cli/main/scripts/install.sh";

/// The release pin without its leading `v`, or `None` unless every byte is allowed in a semver tag.
fn gemini_api_pin(version: &str) -> Option<&str> {
    let pin = strip_v(version);
    (!pin.is_empty()
        && pin
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+')))
    .then_some(pin)
}

async fn is_gemini_api_installed(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    version: &str,
    probed_env: Option<&ProbedEnv>,
) -> bool {
    probe_as_remote_user(
        client,
        container_id,
        remote_user,
        GEMINI_API_VERSION_PROBE,
        probed_env,
    )
    .await
    .is_ok_and(|result| {
        result.exit_code == 0
            && (version == "latest"
                || gemini_api_reported_version(&result.stdout)
                    .is_some_and(|reported| strip_v(&reported) == strip_v(version)))
    })
}

/// `--version` is missing from early releases and follows `GEMINI_OUTPUT_FORMAT`, so ask for JSON explicitly; `FORCE_COLOR` would otherwise colorize it.
const GEMINI_API_VERSION_PROBE: &str = "gemini-api version --output-format=json --color=never";

/// Login-shell startup output can precede the report, so read the last JSON line.
fn gemini_api_reported_version(stdout: &str) -> Option<String> {
    let line = stdout
        .lines()
        .map(str::trim)
        .rfind(|line| line.starts_with('{'))?;
    let report: serde_json::Value = serde_json::from_str(line).ok()?;
    report.get("version")?.as_str().map(str::to_string)
}

fn strip_v(version: &str) -> &str {
    version.strip_prefix('v').unwrap_or(version)
}

async fn install_gemini_api(ctx: &InstallCtx<'_>, version: &str) -> Option<ExecResult> {
    if is_gemini_api_installed(
        ctx.client,
        ctx.container_id,
        ctx.remote_user,
        version,
        ctx.probed_env,
    )
    .await
    {
        debug!("Gemini API CLI install skipped (already at requested version)");
        return None;
    }

    // Always set GEMINI_VERSION so a value inherited from the container env cannot pick the release.
    let tag = if version == "latest" {
        "latest".to_string()
    } else {
        // Only interpolate characters allowed in a semver tag into the root shell.
        let Some(pin) = gemini_api_pin(version) else {
            return Some(failed_exec(format!(
                "invalid Gemini API CLI version {version:?}"
            )));
        };
        format!("v{pin}")
    };
    // Extracting as root keeps the archive's 1001:1001 owner, which `mv` carries into /usr/local/bin.
    let command = format!(
        "curl -fsSL {GEMINI_API_INSTALL_SCRIPT} | GEMINI_INSTALL_DIR=/usr/local/bin GEMINI_VERSION={tag} bash && chown root:root /usr/local/bin/gemini-api"
    );

    let result = ctx
        .client
        .exec_command(
            ctx.container_id,
            &ExecOptions {
                cmd: piped_installer_cmd(&command),
                user: Some("root".to_string()),
                env: None,
                working_dir: None,
            },
        )
        .await
        .unwrap_or_else(|error| failed_exec(error.to_string()));

    if result.exit_code == 0
        && !is_gemini_api_installed(
            ctx.client,
            ctx.container_id,
            ctx.remote_user,
            version,
            ctx.probed_env,
        )
        .await
    {
        return Some(failed_exec(format!(
            "gemini-api on the login PATH does not run or report version {version} after installing to /usr/local/bin"
        )));
    }
    Some(result)
}

/// An `ExecResult` for a step that failed before or around the exec, carrying only the reason.
const fn failed_exec(stderr: String) -> ExecResult {
    ExecResult {
        exit_code: -1,
        stdout: String::new(),
        stderr,
    }
}

/// Run a `curl … | bash` installer so a failed download fails the step.
fn piped_installer_cmd(command: &str) -> Vec<String> {
    ["bash", "-o", "pipefail", "-c", command]
        .map(str::to_string)
        .to_vec()
}

// ── npm tool helpers ─────────────────────────────────────────────────────────

const NPM_PREFIX_MARKER: &str = "cella-npm-prefix=";
const NPM_HOME_MARKER: &str = "cella-npm-home=";

/// Working directory for every exec that runs npm.
/// Without one an exec inherits the container's `WorkingDir` (the workspace folder), and npm reads the user's `package.json` there, so a project `devEngines` mismatch (`EBADDEVENGINES`) fails cella's own global-tool setup.
const NPM_EXEC_WORKING_DIR: &str = "/";

// A writable HOME may be an intentional container remap; reject an inherited,
// unusable value before falling back to the passwd home.
const ENSURE_WRITABLE_NPM_PREFIX_PROGRAM: &str = r#"home="${HOME:-}"
if [ -z "$home" ] || [ ! -d "$home" ] || [ ! -w "$home" ]; then
    user="$(id -un 2>/dev/null)"
    home="$(getent passwd "$user" 2>/dev/null | cut -d: -f6)"
    if [ -z "$home" ]; then
        home="$(awk -F: -v u="$user" '$1 == u { print $6 }' /etc/passwd 2>/dev/null | head -n 1)"
    fi
fi
[ -n "$home" ] && [ -d "$home" ] || exit 1
prefix="$(HOME="$home" npm config get prefix 2>/dev/null)"
if [ -n "$prefix" ] && [ "$prefix" != "undefined" ] \
    && mkdir -p "$prefix/lib/node_modules" "$prefix/bin" 2>/dev/null \
    && [ -w "$prefix/lib/node_modules" ] && [ -w "$prefix/bin" ]; then
    printf 'cella-npm-home=%s\n' "$home"
    exit 0
fi
mkdir -p "$home/.local/bin" "$home/.local/lib" || exit 1
HOME="$home" npm config set prefix "$home/.local" || exit 1
printf 'cella-npm-prefix=%s\n' "$home/.local"
printf 'cella-npm-home=%s\n' "$home""#;

#[derive(Debug, Default, PartialEq, Eq)]
struct NpmPrefixSetup {
    home: Option<String>,
    redirected_prefix: Option<String>,
}

/// Ensure the remote user can write to npm's global prefix, redirecting it to
/// `$HOME/.local` when it cannot.
async fn ensure_writable_npm_prefix(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    probed_env: Option<&ProbedEnv>,
) -> NpmPrefixSetup {
    let result = client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: tool_shell_cmd(probed_env, ENSURE_WRITABLE_NPM_PREFIX_PROGRAM),
                user: Some(remote_user.to_string()),
                env: tool_exec_env(probed_env),
                working_dir: Some(NPM_EXEC_WORKING_DIR.to_string()),
            },
        )
        .await;

    match result {
        Ok(result) if result.exit_code == 0 => {
            let mut setup = NpmPrefixSetup::default();
            for line in result.stdout.lines() {
                if let Some(home) = line.strip_prefix(NPM_HOME_MARKER) {
                    setup.home = Some(home.to_string());
                }
                if let Some(prefix) = line.strip_prefix(NPM_PREFIX_MARKER) {
                    setup.redirected_prefix = Some(prefix.to_string());
                }
            }
            setup
        }
        Ok(result) => {
            warn!(
                "Failed to ensure writable npm prefix (exit {}): {}",
                result.exit_code,
                result.stderr.trim()
            );
            NpmPrefixSetup::default()
        }
        Err(error) => {
            warn!("Failed to ensure writable npm prefix: {error}");
            NpmPrefixSetup::default()
        }
    }
}

/// Check if an npm-installed CLI tool is already present at the desired version.
pub async fn is_npm_tool_installed(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    binary_name: &str,
    version: &str,
    probed_env: Option<&ProbedEnv>,
) -> bool {
    let version_check =
        probe_native_tool_version(client, container_id, remote_user, binary_name, probed_env).await;

    if let Ok(result) = &version_check
        && result.exit_code == 0
    {
        let installed = result.stdout.trim();
        if version == "latest" {
            debug!("{binary_name} already installed: {installed}");
            return true;
        }
        if installed.contains(version) {
            debug!("{binary_name} already at version {version}: {installed}");
            return true;
        }
    }
    false
}

/// Install an npm package globally inside the container.
///
/// Caller must ensure Node.js/npm are available and the global prefix is
/// writable by the remote user before calling this.
///
/// # Errors
///
/// Returns `BackendError` if the exec command fails to run.
pub async fn npm_install_global(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    package: &str,
    version: &str,
    probed_env: Option<&ProbedEnv>,
) -> Result<ExecResult, BackendError> {
    let pkg = if version == "latest" {
        package.to_string()
    } else {
        format!("{package}@{version}")
    };

    client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: tool_shell_cmd(probed_env, &format!("npm install -g {pkg}")),
                user: Some(remote_user.to_string()),
                env: tool_exec_env(probed_env),
                working_dir: Some(NPM_EXEC_WORKING_DIR.to_string()),
            },
        )
        .await
}

// ── Codex ────────────────────────────────────────────────────────────────────

/// Smallest sandboxed command that tells whether the sandbox backend can start.
///
/// Codex materializes helper binaries under `$CODEX_HOME` the moment it runs, and `tools.codex.forward_config` bind-mounts the host's `~/.codex` into the container, so a probe run against the default home would write into the user's host machine on every `cella up`.
/// Pointing `CODEX_HOME` at a throwaway directory for this one exec keeps the probe's residue off both the host and the container.
/// That is not the same run a real session gets — Codex skips materializing those helpers under a temp home — so what the exit status reports is narrower: whether the sandbox backend came up at all.
/// The probe's own exit status is what propagates; the cleanup's is discarded.
const CODEX_SANDBOX_PROBE: &str = r#"d=$(mktemp -d) || exit 1; CODEX_HOME="$d" codex sandbox -- /bin/true; s=$?; rm -rf "$d"; exit $s"#;

/// Exit status a POSIX shell reports when it could not find the command.
const SHELL_COMMAND_NOT_FOUND: i64 = 127;

/// Exit status clap reports for an argument-parsing error, such as a `codex` old enough to lack the `sandbox` subcommand.
const CLAP_USAGE_ERROR: i64 = 2;

/// Smallest command that fails where the sandbox argv Codex builds would.
///
/// `unshare` ships with util-linux rather than with bubblewrap, so this can be asked before deciding whether to install bubblewrap at all.
/// Codex runs `bwrap` with `--unshare-pid --proc /proc`, and `--pid --fork --mount-proc` is the same request.
/// `--mount-proc` is the part Docker's default masked and read-only `/proc` refuses; without it the command succeeds even here, so it is what makes the probe discriminate.
/// Note that this is narrower than "bubblewrap works": a `bwrap` that does not ask for a new PID namespace runs fine in a container this probe rejects.
const USERNS_PROCFS_PROBE: &str = "unshare --user --map-root-user --pid --fork --mount-proc true";

/// Decide whether bubblewrap is worth installing in this container.
///
/// Codex ships its own `bwrap` but prefers any `bwrap` it finds on `PATH`, so a system package does not add a sandbox — it substitutes a different binary into one Codex would have run anyway.
/// That substitution is only safe where the procfs mount succeeds outright.  Where it does not, Codex depends on its own retry that drops `--proc`, and that retry is keyed to the wording its bundled build emits, so a distro `bwrap` fails for real instead.
///
/// Only an exit 0 is a yes.  A missing `unshare` and any other failure both leave the verdict unknown, and skipping is the safe answer either way, since Codex is not left without a sandbox by the skip.
///
/// This gate only governs what cella installs.  It cannot help where the image already ships bubblewrap, which the `common-utils` dev container Feature does on every base image that includes it.
///
/// Runs as the remote user, since that is who will run Codex and therefore bubblewrap.
async fn bubblewrap_is_usable(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    probed_env: Option<&ProbedEnv>,
) -> bool {
    let probe = client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: tool_shell_cmd(probed_env, USERNS_PROCFS_PROBE),
                user: Some(remote_user.to_string()),
                env: tool_exec_env(probed_env),
                working_dir: None,
            },
        )
        .await;

    match probe {
        Ok(result) if result.exit_code == 0 => true,
        Ok(result) if result.exit_code == SHELL_COMMAND_NOT_FOUND => {
            debug!(
                "Skipping the bubblewrap install: unshare is not available to tell whether this container can mount a procfs in a user namespace. Codex will use the `bwrap` it bundles."
            );
            false
        }
        _ => {
            debug!(
                "Skipping the bubblewrap install: this container cannot mount a procfs in a user namespace, so bubblewrap would not run. Codex will use the `bwrap` it bundles."
            );
            false
        }
    }
}

/// What the sandbox probe's exit status says about the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SandboxProbe {
    /// The sandbox set itself up, so Codex can use it.
    Healthy,
    /// The shell never found `codex`, so nothing was probed.
    BinaryMissing,
    /// `codex sandbox` failed on a clap usage error, so this Codex version does not accept the probe command.
    Unsupported,
    /// Codex is there but the sandbox could not set itself up.
    Degraded,
}

/// Read the probe's outcome off its exit status.
///
/// A 127 says the shell never found `codex` at all, which is a PATH or install problem rather than a sandbox one, so it has to stay distinguishable from a sandbox that really is degraded.
/// A 2 says clap rejected the arguments before Codex ever tried to sandbox anything — an old Codex without the `sandbox` subcommand, or a changed CLI surface — which is also not a sandbox failure.
/// An exec that could not run at all is reported as degraded, matching the conservative reading the caller had before this split.
const fn classify_sandbox_probe(probe: Result<&ExecResult, &BackendError>) -> SandboxProbe {
    match probe {
        Ok(result) if result.exit_code == 0 => SandboxProbe::Healthy,
        Ok(result) if result.exit_code == SHELL_COMMAND_NOT_FOUND => SandboxProbe::BinaryMissing,
        Ok(result) if result.exit_code == CLAP_USAGE_ERROR => SandboxProbe::Unsupported,
        _ => SandboxProbe::Degraded,
    }
}

/// Probe the sandbox Codex actually uses, warning when it does not come up.
///
/// `bubblewrap_is_usable` only governs cella's own package batch, so this is what catches a `bwrap` that reached `PATH` by another route — most often the `common-utils` Feature baked into the base image.
/// Such a binary overrides the one Codex bundles, which is why a container can fail here even though cella installed nothing.
///
/// Probing the real thing rather than a `bwrap` binary on `PATH` avoids both failure modes of a presence check: a `bwrap` that exists but cannot run, and a working sandbox driven by the copy Codex vendors alongside its own binary.
/// A missing `codex` binary is a PATH or install problem rather than a sandbox one, so it gets its own message.
/// A pinned Codex old enough to lack the `sandbox` subcommand also gets its own message, since that failure is a version mismatch rather than a sandbox one.
///
/// Runs as the remote user, since that is who will run Codex.
/// Requires Codex to be installed, so callers must invoke this after the install step.
pub async fn check_codex_sandbox(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    probed_env: Option<&ProbedEnv>,
) -> bool {
    let probe = client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: tool_shell_cmd(probed_env, CODEX_SANDBOX_PROBE),
                user: Some(remote_user.to_string()),
                env: tool_exec_env(probed_env),
                working_dir: None,
            },
        )
        .await;

    match classify_sandbox_probe(probe.as_ref()) {
        SandboxProbe::Healthy => true,
        SandboxProbe::BinaryMissing => {
            warn!("Could not probe the Codex sandbox: the codex binary was not found on PATH.");
            false
        }
        SandboxProbe::Unsupported => {
            warn!(
                "Could not probe the Codex sandbox: this Codex version did not accept the probe command."
            );
            false
        }
        SandboxProbe::Degraded => {
            warn!(
                "The Codex sandbox did not start in this container; a bwrap on PATH may be overriding the one Codex bundles. Reproduce with: codex sandbox -- /bin/true"
            );
            false
        }
    }
}

/// Install `OpenAI` Codex CLI inside the container via npm.
///
/// Checks if Codex is already installed before running `npm install -g @openai/codex`.  Caller must ensure Node.js/npm are available and the global prefix is writable by the remote user before calling this.
///
/// The sandbox probe is not run here.  It needs a `codex` that the remote user's login shell can actually reach, and on a redirected npm prefix that only becomes true once `verified_install_step` has symlinked the binary into `/usr/local/bin`, so the caller probes after that step instead.
///
/// Returns `Some(ExecResult)` when npm was invoked (success or non-zero),
/// and `None` when Codex is already present at the requested version.
/// Backend errors are flattened into a synthetic `ExecResult` with exit
/// code `-1` so all failure modes share one shape.
pub async fn install_codex(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    settings: &cella_config::settings::Codex,
    probed_env: Option<&ProbedEnv>,
) -> Option<ExecResult> {
    let already_installed = is_npm_tool_installed(
        client,
        container_id,
        remote_user,
        "codex",
        &settings.version,
        probed_env,
    )
    .await;

    if already_installed {
        None
    } else {
        debug!("Installing Codex ({})...", settings.version);
        Some(
            npm_install_global(
                client,
                container_id,
                remote_user,
                "@openai/codex",
                &settings.version,
                probed_env,
            )
            .await
            .unwrap_or_else(|e| ExecResult {
                exit_code: -1,
                stdout: String::new(),
                stderr: e.to_string(),
            }),
        )
    }
}

// ── Gemini ───────────────────────────────────────────────────────────────────

/// Install Google Gemini CLI inside the container via npm.
///
/// Checks if already installed, then runs `npm install -g @google/gemini-cli`.
/// Caller must ensure Node.js/npm are available and the global prefix is
/// writable by the remote user before calling this.
///
/// Returns `Some(ExecResult)` when npm was invoked (success or non-zero),
/// and `None` when Gemini CLI is already present at the requested version.
/// Backend errors are flattened into a synthetic `ExecResult` with exit
/// code `-1` so all failure modes share one shape.
pub async fn install_gemini(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    settings: &cella_config::settings::Gemini,
    probed_env: Option<&ProbedEnv>,
) -> Option<ExecResult> {
    if is_npm_tool_installed(
        client,
        container_id,
        remote_user,
        "gemini",
        &settings.version,
        probed_env,
    )
    .await
    {
        return None;
    }

    debug!("Installing Gemini CLI ({})...", settings.version);
    Some(
        npm_install_global(
            client,
            container_id,
            remote_user,
            "@google/gemini-cli",
            &settings.version,
            probed_env,
        )
        .await
        .unwrap_or_else(|e| ExecResult {
            exit_code: -1,
            stdout: String::new(),
            stderr: e.to_string(),
        }),
    )
}

// ── Claude Code config helpers ───────────────────────────────────────────────

/// Create a symlink from the host's `.claude` path to the container's so that
/// hardcoded paths in plugin manifests (`installed_plugins.json`, `known_marketplaces.json`)
/// resolve transparently.
///
/// Example: host home `/home/node`, container home `/home/vscode`:
///   `/home/node/.claude` -> `/home/vscode/.claude`
pub async fn create_claude_home_symlink(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
) {
    let Some(host_home) = cella_env::claude_code::host_home() else {
        return;
    };
    let container_home = cella_env::claude_code::container_home(remote_user);

    let host_home_str = host_home.to_string_lossy();
    if *host_home_str == container_home {
        return;
    }

    let claude_target = format!("{container_home}/.claude");
    let claude_link = format!("{host_home_str}/.claude");
    let cmd = format!("mkdir -p {host_home_str} && ln -sfn {claude_target} {claude_link}");

    let _ = client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec!["sh".into(), "-c".into(), cmd],
                user: Some("root".into()),
                env: None,
                working_dir: None,
            },
        )
        .await;
}

/// Populate the tmpfs-backed `~/.claude/plugins/` directory.
///
/// Plugin content (`cache/`, `data/`, `marketplaces/`) is symlinked to the
/// hidden host mount at `/tmp/.cella/host-plugins/` and stays shared. The two
/// manifests cannot be symlinked — their absolute paths differ per container —
/// so they are *computed on the host* through the same codec the live sync uses
/// and uploaded.
///
/// Computing them here rather than rewriting them in-container with `sed` is
/// what makes the seed and the agent agree. A raw substitution rewrites any
/// matching substring, so a workspace of `/src/app` also mangles a foreign
/// entry for `/src/application` — which `PathMap` then rejects at the component
/// boundary, letting the normalized diff push a spurious change to the host
/// manifest — and it breaks outright on a path containing `&` or `|`.
pub async fn setup_plugin_manifests(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
) {
    let container_home = cella_env::claude_code::container_home(remote_user);
    let plugins_dir = format!("{container_home}/.claude/plugins");
    let host_plugins_mount = "/tmp/.cella/host-plugins";

    // Ask the container, not the host. Asking the host gets both cases wrong:
    // with no bind there is no directory to chown, so every `up` warns; and on
    // a container created before the host had any plugin, `~/.claude/plugins`
    // resolves through the `~/.claude` bind to the host's own tree, where
    // seeding would overwrite the host manifests with container-local paths.
    //
    // cella adds this bind and the tmpfs shadowing `~/.claude/plugins`
    // together, so the bind is a good proxy for the tmpfs being there. It is a
    // proxy and not a guarantee: on the compose path a base file declaring its
    // own mount at that target drops cella's tmpfs and keeps the bind.
    if !container_dir_exists(client, container_id, host_plugins_mount).await {
        return;
    }

    // Symlink everything except the two manifests.
    let script = format!(
        concat!(
            "[ -d \"{host}\" ] || exit 0; ",
            "for item in \"{host}\"/* \"{host}\"/.*; do ",
            "  [ -e \"$item\" ] || continue; ",
            "  name=$(basename \"$item\"); ",
            "  case \"$name\" in ",
            "    .|..|installed_plugins.json|known_marketplaces.json) continue ;; ",
            "    *) ln -sfn \"$item\" \"{dir}/$name\" ;; ",
            "  esac; ",
            "done",
        ),
        host = host_plugins_mount,
        dir = plugins_dir,
    );
    let _ = client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec!["sh".into(), "-c".into(), script],
                user: Some("root".into()),
                env: None,
                working_dir: None,
            },
        )
        .await;

    upload_seeded_manifests(client, container_id, remote_user, &plugins_dir).await;

    // Non-recursive on purpose. Everything else in here is a symlink into the
    // `/tmp/.cella/host-plugins` bind, and `chown` dereferences symlinks unless
    // told not to — `-R` would rewrite the ownership of the host's own plugin
    // files on any implementation that does not default to `-P`.
    // `upload_seeded_manifests` chowns the two real files it writes.
    chown_path_in_container(client, container_id, remote_user, &plugins_dir).await;
}

/// Compute both manifests for this container and upload them.
async fn upload_seeded_manifests(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    plugins_dir: &str,
) {
    let Some(host_plugins) = cella_env::claude_code::host_plugins_dir() else {
        return;
    };
    let Some(host_claude) = cella_env::claude_code::host_claude_dir() else {
        return;
    };
    let map = cella_env::claude_code::PathMap {
        claude: (
            cella_env::claude_code::claude_dir_for_user(remote_user),
            host_claude.to_string_lossy().into_owned(),
        ),
        workspace: pinned_workspace_pair(client, container_id).await,
    };

    let files: Vec<FileToUpload> = [SyncDoc::InstalledPlugins, SyncDoc::KnownMarketplaces]
        .into_iter()
        .filter_map(|doc| {
            let content = seeded_manifest(doc, &host_plugins, &map)?;
            Some(FileToUpload {
                path: format!("{plugins_dir}/{}", doc.file_name()),
                content: content.into_bytes(),
                mode: 0o600,
            })
        })
        .collect();
    if files.is_empty() {
        return;
    }
    if let Err(e) = client.upload_files(container_id, &files).await {
        warn!("Failed to seed plugin manifests: {e}");
        return;
    }
    for file in &files {
        chown_path_in_container(client, container_id, remote_user, &file.path).await;
    }
}

/// One manifest, host file → this container's on-disk form.
fn seeded_manifest(
    doc: SyncDoc,
    host_plugins: &std::path::Path,
    map: &cella_env::claude_code::PathMap,
) -> Option<String> {
    let raw = std::fs::read_to_string(host_plugins.join(doc.file_name())).ok()?;
    let canonical = cella_env::claude_code::to_canonical(doc, &raw, None)?;
    // A manifest last written by a container running as a different user still
    // carries that user's home; repair it to the host's before localizing.
    let repaired = cella_env::claude_code::repair_claude_home(&canonical, &map.claude.1);
    Some(cella_env::claude_code::to_local(doc, &repaired, Some(map)))
}

/// The workspace pair pinned into the container's environment at create time.
///
/// Read back from the container rather than recomputed, so the seed and the
/// agent's `PathMap` are provably the same mapping. Absent when the workspace
/// has no host bind behind it, in which case `projectPath` is left alone.
async fn pinned_workspace_pair(
    client: &dyn ContainerBackend,
    container_id: &str,
) -> Option<(String, String)> {
    let result = client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec![
                    "sh".into(),
                    "-c".into(),
                    "printf '%s\\n%s\\n' \"$CELLA_CONTAINER_WORKSPACE\" \"$CELLA_HOST_WORKSPACE\""
                        .into(),
                ],
                user: None,
                env: None,
                working_dir: None,
            },
        )
        .await
        .ok()?;
    let mut lines = result.stdout.lines();
    let container = lines.next()?.trim();
    let host = lines.next()?.trim();
    (!container.is_empty() && !host.is_empty()).then(|| (container.to_string(), host.to_string()))
}

// ── Tool config path pre-creation ────────────────────────────────────────────

/// Pre-create missing tool config files and directories on the host.
///
/// Must be called before [`build_tool_config_mount_specs`] so the `host_*`
/// detection functions find the paths and emit bind-mount specs.
pub fn ensure_tool_config_paths(settings: &cella_config::CellaConfig) {
    let Some(home) = cella_env::paths::home_dir() else {
        warn!("cannot determine HOME; skipping tool config path creation");
        return;
    };
    ensure_tool_config_paths_in(&home, settings);
}

fn ensure_tool_config_paths_in(home: &std::path::Path, settings: &cella_config::CellaConfig) {
    if settings.tools.claude_code.forward_config {
        ensure_file(&home.join(".claude.json"), "{}");
        ensure_dir(&home.join(".claude"));
    }

    if settings.tools.codex.forward_config {
        ensure_dir(&home.join(".codex"));
    }

    if settings.tools.gemini.forward_config {
        ensure_dir(&home.join(".gemini"));
    }

    if settings.tools.nvim.forward_config && settings.tools.nvim.config_path.is_none() {
        ensure_dir(&home.join(".config").join("nvim"));
    }

    if settings.tools.tmux.forward_config && settings.tools.tmux.config_path.is_none() {
        ensure_file(&home.join(".tmux.conf"), "");
    }
}

fn ensure_file(path: &std::path::Path, content: &str) {
    use std::fs::OpenOptions;
    use std::io::Write;

    if path.is_file() {
        return;
    }
    if path.exists() {
        warn!(
            "{} exists but is not a regular file; tool config mount may not work",
            path.display()
        );
        return;
    }
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        warn!("cannot create parent directory {}: {e}", parent.display());
        return;
    }
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut f) => {
            if let Err(e) = f.write_all(content.as_bytes()) {
                warn!("cannot write to {}: {e}", path.display());
                return;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Err(e) =
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                {
                    warn!("cannot set permissions on {}: {e}", path.display());
                }
            }
            debug!("created {}", path.display());
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => warn!("cannot create {}: {e}", path.display()),
    }
}

fn ensure_dir(path: &std::path::Path) {
    if path.is_dir() {
        return;
    }
    if path.exists() {
        warn!(
            "{} exists but is not a directory; tool config mount may not work",
            path.display()
        );
        return;
    }
    match std::fs::create_dir_all(path) {
        Ok(()) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Err(e) =
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                {
                    warn!("cannot set permissions on {}: {e}", path.display());
                }
            }
            debug!("created {}", path.display());
        }
        Err(e) => warn!("cannot create {}: {e}", path.display()),
    }
}

// ── Tool config mounts ───────────────────────────────────────────────────────

/// Build bind/tmpfs mount specs for tool config directories (Claude Code, Codex, Gemini, nvim, tmux).
///
/// Returns a [`Vec<MountSpec>`] rather than mutating [`cella_backend::CreateContainerOptions`]
/// so that both the single-container and compose paths can reuse the same decision logic.
pub fn build_tool_config_mount_specs(
    settings: &cella_config::CellaConfig,
    remote_user: &str,
) -> Vec<MountSpec> {
    let mut out = Vec::new();

    // Claude Code: ~/.claude/ (directory) only.
    //
    // `~/.claude.json` is intentionally NOT bind-mounted as a single file: on
    // VirtioFS (OrbStack) a host atomic-replace (Claude Code rewrites it via
    // temp+rename on every config change) unlinks the backing inode, leaving a
    // ghost mountpoint (`-????????? ?` / `//deleted`) that the `claude` CLI
    // can't read. Instead it is seeded as a regular file at create time (see
    // `build_tool_config_seed_files`) and kept live via the daemon sync hub.
    // Directory mounts are immune — the directory inode is stable.
    if settings.tools.claude_code.forward_config
        && let Some(host_path) = cella_env::claude_code::host_claude_dir()
    {
        let target = cella_env::claude_code::claude_dir_for_user(remote_user);
        out.push(MountSpec::bind(
            host_path.to_string_lossy().to_string(),
            target.clone(),
        ));

        // Hidden mount for host plugins (backward sync access)
        if let Some(host_plugins) = cella_env::claude_code::host_plugins_dir() {
            out.push(MountSpec::bind(
                host_plugins.to_string_lossy().to_string(),
                "/tmp/.cella/host-plugins".to_string(),
            ));
            // tmpfs shadows the parent bind mount's plugins/ subdirectory
            out.push(MountSpec::tmpfs(format!("{target}/plugins")));
        }
    }

    // Codex: ~/.codex
    if settings.tools.codex.forward_config
        && let Some(host_path) = cella_env::codex::host_codex_dir()
    {
        out.push(MountSpec::bind(
            host_path.to_string_lossy().to_string(),
            cella_env::codex::container_codex_dir(remote_user),
        ));
    }

    // Gemini: ~/.gemini
    if settings.tools.gemini.forward_config
        && let Some(host_path) = cella_env::gemini::host_gemini_dir()
    {
        out.push(MountSpec::bind(
            host_path.to_string_lossy().to_string(),
            cella_env::gemini::container_gemini_dir(remote_user),
        ));
    }

    // Nvim: ~/.config/nvim
    if settings.tools.nvim.forward_config
        && let Some(host_path) =
            cella_env::nvim::host_nvim_config_dir(settings.tools.nvim.config_path.as_deref())
    {
        out.push(MountSpec::bind(
            host_path.to_string_lossy().to_string(),
            cella_env::nvim::container_nvim_config_dir(remote_user),
        ));
    }

    // Tmux: ~/.config/tmux/ (directory) only. `~/.tmux.conf` is seeded as a
    // regular file at create time rather than bind-mounted as a single file —
    // same VirtioFS ghost-on-atomic-replace bug as `~/.claude.json` (see
    // `build_tool_config_seed_files`).
    if settings.tools.tmux.forward_config
        && let Some(host_path) =
            cella_env::tmux::host_tmux_config_dir(settings.tools.tmux.config_path.as_deref())
    {
        out.push(MountSpec::bind(
            host_path.to_string_lossy().to_string(),
            cella_env::tmux::container_tmux_config_dir(remote_user),
        ));
    }

    out
}

// ── Tool config env ──────────────────────────────────────────────────────────

/// Build create-time env entries that a tool's *default* behaviour needs, which the user may override.
///
/// The counterpart to [`tool_config_env_vars`], which emits pins: cella-internal `CELLA_*` values the agent protocol depends on, where an override breaks sync rather than customising it.
/// These are ordinary knobs belonging to the tool itself, so callers weigh them against the user's `containerEnv` and let the user win.
///
/// Currently only Codex, whose databases cannot live on the forwarded `~/.codex` — see the "Codex Databases: Container-Local" section of `docs/specs/ai-tool-integration.md` for why.
#[must_use]
pub fn build_tool_config_env_defaults(
    settings: &cella_config::CellaConfig,
    remote_user: &str,
) -> Vec<String> {
    let mut out = Vec::new();

    // Only meaningful while the host directory is forwarded: without that mount
    // `~/.codex` is already container-local and single-kernel.
    if settings.tools.codex.forward_config
        && settings.tools.codex.database == cella_config::settings::CodexDatabase::Container
    {
        out.push(format!(
            "CODEX_SQLITE_HOME={}",
            cella_env::codex::container_codex_db_dir(remote_user)
        ));
    }

    out
}

// ── Single-file config seeding (anti-ghost) ──────────────────────────────────

/// Build regular-file seed uploads for the single-file tool configs that are no
/// longer bind-mounted: `~/.claude.json` and `~/.tmux.conf`.
///
/// Reads each enabled config from the host and targets its container-side path
/// at mode `0o600`. A regular file copy cannot ghost when the host atomically
/// replaces the original (unlike a single-file `VirtioFS` bind mount), which is
/// the root-cause fix. `~/.claude.json` is additionally kept live by the daemon
/// sync hub once the container is running.
#[must_use]
pub fn build_tool_config_seed_files(
    settings: &cella_config::CellaConfig,
    remote_user: &str,
) -> Vec<FileToUpload> {
    let mut files = Vec::new();

    if settings.tools.claude_code.forward_config
        && let Some(host_path) = cella_env::claude_code::host_claude_json_path()
        && let Ok(content) = std::fs::read(&host_path)
    {
        files.push(FileToUpload {
            path: format!(
                "{}/.claude.json",
                cella_env::claude_code::container_home(remote_user)
            ),
            content,
            mode: 0o600,
        });
    }

    if settings.tools.tmux.forward_config
        && let Some(host_path) =
            cella_env::tmux::host_tmux_conf(settings.tools.tmux.config_path.as_deref())
        && let Ok(content) = std::fs::read(&host_path)
    {
        files.push(FileToUpload {
            path: cella_env::tmux::container_tmux_conf(remote_user),
            content,
            mode: 0o600,
        });
    }

    files
}

/// Container env vars required by forwarded Claude Code config.
///
/// `CELLA_SYNC_CLAUDE_CONFIG=1` opts the in-container agent into bidirectional
/// `~/.claude.json` sync; `CELLA_CLAUDE_JSON_PATH` pins the exact file the agent
/// must watch/write so it always matches the seeded path — even when the agent
/// daemon runs as a different user than `remote_user` (so `$HOME` would differ).
/// When plugin manifests are forwarded, `CELLA_PLUGINS_DIR` similarly pins the
/// container path and `CELLA_HOST_HOME` provides the reverse-rewrite target;
/// `CELLA_CONTAINER_WORKSPACE`/`CELLA_HOST_WORKSPACE` pin the workspace pair the
/// agent needs to translate `projectPath`.
/// Container env is immutable after create, so this is injected at create time
/// on both the single-container and compose paths.
///
/// These are pins, not defaults: the agent protocol depends on the exact values,
/// so callers inject them without weighing them against the user's
/// `containerEnv`. Tool-owned knobs the user may override belong in
/// [`build_tool_config_env_defaults`] instead.
#[must_use]
pub fn tool_config_env_vars(
    settings: &cella_config::CellaConfig,
    remote_user: &str,
    workspace: Option<(&str, &std::path::Path)>,
) -> Vec<String> {
    let host_plugins = cella_env::claude_code::host_plugins_dir();
    tool_config_env_vars_in(settings, remote_user, host_plugins.as_deref(), workspace)
}

/// Inner form of [`tool_config_env_vars`] taking the host plugins directory
/// explicitly, so the mapping is testable without touching the host filesystem.
///
/// The plugin vars are gated on `host_plugins` being present because that is the
/// same condition under which [`build_tool_config_mount_specs`] emits the hidden
/// host mount and the tmpfs shadow — env and mounts must not disagree. Deriving
/// the host home from that same path (`…/.claude/plugins` → `…`) keeps them in
/// lockstep by construction.
fn tool_config_env_vars_in(
    settings: &cella_config::CellaConfig,
    remote_user: &str,
    host_plugins: Option<&std::path::Path>,
    workspace: Option<(&str, &std::path::Path)>,
) -> Vec<String> {
    let mut env = Vec::new();
    if settings.tools.claude_code.forward_config {
        let container_home = cella_env::claude_code::container_home(remote_user);
        env.push("CELLA_SYNC_CLAUDE_CONFIG=1".to_string());
        env.push(format!(
            "CELLA_CLAUDE_JSON_PATH={container_home}/.claude.json"
        ));
        if let Some(host_home) = host_plugins
            .and_then(std::path::Path::parent)
            .and_then(std::path::Path::parent)
        {
            env.push(format!(
                "CELLA_PLUGINS_DIR={container_home}/.claude/plugins"
            ));
            env.push(format!("CELLA_HOST_HOME={}", host_home.display()));
        }
        // The workspace pair lets the agent translate `projectPath` in
        // `installed_plugins.json`. Gated on both halves being known: a
        // container whose workspace isn't bind-mounted from a host directory
        // gets no mapping rather than a half-wrong one.
        if let Some((container_workspace, host_workspace)) = workspace {
            env.push(format!("CELLA_CONTAINER_WORKSPACE={container_workspace}"));
            env.push(format!("CELLA_HOST_WORKSPACE={}", host_workspace.display()));
        }
    }
    env
}

/// Seed single-file tool configs into a freshly-created container as regular
/// files (see [`build_tool_config_seed_files`]).
///
/// Any file already present in the container is left untouched, so an
/// agent-applied `~/.claude.json` update (Layer B) is never clobbered by the
/// stale host snapshot. Best-effort: failures are logged, never fatal.
pub async fn seed_tool_config_files(
    client: &dyn ContainerBackend,
    container_id: &str,
    settings: &cella_config::CellaConfig,
    remote_user: &str,
    progress: &ProgressSender,
) {
    // The step lives here rather than at the call sites so that it follows the
    // file list this function owns, and so every caller reports it identically.
    let files = build_tool_config_seed_files(settings, remote_user);
    if files.is_empty() {
        return;
    }

    seed_files_into_container(client, container_id, remote_user, files, progress).await;
}

async fn seed_files_into_container(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    files: Vec<FileToUpload>,
    progress: &ProgressSender,
) {
    let mut to_upload = Vec::with_capacity(files.len());
    for file in files {
        if container_file_exists(client, container_id, &file.path).await {
            debug!("seed: {} already present in container, skipping", file.path);
        } else {
            to_upload.push(file);
        }
    }

    if to_upload.is_empty() {
        return;
    }

    // Below the filter, not above it: whether there is container work to do is
    // decided here, not by the host-side file list.
    let step = progress.step("Seeding tool configuration...");
    match client.upload_files(container_id, &to_upload).await {
        Ok(()) => {
            chown_uploaded_files_and_parents(client, container_id, remote_user, &to_upload).await;
            debug!(
                "Seeded {} tool config file(s) into container",
                to_upload.len()
            );
        }
        Err(e) => warn!("Failed to seed tool config files: {e}"),
    }
    step.finish();
}

/// Chown each uploaded file and its parent directories back to `remote_user`.
///
/// Tar extraction runs as root, so files land root-owned. Additionally,
/// `create_tar_archive` includes directory entries with root ownership that
/// clobber the UID-remapped home directory. This chowns both files and their
/// unique parent directories.
///
/// Every chown here is non-recursive, and that is load-bearing rather than an
/// optimization. `create_tar_archive` skips top-level components, so the only
/// directory entry it can write for `~/.claude.json` is the home directory
/// itself — there is no nested content to repair. Recursing from `/home/<user>`
/// would instead walk every forwarded tool config tree bind-mounted beneath it
/// (`~/.claude`, `~/.codex`, `~/.gemini`, `~/.config/nvim`), costing minutes per
/// `up` on a remote filesystem.
///
/// Cost is the lesser problem. Wherever UID remap is skipped — a `root` or
/// numeric `remoteUser`, or any non-Linux host, see `uid_image` — the container
/// user's UID is not the host user's, so recursing rewrites the ownership of
/// the host's own config files through those bind mounts.
async fn chown_uploaded_files_and_parents(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    files: &[FileToUpload],
) {
    for file in files {
        chown_path_in_container(client, container_id, remote_user, &file.path).await;
    }

    // Every ancestor up to the home directory, not just the direct parent: tar
    // extraction creates the intermediate ones implicitly and root-owned, and
    // with no `-R` anywhere nothing else would repair them. The walk stops at
    // the home directory so it never reaches `/home` or `/`.
    //
    // This assumes no seed path sits beneath a forwarded mount. Both of today's
    // do not (`~/.claude.json` and `~/.tmux.conf` are directly in `$HOME`); a
    // seed file under, say, `~/.config/nvim` would have this chown the host's
    // own directory.
    let home = cella_env::claude_code::container_home(remote_user);
    let home_path = std::path::Path::new(&home);
    let mut parents: Vec<&str> = Vec::new();
    for file in files {
        let mut current = std::path::Path::new(&file.path).parent();
        while let Some(dir) = current {
            if !dir.starts_with(home_path) {
                break;
            }
            let Some(dir_str) = dir.to_str() else { break };
            parents.push(dir_str);
            if dir == home_path {
                break;
            }
            current = dir.parent();
        }
    }
    parents.sort_unstable();
    parents.dedup();
    for parent in parents {
        chown_path_in_container(client, container_id, remote_user, parent).await;
    }
}

/// Whether `path` exists as a directory inside the container.
async fn container_dir_exists(
    client: &dyn ContainerBackend,
    container_id: &str,
    path: &str,
) -> bool {
    matches!(
        client
            .exec_command(
                container_id,
                &ExecOptions {
                    cmd: vec!["test".to_string(), "-d".to_string(), path.to_string()],
                    user: None,
                    env: None,
                    working_dir: None,
                },
            )
            .await,
        Ok(r) if r.exit_code == 0
    )
}

/// Whether `path` exists as a regular file inside the container.
async fn container_file_exists(
    client: &dyn ContainerBackend,
    container_id: &str,
    path: &str,
) -> bool {
    matches!(
        client
            .exec_command(
                container_id,
                &ExecOptions {
                    cmd: vec!["test".to_string(), "-f".to_string(), path.to_string()],
                    user: None,
                    env: None,
                    working_dir: None,
                },
            )
            .await,
        Ok(r) if r.exit_code == 0
    )
}

// ── Verify & symlink ─────────────────────────────────────────────────────────

/// Outcome of checking whether a tool is callable through `cella exec`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// `<shell> -lc "command -v <bin>"` returned exit 0 — the tool is on the
    /// same PATH that `cella exec` uses. Contains the resolved path so callers
    /// can confirm that the installed binary, rather than a foreign copy,
    /// resolves first.
    Reachable(String),
    /// The `-lc` probe failed but a login+interactive probe (`-lic`) found the
    /// binary at the contained absolute path. Caller may choose to symlink it
    /// into `/usr/local/bin` so that the `-lc` wrap `cella exec` uses can
    /// find it next time.
    InstalledElsewhere(String),
    /// Neither probe located the binary. The installer did not produce a
    /// reachable file.
    NotInstalled,
    /// A probe exited 0 but what the shell resolved is not an absolute path.
    /// An rc file that aliases the tool makes `command -v` answer
    /// `alias <bin>='...'`, and a shell function answers with its own name.
    /// Carries that answer so the failure can name what shadowed the binary.
    /// Never used as a symlink source.
    Unresolved(String),
    /// A backend error prevented verification from running. Treated as a
    /// hard failure because we cannot tell the user whether the install
    /// worked.
    ProbeError(String),
}

/// Sentinel that brackets a probe's answer on stdout.
///
/// Same device as the environment probe in `cella-orchestrator`: the command
/// runs under a login shell, so whatever the startup files print lands on the
/// same stdout as the answer. A fixed string is enough here because the
/// payload is a single path rather than arbitrary environment values.
const PROBE_MARKER: &str = "__cella_command_v__";

/// The shell snippet each probe runs.
///
/// Nothing here is specific to one shell's syntax: `shell` is whatever the
/// remote user's login shell is, which `detect_shell` reads from `$SHELL` or
/// `/etc/passwd` and need not be POSIX. `printf` is used rather than
/// `echo -n`, which prints `-n` literally under dash.
fn command_v_probe(binary: &str) -> String {
    format!("printf '%s' '{PROBE_MARKER}'; command -v {binary}; printf '%s' '{PROBE_MARKER}'")
}

/// Resolve only an executable file, past aliases and shell functions.
///
/// The selected login shell may be fish, so it only launches `sh` with a
/// quoted script. The script itself uses POSIX syntax supported by sh, dash,
/// bash and `BusyBox`, and inherits the login shell's effective `PATH`.
fn executable_path_probe(binary: &str) -> String {
    let escaped_binary = binary.replace('\'', "'\\''");
    format!(
        "printf '%s' '{PROBE_MARKER}'; command sh -c 'unalias \"$1\" 2>/dev/null; unset -f \"$1\" 2>/dev/null; command -v \"$1\"' sh '{escaped_binary}'; printf '%s' '{PROBE_MARKER}'"
    )
}

/// What one probe answered.
enum ProbeAnswer {
    /// An absolute path, usable both as an answer and as a symlink source.
    Path(String),
    /// Nothing between the markers: this shell does not resolve the name.
    NotFound,
    /// Something that is not a path.
    Unresolved(String),
}

/// Read one probe's answer.
///
/// The markers make the exit status uninformative — it belongs to the closing
/// `printf` — so "not found" is an empty answer rather than a non-zero exit.
/// A non-zero exit means the shell itself did not run the snippet, which is
/// also nothing found.
fn classify_probe(result: &ExecResult) -> ProbeAnswer {
    if result.exit_code != 0 {
        return ProbeAnswer::NotFound;
    }
    let answer = probe_payload(&result.stdout);
    if answer.is_empty() {
        return ProbeAnswer::NotFound;
    }
    resolved_executable_path(&result.stdout).map_or_else(
        || ProbeAnswer::Unresolved(answer.to_string()),
        ProbeAnswer::Path,
    )
}

/// The probe's answer with the markers and any surrounding shell output
/// removed. Falls back to the whole of `stdout` when the markers are absent,
/// so a shell that mangles the wrapping is no worse off than before it.
fn probe_payload(stdout: &str) -> &str {
    match (stdout.find(PROBE_MARKER), stdout.rfind(PROBE_MARKER)) {
        (Some(open), Some(close)) if close >= open + PROBE_MARKER.len() => {
            &stdout[open + PROBE_MARKER.len()..close]
        }
        _ => stdout,
    }
    .trim()
}

/// The absolute path a probe resolved, or `None` when it answered with
/// something that cannot be executed or symlinked.
fn resolved_executable_path(stdout: &str) -> Option<String> {
    let line = probe_payload(stdout)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())?;
    line.starts_with('/').then(|| line.to_string())
}

async fn run_command_probe(
    client: &dyn ContainerBackend,
    container_id: &str,
    user: &str,
    shell: &str,
    login_arg: &str,
    command: String,
    env: Option<Vec<String>>,
) -> Result<ProbeAnswer, BackendError> {
    client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec![shell.to_string(), login_arg.to_string(), command],
                user: Some(user.to_string()),
                env,
                working_dir: None,
            },
        )
        .await
        .map(|result| classify_probe(&result))
}

/// Probe one login mode, retrying non-path answers without aliases or
/// functions before deciding that the answer cannot name an executable.
async fn resolve_login_probe(
    client: &dyn ContainerBackend,
    container_id: &str,
    user: &str,
    shell: &str,
    login_arg: &str,
    binary: &str,
    env: Option<Vec<String>>,
) -> Result<ProbeAnswer, BackendError> {
    let answer = run_command_probe(
        client,
        container_id,
        user,
        shell,
        login_arg,
        command_v_probe(binary),
        env.clone(),
    )
    .await?;
    let ProbeAnswer::Unresolved(original) = answer else {
        return Ok(answer);
    };

    match run_command_probe(
        client,
        container_id,
        user,
        shell,
        login_arg,
        executable_path_probe(binary),
        env,
    )
    .await?
    {
        ProbeAnswer::Path(path) => Ok(ProbeAnswer::Path(path)),
        ProbeAnswer::NotFound | ProbeAnswer::Unresolved(_) => Ok(ProbeAnswer::Unresolved(original)),
    }
}

/// Check whether `binary` is callable by a login shell, mirroring the exact
/// wrapping `cella exec` uses at `crates/cella-cli/src/commands/exec.rs`.
///
/// Passes `probed_env`'s `PATH` through `tool_exec_env` so the verification
/// decision matches the real env `cella exec` will pass to `docker exec`,
/// not a stricter default PATH.
pub async fn verify_tool_callable(
    client: &dyn ContainerBackend,
    container_id: &str,
    user: &str,
    shell: &str,
    binary: &str,
    probed_env: Option<&ProbedEnv>,
) -> VerifyOutcome {
    let env = tool_exec_env(probed_env);

    // 1. Login-shell probe — matches cella exec's `<shell> -lc ...` wrap.
    let unresolved = match Box::pin(resolve_login_probe(
        client,
        container_id,
        user,
        shell,
        "-lc",
        binary,
        env.clone(),
    ))
    .await
    {
        Ok(ProbeAnswer::Path(path)) => return VerifyOutcome::Reachable(path),
        Ok(ProbeAnswer::Unresolved(answer)) => Some(answer),
        Ok(ProbeAnswer::NotFound) => None,
        Err(e) => return VerifyOutcome::ProbeError(e.to_string()),
    };

    // 2. Login+interactive fallback — catches installers that only touched
    //    `.bashrc` / `.zshrc`, which `-lc` does not source.
    match Box::pin(resolve_login_probe(
        client,
        container_id,
        user,
        shell,
        "-lic",
        binary,
        env,
    ))
    .await
    {
        Ok(ProbeAnswer::Path(path)) => VerifyOutcome::InstalledElsewhere(path),
        Ok(ProbeAnswer::Unresolved(answer)) => VerifyOutcome::Unresolved(answer),
        Ok(ProbeAnswer::NotFound) => {
            unresolved.map_or(VerifyOutcome::NotInstalled, VerifyOutcome::Unresolved)
        }
        Err(e) => VerifyOutcome::ProbeError(e.to_string()),
    }
}

/// Symlink `source_path` to `/usr/local/bin/<binary>` as root.
///
/// `/usr/local/bin` is on the default PATH of every shell in every base image,
/// so placing a symlink there guarantees `cella exec <binary>` resolves.
///
/// Refuses to overwrite a regular file at the target (could be user- or
/// image-provided); replaces existing symlinks via `ln -sfn` so the operation
/// is idempotent across repeated `cella up` runs.
///
/// # Errors
///
/// Returns `Err` with a human-readable reason suitable for `step.fail` when:
///   * a non-symlink already exists at `/usr/local/bin/<binary>`;
///   * the backend exec call fails;
///   * the `ln` invocation exits non-zero.
pub async fn symlink_to_usr_local_bin(
    client: &dyn ContainerBackend,
    container_id: &str,
    binary: &str,
    source_path: &str,
) -> Result<(), String> {
    let target = format!("/usr/local/bin/{binary}");

    // Safety: refuse to overwrite a pre-existing regular file. Replacing a
    // symlink we (or a prior cella run) created is fine.
    let check_cmd = format!("if [ -e {target} ] && [ ! -L {target} ]; then echo regular; fi");
    match client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec!["sh".to_string(), "-c".to_string(), check_cmd],
                user: Some("root".to_string()),
                env: None,
                working_dir: None,
            },
        )
        .await
    {
        Ok(r) if r.stdout.contains("regular") => {
            return Err(format!("pre-existing {target} is not a symlink"));
        }
        Ok(_) => {}
        Err(e) => return Err(format!("pre-check failed: {e}")),
    }

    let link_cmd = format!("ln -sfn '{}' {target}", source_path.replace('\'', "'\\''"));
    match client
        .exec_command(
            container_id,
            &ExecOptions {
                cmd: vec!["sh".to_string(), "-c".to_string(), link_cmd],
                user: Some("root".to_string()),
                env: None,
                working_dir: None,
            },
        )
        .await
    {
        Ok(r) if r.exit_code == 0 => Ok(()),
        Ok(r) => Err(format!("ln exit {}: {}", r.exit_code, r.stderr.trim())),
        Err(e) => Err(format!("exec failed: {e}")),
    }
}

// ── Orchestration ────────────────────────────────────────────────────────────

/// Shared context for per-tool verified install steps. Bundles the
/// container-targeting args so `verified_install_step` stays under the
/// per-function argument limit and so `install_tools` does not repeat itself.
struct InstallCtx<'a> {
    client: &'a dyn ContainerBackend,
    container_id: &'a str,
    remote_user: &'a str,
    shell: &'a str,
    probed_env: Option<&'a ProbedEnv>,
    fallback_bin_dir: Option<&'a str>,
}

async fn executable_by_remote_user(ctx: &InstallCtx<'_>, path: &str) -> bool {
    let escaped_path = path.replace('\'', "'\\''");
    ctx.client
        .exec_command(
            ctx.container_id,
            &ExecOptions {
                cmd: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!("[ -x '{escaped_path}' ]"),
                ],
                user: Some(ctx.remote_user.to_string()),
                env: None,
                working_dir: None,
            },
        )
        .await
        .is_ok_and(|result| result.exit_code == 0)
}

async fn proactively_expose_fallback_binary(ctx: &InstallCtx<'_>, binary: &str) -> bool {
    let Some(dir) = ctx.fallback_bin_dir else {
        return false;
    };
    let fallback_path = format!("{dir}/{binary}");
    if !executable_by_remote_user(ctx, &fallback_path).await {
        return false;
    }

    debug!("{binary}: exposing redirected binary at {fallback_path} before verification");
    match symlink_to_usr_local_bin(ctx.client, ctx.container_id, binary, &fallback_path).await {
        Ok(()) => true,
        Err(error) => {
            debug!("{binary}: could not proactively symlink {fallback_path}: {error}");
            false
        }
    }
}

/// Confirm that a reachable binary is the redirected install.
///
/// `/usr/local/bin/<binary>` counts as ours only when this step successfully
/// created or re-pointed that symlink to the fallback binary. A pre-existing
/// regular file at the same path must not mask the pinned install.
fn verify_resolved_fallback(
    fallback_bin_dir: Option<&str>,
    binary: &str,
    resolved_path: &str,
    exposed_at_usr_local: bool,
) -> Result<(), String> {
    let Some(dir) = fallback_bin_dir else {
        return Ok(());
    };
    let fallback_path = format!("{dir}/{binary}");
    let usr_local_path = format!("/usr/local/bin/{binary}");
    if resolved_path == fallback_path || (exposed_at_usr_local && resolved_path == usr_local_path) {
        Ok(())
    } else {
        Err(format!(
            "installed to {fallback_path} but {resolved_path} resolves first"
        ))
    }
}

async fn symlink_and_reverify(
    ctx: &InstallCtx<'_>,
    binary: &str,
    source_path: &str,
    install_result: Option<&ExecResult>,
    step: PhaseChildHandle,
) -> bool {
    if let Err(error) =
        symlink_to_usr_local_bin(ctx.client, ctx.container_id, binary, source_path).await
    {
        step.fail(&render_failure_reason(
            install_result,
            &format!("symlink failed: {error}"),
        ));
        return false;
    }

    let second = verify_tool_callable(
        ctx.client,
        ctx.container_id,
        ctx.remote_user,
        ctx.shell,
        binary,
        ctx.probed_env,
    )
    .await;
    match second {
        VerifyOutcome::Reachable(path) => {
            if let Err(error) = verify_resolved_fallback(ctx.fallback_bin_dir, binary, &path, true)
            {
                step.fail(&render_failure_reason(install_result, &error));
                return false;
            }
            step.finish();
            true
        }
        other => {
            step.fail(&render_failure_reason(
                install_result,
                &format!("symlink created but still not reachable: {other:?}"),
            ));
            false
        }
    }
}

/// Finish a phase-child step after verifying the tool is callable via the same
/// login-shell wrap `cella exec` uses. When the binary is found outside that
/// environment, or is executable in `fallback_bin_dir`, attempts a
/// `/usr/local/bin` symlink and re-verifies. On any terminal failure, folds the
/// installer's exit code and stderr into the `step.fail` message so the user
/// sees why the `✗` appeared.
///
/// If `install_result` indicates the installer itself exited non-zero, the
/// step fails immediately without even asking `verify_tool_callable` — an
/// older copy of the binary may still be on `PATH` from a previous run, but
/// the upgrade the user asked for did not land.
async fn verified_install_step(
    ctx: &InstallCtx<'_>,
    binary: &str,
    install_result: Option<ExecResult>,
    step: PhaseChildHandle,
) -> bool {
    if matches!(install_result.as_ref(), Some(r) if r.exit_code != 0) {
        step.fail(&render_failure_reason(
            install_result.as_ref(),
            "installer exited non-zero",
        ));
        return false;
    }

    if install_result.is_none() {
        debug!("{binary}: install was idempotent, verifying reachability");
    }

    let exposed_at_usr_local = proactively_expose_fallback_binary(ctx, binary).await;

    let verify = verify_tool_callable(
        ctx.client,
        ctx.container_id,
        ctx.remote_user,
        ctx.shell,
        binary,
        ctx.probed_env,
    )
    .await;

    match verify {
        VerifyOutcome::Reachable(path) => {
            if let Err(error) =
                verify_resolved_fallback(ctx.fallback_bin_dir, binary, &path, exposed_at_usr_local)
            {
                step.fail(&render_failure_reason(install_result.as_ref(), &error));
                return false;
            }
            step.finish();
            true
        }
        VerifyOutcome::InstalledElsewhere(path) => {
            debug!("{binary}: found at {path} but not on login-shell PATH, symlinking");
            symlink_and_reverify(ctx, binary, &path, install_result.as_ref(), step).await
        }
        outcome @ (VerifyOutcome::NotInstalled | VerifyOutcome::Unresolved(_)) => {
            if let Some(dir) = ctx.fallback_bin_dir {
                let fallback_path = format!("{dir}/{binary}");
                if executable_by_remote_user(ctx, &fallback_path).await {
                    debug!(
                        "{binary}: executable at {fallback_path} but not on login-shell PATH, symlinking"
                    );
                    return symlink_and_reverify(
                        ctx,
                        binary,
                        &fallback_path,
                        install_result.as_ref(),
                        step,
                    )
                    .await;
                }
            }
            let reason = match outcome {
                VerifyOutcome::Unresolved(answer) => {
                    format!("`command -v {binary}` answered `{answer}`, not a path")
                }
                _ => "install did not produce a reachable binary".to_string(),
            };
            step.fail(&render_failure_reason(install_result.as_ref(), &reason));
            false
        }
        VerifyOutcome::ProbeError(e) => {
            step.fail(&render_failure_reason(
                install_result.as_ref(),
                &format!("verification failed: {e}"),
            ));
            false
        }
    }
}

/// Compose the `step.fail` reason string. When the installer exited non-zero,
/// prefix with `"installer exit {code}: {stderr_first_line} — "` (stderr line
/// truncated for readability) and also `warn!` the full stderr so it is
/// captured by tracing consumers.
fn render_failure_reason(install_result: Option<&ExecResult>, reason: &str) -> String {
    match install_result {
        Some(r) if r.exit_code != 0 => {
            warn!(
                "Tool install failed (exit {}): {}\nstderr:\n{}",
                r.exit_code,
                reason,
                r.stderr.trim(),
            );
            let head = r.stderr.lines().next().unwrap_or("").trim();
            let head = &head[..head.floor_char_boundary(200)];
            if head.is_empty() {
                format!("installer exit {} — {reason}", r.exit_code)
            } else {
                format!("installer exit {}: {head} — {reason}", r.exit_code)
            }
        }
        _ => reason.to_string(),
    }
}

/// What to install and where.
pub struct InstallSpec<'a> {
    pub settings: &'a cella_config::CellaConfig,
    pub tools: &'a [ToolName],
    pub probed_env: Option<&'a HashMap<String, String>>,
}

/// Install the specified tools inside a container.
///
/// System packages are batch-installed in a single transaction before tool
/// setup begins, eliminating apt lock races between parallel branches.
/// Claude Code (curl-based) runs in parallel with npm-based tools (Codex,
/// Gemini). Codex and Gemini run sequentially to avoid npm global lock
/// contention. Antigravity CLI, Gemini API CLI, nvim, and tmux each run independently.
///
/// Returns the number of tools that failed to install.
pub async fn install_tools(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    shell: &str,
    spec: &InstallSpec<'_>,
    progress: &ProgressSender,
) -> usize {
    let (settings, tools, probed_env) = (spec.settings, spec.tools, spec.probed_env);
    if tools.is_empty() {
        return 0;
    }

    let has = |t: ToolName| tools.contains(&t);
    let needs_npm = has(ToolName::Codex) || has(ToolName::Gemini);

    // Reported separately from the install phase below: this runs before that
    // phase exists, and when it does shell out to the package manager it is the
    // longest un-attributable wait in `up`.
    let packages_step = progress.step("Checking system packages...");
    let (is_alpine, node_available) = install_system_packages(
        client,
        container_id,
        remote_user,
        probed_env,
        tools,
        needs_npm,
    )
    .await;
    packages_step.finish();

    let ctx = InstallCtx {
        client,
        container_id,
        remote_user,
        shell,
        probed_env,
        fallback_bin_dir: None,
    };

    let phase = progress.phase("Installing tools...");

    let antigravity_branch = install_antigravity_branch(&ctx, &phase, has(ToolName::Antigravity));
    let claude_branch =
        install_claude_branch(&ctx, &phase, settings, has(ToolName::ClaudeCode), is_alpine);
    let gemini_api_branch = install_gemini_api_branch(
        &ctx,
        &phase,
        has(ToolName::GeminiApi),
        &settings.tools.gemini_api.version,
    );
    let npm_branch = install_npm_branch(
        &ctx,
        &phase,
        settings,
        has(ToolName::Codex),
        has(ToolName::Gemini),
        needs_npm && !node_available,
    );
    let nvim_branch = install_fallible_branch(
        &ctx,
        &phase,
        "nvim",
        has(ToolName::Nvim),
        install_nvim(
            client,
            container_id,
            remote_user,
            &settings.tools.nvim.version,
        ),
    );
    let tmux_branch = install_fallible_branch(
        &ctx,
        &phase,
        "tmux",
        has(ToolName::Tmux),
        verify_tmux(client, container_id),
    );

    let (antigravity, claude, gemini_api, npm, nvim, tmux) = tokio::join!(
        antigravity_branch,
        claude_branch,
        gemini_api_branch,
        npm_branch,
        nvim_branch,
        tmux_branch
    );
    phase.finish();
    antigravity + claude + gemini_api + npm + nvim + tmux
}

/// Detect the container's package manager and batch-install all system
/// packages needed by the requested tools in a single transaction.
///
/// Returns `(is_alpine, node_available)`.
async fn install_system_packages(
    client: &dyn ContainerBackend,
    container_id: &str,
    remote_user: &str,
    probed_env: Option<&ProbedEnv>,
    tools: &[ToolName],
    needs_npm: bool,
) -> (bool, bool) {
    let pkg_mgr = pkg::detect_package_manager(client, container_id).await;
    let is_alpine = pkg_mgr.is_some_and(PackageManager::is_alpine);

    let npm_was_missing =
        needs_npm && !npm_available_on_path(client, container_id, remote_user, probed_env).await;

    if let Some(mgr) = pkg_mgr {
        let mut needed: Vec<&pkg::PackageSpec> = Vec::new();

        if npm_was_missing {
            needed.push(&pkg::NODEJS);
        }
        if tools.contains(&ToolName::Tmux) {
            needed.push(&pkg::TMUX);
        }
        if tools.contains(&ToolName::Codex)
            && bubblewrap_is_usable(client, container_id, remote_user, probed_env).await
        {
            needed.push(&pkg::BUBBLEWRAP);
        }
        if tools.contains(&ToolName::ClaudeCode) && is_alpine {
            needed.push(&pkg::LIBGCC);
            needed.push(&pkg::LIBSTDCPP);
            needed.push(&pkg::RIPGREP);
        }

        if !needed.is_empty()
            && let Err(e) = pkg::install_packages(client, container_id, mgr, &needed).await
        {
            warn!("Batch package install failed: {e}");
        }
    }

    let node_available = needs_npm
        && if npm_was_missing {
            npm_available_on_path(client, container_id, remote_user, probed_env).await
        } else {
            true
        };

    (is_alpine, node_available)
}

async fn install_antigravity_branch(
    ctx: &InstallCtx<'_>,
    phase: &cella_backend::progress::PhaseHandle,
    requested: bool,
) -> usize {
    if !requested {
        return 0;
    }
    let step = phase.step("Antigravity CLI");
    let result = install_antigravity(ctx).await;
    usize::from(!verified_install_step(ctx, "agy", result, step).await)
}

async fn install_claude_branch(
    ctx: &InstallCtx<'_>,
    phase: &cella_backend::progress::PhaseHandle,
    settings: &cella_config::CellaConfig,
    requested: bool,
    is_alpine: bool,
) -> usize {
    if !requested {
        return 0;
    }
    let step = phase.step("Claude Code");
    let result = install_claude_code(
        ctx.client,
        ctx.container_id,
        ctx.remote_user,
        &settings.tools.claude_code,
        is_alpine,
        ctx.probed_env,
    )
    .await;
    usize::from(!verified_install_step(ctx, "claude", result, step).await)
}

async fn install_gemini_api_branch(
    ctx: &InstallCtx<'_>,
    phase: &cella_backend::progress::PhaseHandle,
    requested: bool,
    version: &str,
) -> usize {
    if !requested {
        return 0;
    }
    let step = phase.step("Gemini API CLI");
    let result = install_gemini_api(ctx, version).await;
    usize::from(!verified_install_step(ctx, "gemini-api", result, step).await)
}

fn npm_install_env(probed_env: Option<&ProbedEnv>, setup: &NpmPrefixSetup) -> ProbedEnv {
    let mut env = probed_env.cloned().unwrap_or_default();
    if let Some(home) = &setup.home {
        env.insert("HOME".to_string(), home.clone());
    }
    if let Some(prefix) = &setup.redirected_prefix {
        env.insert("NPM_CONFIG_PREFIX".to_string(), prefix.clone());
        if let Some(path) = env.get_mut("PATH") {
            path.insert_str(0, &format!("{prefix}/bin:"));
        }
    }
    env
}

async fn install_npm_branch(
    ctx: &InstallCtx<'_>,
    phase: &cella_backend::progress::PhaseHandle,
    settings: &cella_config::CellaConfig,
    codex: bool,
    gemini: bool,
    node_unavailable: bool,
) -> usize {
    if node_unavailable {
        let mut f = 0;
        if codex {
            phase.step("Codex").fail("Node.js/npm not available");
            f += 1;
        }
        if gemini {
            phase.step("Gemini CLI").fail("Node.js/npm not available");
            f += 1;
        }
        return f;
    }
    if !codex && !gemini {
        return 0;
    }
    let npm_setup = ensure_writable_npm_prefix(
        ctx.client,
        ctx.container_id,
        ctx.remote_user,
        ctx.probed_env,
    )
    .await;
    let install_env = npm_install_env(ctx.probed_env, &npm_setup);
    let install_env = (!install_env.is_empty()).then_some(install_env);
    let fallback_bin_dir = npm_setup
        .redirected_prefix
        .as_ref()
        .map(|prefix| format!("{prefix}/bin"));
    let verification_ctx = InstallCtx {
        client: ctx.client,
        container_id: ctx.container_id,
        remote_user: ctx.remote_user,
        shell: ctx.shell,
        probed_env: ctx.probed_env,
        fallback_bin_dir: fallback_bin_dir.as_deref(),
    };
    let mut failures = 0;
    if codex {
        let step = phase.step("Codex");
        let r = install_codex(
            ctx.client,
            ctx.container_id,
            ctx.remote_user,
            &settings.tools.codex,
            install_env.as_ref(),
        )
        .await;
        if verified_install_step(&verification_ctx, "codex", r, step).await {
            // Whenever Codex ends up present — freshly installed or already there — the sandbox is probed and a degraded one warned about.
            // That warning describes the container rather than the install, so it is worth emitting on every run and not only on the run that installed Codex.
            check_codex_sandbox(
                ctx.client,
                ctx.container_id,
                ctx.remote_user,
                install_env.as_ref(),
            )
            .await;
        } else {
            failures += 1;
        }
    }
    if gemini {
        let step = phase.step("Gemini CLI");
        let r = install_gemini(
            ctx.client,
            ctx.container_id,
            ctx.remote_user,
            &settings.tools.gemini,
            install_env.as_ref(),
        )
        .await;
        if !verified_install_step(&verification_ctx, "gemini", r, step).await {
            failures += 1;
        }
    }
    failures
}

async fn install_fallible_branch(
    ctx: &InstallCtx<'_>,
    phase: &cella_backend::progress::PhaseHandle,
    binary: &str,
    requested: bool,
    install_future: impl Future<Output = Result<ExecResult, String>>,
) -> usize {
    if !requested {
        return 0;
    }
    let step = phase.step(binary);
    let ok = match install_future.await {
        Ok(r) => verified_install_step(ctx, binary, Some(r), step).await,
        Err(e) => {
            step.fail(&e);
            false
        }
    };
    usize::from(!ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Single-file config seeding ─────────────────────────────────────────

    #[test]
    fn tool_config_env_vars_opts_in_when_forwarding() {
        let settings = cella_config::CellaConfig::default();
        assert!(settings.tools.claude_code.forward_config, "precondition");
        assert_eq!(
            tool_config_env_vars_in(
                &settings,
                "vscode",
                Some(Path::new("/Users/alice/.claude/plugins")),
                None,
            ),
            vec![
                "CELLA_SYNC_CLAUDE_CONFIG=1".to_string(),
                "CELLA_CLAUDE_JSON_PATH=/home/vscode/.claude.json".to_string(),
                "CELLA_PLUGINS_DIR=/home/vscode/.claude/plugins".to_string(),
                "CELLA_HOST_HOME=/Users/alice".to_string(),
            ]
        );
    }

    #[test]
    fn tool_config_env_vars_pins_path_for_root_user() {
        // The agent may run as a different user than remote_user; pin the path
        // to remote_user's home regardless of the agent's $HOME.
        let settings = cella_config::CellaConfig::default();
        let env = tool_config_env_vars_in(
            &settings,
            "root",
            Some(Path::new("/Users/alice/.claude/plugins")),
            None,
        );
        assert!(env.contains(&"CELLA_CLAUDE_JSON_PATH=/root/.claude.json".to_string()));
        assert!(env.contains(&"CELLA_PLUGINS_DIR=/root/.claude/plugins".to_string()));
        assert!(env.contains(&"CELLA_HOST_HOME=/Users/alice".to_string()));
    }

    #[test]
    fn tool_config_env_vars_keeps_original_vars_without_plugins() {
        let settings = cella_config::CellaConfig::default();
        assert_eq!(
            tool_config_env_vars_in(&settings, "vscode", None, None),
            vec![
                "CELLA_SYNC_CLAUDE_CONFIG=1".to_string(),
                "CELLA_CLAUDE_JSON_PATH=/home/vscode/.claude.json".to_string(),
            ]
        );
    }

    #[test]
    fn tool_config_env_vars_empty_when_forwarding_off() {
        let mut settings = cella_config::CellaConfig::default();
        settings.tools.claude_code.forward_config = false;
        assert!(
            tool_config_env_vars_in(
                &settings,
                "vscode",
                Some(Path::new("/Users/alice/.claude/plugins")),
                None,
            )
            .is_empty()
        );
    }

    #[test]
    fn tool_config_env_vars_pins_the_workspace_pair() {
        let env = tool_config_env_vars_in(
            &cella_config::CellaConfig::default(),
            "vscode",
            Some(Path::new("/Users/alice/.claude/plugins")),
            Some(("/workspaces/cella", Path::new("/Users/alice/src/cella"))),
        );
        assert!(env.contains(&"CELLA_CONTAINER_WORKSPACE=/workspaces/cella".to_string()));
        assert!(env.contains(&"CELLA_HOST_WORKSPACE=/Users/alice/src/cella".to_string()));
    }

    #[test]
    fn tool_config_env_vars_omits_workspace_pair_when_unmapped() {
        let env = tool_config_env_vars_in(
            &cella_config::CellaConfig::default(),
            "vscode",
            Some(Path::new("/Users/alice/.claude/plugins")),
            None,
        );
        assert!(!env.iter().any(|v| v.starts_with("CELLA_HOST_WORKSPACE")));
        assert!(
            !env.iter()
                .any(|v| v.starts_with("CELLA_CONTAINER_WORKSPACE"))
        );
    }

    #[test]
    fn seed_files_empty_when_single_file_forwarding_off() {
        // Both single-file forwards disabled → no host reads, no seeds.
        let mut settings = cella_config::CellaConfig::default();
        settings.tools.claude_code.forward_config = false;
        settings.tools.tmux.forward_config = false;
        assert!(build_tool_config_seed_files(&settings, "vscode").is_empty());
    }

    #[test]
    fn claude_json_no_longer_bind_mounted() {
        // Regression guard for the ghost-file fix: the single-file claude.json
        // mount must never reappear in the mount specs.
        let settings = cella_config::CellaConfig::default();
        let specs = build_tool_config_mount_specs(&settings, "vscode");
        assert!(
            !specs
                .iter()
                .any(|s| s.target.ends_with("/.claude.json") || s.target.ends_with("/.tmux.conf")),
            "single-file claude.json/tmux.conf must be seeded, not bind-mounted: {specs:?}"
        );
    }

    // ── ToolName ───────────────────────────────────────────────────────────

    #[test]
    fn tool_name_from_config_name_roundtrip() {
        for tool in ToolName::ALL {
            assert_eq!(ToolName::from_config_name(tool.config_name()), Some(*tool));
        }
    }

    #[test]
    fn tool_name_from_binary_name_roundtrip() {
        for tool in ToolName::ALL {
            assert_eq!(ToolName::from_binary_name(tool.binary_name()), Some(*tool));
        }
    }

    #[test]
    fn tool_name_from_config_name_unknown() {
        assert_eq!(ToolName::from_config_name("vim"), None);
    }

    #[test]
    fn tool_name_all_has_seven_entries() {
        assert_eq!(ToolName::ALL.len(), 7);
    }

    #[test]
    fn tool_name_display() {
        assert_eq!(ToolName::Antigravity.to_string(), "Antigravity CLI");
        assert_eq!(ToolName::ClaudeCode.to_string(), "Claude Code");
        assert_eq!(ToolName::GeminiApi.to_string(), "Gemini API CLI");
        assert_eq!(ToolName::Nvim.to_string(), "nvim");
    }

    #[test]
    fn tool_name_binary_name_claude_maps_to_claude() {
        assert_eq!(ToolName::ClaudeCode.binary_name(), "claude");
    }

    #[test]
    fn tool_name_antigravity_maps_to_agy() {
        assert_eq!(
            ToolName::from_config_name("antigravity"),
            Some(ToolName::Antigravity)
        );
        assert_eq!(
            ToolName::from_binary_name("agy"),
            Some(ToolName::Antigravity)
        );
    }

    #[test]
    fn tool_name_gemini_api_mappings() {
        assert_eq!(
            ToolName::from_config_name("gemini-api"),
            Some(ToolName::GeminiApi)
        );
        assert_eq!(
            ToolName::from_binary_name("gemini-api"),
            Some(ToolName::GeminiApi)
        );
    }

    #[test]
    fn resolve_tool_names_valid() {
        let names = vec!["claude-code".to_string(), "nvim".to_string()];
        let result = resolve_tool_names(&names);
        assert_eq!(result, vec![ToolName::ClaudeCode, ToolName::Nvim]);
    }

    #[test]
    fn resolve_tool_names_skips_unknown() {
        let names = vec!["claude-code".to_string(), "vim".to_string()];
        let result = resolve_tool_names(&names);
        assert_eq!(result, vec![ToolName::ClaudeCode]);
    }

    #[test]
    fn resolve_tool_names_empty() {
        let result = resolve_tool_names(&[]);
        assert!(result.is_empty());
    }

    // ── normalize_nvim_version_tag ─────────────────────────────────────────

    #[test]
    fn normalize_nvim_bare_semver_gets_v_prefix() {
        assert_eq!(normalize_nvim_version_tag("0.10.3"), "v0.10.3");
        assert_eq!(normalize_nvim_version_tag("1.0.0"), "v1.0.0");
    }

    #[test]
    fn normalize_nvim_already_prefixed_unchanged() {
        assert_eq!(normalize_nvim_version_tag("v0.10.3"), "v0.10.3");
    }

    #[test]
    fn normalize_nvim_special_tags_unchanged() {
        assert_eq!(normalize_nvim_version_tag("stable"), "stable");
        assert_eq!(normalize_nvim_version_tag("nightly"), "nightly");
    }

    // ── is_nvim_installed / is_tmux_installed ──────────────────────────────

    #[tokio::test]
    async fn is_nvim_installed_returns_true_when_present() {
        let backend = MockBackend::new(vec![Ok(ok_exit(0))]);
        assert!(is_nvim_installed(&backend, "test-container", "vscode").await);
    }

    #[tokio::test]
    async fn is_nvim_installed_returns_false_when_absent() {
        let backend = MockBackend::new(vec![Ok(ok_exit(1))]);
        assert!(!is_nvim_installed(&backend, "test-container", "vscode").await);
    }

    #[tokio::test]
    async fn is_tmux_installed_returns_true_when_present() {
        let backend = MockBackend::new(vec![Ok(ok_exit(0))]);
        assert!(is_tmux_installed(&backend, "test-container", "vscode").await);
    }

    #[tokio::test]
    async fn is_tmux_installed_returns_false_when_absent() {
        let backend = MockBackend::new(vec![Ok(ok_exit(1))]);
        assert!(!is_tmux_installed(&backend, "test-container", "vscode").await);
    }

    // ── install_nvim ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn install_nvim_unsupported_arch() {
        let backend = MockBackend::new(vec![Ok(ok_stdout(0, "riscv64\n"))]);
        let Err(err) = install_nvim(&backend, "test-container", "vscode", "stable").await else {
            panic!("expected Err for unsupported arch");
        };
        assert!(err.contains("riscv64"), "got: {err}");
    }

    #[tokio::test]
    async fn install_nvim_success_x86() {
        let backend = MockBackend::new(vec![
            Ok(ok_stdout(0, "x86_64\n")), // uname -m
            Ok(ok_exit(0)),               // curl + extract
            Ok(ok_exit(0)),               // nvim --version verify
        ]);
        let result = install_nvim(&backend, "test-container", "vscode", "stable")
            .await
            .expect("should succeed");
        assert_eq!(result.exit_code, 0);
    }

    // ── verify_tmux ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn verify_tmux_available() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(0)), // command -v tmux
        ]);
        let result = verify_tmux(&backend, "test-container")
            .await
            .expect("should succeed");
        assert_eq!(result.exit_code, 0);
    }

    #[tokio::test]
    async fn verify_tmux_not_available() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // command -v tmux — not found
        ]);
        let Err(err) = verify_tmux(&backend, "test-container").await else {
            panic!("expected Err when tmux not available");
        };
        assert!(err.contains("not available"), "got: {err}");
    }

    #[test]
    fn tool_exec_env_with_path() {
        let mut env = ProbedEnv::new();
        env.insert("PATH".to_string(), "/usr/bin:/usr/local/bin".to_string());
        let result = tool_exec_env(Some(&env));
        assert!(result.is_some());
        let vec = result.unwrap();
        assert_eq!(vec, vec!["PATH=/usr/bin:/usr/local/bin"]);
    }

    #[test]
    fn tool_exec_env_without_path() {
        let env = ProbedEnv::new();
        let result = tool_exec_env(Some(&env));
        assert!(result.is_none());
    }

    #[test]
    fn tool_exec_env_none() {
        let result = tool_exec_env(None);
        assert!(result.is_none());
    }

    #[test]
    fn tool_shell_cmd_with_probed_path() {
        let mut env = ProbedEnv::new();
        env.insert("PATH".to_string(), "/usr/bin".to_string());
        let cmd = tool_shell_cmd(Some(&env), "echo hello");
        assert_eq!(cmd, vec!["sh", "-c", "echo hello"]);
    }

    #[test]
    fn tool_shell_cmd_without_probed_path() {
        let cmd = tool_shell_cmd(None, "echo hello");
        assert_eq!(cmd, vec!["sh", "-l", "-c", "echo hello"]);
    }

    #[test]
    fn tool_shell_cmd_probed_env_without_path_key() {
        let env = ProbedEnv::new();
        let cmd = tool_shell_cmd(Some(&env), "echo hello");
        assert_eq!(cmd, vec!["sh", "-l", "-c", "echo hello"]);
    }

    #[test]
    fn tool_exec_env_ignores_non_forwarded_keys() {
        let mut env = ProbedEnv::new();
        env.insert("SHELL".to_string(), "/bin/bash".to_string());
        let result = tool_exec_env(Some(&env));
        assert!(result.is_none());
    }

    #[test]
    fn tool_exec_env_forwards_path_and_home() {
        let mut env = ProbedEnv::new();
        env.insert("PATH".to_string(), "/usr/bin".to_string());
        env.insert("HOME".to_string(), "/home/user".to_string());
        let result = tool_exec_env(Some(&env)).unwrap();
        assert_eq!(result, vec!["PATH=/usr/bin", "HOME=/home/user"]);
    }

    #[test]
    fn tool_exec_env_forwards_home_and_npm_config_prefix_after_path() {
        let mut env = ProbedEnv::new();
        env.insert("PATH".to_string(), "/usr/bin".to_string());
        env.insert("HOME".to_string(), "/home/user".to_string());
        env.insert(
            "NPM_CONFIG_PREFIX".to_string(),
            "/home/user/.local".to_string(),
        );
        assert_eq!(
            tool_exec_env(Some(&env)),
            Some(vec![
                "PATH=/usr/bin".to_string(),
                "HOME=/home/user".to_string(),
                "NPM_CONFIG_PREFIX=/home/user/.local".to_string(),
            ])
        );
    }

    #[test]
    fn tool_shell_cmd_preserves_complex_inner_command() {
        let complex = "cd /app && npm install && npm run build 2>&1 | tee build.log";
        let mut env = ProbedEnv::new();
        env.insert("PATH".to_string(), "/usr/bin".to_string());
        let cmd = tool_shell_cmd(Some(&env), complex);
        assert_eq!(cmd[2], complex);
    }

    #[test]
    fn tool_shell_cmd_login_shell_for_empty_inner() {
        let cmd = tool_shell_cmd(None, "");
        assert_eq!(cmd, vec!["sh", "-l", "-c", ""]);
    }

    // ── MockBackend for exec-driven tests ──────────────────────────────────

    use std::collections::VecDeque;
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    #[cfg(unix)]
    use std::process::{Command, Output};
    use std::sync::Mutex;

    use cella_backend::{
        BackendCapabilities, BackendKind, BoxFuture, BuildOptions, ContainerInfo,
        CreateContainerOptions, FileToUpload, ImageDetails, InteractiveExecOptions, Platform,
    };

    /// Minimal mock that replays pre-configured `exec_command` responses in order.
    struct MockBackend {
        responses: Mutex<VecDeque<Result<ExecResult, BackendError>>>,
        calls: Mutex<Vec<RecordedExec>>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedExec {
        cmd: Vec<String>,
        user: Option<String>,
        env: Option<Vec<String>>,
        working_dir: Option<String>,
    }

    impl MockBackend {
        fn new(responses: Vec<Result<ExecResult, BackendError>>) -> Self {
            Self {
                responses: Mutex::new(VecDeque::from(responses)),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<RecordedExec> {
            self.calls.lock().unwrap().clone()
        }

        fn assert_all_responses_consumed(&self) {
            assert!(
                self.responses.lock().unwrap().is_empty(),
                "MockBackend: unused responses remain"
            );
        }
    }

    impl ContainerBackend for MockBackend {
        fn kind(&self) -> BackendKind {
            unimplemented!()
        }

        fn capabilities(&self) -> BackendCapabilities {
            unimplemented!()
        }

        fn find_container<'a>(
            &'a self,
            _: &'a Path,
        ) -> BoxFuture<'a, Result<Option<ContainerInfo>, BackendError>> {
            unimplemented!()
        }

        fn create_container<'a>(
            &'a self,
            _: &'a CreateContainerOptions,
        ) -> BoxFuture<'a, Result<String, BackendError>> {
            unimplemented!()
        }

        fn start_container<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
            unimplemented!()
        }

        fn stop_container<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
            unimplemented!()
        }

        fn remove_container<'a>(
            &'a self,
            _: &'a str,
            _: bool,
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            unimplemented!()
        }

        fn inspect_container<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<ContainerInfo, BackendError>> {
            unimplemented!()
        }

        fn list_cella_containers(
            &self,
            _: bool,
        ) -> BoxFuture<'_, Result<Vec<ContainerInfo>, BackendError>> {
            unimplemented!()
        }

        fn find_compose_service<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Option<ContainerInfo>, BackendError>> {
            unimplemented!()
        }

        fn find_container_by_label<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Option<ContainerInfo>, BackendError>> {
            unimplemented!()
        }

        fn container_logs<'a>(
            &'a self,
            _: &'a str,
            _: u32,
        ) -> BoxFuture<'a, Result<String, BackendError>> {
            unimplemented!()
        }

        fn exec_command<'a>(
            &'a self,
            _container_id: &'a str,
            opts: &'a ExecOptions,
        ) -> BoxFuture<'a, Result<ExecResult, BackendError>> {
            self.calls.lock().unwrap().push(RecordedExec {
                cmd: opts.cmd.clone(),
                user: opts.user.clone(),
                env: opts.env.clone(),
                working_dir: opts.working_dir.clone(),
            });
            let response = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockBackend: no more responses");
            Box::pin(async move { response })
        }

        fn exec_stream<'a>(
            &'a self,
            _: &'a str,
            _: &'a ExecOptions,
            _: Box<dyn Write + Send + 'a>,
            _: Box<dyn Write + Send + 'a>,
        ) -> BoxFuture<'a, Result<ExecResult, BackendError>> {
            unimplemented!()
        }

        fn exec_interactive<'a>(
            &'a self,
            _: &'a str,
            _: &'a InteractiveExecOptions,
        ) -> BoxFuture<'a, Result<i64, BackendError>> {
            unimplemented!()
        }

        fn exec_detached<'a>(
            &'a self,
            _: &'a str,
            _: &'a ExecOptions,
        ) -> BoxFuture<'a, Result<String, BackendError>> {
            unimplemented!()
        }

        fn pull_image<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), BackendError>> {
            unimplemented!()
        }

        fn build_image<'a>(
            &'a self,
            _: &'a BuildOptions,
        ) -> BoxFuture<'a, Result<String, BackendError>> {
            unimplemented!()
        }

        fn image_exists<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<bool, BackendError>> {
            unimplemented!()
        }

        fn tag_image<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            unimplemented!()
        }

        fn inspect_image_details<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<ImageDetails, BackendError>> {
            unimplemented!()
        }

        fn upload_files<'a>(
            &'a self,
            _: &'a str,
            _: &'a [FileToUpload],
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            unimplemented!()
        }

        fn ping(&self) -> BoxFuture<'_, Result<(), BackendError>> {
            unimplemented!()
        }

        fn host_gateway(&self) -> &'static str {
            unimplemented!()
        }

        fn detect_platform(&self) -> BoxFuture<'_, Result<Platform, BackendError>> {
            unimplemented!()
        }

        fn detect_container_arch(&self) -> BoxFuture<'_, Result<String, BackendError>> {
            unimplemented!()
        }

        fn inspect_container_env<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Vec<String>, BackendError>> {
            unimplemented!()
        }

        fn inspect_image_env<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Vec<String>, BackendError>> {
            unimplemented!()
        }

        fn inspect_image_user<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<String, BackendError>> {
            unimplemented!()
        }

        fn ensure_network(&self) -> BoxFuture<'_, Result<(), BackendError>> {
            unimplemented!()
        }

        fn ensure_container_network<'a>(
            &'a self,
            _: &'a str,
            _: &'a Path,
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            unimplemented!()
        }

        fn get_container_ip<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Option<String>, BackendError>> {
            unimplemented!()
        }

        fn ensure_agent_provisioned<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: bool,
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            unimplemented!()
        }

        fn write_agent_addr<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            unimplemented!()
        }

        fn agent_volume_mount(&self) -> (String, String, bool) {
            unimplemented!()
        }

        fn prune_old_agent_versions<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<(), BackendError>> {
            unimplemented!()
        }
    }

    fn ok_exit(code: i64) -> ExecResult {
        ExecResult {
            exit_code: code,
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn fail_exit(code: i64, stderr: &str) -> ExecResult {
        ExecResult {
            exit_code: code,
            stdout: String::new(),
            stderr: stderr.to_string(),
        }
    }

    // ── bubblewrap_is_usable ───────────────────────────────────────────────

    #[tokio::test]
    async fn bubblewrap_is_usable_when_a_user_namespace_can_mount_procfs() {
        let backend = MockBackend::new(vec![Ok(ok_exit(0))]);
        let mut env = ProbedEnv::new();
        env.insert("PATH".to_string(), "/usr/bin".to_string());

        assert!(bubblewrap_is_usable(&backend, "test-container", "vscode", Some(&env)).await);
        let call = &backend.calls()[0];
        assert_eq!(call.cmd, vec!["sh", "-c", USERNS_PROCFS_PROBE]);
        assert_eq!(call.user, Some("vscode".to_string()));
    }

    #[tokio::test]
    async fn bubblewrap_is_not_usable_when_the_procfs_mount_is_refused() {
        // This is the container shape that breaks Codex: a distro bwrap would override the one Codex bundles and then fail to start.
        let backend = MockBackend::new(vec![Ok(fail_exit(
            1,
            "unshare: mount /proc failed: Operation not permitted",
        ))]);

        assert!(!bubblewrap_is_usable(&backend, "test-container", "vscode", None).await);
        assert_eq!(
            backend.calls()[0].cmd,
            vec!["sh", "-l", "-c", USERNS_PROCFS_PROBE]
        );
    }

    #[tokio::test]
    async fn bubblewrap_is_not_usable_when_unshare_is_missing() {
        let backend = MockBackend::new(vec![Ok(fail_exit(127, "unshare: not found"))]);

        assert!(!bubblewrap_is_usable(&backend, "test-container", "vscode", None).await);
    }

    #[tokio::test]
    async fn bubblewrap_is_not_usable_when_the_probe_cannot_run() {
        let backend = MockBackend::new(vec![Err(BackendError::ContainerNotFound {
            identifier: "test-container".to_string(),
        })]);

        assert!(!bubblewrap_is_usable(&backend, "test-container", "vscode", None).await);
    }

    // ── install_system_packages: conditional bubblewrap ────────────────────

    #[tokio::test]
    async fn install_system_packages_installs_bubblewrap_where_it_would_work() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(0)), // which apt-get
            Ok(ok_exit(0)), // user namespace can mount a procfs
            Ok(ok_exit(1)), // bwrap not present yet
            Ok(ok_exit(0)), // package install succeeds
        ]);

        install_system_packages(
            &backend,
            "test-container",
            "vscode",
            None,
            &[ToolName::Codex],
            false,
        )
        .await;

        let calls = backend.calls();
        assert!(
            calls
                .iter()
                .any(|call| call.cmd.iter().any(|part| part.contains("bubblewrap"))),
            "bubblewrap should be installed where the container can run it"
        );
        backend.assert_all_responses_consumed();
    }

    #[tokio::test]
    async fn install_system_packages_skips_bubblewrap_where_it_would_break_codex() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(0)), // which apt-get
            Ok(fail_exit(
                1,
                "unshare: mount /proc failed: Operation not permitted",
            )),
        ]);

        install_system_packages(
            &backend,
            "test-container",
            "vscode",
            None,
            &[ToolName::Codex],
            false,
        )
        .await;

        let calls = backend.calls();
        assert!(
            !calls
                .iter()
                .any(|call| call.cmd.iter().any(|part| part.contains("bubblewrap"))),
            "bubblewrap must not be installed where it cannot run"
        );
        backend.assert_all_responses_consumed();
    }

    // ── check_codex_sandbox ──────────────────────────────────────────────

    #[cfg(unix)]
    fn test_process_is_root() -> bool {
        let output = Command::new("id")
            .arg("-u")
            .output()
            .expect("id -u should run");
        assert!(output.status.success(), "id -u should succeed");
        String::from_utf8(output.stdout)
            .expect("id -u should emit UTF-8")
            .trim()
            == "0"
    }

    #[cfg(unix)]
    fn write_npm_prefix_stub(npm_path: &Path) {
        std::fs::write(
            npm_path,
            r#"#!/bin/sh
if [ "$1" = "config" ] && [ "$2" = "get" ] && [ "$3" = "prefix" ]; then
    printf '%s\n' "$NPM_TEST_PREFIX"
    exit 0
fi
if [ "$1" = "config" ] && [ "$2" = "set" ] && [ "$3" = "prefix" ]; then
    printf '%s\n' "$*" >> "$NPM_TEST_LOG"
    exit 0
fi
exit 1
"#,
        )
        .expect("npm stub should be written");
        std::fs::set_permissions(npm_path, std::fs::Permissions::from_mode(0o755))
            .expect("npm stub should be executable");

        let getent_path = npm_path.with_file_name("getent");
        std::fs::write(
            &getent_path,
            r#"#!/bin/sh
if [ "$1" = "passwd" ] && [ -n "$2" ]; then
    printf '%s:x:1000:1000::%s:/bin/sh\n' "$2" "$NPM_TEST_PASSWD_HOME"
    exit 0
fi
exit 1
"#,
        )
        .expect("getent stub should be written");
        std::fs::set_permissions(&getent_path, std::fs::Permissions::from_mode(0o755))
            .expect("getent stub should be executable");
    }

    #[cfg(unix)]
    fn run_npm_prefix_program(
        home: &Path,
        passwd_home: &Path,
        npm_bin: &Path,
        prefix: &Path,
        log: &Path,
    ) -> Output {
        let path = format!(
            "{}:{}",
            npm_bin.display(),
            std::env::var("PATH").expect("test process should have PATH")
        );
        Command::new("sh")
            .arg("-c")
            .arg(ENSURE_WRITABLE_NPM_PREFIX_PROGRAM)
            .env("HOME", home)
            .env("PATH", path)
            .env("NPM_TEST_PREFIX", prefix)
            .env("NPM_TEST_LOG", log)
            .env("NPM_TEST_PASSWD_HOME", passwd_home)
            .output()
            .expect("npm prefix program should run")
    }

    #[tokio::test]
    async fn check_codex_sandbox_runs_probe_as_remote_user() {
        let mut env = ProbedEnv::new();
        env.insert("PATH".to_string(), "/home/vscode/.local/bin".to_string());
        let backend = MockBackend::new(vec![Ok(ok_exit(0))]);

        assert!(check_codex_sandbox(&backend, "test-container", "vscode", Some(&env)).await);

        let call = &backend.calls()[0];
        assert_eq!(call.cmd, vec!["sh", "-c", CODEX_SANDBOX_PROBE]);
        assert_eq!(call.user, Some("vscode".to_string()));
        assert_eq!(
            call.env,
            Some(vec!["PATH=/home/vscode/.local/bin".to_string()])
        );
    }

    #[tokio::test]
    async fn check_codex_sandbox_reports_degraded_on_nonzero_exit() {
        // The sandbox exits 1 when bubblewrap cannot mount a fresh procfs, which is the state the warning tells the user how to fix.
        let backend = MockBackend::new(vec![Ok(fail_exit(
            1,
            "bwrap: Can't mount proc on /proc: Operation not permitted",
        ))]);

        assert!(!check_codex_sandbox(&backend, "test-container", "vscode", None).await);
        assert_eq!(
            backend.calls()[0].cmd,
            vec!["sh", "-l", "-c", CODEX_SANDBOX_PROBE]
        );
    }

    #[tokio::test]
    async fn check_codex_sandbox_reports_degraded_when_probe_cannot_run() {
        let backend = MockBackend::new(vec![Err(BackendError::ContainerNotFound {
            identifier: "test-container".to_string(),
        })]);
        assert!(!check_codex_sandbox(&backend, "test-container", "vscode", None).await);
    }

    #[test]
    fn classify_sandbox_probe_separates_a_missing_binary_from_a_degraded_sandbox() {
        // 127 is the shell failing to find codex, where the securityOpt remedy would be a dead end.
        let healthy = ok_exit(0);
        let missing = fail_exit(127, "sh: codex: not found");
        let usage_error = fail_exit(2, "error: unrecognized subcommand 'sandbox'");
        let degraded = fail_exit(
            1,
            "bwrap: Can't mount proc on /proc: Operation not permitted",
        );
        let unreachable = BackendError::ContainerNotFound {
            identifier: "test-container".to_string(),
        };

        assert_eq!(
            classify_sandbox_probe(Ok(&healthy)),
            SandboxProbe::Healthy,
            "exit 0"
        );
        assert_eq!(
            classify_sandbox_probe(Ok(&missing)),
            SandboxProbe::BinaryMissing,
            "exit 127"
        );
        assert_eq!(
            classify_sandbox_probe(Ok(&usage_error)),
            SandboxProbe::Unsupported,
            "exit 2"
        );
        assert_eq!(
            classify_sandbox_probe(Ok(&degraded)),
            SandboxProbe::Degraded,
            "exit 1"
        );
        assert_eq!(
            classify_sandbox_probe(Err(&unreachable)),
            SandboxProbe::Degraded,
            "exec could not run"
        );
    }

    #[tokio::test]
    async fn check_codex_sandbox_reports_a_missing_binary_rather_than_a_degraded_sandbox() {
        let backend = MockBackend::new(vec![Ok(fail_exit(127, "sh: codex: not found"))]);

        assert!(!check_codex_sandbox(&backend, "test-container", "vscode", None).await);
        assert_eq!(
            backend.calls()[0].cmd,
            vec!["sh", "-l", "-c", CODEX_SANDBOX_PROBE]
        );
    }

    /// cella bind-mounts the host's `~/.codex` into the container, so a probe against the default `CODEX_HOME` would write Codex's helper binaries onto the user's host machine on every `cella up`.
    #[cfg(unix)]
    #[test]
    fn codex_sandbox_probe_writes_outside_the_mounted_codex_home() {
        let temp = tempfile::tempdir().expect("tempdir should be created");
        let home = temp.path().join("home");
        let bin = temp.path().join("bin");
        std::fs::create_dir_all(&home).expect("home should be created");
        std::fs::create_dir_all(&bin).expect("bin should be created");

        let log = temp.path().join("codex-home.log");
        let codex = bin.join("codex");
        std::fs::write(
            &codex,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"${{CODEX_HOME:-$HOME/.codex}}\" >> '{}'\nexit 3\n",
                log.display()
            ),
        )
        .expect("codex stub should be written");
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755))
            .expect("codex stub should be executable");

        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").expect("test process should have PATH")
        );
        let status = Command::new("sh")
            .arg("-c")
            .arg(CODEX_SANDBOX_PROBE)
            .env("HOME", &home)
            .env("PATH", path)
            .status()
            .expect("sandbox probe should run");

        // The probe's exit status must survive the cleanup that follows it.
        assert_eq!(status.code(), Some(3));

        let observed = std::fs::read_to_string(&log).expect("codex stub should have logged");
        let codex_home = Path::new(observed.trim());
        assert!(!codex_home.starts_with(&home), "probed {}", observed.trim());
        assert!(!codex_home.exists(), "probe left {}", observed.trim());
    }

    // ── npm_available_on_path ──────────────────────────────────────────────

    #[tokio::test]
    async fn npm_available_on_path_uses_probed_env() {
        let mut env = ProbedEnv::new();
        env.insert(
            "PATH".to_string(),
            "/home/vscode/.npm/bin:/usr/bin".to_string(),
        );
        let backend = MockBackend::new(vec![Ok(ok_exit(0))]);

        assert!(npm_available_on_path(&backend, "test-container", "vscode", Some(&env)).await);

        let calls = backend.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].cmd, vec!["sh", "-c", "command -v npm"]);
        assert_eq!(calls[0].user, Some("vscode".to_string()));
        assert_eq!(
            calls[0].env,
            Some(vec!["PATH=/home/vscode/.npm/bin:/usr/bin".to_string()])
        );
    }

    #[tokio::test]
    async fn npm_available_on_path_returns_false_when_missing() {
        let backend = MockBackend::new(vec![Ok(ok_exit(1))]);
        assert!(!npm_available_on_path(&backend, "test-container", "vscode", None).await);
    }

    #[tokio::test]
    async fn ensure_writable_npm_prefix_uses_remote_user_env_and_shell_wrapping() {
        let mut env = ProbedEnv::new();
        env.insert("PATH".to_string(), "/opt/node/bin:/usr/bin".to_string());
        let backend = MockBackend::new(vec![Ok(ok_exit(0))]);

        assert_eq!(
            ensure_writable_npm_prefix(&backend, "test-container", "vscode", Some(&env)).await,
            NpmPrefixSetup::default()
        );

        let calls = backend.calls();
        assert_eq!(calls[0].user.as_deref(), Some("vscode"));
        assert_eq!(
            calls[0].env,
            Some(vec!["PATH=/opt/node/bin:/usr/bin".to_string()])
        );
        assert_eq!(
            calls[0].cmd,
            vec!["sh", "-c", ENSURE_WRITABLE_NPM_PREFIX_PROGRAM]
        );
        assert_eq!(calls[0].working_dir.as_deref(), Some("/"));

        let login_backend = MockBackend::new(vec![Ok(ok_exit(0))]);
        assert_eq!(
            ensure_writable_npm_prefix(&login_backend, "test-container", "vscode", None).await,
            NpmPrefixSetup::default()
        );
        assert_eq!(
            login_backend.calls()[0].cmd,
            vec!["sh", "-l", "-c", ENSURE_WRITABLE_NPM_PREFIX_PROGRAM]
        );
        assert_eq!(login_backend.calls()[0].env, None);
    }

    #[tokio::test]
    async fn ensure_writable_npm_prefix_parses_home_and_prefix_independently() {
        let redirected = MockBackend::new(vec![Ok(ok_stdout(
            0,
            &format!(
                "npm notice\n{NPM_HOME_MARKER}/tmp/old\n{NPM_PREFIX_MARKER}/tmp/old\n\
                 {NPM_PREFIX_MARKER}/home/vscode/.local\n{NPM_HOME_MARKER}/home/vscode\n"
            ),
        ))]);
        assert_eq!(
            ensure_writable_npm_prefix(&redirected, "test-container", "vscode", None).await,
            NpmPrefixSetup {
                home: Some("/home/vscode".to_string()),
                redirected_prefix: Some("/home/vscode/.local".to_string()),
            }
        );

        let unchanged = MockBackend::new(vec![Ok(ok_stdout(
            0,
            &format!("npm notice\n{NPM_HOME_MARKER}/home/vscode\n"),
        ))]);
        assert_eq!(
            ensure_writable_npm_prefix(&unchanged, "test-container", "vscode", None).await,
            NpmPrefixSetup {
                home: Some("/home/vscode".to_string()),
                redirected_prefix: None,
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn npm_prefix_program_redirects_when_resolved_prefix_is_not_writable() {
        // Root can write through the read-only directory, so this case cannot be simulated.
        if test_process_is_root() {
            return;
        }

        let temp = tempfile::tempdir().expect("tempdir should be created");
        let home = temp.path().join("home");
        let npm_bin = temp.path().join("bin");
        let read_only_parent = temp.path().join("read-only");
        let prefix = read_only_parent.join("npm-prefix");
        let log = temp.path().join("npm.log");
        std::fs::create_dir_all(&home).expect("home should be created");
        std::fs::create_dir_all(&npm_bin).expect("stub bin should be created");
        std::fs::create_dir_all(&read_only_parent).expect("read-only parent should be created");
        std::fs::write(&log, "").expect("log should be created");
        write_npm_prefix_stub(&npm_bin.join("npm"));
        std::fs::set_permissions(&read_only_parent, std::fs::Permissions::from_mode(0o555))
            .expect("parent should become read-only");

        let output = run_npm_prefix_program(&home, &home, &npm_bin, &prefix, &log);
        std::fs::set_permissions(&read_only_parent, std::fs::Permissions::from_mode(0o755))
            .expect("parent permissions should be restored");

        assert!(
            output.status.success(),
            "program failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(&log).expect("log should be readable"),
            format!("config set prefix {}/.local\n", home.display())
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("stdout should be UTF-8"),
            format!(
                "{NPM_PREFIX_MARKER}{}/.local\n{NPM_HOME_MARKER}{}\n",
                home.display(),
                home.display()
            )
        );
        assert!(home.join(".local/bin").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn npm_prefix_program_preserves_an_existing_writable_prefix() {
        let temp = tempfile::tempdir().expect("tempdir should be created");
        let home = temp.path().join("home");
        let npm_bin = temp.path().join("bin");
        let prefix = temp.path().join("writable-prefix");
        let log = temp.path().join("npm.log");
        std::fs::create_dir_all(&home).expect("home should be created");
        std::fs::create_dir_all(&npm_bin).expect("stub bin should be created");
        std::fs::create_dir_all(&prefix).expect("prefix should be created");
        std::fs::write(&log, "").expect("log should be created");
        write_npm_prefix_stub(&npm_bin.join("npm"));

        let output = run_npm_prefix_program(&home, &home, &npm_bin, &prefix, &log);

        assert!(
            output.status.success(),
            "program failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            std::fs::read_to_string(&log)
                .expect("log should be readable")
                .is_empty()
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("stdout should be UTF-8"),
            format!("{NPM_HOME_MARKER}{}\n", home.display())
        );
        assert!(prefix.join("lib/node_modules").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn npm_prefix_program_prefers_writable_home_over_passwd_home() {
        let temp = tempfile::tempdir().expect("tempdir should be created");
        let home = temp.path().join("remapped-home");
        let passwd_home = temp.path().join("passwd-home");
        let npm_bin = temp.path().join("bin");
        let blocked_prefix = temp.path().join("blocked-prefix");
        let log = temp.path().join("npm.log");
        std::fs::create_dir_all(&home).expect("remapped home should be created");
        std::fs::create_dir_all(&passwd_home).expect("passwd home should be created");
        std::fs::create_dir_all(&npm_bin).expect("stub bin should be created");
        std::fs::write(&blocked_prefix, "not a directory")
            .expect("blocked prefix should be created");
        std::fs::write(&log, "").expect("log should be created");
        write_npm_prefix_stub(&npm_bin.join("npm"));

        let output = run_npm_prefix_program(&home, &passwd_home, &npm_bin, &blocked_prefix, &log);

        assert!(
            output.status.success(),
            "program failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(&log).expect("log should be readable"),
            format!("config set prefix {}/.local\n", home.display())
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("stdout should be UTF-8"),
            format!(
                "{NPM_PREFIX_MARKER}{}/.local\n{NPM_HOME_MARKER}{}\n",
                home.display(),
                home.display()
            )
        );
        assert!(home.join(".local/bin").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn npm_prefix_program_prefers_passwd_home_over_misleading_home() {
        let temp = tempfile::tempdir().expect("tempdir should be created");
        let passwd_home = temp.path().join("passwd-home");
        let misleading_home = temp.path().join("misleading-home");
        let npm_bin = temp.path().join("bin");
        let blocked_prefix = temp.path().join("blocked-prefix");
        let log = temp.path().join("npm.log");
        std::fs::create_dir_all(&passwd_home).expect("passwd home should be created");
        std::fs::create_dir_all(&misleading_home).expect("misleading home should be created");
        std::fs::create_dir_all(&npm_bin).expect("stub bin should be created");
        std::fs::write(&blocked_prefix, "not a directory")
            .expect("blocked prefix should be created");
        std::fs::write(&log, "").expect("log should be created");
        write_npm_prefix_stub(&npm_bin.join("npm"));
        std::fs::set_permissions(&misleading_home, std::fs::Permissions::from_mode(0o555))
            .expect("misleading home should become read-only");

        let output = run_npm_prefix_program(
            &misleading_home,
            &passwd_home,
            &npm_bin,
            &blocked_prefix,
            &log,
        );
        std::fs::set_permissions(&misleading_home, std::fs::Permissions::from_mode(0o755))
            .expect("misleading home permissions should be restored");

        assert!(
            output.status.success(),
            "program failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(&log).expect("log should be readable"),
            format!("config set prefix {}/.local\n", passwd_home.display())
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("stdout should be UTF-8"),
            format!(
                "{NPM_PREFIX_MARKER}{}/.local\n{NPM_HOME_MARKER}{}\n",
                passwd_home.display(),
                passwd_home.display()
            )
        );
        assert!(passwd_home.join(".local/bin").is_dir());
    }

    #[tokio::test]
    async fn claude_code_install_probe_accepts_latest_and_pinned_versions() {
        let latest_backend = MockBackend::new(vec![Ok(ok_stdout(0, "Claude Code 9.9.9\n"))]);
        assert!(
            is_claude_code_installed(&latest_backend, "test-container", "vscode", "latest", None)
                .await
        );

        let pinned_backend = MockBackend::new(vec![Ok(ok_stdout(0, "Claude Code 1.2.3\n"))]);
        assert!(
            is_claude_code_installed(&pinned_backend, "test-container", "vscode", "1.2.3", None)
                .await
        );
    }

    #[tokio::test]
    async fn claude_code_install_probe_rejects_mismatched_version() {
        let backend = MockBackend::new(vec![Ok(ok_stdout(0, "Claude Code 1.2.3\n"))]);
        assert!(
            !is_claude_code_installed(&backend, "test-container", "vscode", "2.0.0", None).await
        );
    }

    #[tokio::test]
    async fn install_claude_code_short_circuits_when_requested_version_exists() {
        let backend = MockBackend::new(vec![Ok(ok_stdout(0, "Claude Code 1.2.3\n"))]);
        let settings = cella_config::settings::ClaudeCode {
            version: "1.2.3".to_string(),
            forward_config: false,
        };

        let result =
            install_claude_code(&backend, "test-container", "vscode", &settings, false, None).await;

        assert!(result.is_none());
        assert_eq!(backend.calls().len(), 1);
    }

    #[tokio::test]
    async fn install_claude_code_runs_native_installer_with_alpine_flag() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // claude --version not installed
            Ok(ok_exit(0)), // native installer
        ]);
        let settings = cella_config::settings::ClaudeCode {
            version: "stable".to_string(),
            forward_config: false,
        };

        let result =
            install_claude_code(&backend, "test-container", "vscode", &settings, true, None)
                .await
                .expect("installer should run");

        assert_eq!(result.exit_code, 0);
        let calls = backend.calls();
        assert_eq!(
            calls[1].cmd,
            vec![
                "sh",
                "-c",
                "curl -fsSL https://claude.ai/install.sh | bash -s stable"
            ]
        );
        assert_eq!(
            calls[1].env,
            Some(vec!["USE_BUILTIN_RIPGREP=0".to_string()])
        );
    }

    #[tokio::test]
    async fn run_claude_install_preserves_probed_path_and_alpine_flag() {
        let mut env = ProbedEnv::new();
        env.insert("PATH".to_string(), "/opt/tools/bin:/usr/bin".to_string());
        let backend = MockBackend::new(vec![Ok(ok_exit(0))]);

        let result = run_claude_install(
            &backend,
            "test-container",
            "vscode",
            "1.0.0",
            true,
            Some(&env),
        )
        .await;

        assert_eq!(result.exit_code, 0);
        let calls = backend.calls();
        assert_eq!(
            calls[0].env,
            Some(vec![
                "PATH=/opt/tools/bin:/usr/bin".to_string(),
                "USE_BUILTIN_RIPGREP=0".to_string()
            ])
        );
        assert_eq!(calls[0].user.as_deref(), Some("vscode"));
    }

    fn test_ctx<'a>(backend: &'a MockBackend, probed_env: Option<&'a ProbedEnv>) -> InstallCtx<'a> {
        InstallCtx {
            client: backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "bash",
            probed_env,
            fallback_bin_dir: None,
        }
    }

    #[tokio::test]
    async fn install_antigravity_runs_native_installer_as_remote_user() {
        let backend = MockBackend::new(vec![Ok(ok_exit(127)), Ok(ok_exit(0)), Ok(ok_exit(0))]);
        let env = ProbedEnv::from([
            ("PATH".to_string(), "/opt/tools/bin:/usr/bin".to_string()),
            ("HOME".to_string(), "/home/vscode".to_string()),
        ]);
        let ctx = test_ctx(&backend, Some(&env));

        let result = install_antigravity(&ctx)
            .await
            .expect("installer should run");

        assert_eq!(result.exit_code, 0);
        let calls = backend.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].cmd, ["sh", "-c", "agy --version"]);
        assert_eq!(calls[0].user.as_deref(), Some("vscode"));
        assert_eq!(
            calls[1].cmd,
            [
                "bash",
                "-o",
                "pipefail",
                "-c",
                "curl -fsSL https://antigravity.google/cli/install.sh | bash"
            ]
        );
        assert_eq!(calls[1].user.as_deref(), Some("vscode"));
        assert_eq!(
            calls[1].env,
            Some(vec![
                "PATH=/opt/tools/bin:/usr/bin".to_string(),
                "HOME=/home/vscode".to_string()
            ])
        );
        assert_eq!(
            calls[2].cmd,
            ["sh", "-c", r#""$HOME/.local/bin/agy" --version"#]
        );
        assert_eq!(calls[2].user.as_deref(), Some("vscode"));
        assert_eq!(calls[2].env, calls[1].env);
    }

    #[tokio::test]
    async fn install_antigravity_fails_when_the_installer_kept_a_broken_agy() {
        let backend = MockBackend::new(vec![
            Ok(fail_exit(126, "agy: cannot execute binary file")),
            Ok(ok_stdout(
                0,
                "Notice: 'agy' is already installed at /home/vscode/.local/bin/agy.\n",
            )),
            Ok(fail_exit(126, "agy: cannot execute binary file")),
        ]);
        let ctx = test_ctx(&backend, None);

        let result = install_antigravity(&ctx)
            .await
            .expect("installer should run");

        assert_ne!(result.exit_code, 0);
        assert!(
            result.stderr.contains("delete ~/.local/bin/agy")
                && result.stderr.contains("installer skips an existing binary"),
            "{}",
            result.stderr
        );
        let calls = backend.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[2].cmd,
            ["sh", "-l", "-c", r#""$HOME/.local/bin/agy" --version"#]
        );
    }

    #[tokio::test]
    async fn install_antigravity_reports_a_failed_installer_without_reprobing() {
        let stderr = "curl: (22) The requested URL returned error: 503";
        let backend = MockBackend::new(vec![Ok(ok_exit(127)), Ok(fail_exit(22, stderr))]);
        let ctx = test_ctx(&backend, None);

        let result = install_antigravity(&ctx)
            .await
            .expect("installer should run");

        assert_eq!(result.exit_code, 22);
        assert_eq!(result.stderr, stderr);
        assert_eq!(backend.calls().len(), 2);
    }

    #[tokio::test]
    async fn install_antigravity_skips_when_installed() {
        let backend = MockBackend::new(vec![Ok(ok_exit(0))]);
        let ctx = test_ctx(&backend, None);

        assert!(install_antigravity(&ctx).await.is_none());
        assert_eq!(backend.calls().len(), 1);
    }

    #[tokio::test]
    async fn install_gemini_api_runs_vendor_installer_as_root() {
        for (version, probe, tag, wire, reprobe) in [
            (
                "latest",
                ok_exit(127),
                "latest",
                Some(
                    "curl -fsSL https://raw.githubusercontent.com/google-gemini/gemini-api-cli/main/scripts/install.sh | GEMINI_INSTALL_DIR=/usr/local/bin GEMINI_VERSION=latest bash && chown root:root /usr/local/bin/gemini-api",
                ),
                ok_stdout(0, GEMINI_API_0_7_0_JSON),
            ),
            (
                "0.5.1",
                ok_stdout(0, GEMINI_API_0_5_10_JSON),
                "v0.5.1",
                None,
                ok_stdout(0, GEMINI_API_0_5_1_JSON),
            ),
            (
                "0.7.0",
                ok_exit(127),
                "v0.7.0",
                Some(
                    "curl -fsSL https://raw.githubusercontent.com/google-gemini/gemini-api-cli/main/scripts/install.sh | GEMINI_INSTALL_DIR=/usr/local/bin GEMINI_VERSION=v0.7.0 bash && chown root:root /usr/local/bin/gemini-api",
                ),
                ok_stdout(0, GEMINI_API_0_7_0_JSON),
            ),
            (
                "v0.7.0",
                ok_exit(127),
                "v0.7.0",
                None,
                ok_stdout(0, GEMINI_API_0_7_0_JSON),
            ),
        ] {
            let backend = MockBackend::new(vec![Ok(probe), Ok(ok_exit(0)), Ok(reprobe)]);
            let ctx = test_ctx(&backend, None);

            let result = install_gemini_api(&ctx, version)
                .await
                .expect("installer should run");

            assert_eq!(result.exit_code, 0, "{version}");
            let calls = backend.calls();
            assert_eq!(calls.len(), 3, "{version}");
            let probe_cmd = [
                "sh",
                "-l",
                "-c",
                "gemini-api version --output-format=json --color=never",
            ];
            assert_eq!(calls[0].cmd, probe_cmd);
            assert_eq!(calls[0].user.as_deref(), Some("vscode"));
            let command = format!(
                "curl -fsSL {GEMINI_API_INSTALL_SCRIPT} | GEMINI_INSTALL_DIR=/usr/local/bin GEMINI_VERSION={tag} bash && chown root:root /usr/local/bin/gemini-api"
            );
            assert_eq!(
                calls[1].cmd,
                ["bash", "-o", "pipefail", "-c", command.as_str()],
                "{version}"
            );
            if let Some(wire) = wire {
                assert_eq!(calls[1].cmd[4], wire, "{version}");
            }
            assert_eq!(calls[1].user.as_deref(), Some("root"));
            assert_eq!(calls[1].env, None);
            assert_eq!(calls[2].cmd, probe_cmd);
            assert_eq!(calls[2].user.as_deref(), Some("vscode"));
        }
    }

    #[tokio::test]
    async fn install_gemini_api_fails_when_latest_does_not_run_afterwards() {
        let backend = MockBackend::new(vec![Ok(ok_exit(127)), Ok(ok_exit(0)), Ok(ok_exit(127))]);
        let ctx = test_ctx(&backend, None);

        let result = install_gemini_api(&ctx, "latest")
            .await
            .expect("installer should run");

        assert_ne!(result.exit_code, 0);
        assert!(result.stderr.contains("does not run"), "{}", result.stderr);
        assert_eq!(backend.calls().len(), 3);
    }

    #[tokio::test]
    async fn install_gemini_api_fails_when_the_pin_is_not_what_resolves_afterwards() {
        let backend = MockBackend::new(vec![
            Ok(ok_stdout(0, GEMINI_API_0_5_0_JSON)),
            Ok(ok_exit(0)),
            Ok(ok_stdout(0, GEMINI_API_0_5_0_JSON)),
        ]);
        let ctx = test_ctx(&backend, None);

        let result = install_gemini_api(&ctx, "0.7.0")
            .await
            .expect("installer should run");

        assert_ne!(result.exit_code, 0);
        assert!(result.stderr.contains("0.7.0"), "{}", result.stderr);
        assert_eq!(backend.calls().len(), 3);
    }

    /// `gemini-api version --output-format=json` as v0.5.0 and v0.7.0 print it.
    const GEMINI_API_0_5_0_JSON: &str =
        "{\"build_time\":\"2026-11-20T00:48:16Z\",\"name\":\"gemini-api\",\"version\":\"0.5.0\"}\n";
    const GEMINI_API_0_7_0_JSON: &str =
        "{\"build_time\":\"2026-12-09T05:40:08Z\",\"name\":\"gemini-api\",\"version\":\"0.7.0\"}\n";
    /// The v0.5.0 output with only the version changed, for near-miss pins.
    const GEMINI_API_0_5_1_JSON: &str =
        "{\"build_time\":\"2026-11-20T00:48:16Z\",\"name\":\"gemini-api\",\"version\":\"0.5.1\"}\n";
    const GEMINI_API_0_5_10_JSON: &str = "{\"build_time\":\"2026-11-20T00:48:16Z\",\"name\":\"gemini-api\",\"version\":\"0.5.10\"}\n";

    #[tokio::test]
    async fn gemini_api_version_probe_compares_the_json_version_exactly() {
        for (version, exit_code, stdout, installed) in [
            ("0.5.1", 0, GEMINI_API_0_5_10_JSON, false),
            ("0.5.1", 0, GEMINI_API_0_5_1_JSON, true),
            ("0.7.0", 0, GEMINI_API_0_7_0_JSON, true),
            ("v0.7.0", 0, GEMINI_API_0_7_0_JSON, true),
            (
                "0.7.0",
                0,
                "{\"name\":\"gemini-api\",\"version\":\"v0.7.0\"}\n",
                true,
            ),
            (
                "0.7.0",
                0,
                "Welcome to the dev container\n{\"name\":\"gemini-api\",\"version\":\"0.7.0\"}\n",
                true,
            ),
            (
                "0.7.0",
                0,
                "{\"name\":\"gemini-api\",\"version\":\"0.7.0\"}\n{\"name\":\"gemini-api\",\"version\":\"0.5.0\"}\n",
                false,
            ),
            (
                "0.7.0",
                0,
                "{\"build_time\":\"2026-12-09T05:40:08Z\",\"name\":\"gemini-api\"}\n",
                false,
            ),
            (
                "0.7.0",
                0,
                "gemini-api 0.7.0\nBuilt: 2026-12-09T05:40:08Z\n",
                false,
            ),
            ("0.7.0", 2, GEMINI_API_0_7_0_JSON, false),
            ("latest", 0, "", true),
            ("latest", 1, GEMINI_API_0_7_0_JSON, false),
        ] {
            let backend = MockBackend::new(vec![Ok(ok_stdout(exit_code, stdout))]);

            assert_eq!(
                is_gemini_api_installed(&backend, "test-container", "vscode", version, None).await,
                installed,
                "pin {version}, exit {exit_code}, stdout {stdout:?}"
            );
        }
    }

    #[tokio::test]
    async fn install_gemini_api_skips_when_requested_version_is_installed() {
        for version in ["latest", "0.7.0", "v0.7.0"] {
            let backend = MockBackend::new(vec![Ok(ok_stdout(0, GEMINI_API_0_7_0_JSON))]);
            let ctx = test_ctx(&backend, None);

            assert!(
                install_gemini_api(&ctx, version).await.is_none(),
                "{version}"
            );
            assert_eq!(backend.calls().len(), 1, "{version}");
        }
    }

    #[tokio::test]
    async fn install_gemini_api_rejects_invalid_tag_before_root_exec() {
        let backend = MockBackend::new(vec![Ok(ok_exit(127))]);
        let ctx = test_ctx(&backend, None);

        let result = install_gemini_api(&ctx, "0.7.0 invalid").await.unwrap();
        assert_ne!(result.exit_code, 0);
        assert!(result.stderr.contains("invalid Gemini API CLI version"));
        assert_eq!(backend.calls().len(), 1);
    }

    #[tokio::test]
    async fn npm_tool_probe_accepts_latest_and_pinned_versions() {
        let latest_backend = MockBackend::new(vec![Ok(ok_stdout(0, "0.99.0\n"))]);
        assert!(
            is_npm_tool_installed(
                &latest_backend,
                "test-container",
                "vscode",
                "codex",
                "latest",
                None
            )
            .await
        );

        let pinned_backend = MockBackend::new(vec![Ok(ok_stdout(0, "codex 0.42.0\n"))]);
        assert!(
            is_npm_tool_installed(
                &pinned_backend,
                "test-container",
                "vscode",
                "codex",
                "0.42.0",
                None
            )
            .await
        );
    }

    #[tokio::test]
    async fn npm_tool_probe_rejects_nonzero_and_mismatched_versions() {
        let nonzero_backend = MockBackend::new(vec![Ok(ok_exit(127))]);
        assert!(
            !is_npm_tool_installed(
                &nonzero_backend,
                "test-container",
                "vscode",
                "gemini",
                "latest",
                None,
            )
            .await
        );

        let mismatch_backend = MockBackend::new(vec![Ok(ok_stdout(0, "0.1.0\n"))]);
        assert!(
            !is_npm_tool_installed(
                &mismatch_backend,
                "test-container",
                "vscode",
                "gemini",
                "0.2.0",
                None,
            )
            .await
        );
    }

    #[tokio::test]
    async fn npm_install_global_omits_latest_suffix_and_pins_specific_version() {
        let latest_backend = MockBackend::new(vec![Ok(ok_exit(0))]);
        npm_install_global(
            &latest_backend,
            "test-container",
            "vscode",
            "@openai/codex",
            "latest",
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            latest_backend.calls()[0].cmd,
            vec!["sh", "-l", "-c", "npm install -g @openai/codex"]
        );

        let pinned_backend = MockBackend::new(vec![Ok(ok_exit(0))]);
        npm_install_global(
            &pinned_backend,
            "test-container",
            "vscode",
            "@google/gemini-cli",
            "1.2.3",
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            pinned_backend.calls()[0].cmd,
            vec!["sh", "-l", "-c", "npm install -g @google/gemini-cli@1.2.3"]
        );
    }

    #[tokio::test]
    async fn npm_install_env_overrides_probed_home_in_install_exec() {
        let mut probed_env = ProbedEnv::new();
        probed_env.insert("PATH".to_string(), "/opt/node/bin:/usr/bin".to_string());
        probed_env.insert("HOME".to_string(), "/root".to_string());
        let setup = NpmPrefixSetup {
            home: Some("/home/vscode".to_string()),
            redirected_prefix: None,
        };
        let install_env = npm_install_env(Some(&probed_env), &setup);
        let backend = MockBackend::new(vec![Ok(ok_exit(0))]);

        npm_install_global(
            &backend,
            "test-container",
            "vscode",
            "@openai/codex",
            "latest",
            Some(&install_env),
        )
        .await
        .expect("npm install should run");

        let call = &backend.calls()[0];
        assert_eq!(call.cmd, vec!["sh", "-c", "npm install -g @openai/codex"]);
        assert_eq!(call.working_dir.as_deref(), Some("/"));
        assert_eq!(
            call.env,
            Some(vec![
                "PATH=/opt/node/bin:/usr/bin".to_string(),
                "HOME=/home/vscode".to_string(),
            ])
        );
    }

    #[tokio::test]
    async fn install_npm_branch_applies_redirect_to_install_but_not_verification() {
        use cella_backend::progress::ProgressSender;

        let home = "/home/vscode";
        let prefix = "/home/vscode/.local";
        let backend = MockBackend::new(vec![
            Ok(ok_stdout(
                0,
                &format!("{NPM_PREFIX_MARKER}{prefix}\n{NPM_HOME_MARKER}{home}\n"),
            )),
            Ok(ok_exit(1)), // codex --version missing
            Ok(ok_exit(0)), // npm install succeeds
            Ok(ok_exit(0)), // redirected binary is executable
            Ok(ok_exit(0)), // symlink pre-check
            Ok(ok_exit(0)), // symlink creation
            Ok(ok_stdout(0, "/usr/local/bin/codex\n")),
            Ok(ok_exit(0)), // codex sandbox probe is healthy
        ]);
        let settings = cella_config::CellaConfig::default();
        let mut env = ProbedEnv::new();
        env.insert("PATH".to_string(), "/opt/node/bin:/usr/bin".to_string());
        env.insert("HOME".to_string(), home.to_string());
        env.insert(
            "NPM_CONFIG_PREFIX".to_string(),
            "/unwritable/npm-prefix".to_string(),
        );
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: Some(&env),
            fallback_bin_dir: None,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");

        let failures = install_npm_branch(&ctx, &phase, &settings, true, false, false).await;
        phase.finish();

        assert_eq!(failures, 0);
        let calls = backend.calls();
        let prefix_index = calls
            .iter()
            .position(|call| {
                call.cmd
                    .iter()
                    .any(|part| part == ENSURE_WRITABLE_NPM_PREFIX_PROGRAM)
            })
            .expect("prefix setup should run");
        let install_index = calls
            .iter()
            .position(|call| {
                call.cmd
                    .iter()
                    .any(|part| part.contains("npm install -g @openai/codex"))
            })
            .expect("Codex install should run");
        assert!(prefix_index < install_index);
        let expected_env = Some(vec![
            format!("PATH={prefix}/bin:/opt/node/bin:/usr/bin"),
            format!("HOME={home}"),
            format!("NPM_CONFIG_PREFIX={prefix}"),
        ]);
        assert_eq!(calls[install_index].env, expected_env);
        assert_eq!(calls[prefix_index].working_dir.as_deref(), Some("/"));
        assert_eq!(calls[install_index].working_dir.as_deref(), Some("/"));
        let probe_index = calls
            .iter()
            .position(|call| call.cmd.iter().any(|part| part == CODEX_SANDBOX_PROBE))
            .expect("Codex sandbox probe should run");
        // The probe must see the redirected prefix so it finds the Codex that was just installed, and must run as the user who will run Codex.
        assert_eq!(calls[probe_index].env, expected_env);
        assert_eq!(calls[probe_index].user, Some("vscode".to_string()));
        let executable_index = calls
            .iter()
            .position(|call| call.cmd == vec!["sh", "-c", "[ -x '/home/vscode/.local/bin/codex' ]"])
            .expect("redirected binary should be checked");
        let symlink_index = calls
            .iter()
            .position(|call| {
                call.cmd.iter().any(|part| {
                    part == "ln -sfn '/home/vscode/.local/bin/codex' /usr/local/bin/codex"
                })
            })
            .expect("redirected binary should be symlinked");
        let verification_index = calls
            .iter()
            .position(|call| call.cmd == verification_cmd("codex"))
            .expect("Codex verification should run");
        assert!(install_index < executable_index);
        assert!(executable_index < symlink_index);
        assert!(symlink_index < verification_index);
        // The symlink is what puts Codex on the login-shell PATH, so the probe cannot run before it.
        assert!(verification_index < probe_index);
        assert_eq!(
            calls[verification_index].env,
            Some(vec![
                "PATH=/opt/node/bin:/usr/bin".to_string(),
                format!("HOME={home}"),
                "NPM_CONFIG_PREFIX=/unwritable/npm-prefix".to_string(),
            ])
        );
    }

    #[tokio::test]
    async fn install_npm_branch_probes_the_sandbox_only_once_codex_is_reachable() {
        use cella_backend::progress::ProgressSender;

        // Regression: with no probed PATH and a redirected npm prefix, `codex` is only on the login-shell PATH once the `/usr/local/bin` symlink exists.
        // Probing before that step reported a missing binary for an install that had in fact succeeded.
        let home = "/home/vscode";
        let prefix = "/home/vscode/.local";
        let backend = MockBackend::new(vec![
            Ok(ok_stdout(
                0,
                &format!("{NPM_PREFIX_MARKER}{prefix}\n{NPM_HOME_MARKER}{home}\n"),
            )),
            Ok(ok_exit(1)), // codex --version missing
            Ok(ok_exit(0)), // npm install succeeds
            Ok(ok_exit(0)), // redirected binary is executable
            Ok(ok_exit(0)), // symlink pre-check
            Ok(ok_exit(0)), // symlink creation
            Ok(ok_stdout(0, "/usr/local/bin/codex\n")),
            Ok(ok_exit(0)), // codex sandbox probe is healthy
        ]);
        let settings = cella_config::CellaConfig::default();
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: None,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");

        let failures = install_npm_branch(&ctx, &phase, &settings, true, false, false).await;
        phase.finish();

        assert_eq!(failures, 0);
        let calls = backend.calls();
        let symlink_index = calls
            .iter()
            .position(|call| {
                call.cmd.iter().any(|part| {
                    part == "ln -sfn '/home/vscode/.local/bin/codex' /usr/local/bin/codex"
                })
            })
            .expect("redirected binary should be symlinked");
        let probe_index = calls
            .iter()
            .position(|call| call.cmd.iter().any(|part| part == CODEX_SANDBOX_PROBE))
            .expect("Codex sandbox probe should run");
        assert!(symlink_index < probe_index);
        backend.assert_all_responses_consumed();
    }

    #[tokio::test]
    async fn install_npm_branch_counts_a_degraded_sandbox_as_a_successful_install() {
        use cella_backend::progress::ProgressSender;

        // A degraded sandbox is a warning about the container, not an install failure — Codex is installed and usable either way.
        let home = "/home/vscode";
        let backend = MockBackend::new(vec![
            Ok(ok_stdout(0, &format!("{NPM_HOME_MARKER}{home}\n"))),
            Ok(ok_exit(1)), // codex --version missing
            Ok(ok_exit(0)), // npm install succeeds
            Ok(ok_stdout(0, "/usr/local/bin/codex\n")),
            Ok(fail_exit(
                1,
                "bwrap: Can't mount proc on /proc: Operation not permitted",
            )),
        ]);
        let settings = cella_config::CellaConfig::default();
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: None,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");

        let failures = install_npm_branch(&ctx, &phase, &settings, true, false, false).await;
        phase.finish();

        assert_eq!(failures, 0);
        backend.assert_all_responses_consumed();
    }

    #[tokio::test]
    async fn install_npm_branch_does_not_invent_path_after_redirect() {
        use cella_backend::progress::ProgressSender;

        let home = "/home/vscode";
        let prefix = "/home/vscode/.local";
        let backend = MockBackend::new(vec![
            Ok(ok_stdout(
                0,
                &format!("{NPM_PREFIX_MARKER}{prefix}\n{NPM_HOME_MARKER}{home}\n"),
            )),
            Ok(ok_exit(1)),                       // codex --version missing
            Ok(ok_exit(0)),                       // npm install succeeds
            Ok(ok_exit(1)),                       // redirected binary is not executable
            Ok(ok_stdout(0, "/usr/bin/codex\n")), // foreign binary resolves
        ]);
        let settings = cella_config::CellaConfig::default();
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: None,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");

        let failures = install_npm_branch(&ctx, &phase, &settings, true, false, false).await;
        phase.finish();

        assert_eq!(failures, 1);
        let calls = backend.calls();
        let install = calls
            .iter()
            .find(|call| {
                call.cmd
                    .iter()
                    .any(|part| part.contains("npm install -g @openai/codex"))
            })
            .expect("Codex install should run");
        assert_eq!(
            install.cmd,
            vec!["sh", "-l", "-c", "npm install -g @openai/codex"]
        );
        assert_eq!(
            install.env,
            Some(vec![
                format!("HOME={home}"),
                format!("NPM_CONFIG_PREFIX={prefix}"),
            ])
        );
        assert!(
            !calls
                .iter()
                .any(|call| call.cmd.iter().any(|part| part.contains("ln -sfn")))
        );
        // Verification failed, so there is no reachable Codex to probe.
        assert!(
            !calls
                .iter()
                .any(|call| call.cmd.iter().any(|part| part == CODEX_SANDBOX_PROBE))
        );
        let verification = calls
            .iter()
            .find(|call| call.cmd == verification_cmd("codex"))
            .expect("Codex verification should run");
        assert_eq!(verification.env, None);
    }

    #[tokio::test]
    async fn install_npm_branch_uses_resolved_home_without_redirect() {
        use cella_backend::progress::ProgressSender;

        let home = "/home/vscode";
        let backend = MockBackend::new(vec![
            Ok(ok_stdout(0, &format!("{NPM_HOME_MARKER}{home}\n"))),
            Ok(ok_exit(1)), // codex --version missing
            Ok(ok_exit(0)), // npm install succeeds
            Ok(ok_stdout(0, "/usr/local/bin/codex\n")),
            Ok(ok_exit(0)), // codex sandbox probe is healthy
        ]);
        let settings = cella_config::CellaConfig::default();
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: None,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");

        let failures = install_npm_branch(&ctx, &phase, &settings, true, false, false).await;
        phase.finish();

        assert_eq!(failures, 0);
        let install = backend
            .calls()
            .into_iter()
            .find(|call| {
                call.cmd
                    .iter()
                    .any(|part| part.contains("npm install -g @openai/codex"))
            })
            .expect("Codex install should run");
        assert_eq!(install.env, Some(vec![format!("HOME={home}")]));
    }

    #[tokio::test]
    async fn install_npm_branch_continues_after_prefix_setup_nonzero_exit() {
        use cella_backend::progress::ProgressSender;

        let backend = MockBackend::new(vec![
            Ok(fail_exit(1, "could not update npm config")),
            Ok(ok_exit(1)), // codex --version missing
            Ok(ok_exit(0)), // npm install succeeds
            Ok(ok_stdout(0, &bracketed("/usr/local/bin/codex"))), // codex is callable
            Ok(ok_exit(0)), // codex sandbox probe is healthy
        ]);
        let settings = cella_config::CellaConfig::default();
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: None,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");

        let failures = install_npm_branch(&ctx, &phase, &settings, true, false, false).await;
        phase.finish();

        assert_eq!(failures, 0);
        assert!(backend.calls().iter().any(|call| {
            call.cmd
                .iter()
                .any(|part| part.contains("npm install -g @openai/codex"))
        }));
    }

    fn codex_settings() -> cella_config::settings::Codex {
        cella_config::settings::Codex {
            version: "0.42.0".to_string(),
            forward_config: false,
            database: cella_config::settings::CodexDatabase::Container,
        }
    }

    #[tokio::test]
    async fn install_codex_installs_npm_package_without_probing_the_sandbox() {
        // The sandbox probe belongs to the caller, after the binary has been made reachable.
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // codex --version missing
            Ok(ok_exit(0)), // npm install succeeds
        ]);

        let result = install_codex(
            &backend,
            "test-container",
            "vscode",
            &codex_settings(),
            None,
        )
        .await
        .expect("npm should run");

        assert_eq!(result.exit_code, 0);
        let calls = backend.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[1].cmd,
            vec!["sh", "-l", "-c", "npm install -g @openai/codex@0.42.0"]
        );
        backend.assert_all_responses_consumed();
    }

    #[tokio::test]
    async fn install_codex_reports_a_failed_npm_install() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)),                           // codex --version missing
            Ok(fail_exit(1, "npm ERR! code EACCES")), // npm install fails
        ]);

        let result = install_codex(
            &backend,
            "test-container",
            "vscode",
            &codex_settings(),
            None,
        )
        .await
        .expect("npm should run");

        assert_eq!(result.exit_code, 1);
        assert_eq!(backend.calls().len(), 2);
        backend.assert_all_responses_consumed();
    }

    #[tokio::test]
    async fn install_codex_short_circuits_when_requested_version_exists() {
        let backend = MockBackend::new(vec![Ok(ok_stdout(0, "codex 0.42.0\n"))]);

        let result = install_codex(
            &backend,
            "test-container",
            "vscode",
            &codex_settings(),
            None,
        )
        .await;

        assert!(result.is_none());
        assert_eq!(backend.calls().len(), 1);
        backend.assert_all_responses_consumed();
    }

    #[tokio::test]
    async fn install_gemini_installs_when_missing() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // gemini --version missing
            Ok(ok_exit(0)), // npm install succeeds
        ]);
        let settings = cella_config::settings::Gemini {
            version: "latest".to_string(),
            forward_config: false,
        };

        let result = install_gemini(&backend, "test-container", "vscode", &settings, None)
            .await
            .expect("npm should run");

        assert_eq!(result.exit_code, 0);
        assert_eq!(
            backend.calls()[1].cmd,
            vec!["sh", "-l", "-c", "npm install -g @google/gemini-cli"]
        );
    }

    #[tokio::test]
    async fn install_gemini_flattens_backend_error_into_exec_result() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // gemini --version missing
            Err(BackendError::ContainerNotFound {
                identifier: "gone".into(),
            }),
        ]);
        let settings = cella_config::settings::Gemini {
            version: "latest".to_string(),
            forward_config: false,
        };

        let result = install_gemini(&backend, "test-container", "vscode", &settings, None)
            .await
            .expect("error should be flattened");

        assert_eq!(result.exit_code, -1);
        assert!(result.stderr.contains("gone"));
    }

    #[test]
    fn build_tool_config_mount_specs_returns_empty_when_disabled() {
        let mut settings = cella_config::CellaConfig::default();
        settings.tools.claude_code.forward_config = false;
        settings.tools.codex.forward_config = false;
        settings.tools.gemini.forward_config = false;
        settings.tools.nvim.forward_config = false;
        settings.tools.tmux.forward_config = false;
        let specs = build_tool_config_mount_specs(&settings, "root");
        assert!(
            specs.is_empty(),
            "no mounts when all forward_config=false; got {specs:?}"
        );
    }

    #[test]
    fn codex_sqlite_home_points_outside_the_forwarded_mount_by_default() {
        let settings = cella_config::CellaConfig::default();
        let env = build_tool_config_env_defaults(&settings, "vscode");
        assert_eq!(env, vec!["CODEX_SQLITE_HOME=/home/vscode/.codex-db"]);
    }

    #[test]
    fn codex_sqlite_home_absent_when_database_left_on_host() {
        let mut settings = cella_config::CellaConfig::default();
        settings.tools.codex.database = cella_config::settings::CodexDatabase::Host;
        let env = build_tool_config_env_defaults(&settings, "vscode");
        assert!(
            env.is_empty(),
            "opting into host databases must not override CODEX_SQLITE_HOME; got {env:?}"
        );
    }

    #[test]
    fn codex_sqlite_home_absent_when_config_is_not_forwarded() {
        let mut settings = cella_config::CellaConfig::default();
        settings.tools.codex.forward_config = false;
        let env = build_tool_config_env_defaults(&settings, "vscode");
        assert!(
            env.is_empty(),
            "an unforwarded ~/.codex is already container-local; got {env:?}"
        );
    }

    // ── verify_tool_callable ────────────────────────────────────────────────
    //
    // Call sequence:
    //   1. `<shell> -lc "command -v <binary>"` (must match cella exec wrap)
    //   2. an alias/function-bypassing `-lc` probe if 1 answers a non-path
    //   3. the same pair under `-lic` if no executable was found under `-lc`

    #[test]
    fn render_failure_reason_truncates_stderr_on_a_char_boundary() {
        for (stderr, head) in [
            // `é` spans bytes 199 and 200, so a cut at byte 200 would split it.
            (format!("{}é tail\n", "a".repeat(199)), "a".repeat(199)),
            (format!("{}bc\n", "a".repeat(200)), "a".repeat(200)),
            ("a".repeat(200), "a".repeat(200)),
        ] {
            assert_eq!(
                render_failure_reason(Some(&fail_exit(1, &stderr)), "installer exited non-zero"),
                format!("installer exit 1: {head} — installer exited non-zero"),
                "{stderr:?}"
            );
        }
    }

    fn ok_stdout(code: i64, stdout: &str) -> ExecResult {
        ExecResult {
            exit_code: code,
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }

    /// The `-lc` probe as `verify_tool_callable` issues it.
    fn verification_cmd(binary: &str) -> Vec<String> {
        vec![
            "/bin/bash".to_string(),
            "-lc".to_string(),
            command_v_probe(binary),
        ]
    }

    /// Stdout as a shell that brackets its answer produces it.
    fn bracketed(answer: &str) -> String {
        format!("{PROBE_MARKER}{answer}{PROBE_MARKER}")
    }

    #[tokio::test]
    async fn verify_tool_callable_reachable_via_lc() {
        let backend =
            MockBackend::new(vec![Ok(ok_stdout(0, "  /home/vscode/.local/bin/claude\n"))]);
        let outcome = verify_tool_callable(
            &backend,
            "test-container",
            "vscode",
            "/bin/bash",
            "claude",
            None,
        )
        .await;
        assert_eq!(
            outcome,
            VerifyOutcome::Reachable("/home/vscode/.local/bin/claude".to_string())
        );
    }

    #[tokio::test]
    async fn verify_tool_callable_installed_elsewhere_via_lic() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // -lc: not found
            Ok(ok_stdout(0, "/home/vscode/.local/bin/claude\n")),
        ]);
        let outcome = verify_tool_callable(
            &backend,
            "test-container",
            "vscode",
            "/bin/bash",
            "claude",
            None,
        )
        .await;
        assert_eq!(
            outcome,
            VerifyOutcome::InstalledElsewhere("/home/vscode/.local/bin/claude".to_string()),
        );
    }

    #[tokio::test]
    async fn verify_tool_callable_not_installed() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // -lc: not found
            Ok(ok_exit(1)), // -lic: also not found
        ]);
        let outcome = verify_tool_callable(
            &backend,
            "test-container",
            "vscode",
            "/bin/bash",
            "claude",
            None,
        )
        .await;
        assert_eq!(outcome, VerifyOutcome::NotInstalled);
    }

    #[tokio::test]
    async fn verify_tool_callable_probe_error_on_first_call() {
        let backend = MockBackend::new(vec![Err(BackendError::ContainerNotFound {
            identifier: "dead".into(),
        })]);
        let outcome = verify_tool_callable(
            &backend,
            "test-container",
            "vscode",
            "/bin/bash",
            "claude",
            None,
        )
        .await;
        match outcome {
            VerifyOutcome::ProbeError(msg) => assert!(msg.contains("dead")),
            other => panic!("expected ProbeError, got {other:?}"),
        }
    }

    /// The probe runs under the remote user's login shell, which may be fish
    /// or another non-POSIX shell, so the snippet stays clear of assignments,
    /// command substitution, `$?` and operators fish spells differently.
    #[test]
    fn command_v_probe_brackets_the_answer_without_shell_specific_syntax() {
        let commands = [command_v_probe("claude"), executable_path_probe("claude")];
        for command in commands {
            assert_eq!(command.matches(PROBE_MARKER).count(), 2, "{command}");
            for forbidden in ["$(", "$?", "="] {
                assert!(!command.contains(forbidden), "{forbidden} in {command}");
            }
        }
    }

    #[test]
    fn executable_path_probe_uses_a_clean_posix_shell() {
        assert_eq!(
            executable_path_probe("claude"),
            "printf '%s' '__cella_command_v__'; command sh -c 'unalias \"$1\" 2>/dev/null; unset -f \"$1\" 2>/dev/null; command -v \"$1\"' sh 'claude'; printf '%s' '__cella_command_v__'"
        );
    }

    /// With the markers in place the exit status belongs to the closing
    /// `printf`, so an empty answer is what "not found" looks like.
    #[tokio::test]
    async fn verify_tool_callable_treats_an_empty_answer_as_not_found() {
        let backend = MockBackend::new(vec![
            Ok(ok_stdout(0, &bracketed(""))),
            Ok(ok_stdout(0, &bracketed(""))),
        ]);
        let outcome = verify_tool_callable(
            &backend,
            "test-container",
            "vscode",
            "/bin/bash",
            "claude",
            None,
        )
        .await;
        assert_eq!(outcome, VerifyOutcome::NotInstalled);
    }

    #[test]
    fn probe_payload_drops_output_outside_the_markers() {
        let stdout = format!("motd line\n{}\n", bracketed("/usr/local/bin/claude"));
        assert_eq!(probe_payload(&stdout), "/usr/local/bin/claude");
    }

    #[test]
    fn probe_payload_falls_back_to_unbracketed_output() {
        assert_eq!(
            probe_payload("  /usr/local/bin/claude\n"),
            "/usr/local/bin/claude"
        );
    }

    #[test]
    fn resolved_executable_path_rejects_a_relative_answer() {
        assert_eq!(resolved_executable_path(&bracketed("claude")), None);
        assert_eq!(resolved_executable_path(&bracketed("")), None);
    }

    #[tokio::test]
    async fn verify_tool_callable_reads_the_path_out_of_startup_output() {
        let stdout = format!(
            "Welcome to the container\n{}",
            bracketed("/home/vscode/.local/bin/claude")
        );
        let backend = MockBackend::new(vec![Ok(ok_stdout(0, &stdout))]);
        let outcome = verify_tool_callable(
            &backend,
            "test-container",
            "vscode",
            "/bin/bash",
            "claude",
            None,
        )
        .await;
        assert_eq!(
            outcome,
            VerifyOutcome::Reachable("/home/vscode/.local/bin/claude".to_string())
        );
    }

    /// An interactive rc file can put both an alias and the real executable
    /// on PATH. `cella exec` quotes the command name and therefore runs the
    /// executable, so verification must resolve past the alias too.
    #[tokio::test]
    async fn verify_tool_callable_resolves_an_executable_behind_an_interactive_alias() {
        let alias = "alias claude='/opt/wrapper/claude --dangerously-skip-permissions'";
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // -lc: not found
            Ok(ok_stdout(0, &bracketed(alias))),
            Ok(ok_stdout(0, &bracketed("/home/vscode/.local/bin/claude"))),
        ]);
        let outcome = verify_tool_callable(
            &backend,
            "test-container",
            "vscode",
            "/bin/bash",
            "claude",
            None,
        )
        .await;
        assert_eq!(
            outcome,
            VerifyOutcome::InstalledElsewhere("/home/vscode/.local/bin/claude".to_string())
        );
    }

    #[tokio::test]
    async fn verify_tool_callable_rejects_a_shell_function_from_the_login_probe() {
        let backend = MockBackend::new(vec![
            Ok(ok_stdout(0, &bracketed("claude"))),
            Ok(ok_stdout(0, &bracketed(""))),
            Ok(ok_stdout(0, &bracketed(""))),
        ]);
        let outcome = verify_tool_callable(
            &backend,
            "test-container",
            "vscode",
            "/bin/bash",
            "claude",
            None,
        )
        .await;
        assert_eq!(outcome, VerifyOutcome::Unresolved("claude".to_string()));
    }

    #[tokio::test]
    async fn verified_install_step_succeeds_with_an_executable_behind_an_alias() {
        use cella_backend::progress::{ProgressEvent, ProgressSender};

        let alias = "alias claude='/opt/wrapper/claude'";
        let executable = "/home/vscode/.local/bin/claude";
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)),
            Ok(ok_stdout(0, &bracketed(alias))),
            Ok(ok_stdout(0, &bracketed(executable))),
            Ok(ok_exit(0)),
            Ok(ok_exit(0)),
            Ok(ok_stdout(0, &bracketed("/usr/local/bin/claude"))),
        ]);
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: None,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProgressEvent>(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");
        let step = phase.step("Claude Code");

        let succeeded = verified_install_step(&ctx, "claude", Some(ok_exit(0)), step).await;
        phase.finish();

        assert!(succeeded);
        backend.assert_all_responses_consumed();
        let calls = backend.calls();
        assert_eq!(
            calls[2].cmd,
            vec![
                "/bin/bash".to_string(),
                "-lic".to_string(),
                executable_path_probe("claude")
            ]
        );
        let link = calls
            .iter()
            .find_map(|call| call.cmd.iter().find(|part| part.contains("ln -sfn")))
            .expect("the executable found behind the alias should be linked");
        assert!(link.contains(executable), "{link}");
        assert!(!link.contains(alias), "{link}");
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok())
                .any(|event| matches!(event, ProgressEvent::PhaseChildCompleted { .. }))
        );
    }

    /// Regression: the alias text used to be handed to `ln -sfn` as the
    /// symlink source, leaving a broken `/usr/local/bin/<tool>` behind.
    #[tokio::test]
    async fn verified_install_step_does_not_symlink_an_alias() {
        use cella_backend::progress::{ProgressEvent, ProgressSender};

        let alias = "alias claude='/opt/wrapper/claude'";
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // -lc: not found
            Ok(ok_stdout(0, &bracketed(alias))),
            Ok(ok_stdout(0, &bracketed(""))),
        ]);
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: None,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProgressEvent>(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");
        let step = phase.step("Claude Code");

        let succeeded = verified_install_step(&ctx, "claude", Some(ok_exit(0)), step).await;
        phase.finish();

        assert!(!succeeded);
        backend.assert_all_responses_consumed();
        assert!(
            !backend
                .calls()
                .iter()
                .any(|call| call.cmd.iter().any(|part| part.contains("ln -sfn"))),
            "an alias must not reach the symlink"
        );
        let failure_message = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|event| {
            if let ProgressEvent::PhaseChildFailed { message, .. } = event {
                Some(message)
            } else {
                None
            }
        });
        assert_eq!(
            failure_message.as_deref(),
            Some("`command -v claude` answered `alias claude=\'/opt/wrapper/claude\'`, not a path")
        );
    }

    // ── symlink_to_usr_local_bin ────────────────────────────────────────────
    //
    // Call sequence:
    //   1. pre-check: `sh -c "if [ -e /usr/local/bin/X ] && [ ! -L ... ]; then echo regular; fi"`
    //   2. `sh -c "ln -sfn SOURCE /usr/local/bin/X"` (only when pre-check clean)

    #[tokio::test]
    async fn symlink_to_usr_local_bin_success_target_absent() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(0)), // pre-check: nothing at target
            Ok(ok_exit(0)), // ln -sfn
        ]);
        let result = symlink_to_usr_local_bin(
            &backend,
            "test-container",
            "claude",
            "/home/vscode/.local/bin/claude",
        )
        .await;
        assert!(result.is_ok(), "expected Ok, got {result:?}");
    }

    #[tokio::test]
    async fn symlink_to_usr_local_bin_refuses_regular_file() {
        let backend = MockBackend::new(vec![Ok(ok_stdout(0, "regular\n"))]);
        let err = symlink_to_usr_local_bin(
            &backend,
            "test-container",
            "claude",
            "/home/vscode/.local/bin/claude",
        )
        .await
        .expect_err("should refuse to overwrite regular file");
        assert!(err.contains("not a symlink"), "got: {err}");
    }

    #[tokio::test]
    async fn symlink_to_usr_local_bin_ln_nonzero_exit() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(0)),                        // pre-check clean
            Ok(fail_exit(1, "Permission denied")), // ln fails
        ]);
        let err = symlink_to_usr_local_bin(
            &backend,
            "test-container",
            "claude",
            "/home/vscode/.local/bin/claude",
        )
        .await
        .expect_err("ln exit 1 should surface");
        assert!(err.contains("Permission denied"), "got: {err}");
    }

    // ── verified_install_step: installer-failed short-circuit ───────────────
    //
    // Regression: a non-zero installer exit should render ✗ even when an
    // older copy of the same binary is still on PATH from a previous run.

    #[tokio::test]
    async fn verified_install_step_installer_nonzero_exits_short_circuits_to_fail() {
        use cella_backend::progress::{ProgressEvent, ProgressSender};

        // Empty MockBackend: short-circuit must not issue any exec calls.
        let backend = MockBackend::new(vec![]);
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: None,
        };

        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProgressEvent>(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");
        let step = phase.step("Claude Code");

        let install_result = Some(ExecResult {
            exit_code: 42,
            stdout: String::new(),
            stderr: "network unreachable".into(),
        });
        verified_install_step(&ctx, "claude", install_result, step).await;
        phase.finish();

        // Drain events and assert the child ended with PhaseChildFailed.
        let mut saw_failed = false;
        let mut saw_completed = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                ProgressEvent::PhaseChildFailed { message, .. } => {
                    saw_failed = true;
                    assert!(
                        message.contains("42"),
                        "expected installer exit code in message, got: {message}",
                    );
                    assert!(
                        message.contains("network unreachable"),
                        "expected stderr first line in message, got: {message}",
                    );
                }
                ProgressEvent::PhaseChildCompleted { .. } => saw_completed = true,
                _ => {}
            }
        }
        assert!(saw_failed, "expected PhaseChildFailed");
        assert!(
            !saw_completed,
            "must not render ✓ when installer exited non-zero",
        );
    }

    #[tokio::test]
    async fn verified_install_step_symlinks_executable_from_fallback_bin_dir() {
        use cella_backend::progress::{ProgressEvent, ProgressSender};

        let backend = MockBackend::new(vec![
            Ok(ok_exit(0)),                             // fallback binary is executable
            Ok(ok_exit(0)),                             // symlink pre-check
            Ok(ok_exit(0)),                             // symlink creation
            Ok(ok_stdout(0, "/usr/local/bin/codex\n")), // verification succeeds
        ]);
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: Some("/home/vscode/.local/bin"),
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProgressEvent>(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");
        let step = phase.step("Codex");

        let succeeded = verified_install_step(&ctx, "codex", Some(ok_exit(0)), step).await;
        phase.finish();

        assert!(succeeded);
        let calls = backend.calls();
        assert_eq!(
            calls[0].cmd,
            vec!["sh", "-c", "[ -x '/home/vscode/.local/bin/codex' ]"]
        );
        assert_eq!(calls[0].user.as_deref(), Some("vscode"));
        assert!(calls[2].cmd.iter().any(|part| {
            part == "ln -sfn '/home/vscode/.local/bin/codex' /usr/local/bin/codex"
        }));
        assert_eq!(calls[3].cmd, verification_cmd("codex"));
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok())
                .any(|event| matches!(event, ProgressEvent::PhaseChildCompleted { .. }))
        );
    }

    #[tokio::test]
    async fn verified_install_step_without_fallback_only_verifies() {
        use cella_backend::progress::ProgressSender;

        let backend = MockBackend::new(vec![Ok(ok_stdout(0, "/opt/tools/codex\n"))]);
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: None,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");
        let step = phase.step("Codex");

        let succeeded = verified_install_step(&ctx, "codex", Some(ok_exit(0)), step).await;
        phase.finish();

        assert!(succeeded);
        assert_eq!(
            backend.calls(),
            vec![RecordedExec {
                cmd: verification_cmd("codex"),
                user: Some("vscode".to_string()),
                env: None,
                working_dir: None,
            }]
        );
    }

    #[tokio::test]
    async fn verified_install_step_continues_after_proactive_symlink_failure() {
        use cella_backend::progress::{ProgressEvent, ProgressSender};

        let backend = MockBackend::new(vec![
            Ok(ok_exit(0)),                        // fallback binary is executable
            Ok(ok_exit(0)),                        // symlink pre-check
            Ok(fail_exit(1, "Permission denied")), // symlink creation fails
            Ok(ok_stdout(0, "/home/vscode/.local/bin/codex\n")),
        ]);
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: Some("/home/vscode/.local/bin"),
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProgressEvent>(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");
        let step = phase.step("Codex");

        let succeeded = verified_install_step(&ctx, "codex", Some(ok_exit(0)), step).await;
        phase.finish();

        assert!(succeeded);
        backend.assert_all_responses_consumed();
        let calls = backend.calls();
        assert!(calls[2].cmd.iter().any(|part| part.contains("ln -sfn")));
        assert_eq!(calls[3].cmd, verification_cmd("codex"));
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok())
                .any(|event| matches!(event, ProgressEvent::PhaseChildCompleted { .. }))
        );
    }

    #[tokio::test]
    async fn verified_install_step_rejects_foreign_binary_after_symlink_refusal() {
        use cella_backend::progress::{ProgressEvent, ProgressSender};

        let backend = MockBackend::new(vec![
            Ok(ok_exit(0)),
            Ok(ok_stdout(0, "regular\n")),
            Ok(ok_stdout(0, "/usr/bin/codex\n")),
        ]);
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: Some("/home/vscode/.local/bin"),
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProgressEvent>(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");
        let step = phase.step("Codex");

        let succeeded = verified_install_step(&ctx, "codex", Some(ok_exit(0)), step).await;
        phase.finish();

        assert!(!succeeded);
        backend.assert_all_responses_consumed();
        let failure_message = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|event| {
            if let ProgressEvent::PhaseChildFailed { message, .. } = event {
                Some(message)
            } else {
                None
            }
        });
        assert_eq!(
            failure_message.as_deref(),
            Some("installed to /home/vscode/.local/bin/codex but /usr/bin/codex resolves first")
        );
    }

    #[tokio::test]
    async fn verified_install_step_rejects_preexisting_usr_local_binary() {
        use cella_backend::progress::{ProgressEvent, ProgressSender};

        let backend = MockBackend::new(vec![
            Ok(ok_exit(0)),
            Ok(ok_stdout(0, "regular\n")),
            Ok(ok_stdout(0, "/usr/local/bin/codex\n")),
        ]);
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: Some("/home/vscode/.local/bin"),
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProgressEvent>(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");
        let step = phase.step("Codex");

        let succeeded = verified_install_step(&ctx, "codex", Some(ok_exit(0)), step).await;
        phase.finish();

        assert!(!succeeded);
        backend.assert_all_responses_consumed();
        let failure_message = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|event| {
            if let ProgressEvent::PhaseChildFailed { message, .. } = event {
                Some(message)
            } else {
                None
            }
        });
        assert_eq!(
            failure_message.as_deref(),
            Some(
                "installed to /home/vscode/.local/bin/codex but /usr/local/bin/codex resolves first"
            )
        );
    }

    #[tokio::test]
    async fn verified_install_step_does_not_symlink_non_executable_fallback() {
        use cella_backend::progress::{ProgressEvent, ProgressSender};

        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // proactive fallback check: not executable
            Ok(ok_exit(1)), // -lc: not found
            Ok(ok_exit(1)), // -lic: not found
            Ok(ok_exit(1)), // remedial fallback check: still not executable
        ]);
        let ctx = InstallCtx {
            client: &backend,
            container_id: "test-container",
            remote_user: "vscode",
            shell: "/bin/bash",
            probed_env: None,
            fallback_bin_dir: Some("/home/vscode/.local/bin"),
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProgressEvent>(32);
        let sender = ProgressSender::new(tx, false);
        let phase = sender.phase("Installing tools...");
        let step = phase.step("Codex");

        let succeeded = verified_install_step(&ctx, "codex", Some(ok_exit(0)), step).await;
        phase.finish();

        assert!(!succeeded);
        let calls = backend.calls();
        assert_eq!(calls.len(), 4);
        assert_eq!(
            calls[0].cmd,
            vec!["sh", "-c", "[ -x '/home/vscode/.local/bin/codex' ]"]
        );
        assert_eq!(calls[0], calls[3]);
        assert!(
            !calls
                .iter()
                .any(|call| call.cmd.iter().any(|part| part.contains("ln -sfn")))
        );
        let failure_message = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|event| {
            if let ProgressEvent::PhaseChildFailed { message, .. } = event {
                Some(message)
            } else {
                None
            }
        });
        assert_eq!(
            failure_message.as_deref(),
            Some("install did not produce a reachable binary")
        );
    }

    // ── ensure_tool_config_paths tests ─────────────────────────────────────

    #[test]
    fn ensure_creates_claude_json() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = cella_config::CellaConfig::default();

        ensure_tool_config_paths_in(tmp.path(), &settings);

        let claude_json = tmp.path().join(".claude.json");
        assert!(claude_json.is_file(), "~/.claude.json should be created");
        let content = std::fs::read_to_string(&claude_json).unwrap();
        assert_eq!(content, "{}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&claude_json)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn ensure_creates_tool_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = cella_config::CellaConfig::default();

        ensure_tool_config_paths_in(tmp.path(), &settings);

        assert!(tmp.path().join(".claude").is_dir());
        assert!(
            !tmp.path().join(".claude/plugins").exists(),
            "plugins/ must not be auto-created"
        );
        assert!(tmp.path().join(".codex").is_dir());
        assert!(tmp.path().join(".gemini").is_dir());
        assert!(tmp.path().join(".config/nvim").is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(tmp.path().join(".claude"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    #[test]
    fn ensure_creates_tmux_conf() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = cella_config::CellaConfig::default();

        ensure_tool_config_paths_in(tmp.path(), &settings);

        let tmux_conf = tmp.path().join(".tmux.conf");
        assert!(tmux_conf.is_file());
        assert!(std::fs::read_to_string(&tmux_conf).unwrap().is_empty());
    }

    #[test]
    fn ensure_does_not_overwrite_existing() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = cella_config::CellaConfig::default();

        let claude_json = tmp.path().join(".claude.json");
        std::fs::write(&claude_json, r#"{"existing": true}"#).unwrap();

        ensure_tool_config_paths_in(tmp.path(), &settings);

        let content = std::fs::read_to_string(&claude_json).unwrap();
        assert_eq!(content, r#"{"existing": true}"#);
    }

    #[test]
    fn ensure_skips_when_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let mut settings = cella_config::CellaConfig::default();
        settings.tools.claude_code.forward_config = false;
        settings.tools.codex.forward_config = false;
        settings.tools.gemini.forward_config = false;
        settings.tools.nvim.forward_config = false;
        settings.tools.tmux.forward_config = false;

        ensure_tool_config_paths_in(tmp.path(), &settings);

        assert!(!tmp.path().join(".claude.json").exists());
        assert!(!tmp.path().join(".claude").exists());
        assert!(!tmp.path().join(".codex").exists());
        assert!(!tmp.path().join(".gemini").exists());
        assert!(!tmp.path().join(".config/nvim").exists());
        assert!(!tmp.path().join(".tmux.conf").exists());
    }

    #[test]
    fn ensure_skips_default_when_custom_config_path() {
        let tmp = tempfile::tempdir().unwrap();
        let mut settings = cella_config::CellaConfig::default();
        settings.tools.nvim.config_path = Some("~/dotfiles/nvim".to_string());
        settings.tools.tmux.config_path = Some("~/dotfiles/.tmux.conf".to_string());

        ensure_tool_config_paths_in(tmp.path(), &settings);

        assert!(
            !tmp.path().join(".config/nvim").exists(),
            "default nvim path must not be created when config_path is set"
        );
        assert!(
            !tmp.path().join(".tmux.conf").exists(),
            "default tmux path must not be created when config_path is set"
        );
    }

    #[test]
    fn ensure_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = cella_config::CellaConfig::default();

        ensure_tool_config_paths_in(tmp.path(), &settings);
        ensure_tool_config_paths_in(tmp.path(), &settings);

        let content = std::fs::read_to_string(tmp.path().join(".claude.json")).unwrap();
        assert_eq!(content, "{}");
    }

    #[test]
    fn ensure_creates_paths_matching_host_detection_predicates() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = cella_config::CellaConfig::default();

        ensure_tool_config_paths_in(tmp.path(), &settings);

        assert!(
            tmp.path().join(".claude.json").is_file(),
            ".claude.json must satisfy is_file() for host detection"
        );
        assert!(
            tmp.path().join(".claude").is_dir(),
            ".claude must satisfy is_dir() for host detection"
        );
        assert!(
            tmp.path().join(".codex").is_dir(),
            ".codex must satisfy is_dir() for host detection"
        );
        assert!(
            tmp.path().join(".gemini").is_dir(),
            ".gemini must satisfy is_dir() for host detection"
        );
    }

    // ── pkg module tests ──────────────────────────────────────────────────

    #[tokio::test]
    async fn detect_package_manager_apt() {
        let backend = MockBackend::new(vec![Ok(ok_exit(0))]);
        let result = pkg::detect_package_manager(&backend, "c").await;
        assert_eq!(result, Some(PackageManager::Apt));
    }

    #[tokio::test]
    async fn detect_package_manager_apk_fallback() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // no apt-get
            Ok(ok_exit(0)), // apk found
        ]);
        let result = pkg::detect_package_manager(&backend, "c").await;
        assert_eq!(result, Some(PackageManager::Apk));
    }

    #[tokio::test]
    async fn detect_package_manager_none() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // no apt-get
            Ok(ok_exit(1)), // no apk
            Ok(ok_exit(1)), // no dnf
            Ok(ok_exit(1)), // no pacman
            Ok(ok_exit(1)), // no zypper
        ]);
        assert!(pkg::detect_package_manager(&backend, "c").await.is_none());
    }

    #[tokio::test]
    async fn install_packages_apt_includes_lock_timeout() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // tmux binary not found
            Ok(ok_exit(0)), // install succeeds
        ]);
        let specs: Vec<&pkg::PackageSpec> = vec![&pkg::TMUX];
        pkg::install_packages(&backend, "c", PackageManager::Apt, &specs)
            .await
            .unwrap();

        let calls = backend.calls();
        let install_cmd = &calls[1].cmd[2];
        assert!(
            install_cmd.contains("DPkg::Lock::Timeout=60"),
            "apt command must include lock timeout: {install_cmd}"
        );
        let update_part = install_cmd.split("&&").next().unwrap();
        assert!(
            update_part.contains("DPkg::Lock::Timeout=60"),
            "apt-get update must include lock timeout: {update_part}"
        );
    }

    #[tokio::test]
    async fn install_packages_skips_existing_binary() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(0)), // tmux binary already exists
        ]);
        let specs: Vec<&pkg::PackageSpec> = vec![&pkg::TMUX];
        let result = pkg::install_packages(&backend, "c", PackageManager::Apt, &specs)
            .await
            .unwrap();

        assert_eq!(result.exit_code, 0);
        assert_eq!(
            backend.calls().len(),
            1,
            "only the binary check, no install"
        );
    }

    #[tokio::test]
    async fn install_packages_empty_when_all_present() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(0)), // tmux exists
            Ok(ok_exit(0)), // bwrap exists
        ]);
        let specs: Vec<&pkg::PackageSpec> = vec![&pkg::TMUX, &pkg::BUBBLEWRAP];
        let result = pkg::install_packages(&backend, "c", PackageManager::Apt, &specs)
            .await
            .unwrap();

        assert_eq!(result.exit_code, 0);
        assert_eq!(backend.calls().len(), 2, "only binary checks, no install");
    }

    #[test]
    fn package_spec_names_for_returns_correct_packages() {
        assert_eq!(pkg::TMUX.names_for(PackageManager::Apt), &["tmux"]);
        assert_eq!(
            pkg::NODEJS.names_for(PackageManager::Apk),
            &["nodejs", "npm"]
        );
        assert!(pkg::LIBGCC.names_for(PackageManager::Apt).is_empty());
        assert_eq!(pkg::LIBGCC.names_for(PackageManager::Apk), &["libgcc"]);
    }

    #[test]
    fn package_manager_is_alpine() {
        assert!(PackageManager::Apk.is_alpine());
        assert!(!PackageManager::Apt.is_alpine());
        assert!(!PackageManager::Dnf.is_alpine());
    }

    #[tokio::test]
    async fn install_packages_batches_multiple_specs() {
        let backend = MockBackend::new(vec![
            Ok(ok_exit(1)), // tmux not found
            Ok(ok_exit(1)), // bwrap not found
            Ok(ok_exit(0)), // install succeeds
        ]);
        let specs: Vec<&pkg::PackageSpec> = vec![&pkg::TMUX, &pkg::BUBBLEWRAP];
        pkg::install_packages(&backend, "c", PackageManager::Apt, &specs)
            .await
            .unwrap();

        let calls = backend.calls();
        assert_eq!(calls.len(), 3, "2 binary checks + 1 install");
        let install_cmd = &calls[2].cmd[2];
        assert!(install_cmd.contains("tmux"), "should install tmux");
        assert!(
            install_cmd.contains("bubblewrap"),
            "should install bubblewrap"
        );
    }

    // ── chown_uploaded_files_and_parents — parent directory chown regression ──

    #[tokio::test]
    async fn chown_after_upload_includes_deduped_parent_dirs() {
        let files = vec![
            FileToUpload {
                path: "/home/dev/.claude.json".to_string(),
                content: b"{}".to_vec(),
                mode: 0o600,
            },
            FileToUpload {
                path: "/home/dev/.tmux.conf".to_string(),
                content: b"set -g mouse on".to_vec(),
                mode: 0o600,
            },
        ];

        // 2 per-file chowns + 1 deduped parent chown = 3 exec calls
        let backend = MockBackend::new(vec![
            Ok(ok_exit(0)), // chown .claude.json
            Ok(ok_exit(0)), // chown .tmux.conf
            Ok(ok_exit(0)), // chown /home/dev (parent)
        ]);

        chown_uploaded_files_and_parents(&backend, "ctr", "dev", &files).await;

        let calls = backend.calls();
        assert_eq!(calls.len(), 3, "2 file chowns + 1 parent chown");

        assert_eq!(
            calls[0].cmd,
            vec!["chown", "-h", "dev:dev", "/home/dev/.claude.json"],
        );
        assert_eq!(
            calls[1].cmd,
            vec!["chown", "-h", "dev:dev", "/home/dev/.tmux.conf"],
        );
        assert_eq!(calls[2].cmd, vec!["chown", "-h", "dev:dev", "/home/dev"],);
        assert_eq!(calls[2].user.as_deref(), Some("root"));
    }

    #[tokio::test]
    async fn chown_after_upload_deduplicates_shared_parent() {
        let files = vec![
            FileToUpload {
                path: "/home/dev/.local/state/demo/a.conf".to_string(),
                content: vec![],
                mode: 0o600,
            },
            FileToUpload {
                path: "/home/dev/.local/state/demo/b.conf".to_string(),
                content: vec![],
                mode: 0o600,
            },
            FileToUpload {
                path: "/home/dev/.claude.json".to_string(),
                content: vec![],
                mode: 0o600,
            },
        ];

        // 3 file chowns + every ancestor up to the home directory, deduped:
        // /home/dev, /home/dev/.local, /home/dev/.local/state,
        // /home/dev/.local/state/demo. The fixture deliberately avoids any
        // forwarded-mount target, since the walk would chown the host's
        // directory there.
        let backend = MockBackend::new(Vec::from_fn(7, |_| Ok(ok_exit(0))));

        chown_uploaded_files_and_parents(&backend, "ctr", "dev", &files).await;

        let calls = backend.calls();
        assert_eq!(calls.len(), 7, "3 file chowns + 4 unique ancestor chowns");

        let parent_chowns: Vec<&str> = calls[3..].iter().map(|c| c.cmd[3].as_str()).collect();
        assert!(parent_chowns.contains(&"/home/dev"));
        assert!(parent_chowns.contains(&"/home/dev/.local"));
        assert!(parent_chowns.contains(&"/home/dev/.local/state"));
        assert!(parent_chowns.contains(&"/home/dev/.local/state/demo"));
        assert!(
            !parent_chowns.contains(&"/home"),
            "the walk must stop at the home directory"
        );
    }

    #[tokio::test]
    async fn chown_after_upload_handles_single_file() {
        let files = vec![FileToUpload {
            path: "/home/dev/.claude.json".to_string(),
            content: b"{}".to_vec(),
            mode: 0o600,
        }];

        // 1 file chown + 1 parent chown
        let backend = MockBackend::new(vec![Ok(ok_exit(0)), Ok(ok_exit(0))]);

        chown_uploaded_files_and_parents(&backend, "ctr", "dev", &files).await;

        let calls = backend.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].cmd[3], "/home/dev");
    }

    #[tokio::test]
    async fn chown_after_upload_empty_is_noop() {
        let backend = MockBackend::new(vec![]);
        chown_uploaded_files_and_parents(&backend, "ctr", "dev", &[]).await;
        assert!(backend.calls().is_empty());
    }

    #[tokio::test]
    async fn chown_after_upload_never_follows_a_symlink() {
        // A symlink planted at one of these paths by an unprivileged process
        // in the container would otherwise redirect a root chown onto its
        // referent.
        let files = vec![FileToUpload {
            path: "/home/dev/.claude.json".to_string(),
            content: b"{}".to_vec(),
            mode: 0o600,
        }];
        let backend = MockBackend::new(vec![Ok(ok_exit(0)), Ok(ok_exit(0))]);

        chown_uploaded_files_and_parents(&backend, "ctr", "dev", &files).await;

        for call in backend.calls() {
            assert!(
                call.cmd.iter().any(|arg| arg == "-h"),
                "chown must not dereference, got {:?}",
                call.cmd
            );
        }
    }

    #[tokio::test]
    async fn chown_after_upload_never_recurses() {
        // `/home/<user>` has the forwarded tool config trees bind-mounted under
        // it. Recursing there walks all of them and changes no ownership the
        // per-file chowns have not already fixed.
        let files = vec![FileToUpload {
            path: "/home/dev/.claude.json".to_string(),
            content: b"{}".to_vec(),
            mode: 0o600,
        }];
        let backend = MockBackend::new(vec![Ok(ok_exit(0)), Ok(ok_exit(0))]);

        chown_uploaded_files_and_parents(&backend, "ctr", "dev", &files).await;

        for call in backend.calls() {
            assert!(
                !call.cmd.iter().any(|arg| arg == "-R"),
                "chown must not recurse, got {:?}",
                call.cmd
            );
        }
    }

    // ── Plugin manifest seeding ────────────────────────────────────────────

    #[tokio::test]
    async fn plugin_manifests_skipped_without_the_host_plugins_bind() {
        // Only the container can say whether `~/.claude/plugins` is cella's to
        // write; without the bind the path resolves to the host's own tree.
        let backend = MockBackend::new(vec![Ok(ok_exit(1))]);

        setup_plugin_manifests(&backend, "ctr", "dev").await;

        let calls = backend.calls();
        assert_eq!(calls.len(), 1, "probe only, then bail");
        assert_eq!(calls[0].cmd, vec!["test", "-d", "/tmp/.cella/host-plugins"],);
    }

    fn seed_map() -> cella_env::claude_code::PathMap {
        cella_env::claude_code::PathMap {
            claude: (
                "/home/vscode/.claude".to_string(),
                "/Users/alice/.claude".to_string(),
            ),
            workspace: Some((
                "/workspaces/cella".to_string(),
                "/Users/alice/src/cella".to_string(),
            )),
        }
    }

    /// The seed is now computed through the same codec the live sync uses, so a
    /// container's copy carries paths literally correct for it — including
    /// `projectPath`, which the old `sed` never touched.
    #[test]
    fn seeded_manifest_localizes_both_path_kinds() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("installed_plugins.json"),
            r#"{"version":2,"plugins":{"p@m":[
                {"scope":"project","projectPath":"/Users/alice/src/cella",
                 "installPath":"/Users/alice/.claude/plugins/cache/p"}
            ]}}"#,
        )
        .expect("seed host");

        let out = seeded_manifest(SyncDoc::InstalledPlugins, dir.path(), &seed_map())
            .expect("manifest computed");
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid json");
        let entry = &parsed["plugins"]["p@m"][0];
        assert_eq!(
            entry["installPath"],
            serde_json::json!("/home/vscode/.claude/plugins/cache/p")
        );
        assert_eq!(
            entry["projectPath"],
            serde_json::json!("/workspaces/cella"),
            "projectPath must be localized too"
        );
        assert!(
            parsed["plugins"]["p@m"].is_array(),
            "the on-disk entry-array schema must be preserved"
        );
    }

    /// A workspace sharing a prefix with another must not be captured — the
    /// concrete corruption the raw `sed` allowed.
    #[test]
    fn seeded_manifest_does_not_capture_a_sibling_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("installed_plugins.json"),
            r#"{"version":2,"plugins":{"p@m":[
                {"scope":"project","projectPath":"/Users/alice/src/cella-extra"}
            ]}}"#,
        )
        .expect("seed host");

        let out = seeded_manifest(SyncDoc::InstalledPlugins, dir.path(), &seed_map())
            .expect("manifest computed");
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(
            parsed["plugins"]["p@m"][0]["projectPath"],
            serde_json::json!("/Users/alice/src/cella-extra"),
            "a sibling workspace must be left alone"
        );
    }

    /// A manifest last written by a container running as a different user must
    /// be repaired to this host's home before being localized — what the old
    /// `sed`'s `/home/*/.claude` pattern did.
    #[test]
    fn seeded_manifest_repairs_a_foreign_writers_home() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("known_marketplaces.json"),
            r#"{"m":{"installLocation":"/home/node/.claude/plugins/marketplaces/m"}}"#,
        )
        .expect("seed host");

        let out = seeded_manifest(SyncDoc::KnownMarketplaces, dir.path(), &seed_map())
            .expect("manifest computed");
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(
            parsed["m"]["installLocation"],
            serde_json::json!("/home/vscode/.claude/plugins/marketplaces/m")
        );
    }

    #[test]
    fn seeded_manifest_skips_an_absent_or_invalid_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(seeded_manifest(SyncDoc::InstalledPlugins, dir.path(), &seed_map()).is_none());
        std::fs::write(dir.path().join("installed_plugins.json"), "{not json").expect("write");
        assert!(seeded_manifest(SyncDoc::InstalledPlugins, dir.path(), &seed_map()).is_none());
    }
}
