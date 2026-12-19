# Container Sandbox

A sandbox for AI-agents build on top of Apple Container.

An analog of docker sandbox.

## Daemon

### Overview

- one daemon per machine, like sbx (`sbx daemon start`); holds everything below
    - unlike sbx: exits 2s after it's idle (no connection, no sandbox container running)
    - same binary: `container-sandbox daemon`
    - started by the CLI on demand, own process group (Ctrl-C in the terminal doesn't reach it)
    - one at a time: holds `daemon.lock`
    - CLI ↔ daemon: Unix socket `daemon.sock`; one connection per CLI command
    - owns: proxy, open-url, sandbox containers and networks, registry, Keychain writes
- sandboxes persist: see [Persistent Sandboxes](#persistent-sandboxes)
- one `--internal` network per sandbox: `container-sandbox-<id>`
- files: `~/Library/Application Support/container-sandbox/`
    - `daemon.sock`, `daemon.lock`, `daemon.log`
    - `sandboxes.json`: every sandbox `{id, agent, image, created, session_id, workspace, read_only}`; `id` is also the container id (`--name <id>`)
    - `sandboxes/<id>/`: mounted into that sandbox's container at `/mnt/container-sandbox` (`ca.pem`, `bin/xdg-open`, `start.sh`)
        - one per sandbox: a sandbox can't read another's `start.sh` (its task)

### Lifecycle

- start: on demand, when a CLI finds no daemon
    - each command: `connect_or_start_daemon()` → `open_session(connection, request)` … `close_session(session)`
    - nothing answers on `daemon.sock` → spawns `container-sandbox daemon` (own process group), retries for 5s
- the daemon process holds `daemon.lock`, not the CLI that started it
    - CLI 1 starts it, CLI 2 joins, CLI 1 exits → daemon and lock stay
    - a new daemon waits for the lock while another runs or exits, then takes over
- running: a connection stays open until its CLI is done (an attached run: until the agent exits)
- stop: the daemon decides, in its accept loop
    - idle = no open connection and no sandbox container running (checked every 2s)
    - idle for 2s (`IDLE_EXIT`): removes `daemon.sock`, serves anything that connected just before, exits
    - served something → re-creates the socket, keeps running
    - a CLI arriving after the removal starts a new daemon, which waits for the lock
    - the 2s: a relaunch reuses the daemon; a daemon that never gets a request ends
- start / crash recovery
    - registry entries whose container is gone are dropped (network, Keychain, files)
    - every sandbox gets its proxy route and this daemon's CA (`sandboxes/<id>/ca.pem`)
    - a sandbox still running from a dead daemon read the old CA at start → relaunch it
- update: a rebuilt binary doesn't replace a running daemon; it's replaced once idle
- code
    - `daemon/mod.rs`: the daemon process (`run`, connections, request / reply types)
    - `daemon/client.rs`: the CLI side (`connect_or_start_daemon`, `open_session`, `close_session`)
    - `daemon/sandbox.rs`: sandboxes (create, run, stop, rm, prune, ls, reconcile against `container`)
    - `daemon/open_url.rs`: open-url and login callback forwarding

### Network

- `--internal`: container reaches only the Mac
    - no internet, no DNS → all traffic must go through the proxy (enforced, not advisory)
- proxy: `0.0.0.0:3128`, open-url: `0.0.0.0:3129`, both only accept registered sandbox subnets
    - reason for `0.0.0.0`: the gateway IP only exists while a container is attached
- sandbox ↔ sandbox
    - different networks: blocked (tested)
    - same network: reachable (tested)
- `--cap-drop NET_RAW`
    - can't change its address anyway (no `NET_ADMIN`, tested)
    - raw sockets could still send single packets with a fake source; dropping removes that
    - cost: `ping`, which can't reach anything on an internal network anyway

### Tested

| | result |
|---|---|
| `network create --internal` without `--subnet` | free subnet picked (`192.168.128.0/24`) |
| gateway IP before a container attaches | doesn't exist |
| internal → host gateway | reachable |
| internal → internet / DNS | blocked |
| internal → another network's gateway / container | blocked |
| internal → same network's container | reachable |
| internal → Mac's LAN IP | **reachable** |
| `sudo ip addr add` / `del` in the container | refused |
| full flow (daemon, network, proxy, key mode, open-url rejects `file://`, teardown) | works |
| CLI 1 starts daemon, CLI 2 joins, CLI 1 exits | daemon stays for CLI 2 |
| relaunch 0.5s after the last session | same daemon reused |
| reopen right around the idle exit (1.9s – 2.2s, 7 times) | 7/7 ok |
| two CLIs start at once, no daemon | both ok, one daemon |
| idle 2s after the last session | daemon exits, lock released |
| `run --detach`: headless task, container stops when done | ok; daemon stays while it runs |
| `ls` / `prune` / agent mismatch refused | ok |
| `container rm` by hand → next command drops the entry, network, files | ok |
| attach while detached task runs → asks; `n` leaves it | ok |
| attach after the detached task → `claude --resume <session id>` attached | ok |
| workspace: same-path mount, working directory, `--ro`, refused from another directory / other `--ro` | ok |

- attention: the container reaches any Mac service bound to `0.0.0.0` via the LAN IP. Bind those to `127.0.0.1`.
- macOS Local Network privacy: the daemon talks over the container bridge (a local network), so macOS may ask once to allow it. Not seen in tests.
    - sbx never asks: its daemon only listens on `127.0.0.1`; sandboxes reach it through its own VM networking (Unix sockets / vsock), not a bridge

### Egress (`src/egress/`)

#### Traits

```rust
/// A service whose credential the proxy injects. Holds its own credential in memory.
trait ServiceAuth {
    fn service(&self) -> &'static str;          // e.g. "anthropic"; Keychain key
    fn intercepts(&self, host: &str) -> bool;   // decided at CONNECT
    fn credential(&self) -> Option<RealCredential>;
    fn set_credential(&self, cred: RealCredential);
    async fn on_request(&self, req: Request<Body>) -> Result<Request<Body>>;          // placeholder → real
    async fn on_response(&self, uri: &Uri, res: Response<Body>)
        -> Result<(Response<Body>, Option<RealCredential>)>;                          // real → placeholder
}

/// An agent is its own service's auth, plus how it starts in the container.
trait AgentProvider: ServiceAuth {
    fn image(&self) -> &'static str;
    fn startup_script(&self, mode: &StartMode) -> String;  // placeholder for its credential, then exec the agent in `mode`
}

enum RealCredential {
    ApiKey(Secret),
    OAuth { access_token: Secret, refresh_token: Secret, expires_at: SystemTime, scopes: Vec<String> },
}
```

- `async` here for reading; in code: boxed futures, so both traits work as `&dyn`
- `agent::get(agent, api_key)`: a new provider per launch (each holds its own credential)
- `Claude` implements both; a service like GitHub would implement only `ServiceAuth`
- why a trait, not a config table: provider differences stay in their own code
- why `intercepts`: once passed through, the proxy never sees a request

#### Proxy

- per connection: source IP → sandbox (by subnet) → its auths
    - unknown source: dropped
- CONNECT `host:443` + an auth `intercepts(host)` → terminate TLS, run that auth's hooks
- other CONNECT → tunnel untouched
- plain `http://` → forwarded untouched (credentials only travel over TLS)
- one CA per daemon run, private key never leaves memory
- TLS: `aws-lc-rs` (rustls deprecates `ring`: no post-quantum key exchange)
    - cost: ~1.5 MB, C compiler at build time
- streaming bodies pass through; a hook reads a body only where it must (token endpoint)

#### Credentials

- held in memory by each auth
- Keychain only between launches
    - service `container-sandbox`, account `<sandbox id>/<service>`
    - read once when a sandbox is added (if the auth has no credential)
    - written when a login or refresh issues new tokens
- one entry per sandbox + service: sandboxes never share a refresh token
- `api_key: Some` → key mode, key in memory only, never in Keychain
- `api_key: None` → OAuth; none stored yet → `/login` in the container, captured by the proxy

`Claude`:

| hook | host / path | credential | action |
|---|---|---|---|
| `intercepts` | `api.anthropic.com`, `mcp-proxy.anthropic.com`, `platform.claude.com` | — | true |
| `on_request` | API hosts | `ApiKey` | set `x-api-key` |
| `on_request` | API hosts | `OAuth` | `Authorization: Bearer` placeholder → real |
| `on_request` | `platform.claude.com/v1/oauth/token` | any | `accept-encoding: identity` |
| `on_request` | token endpoint (refresh) | `OAuth` | body: placeholder refresh token → real (string replace: JSON or form) |
| `on_response` | token endpoint | — | tokens → placeholders, keep `expires_in`; saved to Keychain before Claude sees it |
| `startup_script` | — | `ApiKey` | `export ANTHROPIC_API_KEY=sk-ant-api03-proxy-managed` (Claude asks once to use it, like on the host) |
| `startup_script` | — | `OAuth` | `~/.claude/.credentials.json`: placeholders, real `expiresAt` (ms), `scopes` |
| `startup_script` | — | none | nothing → `/login` |

- placeholders: `sk-ant-oat01-proxy-managed`, `sk-ant-ort01-proxy-managed`
- written by the startup script, not mounted: a mounted file can't be replaced by rename (`Device or resource busy`)

### Open URL (`src/daemon/open_url.rs`)

- rules from sbx's `open-url@1` spec
- container side
    - `xdg-open` on `PATH` + `BROWSER` → same helper (`sandboxes/<id>/bin/xdg-open`)
    - exactly one URL argument
    - POSTs to `http://<gateway>:3129` (bypasses the proxy), exit 0 only if accepted
    - fails → prints the URL, exit 1
- daemon side
    - only registered sandbox subnets
    - only absolute `http` / `https` with a host
    - rejects: other schemes, file paths, credentials in the URL, whitespace, control characters, backslashes
    - fixed opener: `/usr/bin/open <url>`, one argument, can't be an option (starts with `http`)
    - bounded: 8 KiB, 5s, one request at a time, at most one launch per second
    - URLs never logged (can hold login codes)
    - reason for the restriction: `open` also runs apps and files → a container could get a script executed on the Mac
- login callback: `redirect_uri=http://localhost:<port>/…` (or `127.0.0.1`) is forwarded into the sandbox
    - reason: the browser on the Mac redirects to the Mac's localhost; the agent's callback server is in the container
    - the agent listens on the container's loopback only (Claude: `127.0.0.1:<port>`) → not reachable by container IP
    - daemon listens on the Mac's `127.0.0.1:<port>` before opening the browser
    - each connection: `container exec -i <id> bash` + `/dev/tcp/127.0.0.1/<port>` into the container's loopback
        - `exec 4<&0` first: bash gives a background command `/dev/null` as stdin
    - forwarded for 5 min (login window), then closed
    - needs `bash` in the image
    - sbx doesn't do this (its spec: callbacks not forwarded); no paste-code needed here
    - tested: Mac `127.0.0.1:8765` → server on the container's loopback, through the daemon

### Open questions

- agents talking to each other
    - daemon-relayed messages (MCP server: `send_message` / `read_messages`): controlled, logged, networks stay isolated
    - or: cooperating sandboxes share one network (direct, any protocol, exposes every service; attribution by container IP)
- containers without `curl` can't use the open-url helper
- containers without `bash` can't receive login callbacks

## Persistent Sandboxes

### Why persist

- unfinished work lives in the sandbox
    - environment the agent built: dependencies, build outputs, databases, images built inside, services
    - (sbx: unmerged git worktree changes, removed only by `sbx rm`)
- the agent's memory of the task: conversation history, plans → `claude --resume` next day
- running without a terminal: detached runs; the sandbox needs its own lifetime, not the CLI's
- setup cost paid once: image unpack, first-run setup, installs
- same reasons sbx keeps sandboxes (`sbx ls`: `my-sandbox  claude  ● running …  8h`; `stop` without removing; `rm` / `prune`)

### Commands

- clap subcommands; `daemon` is hidden (started by the CLI)
- `run <agent> [--name <id>] [--detach <task>] [--ro]`: create if missing, then start it attached, or detached with `--detach`
    - `<agent>`: `agent::get` name (`claude`, …), like `sbx run claude`
    - no `--name` → uuid
    - agent is fixed at create, kept in the registry
    - existing sandbox: `<agent>` must match the registry, otherwise refused
    - reason: the container's image and its credential placeholders belong to that agent
- `stop <id>`: stop the container, keep it
- `rm <id>`: stop if running, then remove container, network, Keychain entries, registry entry (same as `sbx rm`)
- `prune`: `rm` every stopped sandbox
- `ls`: every sandbox, running or stopped: id, agent, status, created, workspace

### Container

- one agent per sandbox, and it is the container's main process
    - the container runs the agent, not a shell
    - agent exits → container stops; its state stays for the next `run`
    - no keep-alive process needed
- created once: `container create -t -i --name <id> --network container-sandbox-<id> --cap-drop NET_RAW -v sandboxes/<id>:/mnt/container-sandbox -e … --entrypoint sh <image> /mnt/container-sandbox/start.sh`
    - entrypoint, env, mounts, TTY are fixed at create; `container start` takes no options
    - env fixed at create stays valid: proxy / open-url point at the sandbox's own gateway (network persists with the sandbox); CA path never changes
- each `run`: the daemon rewrites `sandboxes/<id>/start.sh`, then the CLI runs `container start -a -i <id>`
    - `start.sh` = the provider's startup script: placeholder with the current `expiresAt`, `ANTHROPIC_API_KEY` placeholder if the shell has a key, then `exec` the agent
    - reason: fresh credential state every run while the container keeps its filesystem
    - tested: TTY attaches (`/dev/pts/0`), container stops when the main process exits, the next `start` runs the rewritten file
    - untested: typed input at a real keyboard through `start -a -i`
- Claude's mode follows the container's: started attached (`-a -i`) → Claude runs as normal; started detached → Claude runs headless
- detached run: headless, with a known session id
    - `run … --detach <task>` → `start.sh` runs `claude -p --session-id <uuid> "<task>"`; `container start` without `-a`
    - session id: generated by the daemon, kept in the registry
    - headless: interactive Claude with no one attached just waits for input; `-p` works the task and exits → container stops
- attaching to a detached sandbox: stop, then resume
    - Apple `container` has no `attach` (tested: `container start -a -i` on a running container → `Error: attach is currently unsupported on already running containers`)
    - `run <agent> --name <id>` on a running detached sandbox: asks before interrupting the task, then `container stop`, then `container start -a -i` with `start.sh` running `claude --resume <session-id>`
    - kept: the conversation (Claude writes it to `~/.claude/projects/…` as it goes, in the persisted filesystem)
    - lost: in-flight work (a running tool call, a half-applied edit), processes the agent started
    - finished detached sandbox (stopped): `run <agent> --name <id>` resumes the same session attached, no stop needed
- per-agent argv by mode, like sbx's `agent-sessions@1` (`prompt: ["-p", "--", "{{.Prompt}}"]`, `resume: ["--resume", "{{.SessionID}}"]`)
    - `AgentProvider::startup_script(mode)`; mode: interactive / headless prompt + session id / resume session id
    - each agent has its own (Codex: `codex resume`)
    - would need something in between (tmux in the container, or a relay)
- image update: an existing sandbox keeps its image until `rm`; a new sandbox gets the latest

### Workspace

- the directory `run` is launched from is mounted into the container at the same path, like sbx
    - and is the container's working directory: the agent starts there
    - parent directories are empty placeholders (tested: a sibling file on the Mac isn't visible)
- `--ro`: mounted read-only (tested: writes fail with `Read-only file system`)
- read-write: the agent writes as `agent`; on the Mac the files belong to you (tested)
- fixed at create, like the agent: mounts can't change after `container create`
    - `run` from another directory, or with a different `--ro`, is refused
- `--mount type=virtiofs,source=<path>,target=<path>[,readonly]` + `-w <path>`
    - a path with a comma is refused: `--mount` separates fields with commas
- only the current directory for now; global settings (e.g. `~/.claude`) later

### Network

- created with the sandbox, deleted by `rm`
- the proxy routes by the sandbox's subnet

### Registry

- the only record of sandboxes that exist but aren't running
- `sandboxes.json`: `{id, agent, image, created, session_id, workspace, read_only}`
    - `session_id`: the detached run's session, for `--resume`
- written by the daemon only (create, `rm`)
- `ls`: registry + `container ls` for status
- `container` is the truth; the registry can go stale: a user can `container rm` or `container stop` directly
- checked against `container ls -a` / `container network ls` on every registry use (`run`, `ls`, `stop`, `rm`, daemon start)
    - container gone (user ran `container rm`) → the sandbox is gone: delete its network, Keychain entries, registry entry
        - reason: deleting the container deletes the sandbox's state; nothing left to resume
        - `run --name <id>` afterwards creates a new sandbox
    - container stopped outside the CLI → status `stopped`; `run` starts it
    - network gone, container still there: can't happen
        - `container network delete` refuses while any container refers to it, stopped or running (tested)
        - so `rm` deletes the container first, then the network

### Credentials

- Keychain entries per sandbox (`<id>/<service>`) already outlive a run
- `rm` deletes them
- CA per daemon run: `sandboxes/<id>/ca.pem` is rewritten; the agent reads it at each `start` (`NODE_EXTRA_CA_CERTS`)
    - an agent still running when the daemon restarts keeps the old CA → relaunch the agent

### API key vs OAuth

- same experience as running `claude` on the host
- resolved from the CLI's environment on each `run`
    - `ANTHROPIC_API_KEY` set → real key to the daemon (memory only, never Keychain); container gets `ANTHROPIC_API_KEY=<placeholder>`
    - not set → OAuth from Keychain, or `/login`
    - exported by `start.sh`, written fresh for each run
- interactive, not `-p`: Claude asks once whether to use the detected key
    - approve → key mode; proxy swaps the placeholder `x-api-key` for the real key
    - decline → OAuth: `/login` → token endpoint → `on_response` issues `OAuth` → the auth switches from `ApiKey` to `OAuth`
    - the choice is remembered in the container's `~/.claude.json` → asked once per sandbox
- `RealCredential` is one-or-the-other: a decline replaces `ApiKey` with the issued `OAuth`
- an OAuth login kept in Keychain isn't used while the shell has a key; declining asks for `/login` again
    - same as the host: `/login` always opens the browser, even with an active credential
- Claude's own order, for reference: `ANTHROPIC_AUTH_TOKEN` > `ANTHROPIC_API_KEY` > `apiKeyHelper` > … > `/login` OAuth
- not `settings.json` `apiKeyHelper`: it skips the approval prompt and outranks OAuth, so it's not the host experience

### Daemon lifecycle

- stays up while any sandbox container is running, attached or detached
    - reason: a detached sandbox still needs the proxy with no CLI connected
    - running sandboxes: from `container ls`, checked by the daemon
- exits after `IDLE_EXIT` with no session open and no sandbox container running
- daemon start: routes for sandboxes already running (detached)
- a container started directly with `container start` has no proxy route: run sandboxes through the CLI
- start: reconciles the registry with `container ls`
    - only entries whose container no longer exists are dropped
- `rm` / `prune` delete the container before its network: `container network delete` refuses while a container refers to it

### Open questions

- detached sandbox in API-key mode + daemon restart: the real key lived only in the old daemon's memory → its requests fail until relaunched
    - OAuth is unaffected: reloaded from Keychain

## Decisions

- use kit images directly, for example: `docker.io/sbx/claude:latest`
    - https://hub.docker.com/u/sbx
    - reason: no manual version management, holding a different docker file for each agent to support
- egress for handling credentials (generic logic, specific client).
    - reuse the `egress-gateway` of strands box (for `secret.ref`, use `credsd://` or a [secret-source.<scheme>] table)
    - agent login, ax: anthropic.com (for endpoints and specification examples: https://github.com/docker/sandbox-kit-spec/tree/main/examples).
    ```yaml
    - type: com.docker.sandbox/credential@1
        name: Anthropic access
        # optional, faithfully: v2 credentials default to not-required and the
        # v3 default inverts (an entry is required unless it opts out). A
        # required credential warns at create when the CLI has no literal
        # value to ship — which an OAuth record never is; OAuth lives with the
        # daemon's token manager and the proxy, not the wire payload. Claude
        # runs without any binding at all (it falls back to /login), so
        # required would warn spuriously on exactly the healthy OAuth setup.
        optional: true
        description: Anthropic API access (API key or claude.ai OAuth)
        config:
        service: anthropic
        phase: runtime
        # No proxyManaged here, faithfully: that flag unconditionally
        # plants the env var as an in-container sentinel whether or not a
        # host credential is bound — for agents that refuse API-key mode
        # without the variable present. Claude Code instead derives its
        # mode from the surfaced credential state (the settings.json hook
        # below), so a phantom ANTHROPIC_API_KEY would falsely signal key
        # auth on hosts with no credential at all.
        apiKey:
            name: ANTHROPIC_API_KEY
            # MIGRATION NOTE: v2 also carried inject rules for
            # console.anthropic.com and claude.ai — domains its own allowlist
            # never admitted, so the proxy could never fire them. v3's
            # inject-within-allow validation surfaces exactly that dead
            # config; the rules are dropped rather than the allowlist
            # widened, preserving observable behavior.
            inject:
            - {domain: api.anthropic.com, header: x-api-key, format: "%s"}
            - {domain: mcp-proxy.anthropic.com, header: x-api-key, format: "%s"}
        oauth:
            tokenEndpoint: {host: platform.claude.com, path: /v1/oauth/token}
            sentinels:
            accessToken: sk-ant-oat01-proxy-managed
            refreshToken: sk-ant-ort01-proxy-managed
            # Full fidelity with v2's credentialFile.template, declaratively:
            # expiresAt renders as a JSON number, scopes as a JSON array, and
            # primaryApiKey — the declarative counterpart of the template's
            # {{if .PrimaryApiKey}} — omits its key when no key is captured.
            # The structure is JSON-encoded after substitution, so the output
            # is well-formed no matter what the values contain.
            credentialFile:
            path: ~/.claude/.credentials.json
            structure:
                claudeAiOauth:
                accessToken: "{{.AccessToken}}"
                refreshToken: "{{.RefreshToken}}"
                expiresAt: "{{.ExpiresAt}}"
                scopes: "{{.Scopes}}"
                primaryApiKey: "{{.PrimaryApiKey}}"
    ```
    - other ones such as github?
    - The container's credential file is a placeholder just like sbx, ex: `~/.claude/.credentials.json`, except for the `expiresAt` field, the `expiresAt`  will be the *real* expiry.
        - Reason: Using the real `expiresAt` and letting Claude trigger the token refresh.
        - Flow:
            1. Claude sees the token is close to expiring (or gets a 401) and POSTs to platform.claude.com/v1/oauth/token with the placeholder refresh token.
            2. The gateway intercepts it, swaps in the real refresh token, and forwards the request.
            3. Anthropic returns new real tokens. The gateway stores them (back into credsd) and returns placeholders plus the real expires_in to Claude.
            4. Claude updates its file with the new expiry and keeps going.
        - Advantages:
            - One refresher. Only the gateway calls the token endpoint, and only when Claude asks. Nothing refreshes on a separate timer.
            - Accurate state. Claude's own expiry handling stays correct, with no fake values.
        - What this needs in the gateway, beyond header injection (one handler is enough to handle both login and refresh)
            - initial login:
                1. /login in the container. You open the URL (pasting it, or via a forwarder) and paste the code back.
                2. Claude POSTs the code to platform.claude.com/v1/oauth/token.
                3. The gateway intercepts the response, stores the real access and refresh tokens in credsd, and returns placeholders with the real expires_in.
                4. Claude writes its .credentials.json with placeholders and the real expiry.
                5. Later refreshes take the same path, as in the earlier flow.
            - refresh:
                1. Request body rewrite on the token endpoint: placeholder refresh token → real one.
                2. Response body rewrite: real tokens → placeholders, with expiry passed through.
                3. Write-back: store the new real tokens in credsd.
        - attention point (but doesn't apply in this case): if your host Claude uses the same login, the two can invalidate each other when refresh tokens rotate. Why it doesn't apply? I don't even know where are the oauth credentials stored in my host machine so the user will have to run the `/login` command in the sandbox anyway, just like `sbx`.
    - for secret.ref, use `credsd://` or a [secret-source.<scheme>] table


## Approach Memo

### With Kit image

Base command using kit image: `container run -it --rm docker.io/sbx/claude:latest`

1. Host files: none visible

- It's a small Linux VM (arm64), not a regular container. Its whole disk is its own 504 GB virtual drive.
- no shared folders, no bind mounts or /mnt//media shares from your host machine.
- /home/agent/workspace is empty, so it isn't a mirror of a folder on your host.
- Inside the VM ClaudeCode have full access: Claude is the user agent, can use sudo without a password, and is in the docker group.

2. Network: full internet access

- The VM sits on 192.168.65.0/24 and routes out through 192.168.65.1. That looks like Docker Desktop's network, so it probably reaches the
internet through mac host.
- didn't see any filtering. These all responded: github.com, api.github.com, pypi.org, registry.npmjs.org, google.com, example.com and
Docker Hub. Docker Hub's 401 just means it wanted a login, which is normal, and the image pull itself worked.
- GitHub over HTTPS works for public repos; git ls-remote succeeded.
- GitHub over SSH connects but has no key: it answers "Permission denied (publickey)". No GitHub token or Docker login is set up either, so
private repos and pushing won't work until you add credentials.

3. Docker: no, not in practice

- The Docker client, dockerd and containerd are installed, but no daemon is running and there's no host Docker socket passed in.
- started dockerd with sudo to test it:
    - With default settings it failed to start because it isn't allowed to change firewall (iptables) rules.
    - With Docker's networking turned off, the daemon started and pulled hello-world. It then failed to unpack the image because it isn't
    allowed to mount filesystems.
- The cause is that even sudo here lacks the admin and network-admin permissions (Linux "capabilities") that Docker needs. It's the standard
restricted set a normal container gets. That means no container can start. To run containers, the sandbox would need either your host's Docker socket passed in or extra permissions. Check your sandbox kit's settings for a Docker-access option. Be aware that sharing the host's Docker socket effectively gives the sandbox root access to your host.


### With base image

Base command using base image: `container run -it --rm docker/sandbox-templates:claude-code`

(or the *new* template: `container run -it --rm  dhi.io/sbx-templates:claude-code-docker`. Docker calls it new but it is as stale as the one above. kit seems to be the only source that provides up-to-date (or almost) ones.)

1. Host files: none visible

- This is a microVM, not a plain container. It runs its own Linux kernel (6.12.28, arm64), boots from virtio disks, and has no /.dockerenv.
Process 1 is just tini → claude.
- The only filesystem is one 504 GB virtual disk (/dev/vdb) mounted at /. There are no bind mounts, and /mnt, /media and /host are empty or don't exist. No path leading to your Mac or PC's files.
- /home/agent/workspace is empty. No project folder was mounted or synced in, because you started it "without any additional configuration." If you start the sandbox with a workspace path, that folder should show up here.
- Inside the VM ClaudeCode have full access: Claude is the user agent, can use sudo without a password, and is in the docker group.

2. Network: full outbound internet
- no proxy restricting traffic. DNS goes through 192.168.65.1, which is Docker Desktop's host gateway.
- git and gh are installed, but no GitHub credentials (gh auth status says not logged in).

3. Starting Docker containers: not right now

- The docker command-line tool (v29.9.2) is installed and Claude is in the docker group.
- But no Docker daemon is running and there's no /var/run/docker.sock. The daemon program (dockerd) isn't installed either. docker run
fails, and Claude couldn't start a daemon with sudo.
- To get container support, either start the sandbox with Docker-in-sandbox or socket access turned on, or let Claude install
docker.io/containerd with sudo apt and run a daemon inside the VM. Since Claude is root in a VM with its own kernel, that would probably work.


| What differs | `docker.io/sbx/claude:latest` | `docker/sandbox-templates:claude-code` |
|---|---|---|
| Default launch, verified from the arm64 image configs | `claude --dangerously-skip-permissions` | `tini -- claude --dangerously-skip-permissions` |
| Docker tools in your test | `dockerd` and `containerd` present, but runtime restrictions blocked nested Docker | Docker CLI present, `dockerd` absent |
| `sbx` configuration | Includes files that `sbx` reads when it creates a sandbox | Standard agent image |

### With `sbx run claude`

No additional configuration / customization

1. Host files: 2

- Host path: directory running the sandbox; Inside the sandbox: same path, access: read/write
- root skills folder; inside the sandbox: `/home/agent/.claude/skills`, access: ready only. However this is NOT the host skills, it is purely empty. Specifically, *nothing from the host ~/.claude was inherited.*
- The sandbox is in *direct mode*, aka: when Claude edit or commit in the project folder, the change shows up on your Mac right away.  (implemented with `virtiofs`)
- The folder above it (/Users/itsuki/Desktop) is an empty placeholder that holds only container-sandbox. Claude can't see your other
Desktop files, your home folder, ~/.ssh, or other projects.
- The host's DNS settings (/etc/resolv.conf) are also passed in read-only, but that's a setting, not files.

2. Network: full outbound internet
- All outbound traffic goes through a proxy on the host (gateway.docker.internal:3128). With no extra configuration, it currently lets everything Claude tried through
- Services on Mac are reachable through host.docker.internal, if the network policy allows the port.

**Important: Credential Handling**

Even though the login is run with the `/login` command, `.credentials.json` only holds placeholder tokens, and the proxy swaps in the real ones on each request.

3. Starting Docker containers: yes

- The Docker engine (v29.10.2) runs inside the sandbox, not on your Mac's Docker. Its images and data live on the sandbox's own
disk, and docker ps here won't show your host's containers.
- Bind mounts (-v) can only reach what the sandbox can see. Mounting /Users/itsuki/Desktop showed just container-sandbox, so
containers can't reach the rest of your Mac either.
- To reach a container's port from your Mac, you'd need to publish it with sbx port publish my-sandbox <port>:<port>.

### Credential handling difference

Behavior when running `/login`:
- sbx: Open the webpage directly on the host machine and we authorize (exact same behavior as if we were running it directly in the host)
- container: prompt for pasting the URL, and paste back a token

Credential storage:
- sbx: within the proxy and `.credentials.json` only holds placeholder tokens
- container: directly within `.credentials.json`

Two capabilities causing this:
- `open-url@1` to open the browser on the host machine
- `credential@1`: OAuth through the proxy

To reproduce this
- Opening URLs: set `BROWSER` (an env) in the container to a small script that sends the URL to a listener on your host, which runs open
"$url". (Claude might not be using `xdg-open` instead so install the script under both name space)
    - Browser:

    ```bash
    docker run -it -e BROWSER=/usr/local/bin/host-open my-image     # at run time
    ```
    or
    ```Dockerfile
    ENV BROWSER=/usr/local/bin/host-open                            # baked into the image
    ```
    - xdg-open: Script inside the container (/usr/local/bin/host-open, also copied or symlinked as /usr/local/bin/xdg-open) and listener on the mac side.
        - script

        ```bash
        #!/bin/sh
        curl -s --max-time 5 --data-binary "$1" http://host.docker.internal:8899/ >/dev/null || echo "Open this URL: $1"
        ```

        - mac listener:

        ```py
        # host_open.py — run with: python3 host_open.py
        import subprocess
        from http.server import BaseHTTPRequestHandler, HTTPServer

        def do_POST(self):
            url = self.rfile.read(int(self.headers.get("Content-Length", 0))).decode().strip()
            subprocess.run(["open", url])
            self.send_response(204)
            self.end_headers()
        ```

- Credentials: run an egress proxy that intercepts TLS (mitmproxy, for example), with its CA trusted in the container. It would
capture the real tokens from `platform.claude.com/v1/oauth/token`, give the container placeholder tokens, and swap them back on
requests to `api.anthropic.com`. This is the hard part, and you'd also need to handle token refresh.

### difference between sbx and direct ruining from host

#### highlight, opened file not reflect to the sandboxed claude
- How it works on host: the VS Code or JetBrains extension starts a small local WebSocket server and writes a lock file to ~/.claude/ide/<port>.lock with the port and an auth token. Claude Code reads that file, connects to localhost:<port>, and the editor sends it the active file, the selection and diagnostics.
- Why that breaks in the sandbox:
    - No lock file. The sandbox's ~/.claude is its own folder, not your Mac's, and it has no ide/ directory. Claude Code can't even tell an editor is running.
    - Different localhost. localhost here is the VM, not your Mac. Even with the lock file, Claude Code would have to reach the port through host.docker.internal. The extension may only listen on the Mac's own loopback, and the network policy would have to allow that port.
    - Only the project folder is shared, so Claude Code couldn't learn anything from the editor's state files either.

One possible solution (not tried)
- mount only ~/.claude/ide (read-only is fine), plus
- a small script that reads each *.lock and starts socat TCP-LISTEN:<port>,fork TCP:host.docker.internal:<port>, plus
- a network policy rule allowing those ports.

Do NOT mount the whole `~/.claude` because
- The real credentials (.credentials.json) would sit in the sandbox, which undoes the proxy protection from before.
- The sandbox's settings (bypass permissions, sbx-claude-hook hooks, status line) would be replaced by the host settings. Hooks
that point to macOS paths or binaries wouldn't run on this Linux VM.
- The Mac's Claude Code and this one would share history, sessions and state while both running.

## Q&A

### Apple container's [SandboxSnapshot](https://github.com/apple/container/blob/main/Sources/Services/Runtime/RuntimeClient/SandboxSnapshot.swift)

It is totally unrelated to an AI-agent sandbox.
It is the isolated runtime environment that containers run inside, a lightweight Linux VM, a piece of the container system's internals, not a security product for running untrusted code. The closest match is a Kubernetes pod sandbox, not a Docker "agent sandbox".
```
macOS host
└─ runtime helper (XPC service, one per sandbox)
    └─ sandbox = lightweight Linux VM (owns the network attachments)
        └─ container(s) = Linux processes with their own root filesystem
```


### Modify Container's source vs a separate tool

Conclusion: No need to modify the container source *unless* I need something the runtime doesn't offer yet, such as a new isolation or policy control at the VM or network level.


1. Build on top as a separate tool. Specifically, by call the container CLI (container run, exec, stop, rm, and so on) from my tool. This works much like a Docker-based sandbox that runs docker run underneath.
    - another approach will be to link the swift library, but didn't see much of a benefit of taking this approach right now.
2. Add a container sandbox ... command without forking, using plugin.
    - `DefaultCommand.swift:84` sends any unknown subcommand to a CLI plugin. If container sandbox isn't a built-in command, it looks for a plugin named sandbox and execs its binary. From `PluginLoader.swift` and `PluginFactory.swift`, with the following layout:
    ```
    <install-root>/libexec/container-plugins/sandbox/
        ├─ config.toml      # abstract, author, version; no services section = CLI plugin
        ├─ bin/sandbox      # my executable; receives the remaining args
        └─ resources/       # optional
    ```
    - Example: `Sources/Plugins/Cluster/config.toml`
    - Note: plugins are only listed after `container system start` .


### Docker sandbox vs Apple container

Pre: Docker sandbox run its own microVM instead of just a docker container.

| | Docker Sandboxes | Apple `container` |
|---|---|---|
| VM granularity | One microVM per agent session | One lightweight VM per container |
| Inside the VM | Docker Engine preinstalled | Add Docker or Podman ourselves if we want the agent to be able to start/build containers themselves(*1) |
| Networking and credentials | Sandboxes are isolated from each other and from the host; credentials are injected from outside the VM | set this up ourselves with `container` networks and env/mounts |
| Status | Experimental (one practitioner's post says Linux only gets the older container-based sandboxes so far) | — |


*1: Why not adding `container`: `container` is macOS, and the image we will be using is going to be Linux. So if the agent wants to start a container, build an image within the sandbox, it has to use Docker or Podman.


Sources:
- [Why MicroVMs: The Architecture Behind Docker Sandboxes](https://www.docker.com/blog/why-microvms-the-architecture-behind-docker-sandboxes/)
- [Docker Sandboxes vs. Containers: Choosing the Right Isolation for AI Agents](https://www.docker.com/blog/docker-sandboxes-vs-containers/)
- [Docker Sandboxes OnePager](https://www.docker.com/guide/Docker-Sandboxes-OnePager/)
- [Comparing sandboxing approaches for AI agents](https://www.docker.com/blog/comparing-sandboxing-approaches-ai-agents/)

### Docker sandbox Q&A

**Q: are all agents pre-installed onto the vm or upon request?**
A: If you mean Docker Desktop’s Docker Sandboxes, the CLI comes preinstalled in an agent-specific template. Docker uses that template when it creates the sandbox.
- `sbx run claude` creates a sandbox from the Claude template and launches Claude Code.
- `sbx run codex` creates a sandbox from the Codex template and launches Codex. Claude Code isn’t installed as part of that setup.

*Take away*

Docker provides [base images for sandbox workloads](https://docs.docker.com/sandboxes/kits/author/base-images/) that contains agent CLI built in,
including Claude code, codex, and etc.
For example, we can use `docker/sandbox-templates:codex` as-is or as the Dockerfile’s FROM image.
It already includes Codex, and it’s a regular container image on Docker Hub, so it works with Docker or Podman without sbx or Docker Desktop.

`docker/sandbox-templates:codex` vs `docker.io/sbx/codex:latest`
- `docker/sandbox-templates:codex` is the container base image. It already has Codex installed and is the one to use with docker run or in a Dockerfile’s FROM line.
- `docker.io/sbx/codex:latest` is the workload kit that sbx run codex resolves to. It packages the agent for sbx, which uses the kit’s configuration to set up and launch Codex inside the sandbox. Docker Hub hosts both. Workload kits

There are also the options to
- [Build a custom agent on a shell image](https://docs.docker.com/sandboxes/kits/author/base-images/#build-a-custom-agent-on-a-shell-image).
    - `dhi.io/sbx-templates:shell` for docker hardened image
    - `dhi.io/sbx-templates:shell-docker` for an image with Docker Engine built-in
- [Use your own Linux image](https://docs.docker.com/sandboxes/kits/author/base-images/#use-your-own-linux-image)




## References

- docker sandbox: https://docs.docker.com/sandboxes/
- sandbox CLI: https://docs.docker.com/sandboxes-cli/
