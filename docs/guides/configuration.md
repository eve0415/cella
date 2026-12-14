# Configuration

Cella uses a layered configuration system that lets you set defaults globally, override per-project, and embed settings in `devcontainer.json`. Config files use TOML (preferred) or JSON with JSONC comments.

## Config file locations

Cella loads configuration from three locations, merged in order:

| Priority | Path | Scope |
|----------|------|-------|
| 1 (lowest) | `~/.cella/config.toml` | Global defaults for all projects |
| 2 | `customizations.cella` in `devcontainer.json` | Shared with version control |
| 3 (highest) | `.devcontainer/cella.toml` | Project-level overrides |

Each location is optional. When no config files exist, all settings use their defaults.

The global and project-level configs can use either `.toml` or `.json` extension. When both exist in the same directory, the TOML file takes precedence and the JSON file is ignored. JSON files support JSONC comments (`//` and `/* */`).

### devcontainer.json

Settings in `devcontainer.json` go under `customizations.cella`:

```jsonc
{
  "image": "mcr.microsoft.com/devcontainers/base:ubuntu",
  "customizations": {
    "cella": {
      "credentials": { "gh": true },
      "tools": { "claude-code": { "version": "stable" } }
    }
  }
}
```

## Resolution order and merge semantics

Layers are merged from lowest to highest priority. The merge algorithm handles different value types differently:

| Value type | Behavior | Example |
|------------|----------|---------|
| Scalar (string, number, bool) | Higher-priority layer wins | `mode = "logged"` overrides `mode = "disabled"` |
| Object | Recursive merge — sibling fields are preserved | Setting `[credentials.ai] enabled = false` in project config doesn't remove `gh = true` from global |
| Array | Concatenated — all layers' entries are combined | `network.rules` from global + project are joined, not replaced |

Array concatenation is notable: if the global config defines two network rules and the project config defines one, the result has all three. This is intentional — it lets teams layer organizational rules with project-specific ones.

### Example

Global config (`~/.cella/config.toml`):

```toml
[credentials]
gh = true

[credentials.ai]
enabled = true
openai = false
```

Project config (`.devcontainer/cella.toml`):

```toml
[credentials.ai]
anthropic = false
```

Result after merge:

```toml
[credentials]
gh = true                # preserved from global

[credentials.ai]
enabled = true           # preserved from global
openai = false           # preserved from global
anthropic = false        # added by project
```

## Settings reference

All enum values are lowercase strings in config files.

### `[credentials]`

Controls credential forwarding into containers.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `gh` | bool | `true` | Forward GitHub CLI credentials |

```toml
[credentials]
gh = true
```

#### `[credentials.ai]`

Controls which AI provider API keys are forwarded from the host environment into containers. Unknown provider names default to enabled.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | bool | `true` | Global toggle — when `false`, no AI keys are forwarded |
| *`<provider>`* | bool | `true` | Per-provider override — known providers: `anthropic`, `openai`, `gemini`, `groq`, `mistral`, `deepseek`, `xai`, `fireworks`, `together`, `perplexity`, `cohere`, `typesafe` |

```toml
[credentials.ai]
enabled = true
openai = false         # disable OpenAI key forwarding
anthropic = true       # explicitly enable (also the default)
```

When `enabled = false`, all per-provider toggles are ignored and no keys are forwarded.

### `[tools]`

Controls tool installation and host config forwarding for dev tools. Tools are **not installed by default** — use `cella install` to install tools on-demand, or list them in `install` for eager installation during `cella up`.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `install` | list | `[]` | Tools to install during `cella up`. Valid values are `"antigravity"`, `"claude-code"`, `"codex"`, `"gemini"`, `"gemini-api"`, `"nvim"`, and `"tmux"` |

```toml
[tools]
install = ["claude-code", "nvim"]
```

#### `cella install`

Install tools into a running container:

```sh
cella install                    # interactive selector
cella install claude-code nvim   # install specific tools
cella install antigravity gemini-api  # install specific tools
cella install --all              # install everything
cella install codex --version 0.1.2  # pin a version
cella install gemini-api --version 0.7.0  # pin a version
```

After installing, run tools with `cella exec`:

```sh
cella exec nvim
cella exec tmux new-session -As main
```

#### `[tools.claude-code]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `forward_config` | bool | `true` | Bind-mount host config into the container |
| `version` | string | `"latest"` | `"latest"`, `"stable"`, or a pinned version like `"1.0.58"` |

Host paths mounted when `forward_config = true`:
- `~/.claude/` → `$HOME/.claude/`
- `~/.claude.json` → `$HOME/.claude.json`

```toml
[tools.claude-code]
forward_config = true
version = "latest"
```

#### `[tools.codex]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `forward_config` | bool | `true` | Bind-mount host config into the container |
| `database` | `"container"` \| `"host"` | `"container"` | Where Codex keeps its SQLite databases |
| `version` | string | `"latest"` | `"latest"` or a pinned version like `"0.1.2"` |

Host paths mounted when `forward_config = true`:
- `~/.codex/` → `$HOME/.codex/`

Codex opens its SQLite databases in WAL mode, which only works while every process using them shares one kernel.
The forwarded `~/.codex` is shared with the Codex app on your host, which does not share a kernel with the container, so by default cella points `CODEX_SQLITE_HOME` at `$HOME/.codex-db` inside the container and leaves the rest of `~/.codex` forwarded.
Config, credentials and session transcripts stay shared, and Codex rebuilds its thread index from the forwarded transcripts, so history survives a container rebuild.
Set `database = "host"` to keep the databases on the mount instead.

```toml
[tools.codex]
version = "latest"
```

#### `[tools.antigravity]`

Antigravity CLI (`agy`) updates itself. Its optional `[tools.antigravity]` table is empty, and `[tools.gemini] forward_config` controls its shared `~/.gemini/` mount.

For headless OAuth sign-in, run `cella exec agy login --no-browser` and follow the prompts. Antigravity uses Linux Secret Service over D-Bus when available and can store the session in a file on headless systems. For API-key access, set `GEMINI_API_KEY` on the host and add `"modelProvider": "gemini"` to `~/.gemini/antigravity-cli/settings.json` in the container or on the host when the directory is forwarded. [Google Antigravity authentication docs](https://antigravity.google/docs/install/?tab=cli), [Antigravity CLI changelog](https://github.com/google-antigravity/antigravity-cli/blob/main/CHANGELOG.md)

The mount shares updater state in `~/.gemini/antigravity-cli/updater/` with the host. To disable updates inside the container, set `AGY_CLI_DISABLE_AUTO_UPDATE` to `"true"` in `containerEnv` in `devcontainer.json`. [Google Antigravity troubleshooting docs](https://antigravity.google/docs/cli/troubleshooting/)

#### `[tools.gemini]`

Since June 18, 2026, Google has directed Gemini CLI users on the free, Google AI Pro, and Google AI Ultra tiers to Antigravity CLI. Gemini CLI remains available with Gemini Code Assist Standard or Enterprise and paid Gemini API keys. [Gemini Code Assist docs](https://developers.google.com/gemini-code-assist/docs/deprecations/code-assist-individuals), [Google Developers Blog](https://developers.googleblog.com/an-important-update-transitioning-gemini-cli-to-antigravity-cli/)

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `forward_config` | bool | `true` | Bind-mount the shared Gemini CLI and Antigravity CLI config directory into the container |
| `version` | string | `"latest"` | `"latest"` or a pinned version like `"0.1.2"` |

Host paths mounted when `forward_config = true`:
- `~/.gemini/` → `$HOME/.gemini/`

```toml
[tools.gemini]
version = "latest"
```

#### `[tools.gemini-api]`

Gemini API CLI (`gemini-api`) provides terminal and script access to the Gemini API. It uses the existing `GEMINI_API_KEY` forwarding and keeps its config inside the container.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `version` | string | `"latest"` | `"latest"` or a pin such as `"0.7.0"` or `"v0.7.0"`. The first pinnable release is `v0.3.0`. |

Without D-Bus, `gemini-api auth login` saves the key in plain text in `~/.config/gemini-api/config.yaml`. Set `GEMINI_NO_KEYRING` to `"true"` in `containerEnv` to select file storage explicitly. [Gemini API CLI docs](https://github.com/google-gemini/gemini-api-cli)

The WebSocket connections used by `gemini-api environments connect` and `gemini-api environments serve`, including workers provisioned by `gemini-api environments poll`, are unavailable under [credential protection](credential-protection.md).

#### `[tools.nvim]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `forward_config` | bool | `true` | Bind-mount host nvim config into the container |
| `version` | string | `"stable"` | `"stable"`, `"nightly"`, or a pinned version like `"0.10.3"` |
| `config_path` | string | *unset* | Override host config source directory (default: `~/.config/nvim`) |

Host paths mounted when `forward_config = true`:
- `~/.config/nvim/` (or custom `config_path`) → `$HOME/.config/nvim/`

The `config_path` option changes where cella reads config on the host — the container destination is always `$HOME/.config/nvim/`.

```toml
[tools.nvim]
forward_config = true
version = "stable"
config_path = "~/dotfiles/nvim"
```

#### `[tools.tmux]`

Tmux has no `version` field — it is installed via the container's system package manager.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `forward_config` | bool | `true` | Bind-mount host tmux config into the container |
| `config_path` | string | *unset* | Override host config source path (default: `~/.tmux.conf` or `~/.config/tmux/`) |

Host paths mounted when `forward_config = true`:
- `~/.tmux.conf` → `$HOME/.tmux.conf`
- `~/.config/tmux/` → `$HOME/.config/tmux/`

The `config_path` option changes where cella reads config on the host — the container destinations are always `$HOME/.tmux.conf` and `$HOME/.config/tmux/`.

```toml
[tools.tmux]
forward_config = true
config_path = "~/dotfiles/tmux"
```

### `[network]`

Network proxy and blocking settings. See [Network Proxy](network-proxy.md) for full details on modes, rules, path patterns, CA certificates, and CLI commands.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `mode` | string | *unset* | `"denylist"` or `"allowlist"` — when unset, does not override `devcontainer.json` |
| `proxy` | object | *(see below)* | Proxy configuration |
| `rules` | array | `[]` | Network blocking rules |

#### `[network.proxy]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | bool | `true` | Enable proxy forwarding |
| `http` | string | *unset* | HTTP proxy URL override |
| `https` | string | *unset* | HTTPS proxy URL override |
| `no_proxy` | string | *unset* | `NO_PROXY` override |
| `ca_cert` | string | *unset* | Path to additional CA certificate |
| `proxy_port` | integer | `18080` | In-container proxy listen port |

#### `[[network.rules]]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `domain` | string | *(required)* | Domain glob pattern |
| `paths` | array of strings | `[]` | Path glob patterns |
| `action` | string | *(required)* | `"block"`, `"allow"`, or `"respond"` |
| `responses` | array of tables | `[]` | Mock responses for a `"respond"` rule, served in order (see [Mock responses](network-proxy.md#mock-responses)) |
| `response_headers` | table of strings | `{}` | Headers an `"allow"` rule adds to upstream responses (see [Response headers](network-proxy.md#response-headers)) |

`"respond"`, `responses`, and `response_headers` work only in `.devcontainer/cella.toml` and `~/.cella/config.toml`, not under `customizations.cella` in `devcontainer.json`.

#### `[[network.rules.responses]]`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `status` | integer | *(required)* | HTTP status code, `200` to `599` |
| `headers` | table of strings | `{}` | Response headers |
| `body` | string | *unset* | Response body |
| `body_file` | string | *unset* | File to use as the response body, relative to the config file's directory |

### `[cli]`

Persisted defaults for CLI flags.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `skip_checksum` | bool | `false` | Skip agent binary checksum verification |
| `no_network_rules` | bool | `false` | Disable all network blocking rules |

```toml
[cli]
skip_checksum = false
no_network_rules = false
```

#### `[cli.build]`

Build-specific CLI defaults.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `no_cache` | bool | `false` | Disable Docker build cache |

```toml
[cli.build]
no_cache = false
```

### `[clipboard]`

Host clipboard integration.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `wayland` | bool | `true` | Serve a Wayland clipboard socket in the container and set `WAYLAND_DISPLAY` |

```toml
[clipboard]
wayland = true
```

cella bridges the host clipboard two ways. The `/cella/bin` shims (`xclip`, `xsel`, `wl-copy`, `wl-paste`) cover tools that shell out. The Wayland socket covers tools that speak the protocol directly — anything built on `arboard` or `wl-clipboard-rs`, which never exec anything and so cannot see the shims.

Turn `wayland` off if a GUI toolkit in your container misbehaves when it believes a compositor is present. cella advertises only clipboard globals — a seat and the two data-control managers — never `wl_compositor` or `wl_shm`. The shims keep working either way.

`WAYLAND_DISPLAY` is baked in at container create time, so changing this setting takes effect on the next `cella up`, not on a restart. `DISPLAY` is never set.

## Validation

All config sections use strict validation — unknown fields are rejected. A typo like `[securityy]` or `enbled = true` produces an error at load time rather than being silently ignored.
