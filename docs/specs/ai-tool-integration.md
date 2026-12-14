# AI Tool Integration

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD", "SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be interpreted as described in [RFC 2119](https://www.ietf.org/rfc/rfc2119.txt).

## Summary

cella installs four AI coding tools (Antigravity CLI, Claude Code, Codex CLI, Gemini CLI), one API client (Gemini API CLI), and two supporting tools (Neovim and tmux) inside dev containers. Installation is opt-in and uses the same `cella-tool-install` pipeline for `cella up` and `cella install`. Configuration forwarding uses directory bind mounts and seeded copies of single-file configs, with live bidirectional sync for `~/.claude.json`. Provider credentials are injected at exec time.

## Architecture

### Tool Lifecycle

```mermaid
flowchart TB
    subgraph "1. Installation"
        config["cella.toml<br/>[tools] install list"]
        cli["cella install<br/>(interactive / named)"]
        config --> resolve["resolve tool names"]
        cli --> resolve
        resolve --> deps["ensure dependencies<br/>(Node.js, bubblewrap where<br/>usable, Alpine libs)"]
        deps --> install["run installer<br/>(curl, npm, apt/apk,<br/>GitHub release)"]
        install --> verify["verify callable<br/>(login-shell probe)"]
        verify -->|not on PATH| symlink["/usr/local/bin symlink"]
        verify -->|on PATH| done["tool ready"]
        symlink --> done
    end

    subgraph "2. Config Forwarding"
        hostcfg["host config<br/>(~/.claude/, ~/.codex/,<br/>~/.gemini/, etc.)"]
        hostcfg -->|bind mount at<br/>container creation| containercfg["container config<br/>($HOME/.claude/,<br/>$HOME/.codex/, etc.)"]
    end

    subgraph "3. Credential Injection"
        hostkeys["host env vars<br/>(ANTHROPIC_API_KEY,<br/>OPENAI_API_KEY, ...)"]
        hostkeys -->|read live on<br/>exec/shell| inject["inject into<br/>container env"]
        inject -->|protect=false| direct["direct value"]
        inject -->|protect=true| phantom["phantom token<br/>(see credential-protection.md)"]
    end
```

### Crate Responsibilities

| Crate | Role |
|---|---|
| `cella-tool-install` | Installation logic for all seven tools, including idempotency checks, dependency provisioning, installer execution, callable verification, and `/usr/local/bin` symlinking |
| `cella-config` | `[tools]` TOML schema with `Tools`, `Antigravity`, `ClaudeCode`, `Codex`, `Gemini`, `GeminiApi`, `Nvim`, and `Tmux` settings structs using `deny_unknown_fields` |
| `cella-env` | Host config path detection (`claude_code`, `codex`, `gemini`, `nvim`, `tmux` modules), AI key detection (`ai_keys` module), container path computation |
| `cella-cli` | `cella install` command: interactive picker, `--version` override, `--all` flag. `cella exec` / `cella shell`: live credential injection |
| `cella-orchestrator` | Re-exports `cella-tool-install` as `tool_install`, wires installation into the `cella up` lifecycle, phantom token generation |

## Supported Tools

| Tool | Config Key | Binary | Package / Source | Install Method |
|---|---|---|---|---|
| Antigravity CLI | `antigravity` | `agy` | `antigravity.google/cli/install.sh` | Native installer via curl |
| Claude Code | `claude-code` | `claude` | `claude.ai/install.sh` | Native installer via curl |
| Codex CLI | `codex` | `codex` | `@openai/codex` (npm) | `npm install -g` |
| Gemini CLI | `gemini` | `gemini` | `@google/gemini-cli` (npm) | `npm install -g` |
| Gemini API CLI | `gemini-api` | `gemini-api` | `google-gemini/gemini-api-cli` releases | Native installer via curl |
| Neovim | `nvim` | `nvim` | GitHub releases | Tarball extract to `/usr/local` |
| tmux | `tmux` | `tmux` | System package manager | apt-get, apk, dnf, pacman, or zypper |

### Tool Categories

**AI tools** receive provider keys through credential forwarding. Claude Code, Codex, and Gemini CLI support version pins and host config forwarding. Antigravity CLI updates itself and shares Gemini CLI's config mount. Gemini API CLI supports version pins and keeps its config inside the container.

**Supporting tools** (Neovim, tmux) provide the terminal editing and multiplexing environment that AI coding tools operate within. They support config forwarding but have no credential requirements.

## Installation

### Entry Points

Tools are installed through two entry points:

1. **`cella up`** -- Installs tools listed in `[tools] install`:
   ```toml
   [tools]
   install = ["claude-code", "nvim"]
   ```
   Installation runs after the container is started and the user environment is probed.

2. **`cella install`** -- On-demand installation into a running container:
   ```sh
   cella install                           # interactive selector
   cella install claude-code nvim          # install specific tools
   cella install --all                     # install everything
   cella install codex --version 0.1.2     # pin a version
   ```

Both entry points use the same `install_tools()` function from `cella-tool-install`.

### Idempotency

Installers with version probes check the installed version before running:

- **Antigravity CLI** skips installation when `agy --version` exits 0 as the remote user.
- **Claude Code**: `claude --version` -- if the output contains the pinned version (or any version when `"latest"` / `"stable"` is requested), installation is skipped.
- **Codex / Gemini**: `<binary> --version` -- same logic as Claude Code.
- **Gemini API CLI** runs `gemini-api version --output-format=json --color=never` as the remote user. For `"latest"`, any exit 0 skips installation. For a pin, the `version` field of the last JSON line of output must exactly match the pin, after removing an optional leading `v` from both. Reading the last JSON line skips login-shell startup output, and `--color=never` keeps `FORCE_COLOR` from wrapping the JSON in escape codes. The probe avoids `--version` because `v0.3.0` rejects that flag and later releases print it as JSON when `GEMINI_OUTPUT_FORMAT=json` is set.
- **Neovim**: Separate install path (no pre-check against version output; always installs).
- **tmux**: `which tmux` -- installed if the binary exists on PATH.

When the idempotency check finds a suitable version, the installer returns `None` and the callable verification still runs.

### Dependency Provisioning

Tools that require runtime dependencies have them provisioned automatically:

| Tool | Dependency | Provisioning |
|---|---|---|
| Claude Code (Alpine) | `libgcc`, `libstdc++`, `ripgrep` | `apk add --no-cache` before installer; sets `USE_BUILTIN_RIPGREP=0` |
| Codex | `bubblewrap` (sandbox binary) | `apt-get` or `apk` depending on distro, and only where a user-namespace procfs mount succeeds |
| Codex, Gemini | Node.js / npm | If npm is not on PATH (including probed user env), installs via `apt-get` or `apk` |

Codex ships its own `bwrap` and prefers any `bwrap` it finds on `PATH`, so installing the system package does not add a sandbox — it substitutes a different binary into one Codex runs either way. That substitution is only safe where a new PID namespace can mount a fresh procfs, which Docker's default `MaskedPaths` and `ReadonlyPaths` refuse; elsewhere Codex relies on its own retry that drops `--proc`, and that retry only recognises the wording its bundled build emits, so a distro `bwrap` fails outright instead. cella therefore runs `unshare --user --map-root-user --pid --fork --mount-proc true` as the remote user before assembling the system-package batch, and adds bubblewrap only on exit 0. Where it does not pass, cella installs nothing and Codex uses the `bwrap` it bundles, which starts and enforces with no changes to the container.

This gate only governs what cella installs; it cannot help where the image already ships bubblewrap. The `common-utils` Feature installs it unconditionally, so the dev container base images and anything layered on them arrive with one already present, and cella does not remove packages the image shipped. On those images the post-install probe still reports a sandbox that did not come up.

Once Codex is installed and verified reachable, cella runs `codex sandbox -- /bin/true` as the remote user and warns if the sandbox does not come up, which after the install-time probe means a `bwrap` arrived by some route other than cella's own package batch. The probe is given a throwaway `CODEX_HOME` that is removed afterwards, so the helper binaries Codex materializes on startup never reach the host `~/.codex` that `tools.codex.forward_config` bind-mounts into the container; Codex skips those helpers under a temp home, so the exit status reports whether the sandbox backend started rather than reproducing a full session. Not every non-zero exit is a degraded sandbox: exit 127 is the shell never finding `codex`, and exit 2 is clap rejecting the arguments — a Codex too old for the `sandbox` subcommand, or a changed CLI surface. Both get their own message, without the bwrap-override remedy that would not apply to either.

`"securityOpt": ["systempaths=unconfined"]` in devcontainer.json lets the procfs mount succeed, so the sandbox gets a private `/proc` instead of the retry's fallback of reusing the container's. It buys that by dropping both of Docker's default sets. `ReadonlyPaths` (`/proc/bus`, `/proc/fs`, `/proc/irq`, `/proc/sys`, `/proc/sysrq-trigger`) become writable, and `/proc/sysrq-trigger` is a host-kernel action primitive — writing to it can reboot, panic, or remount on the host. `MaskedPaths` (`/proc/acpi`, `/proc/asound`, `/proc/interrupts`, `/proc/kcore`, `/proc/keys`, `/proc/latency_stats`, `/proc/sched_debug`, `/proc/scsi`, `/proc/timer_list`, `/proc/timer_stats`, `/sys/firmware`, `/sys/devices/virtual/powercap`, plus one `thermal_throttle` entry per host CPU) become readable.

Node.js availability is checked using the probed user environment PATH (from `userEnvProbe`) to detect npm installed by devcontainer features (e.g., nvm). The implementation falls back to a login shell when no probed environment is available. The check runs as the remote user, since that is the user who runs the install — probing as root hides a Node that is only on the user's PATH.

### Install Methods

**Antigravity CLI** runs the vendor installer as the remote user with the probed environment when available.

```sh
curl -fsSL https://antigravity.google/cli/install.sh | bash
```

The installer writes `~/.local/bin/agy` and runs `agy install` to configure the shell profiles used to find the binary.
It exits 0 without reinstalling when `~/.local/bin/agy` already exists, so after it exits 0 cella runs `"$HOME/.local/bin/agy" --version` as the remote user and fails the step when that does not exit 0.

**Claude Code** uses the official native installer:
```sh
curl -fsSL https://claude.ai/install.sh | bash -s <version>
```
The installer runs as the remote user (not root). On Alpine containers, `USE_BUILTIN_RIPGREP=0` is set in the environment to use the system ripgrep instead of the bundled binary.

**Codex and Gemini** use npm global install:
```sh
npm install -g @openai/codex          # latest
npm install -g @openai/codex@0.1.2    # pinned
npm install -g @google/gemini-cli     # latest
npm install -g @google/gemini-cli@1.0  # pinned
```
When `version = "latest"`, the `@version` suffix is omitted. npm commands run as the remote user with the probed PATH when available, falling back to a login shell otherwise.

Before either install, cella checks that npm's resolved global prefix is writable by the remote user, and redirects it to `$HOME/.local` when it is not.
This is what makes npm from a distro package work: Debian's npm pins `prefix=/usr/local`, which is root-owned, so a user-run `npm install -g` fails with `EACCES`.
npm installed by the devcontainer `node` feature already has a user-writable prefix, so nothing is redirected there.
The redirect is written to the user's `~/.npmrc` (so later manual upgrades keep working) and passed to the install as `NPM_CONFIG_PREFIX`.
Verification then runs against the real login-shell environment, so it judges what `cella exec` will actually resolve.
Because that check cannot tell a redirected binary from a same-named one already on PATH, the redirected binary is symlinked into `/usr/local/bin` before verifying; a symlink that cannot be created (a pre-existing regular file is never overwritten) is not fatal.
`$HOME/.local/bin` is already on PATH via cella's shell integration, and is where the Claude Code installer lands too.

**Gemini API CLI** runs the vendor installer as root and installs `gemini-api` into `/usr/local/bin`.

```sh
curl -fsSL https://raw.githubusercontent.com/google-gemini/gemini-api-cli/main/scripts/install.sh | GEMINI_INSTALL_DIR=/usr/local/bin GEMINI_VERSION=latest bash && chown root:root /usr/local/bin/gemini-api
curl -fsSL https://raw.githubusercontent.com/google-gemini/gemini-api-cli/main/scripts/install.sh | GEMINI_INSTALL_DIR=/usr/local/bin GEMINI_VERSION=v0.7.0 bash && chown root:root /usr/local/bin/gemini-api
```

The installer verifies the archive against the release's `checksums.txt`. cella adds the `v` prefix to bare pins. The release archive records a non-root owner that extraction as root keeps, so cella resets the binary to `root:root`. After every install, cella runs the version probe again and fails the step when the `gemini-api` on the login PATH does not run, or does not report the pin.

Both vendor installers run under `bash -o pipefail -c`, so a failed download fails the step instead of piping an empty script into `bash`. `v0.3.0` is the first pinnable release because earlier releases lack the checksum asset. [Gemini API CLI releases](https://github.com/google-gemini/gemini-api-cli/releases)

**Neovim** downloads from GitHub releases:
```
https://github.com/neovim/neovim/releases/download/<tag>/nvim-linux-<arch>.tar.gz
```
Supported architectures: `x86_64` (`amd64`) and `aarch64` (`arm64`). The tarball is extracted to `/usr/local` with `--strip-components=1`. Bare semver versions (e.g., `"0.10.3"`) are normalized to `v0.10.3`; special tags like `"stable"` and `"nightly"` are used as-is. Unsupported architectures (e.g., `riscv64`) produce a clear error directing the user to install nvim in their container image.

**tmux** uses the container's system package manager with a fallback chain:
1. `apt-get update -qq && apt-get install -y -qq tmux`
2. `apk add --no-cache tmux`
3. `dnf install -y tmux`
4. `pacman -S --noconfirm tmux`
5. `zypper install -y tmux`

Each package manager is probed via `which` before attempting installation. If no supported package manager is found, the installer returns an error.

### Verification

After installation, every tool MUST be verified as callable through the same shell wrapping that `cella exec` uses. The verification runs a two-phase probe:

1. **Login shell probe**: `<shell> -lc "command -v <binary>"` with the probed PATH. This matches the exact wrapping `cella exec` uses.
2. **Interactive fallback**: `<shell> -lic "command -v <binary>"` -- catches installers that only modified `.bashrc` / `.zshrc` (which `-lc` does not source).

Each probe brackets the answer with a marker, because the shell's startup files write to the same stdout, and only an absolute path is accepted as a result. The wrapping is shell-neutral -- the probe runs under the remote user's login shell, which need not be POSIX. Under `-lic`, an rc file that aliases the tool makes `command -v` answer `alias <binary>='...'` instead of a path, and a shell function answers with its own name; neither can be executed or symlinked. With the markers in place an empty answer, not the exit status, is what "not found" looks like.

Four outcomes are possible:

| Outcome | Action |
|---|---|
| `Reachable` | Tool is on the login-shell PATH. No remediation needed. |
| `InstalledElsewhere(path)` | Binary found at an absolute path not on the login-shell PATH. A symlink is created at `/usr/local/bin/<binary>` pointing to the discovered path, then re-verified. |
| `NotInstalled` | Neither probe found the binary. Installation failed. |
| `Unresolved(answer)` | A probe exited 0 but answered with something that is not a path. Reported as a failed install, and never used as a symlink source. |

The `/usr/local/bin` symlink remediation refuses to overwrite existing regular files (only replaces symlinks), making it safe across repeated `cella up` runs.

### Parallelism

`install_tools()` runs installation branches concurrently using `tokio::join!`:

- **Antigravity CLI**, **Claude Code**, and **Gemini API CLI** each have an independent installer branch and run without npm.
- **Codex and Gemini** run sequentially within their branch to avoid npm global lock contention.
- **Neovim** runs independently.
- **tmux** runs independently.

Each installer branch contributes its failures to the total reported to the caller.

## Configuration Forwarding

Configuration forwarding shares host tool configuration into the container at creation time. Directories are bind-mounted; the two single-file configs are seeded as regular files (see [Single-File Configs](#single-file-configs-copy-instead-of-mount)). This preserves the user's settings, CLAUDE.md files, MCP server configurations, and plugin state across container rebuilds.

### Per-Tool Forwarding

The tools in this table forward host config by default. Set `forward_config = false` in the corresponding tool settings to disable forwarding. `[tools.gemini] forward_config` controls the single mount shared by Gemini CLI and Antigravity CLI. When forwarding is enabled, cella pre-creates any absent config paths on the host before building mount specs.

| Tool | Host Path(s) | Container Path(s) | Mechanism |
|---|---|---|---|
| Claude Code | `~/.claude.json` | `$HOME/.claude.json` | **Seeded copy + live sync** (not a mount) |
| Claude Code | `~/.claude/` | `$HOME/.claude/` | Bind mount (empty dir pre-created, mode 0700) |
| Codex | `~/.codex/` | `$HOME/.codex/` | Bind mount (empty dir pre-created, mode 0700) |
| Gemini CLI and Antigravity CLI | `~/.gemini/` | `$HOME/.gemini/` | Bind mount (empty dir pre-created, mode 0700) |
| Neovim | `~/.config/nvim/` (or `config_path`) | `$HOME/.config/nvim/` | Bind mount (empty dir pre-created, mode 0700) |
| tmux | `~/.tmux.conf` | `$HOME/.tmux.conf` | **Seeded copy at create** (not a mount) |
| tmux | `~/.config/tmux/` (or `config_path`) | `$HOME/.config/tmux/` | Bind mount |

Container paths are computed from the remote user: `/home/<user>` for regular users, `/root` for root. Directory configs are bind-mounted; the two single-file configs (`~/.claude.json`, `~/.tmux.conf`) are **seeded as regular files** rather than bind-mounted — see below.

The `~/.gemini/` mount includes Antigravity CLI config under `antigravity-cli/` and `config/`. The host and container share `~/.gemini/antigravity-cli/updater/` lock and debounce state. Set `AGY_CLI_DISABLE_AUTO_UPDATE` to `"true"` in `containerEnv` to disable the container updater. [Google Antigravity troubleshooting docs](https://antigravity.google/docs/cli/troubleshooting/)

### Single-File Configs: Copy Instead of Mount

`~/.claude.json` and `~/.tmux.conf` are *not* bind-mounted. A single-file bind mount over a virtualized share (VirtioFS on OrbStack/macOS) ghosts the moment the host atomically replaces the file (`write temp` + `rename`, which Claude Code does on **every** config write): the guest's handle goes stale and the path becomes an unreadable, unremovable mountpoint (`-????????? ? … .claude.json`, source marked `//deleted`). Directory mounts are immune — the directory inode is stable.

Instead, cella **uploads the host file into the container as a regular file** at create time (`upload_files`, chowned to the remote user, mode 0600). A regular file cannot ghost on host replace. `~/.claude.json` is seeded only if absent, since its ongoing updates are owned by the live-sync layer below; `~/.tmux.conf` is seeded once at create (read-mostly).

#### Claude Code Document Live Sync

For a *running* container, three documents stay in sync between the host and every opted-in container via the cella daemon: `~/.claude.json` and the two plugin manifests, `~/.claude/plugins/installed_plugins.json` and `known_marketplaces.json`. One opt-in covers all three (it mirrors `forward_config`; the orchestrator sets `CELLA_SYNC_CLAUDE_CONFIG=1` and pins `CELLA_CLAUDE_JSON_PATH`, `CELLA_PLUGINS_DIR`, `CELLA_HOST_HOME`, `CELLA_CONTAINER_WORKSPACE`, and `CELLA_HOST_WORKSPACE` at create time).

- The daemon (host-native) runs **one merge hub per document**. Each hub holds the canonical value, a snapshot of what the host file last held, and a content hash. The daemon watches all three host files and is their **sole writer** — agents never write the host mount, so N containers can't race on one file.
- Each agent watches its container copies. On a change it converts the file to canonical form, diffs that against a **baseline persisted in the container** (`/tmp/.cella/doc-sync/`), and sends only the resulting RFC 7386 merge patch. A key the container never touched is absent from the patch, so a container holding a stale copy cannot revert a peer's change.
- The daemon applies the patch to canonical, writes the host file, and broadcasts canonical to every opted-in agent. Each agent converts canonical back to its own on-disk form and applies it atomically.
- The baseline lives with the container rather than in the daemon precisely so it survives a daemon restart or a cella upgrade — the case the earlier daemon-side snapshot map could not handle.
- Each canonical state carries a monotonic revision. The daemon serializes its transactions but fans out after releasing the document lock, so a newer push can overtake an older one; an agent drops any revision below the last it applied, and resets that watermark on every (re)connect because revisions restart with the daemon.
- Loop suppression: each side records the SHA-256 of the bytes it last wrote/observed and drops watcher events that match. Watchers watch the *parent directory* (filtered to the filename) so they survive atomic-replace, and all writes are atomic (temp + rename).
- On (re)connect an agent announces, per document and *before* it starts processing pushes, its whole document (`ConfigDocSnapshot`) followed by the patch against its baseline; the daemon merges them and always replies with canonical, which is how a container that changed nothing while disconnected learns what it missed. A document that could not be read at that moment is not announced at all, and the next edit forwarded for it carries the whole document again rather than a delta the daemon may have nothing to apply to. Until that edit, such a container is unrepresented in the hub, so a push that follows a peer's announcement replaces its copy wholesale — the same stance the writer already takes, where an unreadable file has nothing worth preserving across a push.
- Opt-in is enforced on **both** directions: the daemon only broadcasts to agents that advertised sync, and it only *ingests* a container's `ConfigDocPatch` or `ConfigDocSnapshot` if that container opted in. A container without config forwarding can neither read pushes nor write any host document nor reach peers.

**Merge semantics (RFC 7386).** An agent's patch is applied to canonical directly; a host-side change (which has no agent to derive a patch) is diffed against the hub's host snapshot first. Objects merge key-by-key, `null` deletes, and a shared scalar is last-writer-wins. The host snapshot is deliberately distinct from canonical: canonical is the merged union and carries keys only some container ever had, so diffing a host edit against it would fabricate a deletion for each of them.

**Path translation.** Claude Code string-prefix-matches `installPath` / `installLocation`, so each side's copy must carry paths literally correct for it. The agent rewrites `installPath`, `installLocation`, and `projectPath` on the *parsed value* — never the raw text, so a matching prefix inside an unrelated string can't be corrupted — using two bidirectional pairs (`{container_home}/.claude ↔ {host_home}/.claude` and `{container_workspace} ↔ {host_workspace}`), longest prefix first. Canonical is always host-shaped. `~/.claude.json` needs no translation: host `projects` keys (`/Users/…`) and container keys (`/workspaces/…`) are disjoint and merge additively.

**Entry-array normalization.** RFC 7386 replaces arrays wholesale, so `installed_plugins.json` entry arrays are normalized in memory and on the wire into an object keyed by install context (`user`, `project:/path`, `local:/path`), making each context independently mergeable. The on-disk schema is unchanged — entries are denormalized back to a sorted array before every write.

**Behavior & accepted trade-offs:**
- **Propagation is effectively between `claude` runs, not mid-session.** Claude Code holds `~/.claude.json` in memory and rewrites it wholesale on change, so a sync write landing while a `claude` session is live is overwritten by that session's next save. (This was equally true of the old shared bind mount — not a regression.)
- **Deletions propagate.** Removing a key (e.g. disabling an MCP server) on the host or in a container removes it from the canonical document and from every other container. The only thing a merge-patch can't represent is setting a key to an explicit JSON `null` (RFC 7386), which none of these documents use.
- **`projects` accumulates** across the host and every container (keys are unioned), so the map grows with each environment's paths.
- **Concurrent edits to the *same* key are last-writer-wins.** Two containers refreshing the same marketplace within one debounce window resolve to whichever patch the daemon applies second; edits to *different* keys always merge.
- **Edits made while the daemon is unreachable land only on reconnect.** The agent buffers rather than writing the host file directly — a direct-write fallback would reinstate the whole-file overwrite in a narrower window.
- **The compose path resolves its workspace mapping from the service's own `volumes:`**, since compose ignores `workspaceMount`. A workspace backed by a named volume gets no mapping and `projectPath` passes through untranslated.
- **A `projectPath` belonging to another container's workspace is left untranslated.** It matches neither mapping, so it passes through in both directions rather than being mangled, and is inert on any side that isn't that container. Because patches only carry what a container actually edited, such an entry is not re-pushed while untouched — but a container that *does* edit one forwards the untranslated path, and entries already on the host from before this change are not retroactively cleaned.
- **A hub with no valid source stays silent, and only a whole document seeds it.** If the host document is absent or malformed when the daemon starts, its canonical is `{}` — indistinguishable from a genuinely empty document — so it neither pushes nor writes the host file rather than overwrite a container's good copy. It seeds as soon as the host file becomes readable, or as soon as a container announces a non-empty document. A patch never seeds it, however much it carries: a patch is a delta against a baseline that lives in the container and outlives the daemon, so canonical after applying one is a fragment of that container's document — and a push is applied wholesale, so pushing the fragment back would delete every key the patch happened not to mention, in the sender and in every peer. An unseeded hub does not even keep the patches it receives: a fragment left in canonical would be published by whatever seeds the hub next, as if it belonged to the announced document. Because the containers' baselines can outlive the daemon's memory of them while the host file cannot seed it, such a hub accepts `ConfigDocSnapshot` from any container for the rest of its life — including after a host file appears mid-life — so a container reconnecting with a stale copy can put an older value back for a key they both hold. That is the accepted direction of the trade: an announcement merges key by key and never removes anything (a `null` inside it is a value, not a tombstone), whereas refusing announcements once anything had seeded the hub would leave every container that has not yet announced facing a canonical that cannot contain its keys, to be overwritten wholesale by the first push. A hub that did read the host file at startup ignores announcements outright, so there a container reconnecting with a stale copy cannot re-assert it over a peer's newer state.
- **A lost container baseline degrades safely.** If `/tmp/.cella/doc-sync/` is wiped mid-life (e.g. a base image mounting `/tmp` as tmpfs), the agent falls back to the file's current content. A merge patch only emits `null` for a key present in its base, so the worst case is a local edit that fails to propagate — never a peer's state being reverted.
- **Container→host is unrestricted (accepted risk).** A container can write any key — including executable config (`mcpServers`, `hooks`, `apiKeyHelper`, `env`) — and it is merged into the host `~/.claude.json` and executed on the host the next time Claude Code starts. This is the intended feature (configure once, sync everywhere) under the assumption that you trust what runs in your own containers. Note that `postCreateCommand`, build scripts, and dependencies also execute in a container, so a not-fully-trusted workspace can reach the host this way; no key allowlist is applied.
**Path translation at create time.** The two manifests are computed *on the host*, through the same codec the live sync uses (`to_canonical` → repair any foreign writer's `.claude` home → `to_local` with this container's `PathMap`), and uploaded. They are the only entries under `plugins/` that are copies rather than symlinks, because their absolute paths differ per container. The workspace half of the mapping is read back from the container's own pinned environment, so the seed and the agent are provably the same mapping. A raw text substitution is deliberately not used: it rewrites any matching substring, so a workspace of `/src/app` would also mangle a foreign entry for `/src/application`, and it breaks on a path containing `&` or `|`.

- **Legacy containers** created before this change keep the old (potentially ghosting) single-file mount; daemon pushes to them are best-effort no-ops until they are rebuilt. Migration is out of scope.

Observe / reproduce (inside a container after `cella up`):
```sh
findmnt -T ~/.claude.json      # expect: no output (regular file, not a mount)
stat ~/.claude.json && cat ~/.claude.json   # expect: succeeds, valid JSON (no ? ghost)
# host: edit ~/.claude.json (add an mcpServers entry) -> container reflects it within ~1s
# host: trigger Claude Code's atomic save repeatedly -> the container copy never ghosts
```

### Codex Databases: Container-Local

The Codex CLI keeps six runtime SQLite databases (`state_5`, `thread_history_1`, `memories_1`, `queue_1`, `logs_2` and `goals_1`) directly inside `CODEX_HOME`, and opens every one of them in WAL mode.
WAL keeps its frame index and reader marks in a `-shm` file that each connection maps with `MAP_SHARED`, which is coherent only among processes sharing one kernel's page cache; SQLite states the requirement as "all processes using a database must be on the same host computer" ([sqlite.org/wal.html](https://sqlite.org/wal.html)).
The forwarded `~/.codex` bind mount crosses exactly that boundary on macOS, where the host Codex app and the containers run under different kernels, so a checkpoint on one side can reset the WAL underneath a reader on the other.
Codex detects the result as `SQLITE_CORRUPT`, quarantines the database into `~/.codex/db-backups/sqlite-<timestamp>-<n>/`, and rebuilds an empty one.
The journal mode is not configurable, and the same failure is tracked upstream for other shared filesystems in [openai/codex#30957](https://github.com/openai/codex/issues/30957) and for this container case in [openai/codex#44772](https://github.com/openai/codex/issues/44772).

cella therefore sets `CODEX_SQLITE_HOME` to `$HOME/.codex-db`, a container-local path outside the bind mount, so every database the CLI opens is opened by one kernel only.
`~/.codex` continues to forward normally, so `config.toml`, `auth.json`, `AGENTS.md`, `skills/` and the `sessions/` rollout transcripts stay shared with the host and with every other container.
Only the databases are split, and they are a derived cache rather than the system of record: Codex reconstructs its thread index from the forwarded `sessions/` rollouts, so session history survives a container rebuild.

`~/.codex/sqlite/codex-dev.db` is also a WAL database on the forwarded mount, but it belongs to the host Codex app: the CLI binary contains no reference to that filename and never opens it, so it is outside what this setting moves.

A `CODEX_SQLITE_HOME` in devcontainer.json `containerEnv` or `remoteEnv` overrides cella's value on both paths.
Setting it in a compose service's own `environment:` does not: cella's override file is appended last and compose resolves duplicate keys last-wins, so use `remoteEnv` or `database = "host"` there.

`tools.codex.database = "host"` leaves the databases on the forwarded mount instead.
That is the configuration described above as corrupting, and it exists as an escape hatch for hosts where `~/.codex` is not a cross-kernel share.

### Claude Code Specifics

Claude Code has additional forwarding logic beyond the basic bind mount:

**Home symlink**: When the host home directory differs from the container home directory (e.g., host is `/home/node`, container is `/home/vscode`), a symlink is created so that hardcoded paths in plugin manifests resolve transparently:
```
/home/node/.claude -> /home/vscode/.claude
```

**Plugin manifest handling**: The host `~/.claude/plugins/` directory receives special treatment:
1. A hidden bind mount at `/tmp/.cella/host-plugins/` provides access to the host plugins directory.
2. A tmpfs overlay shadows the `plugins/` subdirectory within the main `~/.claude/` bind mount.
3. Plugin data directories (`cache/`, `data/`, `marketplaces/`) are symlinked from the tmpfs to the hidden host mount — they stay live and shared.
4. Manifest files (`installed_plugins.json`, `known_marketplaces.json`) are computed on the host through the sync codec and uploaded at create time, then kept live by the sync hub described under [Claude Code Document Live Sync](#claude-code-document-live-sync). They are the only entries that are copies rather than symlinks, because their absolute paths differ per container.
5. `CELLA_PLUGINS_DIR`, `CELLA_HOST_HOME`, `CELLA_CONTAINER_WORKSPACE`, and `CELLA_HOST_WORKSPACE` pin the translation at create time (env is immutable afterwards). The agent sends merge patches; the daemon owns the host files.

### Custom Config Paths

Neovim and tmux support a `config_path` override that changes the host source directory while keeping the container destination fixed:

```toml
[tools.nvim]
config_path = "~/dotfiles/nvim"    # host reads from here
# container always gets $HOME/.config/nvim/

[tools.tmux]
config_path = "~/dotfiles/tmux"    # host reads from here
# container always gets $HOME/.tmux.conf and $HOME/.config/tmux/
```

When `config_path` is set, the default host path is not pre-created. Tilde expansion is applied to custom paths.

## Credential Integration

For API-key authentication, cella handles credential injection based on the `credentials.protect` setting.

Gemini CLI, Antigravity CLI, and Gemini API CLI use the existing Gemini provider. In API-key mode Antigravity reads `GEMINI_API_KEY` when `~/.gemini/antigravity-cli/settings.json` sets `"modelProvider": "gemini"`. For headless OAuth sign-in, use `agy login --no-browser`. Antigravity uses the system keyring when available and can fall back to file-backed tokens in a headless container without D-Bus. [Google Antigravity authentication docs](https://antigravity.google/docs/install/?tab=cli), [Antigravity CLI changelog](https://github.com/google-antigravity/antigravity-cli/blob/main/CHANGELOG.md)

Gemini API CLI resolves credentials from flags, environment variables, the OS keychain, and then its config file. On Linux without D-Bus, `gemini-api auth login` saves the key in plain text to `~/.config/gemini-api/config.yaml`. `GEMINI_NO_KEYRING=true` in `containerEnv` explicitly selects file storage. Credential protection cannot carry the WebSocket connections used by `gemini-api environments connect` and `gemini-api environments serve`, including workers provisioned by `gemini-api environments poll`. [Gemini API CLI docs](https://github.com/google-gemini/gemini-api-cli)

### Direct Injection (protect = false)

API keys are read live from the host environment on every `cella exec` or `cella shell` invocation and passed as environment variables to the container process (see [Environment Forwarding](environment-forwarding.md) for the general environment injection mechanism). Keys are never stored in container labels, image layers, or persistent environment configuration.

12 AI provider keys are supported:

| Provider | Environment Variable |
|---|---|
| Anthropic | `ANTHROPIC_API_KEY` |
| OpenAI | `OPENAI_API_KEY` |
| Gemini | `GEMINI_API_KEY` |
| Groq | `GROQ_API_KEY` |
| Mistral | `MISTRAL_API_KEY` |
| DeepSeek | `DEEPSEEK_API_KEY` |
| xAI | `XAI_API_KEY` |
| Fireworks | `FIREWORKS_API_KEY` |
| Together | `TOGETHER_API_KEY` |
| Perplexity | `PERPLEXITY_API_KEY` |
| Cohere | `COHERE_API_KEY` |
| TypeSafe | `TYPESAFE_API_KEY` |

A key is injected only when all of the following hold:

1. `credentials.ai.enabled = true` (global toggle, default: `true`)
2. The per-provider toggle is `true` (default: `true` for all providers)
3. The host environment variable is set and non-empty
4. The variable is not already defined in the user's `containerEnv` or `remoteEnv`

### Protected Injection (protect = true)

When credential protection is active, real API keys never enter the container. Instead, opaque phantom tokens (`pt-<uuid-v4>`) are injected as environment variables. When a container process makes an HTTP request to a known credential domain, the in-container agent's MITM proxy intercepts it and tunnels the request to the host daemon, which replaces the phantom token with the real credential before making the upstream HTTPS request.

See [Credential Protection](credential-protection.md) for the full specification of phantom token generation, registration, wire protocol, and security properties.

### Provider Configuration

Per-provider toggles allow disabling key forwarding for specific providers:

```toml
[credentials.ai]
enabled = true       # global toggle
openai = false       # disable OpenAI key forwarding
anthropic = true     # explicitly enable (also the default)
```

When `enabled = false`, all per-provider toggles are ignored and no AI keys are forwarded regardless of individual settings. Unknown provider names default to enabled.

## Version Management

### Version Specifiers

Version support varies by tool.

| Tool | Config Field | Accepted Values | Default |
|---|---|---|---|
| Antigravity CLI | N/A | Self-updating | N/A |
| Claude Code | `tools.claude-code.version` | `"latest"`, `"stable"`, or pinned (e.g., `"1.0.58"`) | `"latest"` |
| Codex | `tools.codex.version` | `"latest"` or pinned (e.g., `"0.1.2"`) | `"latest"` |
| Gemini | `tools.gemini.version` | `"latest"` or pinned (e.g., `"0.1.2"`) | `"latest"` |
| Gemini API CLI | `tools.gemini-api.version` | `"latest"` or a pin at or above `v0.3.0`, with an optional leading `v` | `"latest"` |
| Neovim | `tools.nvim.version` | `"stable"`, `"nightly"`, or pinned (e.g., `"0.10.3"`) | `"stable"` |
| tmux | N/A | Installed via system package manager; no version pinning | N/A |

### Version Override

The `cella install --version` flag overrides the configured version for a single tool:

```sh
cella install claude-code --version 1.0.58
```

Constraints:
- `--version` MUST specify exactly one tool name.
- `--version` MUST NOT be combined with `--all`.
- `--version` is unavailable for Antigravity CLI and tmux. Antigravity updates itself, and the system package manager controls the tmux version.

When `--version` is specified, the CLI skips the initial installed-tool filter. The installer still checks whether the requested version is present.

### Latest Resolution

For npm-based tools (Codex, Gemini), `"latest"` resolves to whatever version npm's registry returns for `npm install -g <package>` (no `@version` suffix). For Claude Code, `"latest"` and `"stable"` are passed directly to the native installer script. For Neovim, `"stable"` and `"nightly"` map to the corresponding GitHub release tags.

For Gemini API CLI, cella passes `GEMINI_VERSION=latest` and the vendor script resolves it to the latest GitHub release. cella always sets `GEMINI_VERSION`, so a value inherited from the container environment cannot select the release.

### Pinned Version Behavior

When a specific version is pinned:
- Claude Code, Codex, and Gemini CLI use a substring match. Gemini API CLI compares the JSON `version` field exactly, after stripping an optional leading `v` from it and from the pin.
- If the installed version matches, installation is skipped.
- If the installed version does not match, the installer runs to upgrade or downgrade.

## Configuration Reference

Full `[tools]` section in `cella.toml` (see [Configuration Guide](../guides/configuration.md) for the broader configuration system, merge semantics, and config file locations):

```toml
[tools]
# Tools to install eagerly during `cella up`.
# Valid values are "antigravity", "claude-code", "codex", "gemini", "gemini-api", "nvim", and "tmux".
install = ["claude-code", "nvim"]

[tools.antigravity]

[tools.claude-code]
forward_config = true     # bind-mount ~/.claude/ and ~/.claude.json (default: true)
version = "latest"        # "latest", "stable", or pinned e.g. "1.0.58" (default: "latest")

[tools.codex]
forward_config = true     # bind-mount ~/.codex/ (default: true)
database = "container"    # "container" or "host" (default: "container")
version = "latest"        # "latest" or pinned e.g. "0.1.2" (default: "latest")

[tools.gemini]
forward_config = true     # Share ~/.gemini/ with Gemini CLI and Antigravity CLI.
version = "latest"        # "latest" or pinned e.g. "0.1.2" (default: "latest")

[tools.gemini-api]
version = "latest"        # Use "latest" or a release pin such as "v0.7.0".

[tools.nvim]
forward_config = true     # bind-mount nvim config (default: true)
version = "stable"        # "stable", "nightly", or pinned e.g. "0.10.3" (default: "stable")
# config_path = "~/dotfiles/nvim"  # override host config source (default: ~/.config/nvim)

[tools.tmux]
forward_config = true     # bind-mount tmux config (default: true)
# config_path = "~/dotfiles/tmux"  # override host config source (default: ~/.tmux.conf)
```

### Settings Schema

#### `[tools]`

| Field | Type | Default | Description |
|---|---|---|---|
| `install` | `string[]` | `[]` | Tools to install during `cella up`. Valid values are `"antigravity"`, `"claude-code"`, `"codex"`, `"gemini"`, `"gemini-api"`, `"nvim"`, and `"tmux"` |

#### `[tools.antigravity]`

The optional table is empty. The CLI updates itself and uses the config mount controlled by `[tools.gemini] forward_config`.

#### `[tools.claude-code]`

| Field | Type | Default | Description |
|---|---|---|---|
| `forward_config` | `bool` | `true` | Bind-mount `~/.claude/` and `~/.claude.json` from host |
| `version` | `string` | `"latest"` | `"latest"`, `"stable"`, or pinned semver |

#### `[tools.codex]`

| Field | Type | Default | Description |
|---|---|---|---|
| `forward_config` | `bool` | `true` | Bind-mount `~/.codex/` from host |
| `database` | `"container"` \| `"host"` | `"container"` | Where Codex keeps its SQLite databases |
| `version` | `string` | `"latest"` | `"latest"` or pinned semver |

#### `[tools.gemini]`

| Field | Type | Default | Description |
|---|---|---|---|
| `forward_config` | `bool` | `true` | Bind-mount `~/.gemini/` from host for Gemini CLI and Antigravity CLI |
| `version` | `string` | `"latest"` | `"latest"` or pinned semver |

#### `[tools.gemini-api]`

| Field | Type | Default | Description |
|---|---|---|---|
| `version` | `string` | `"latest"` | `"latest"` or a pin at or above `v0.3.0`, with an optional leading `v` |

#### `[tools.nvim]`

| Field | Type | Default | Description |
|---|---|---|---|
| `forward_config` | `bool` | `true` | Bind-mount nvim config from host |
| `version` | `string` | `"stable"` | `"stable"`, `"nightly"`, or pinned semver |
| `config_path` | `string?` | *(unset)* | Override host config source directory (default: `~/.config/nvim`) |

#### `[tools.tmux]`

| Field | Type | Default | Description |
|---|---|---|---|
| `forward_config` | `bool` | `true` | Bind-mount tmux config from host |
| `config_path` | `string?` | *(unset)* | Override host config source path (default: `~/.tmux.conf` or `~/.config/tmux/`) |

All tool config sections use strict validation -- unknown fields are rejected at parse time (`deny_unknown_fields`).

## Error Handling

### Installation Errors

| Condition | Behavior |
|---|---|
| Unknown tool name in `[tools] install` | Warning logged, tool skipped. Valid names are `antigravity`, `claude-code`, `codex`, `gemini`, `gemini-api`, `nvim`, and `tmux`. |
| npm not available and required | Codex/Gemini step fails with "Node.js/npm not available". Other tools proceed. |
| npm prefix cannot be made writable | Warning logged, the install is attempted anyway so npm's own error reaches the user. |
| Another binary of the same name resolves first | Step marked failed, naming both the path installed to and the path that resolves. Only checked when the prefix was redirected. |
| Installer exits non-zero | Step marked failed immediately. The installer's exit code and first line of stderr are included in the failure message. Verification is not attempted. |
| Binary not on PATH after install | If found via interactive shell probe (`-lic`), a `/usr/local/bin` symlink is attempted. If still unreachable, step marked failed. |
| Unsupported architecture (nvim) | Error returned with the detected architecture. User directed to install nvim in their container image. |
| No package manager found (tmux) | Error listing the package managers that were tried (apt-get, apk, dnf, pacman, zypper). |
| Backend exec error | Flattened into a synthetic `ExecResult` with exit code `-1` and the error string in stderr. |

Tool installation failures are non-fatal to `cella up` -- other tools and the container lifecycle continue. The failure count is reported. For `cella install`, the process exits with an error if any tool fails.

### Configuration Forwarding Errors

| Condition | Behavior |
|---|---|
| Host config path does not exist | Mount spec is not emitted. Tool works with container-local defaults. |
| Host path is not the expected type (file vs. directory) | Warning logged. Mount spec is not emitted. |
| Plugin manifest path rewriting fails | Silent fallback. Plugin paths may reference the wrong home directory. |

### Credential Injection Errors

| Condition | Behavior |
|---|---|
| `credentials.ai.enabled = false` | No AI keys are forwarded. Tools prompt the user to provide keys manually. |
| Host env var is unset or empty | That provider's key is not injected. No error -- other keys proceed. |
| Phantom token registration fails | Warning logged. Container starts without protection for that provider. Fail-closed at request time (see [Credential Protection](credential-protection.md)). |

## Config Forwarding Diagnostics

When a host config directory is absent and pre-creation fails, cella emits a warning diagnostic identifying the missing path and which tool is affected. The mount spec is omitted (the tool uses container-local defaults), but the user is informed rather than left guessing.

## Plugin Manifest Path Rewriting

Two mechanisms, at different points in a container's life:

Both the create-time seed and the live sync use the **same** field-targeted rewriting on parsed JSON (`installPath`, `installLocation`, `projectPath`), with prefixes matched only at path-component boundaries. `repair_claude_home` additionally normalizes any previous writer's home (`/home/*/.claude`, `/Users/*/.claude`, `/root/.claude`) to this host's, so a manifest written by a container with a different remote user still resolves — on the host side, where it repairs the canonical document rather than only one container's copy.

### Custom Tool Definitions

The `ToolName` enum and the tool config schema are designed for additive expansion. Adding a new tool requires:

1. A new variant in `ToolName` (with `config_name`, `binary_name`, `display_name` mappings).
2. A new settings struct in `cella-config` with `deny_unknown_fields`.
3. A new field in the `Tools` struct.
4. Host detection and container path helpers in `cella-env`.
5. An installer function in `cella-tool-install`.

The installation pipeline (dependency provisioning, parallel execution, verification, symlink remediation) is reusable -- new tools plug into the existing `install_tools()` framework.

### IDE Integration

Tool configuration forwarding is independent of the terminal-based `cella exec` workflow. IDE extensions that manage dev containers can use the same mount specs (`build_tool_config_mount_specs()`) to forward tool configurations when creating containers through their own lifecycle. The mount spec builder takes a `CellaConfig` and `remote_user` and returns a `Vec<MountSpec>` suitable for any container creation API.

### Offline / Air-gapped Installation

Tools that support pre-downloaded archives can be installed from local sources:
- **Neovim**: The tarball URL construction is centralized in `install_nvim()`. An extension point for local archive paths allows air-gapped environments to provide the tarball via a volume mount.
- **npm tools**: A local npm registry or `--prefer-offline` flag can be injected via the probed environment's npm configuration.
- **Claude Code**: The native installer fetches from `claude.ai`. Air-gapped environments require pre-installing Claude Code in the container image.

## Limitations

1. **No automatic updates** -- tools are installed at the configured version. There is no background update check or auto-upgrade mechanism. Users run `cella install <tool> --version <new>` to upgrade.
2. **npm global lock contention** -- Codex and Gemini install sequentially because concurrent `npm install -g` commands can corrupt the global package directory. This adds latency when both are installed together.
3. **Alpine Claude Code dependencies** -- the Alpine dependency list (`libgcc`, `libstdc++`, `ripgrep`) is hardcoded. If the Claude Code native installer changes its requirements, the dependency list requires a cella update.
4. **tmux has no version pinning** -- the system package manager determines the tmux version. Different base images ship different tmux versions.
5. **Neovim architecture support** -- only `x86_64` and `aarch64` Linux binaries are available from GitHub releases. Other architectures (e.g., `riscv64`, `s390x`) require the user to pre-install nvim in their container image.
