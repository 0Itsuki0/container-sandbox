# Architecture


## Architecture Overview

![](./architecture.svg)


## Sandbox Registry

- record of *all* sandboxes, including the ones that exist but aren't running
- `registry/<name>.json`: one file per sandbox `{name, container_id, agent, created, session_id, workspace, read_only, config_home, ports, volumes, network, remove_after_run}`; `name` is what `--name` sets, `container_id` its container's (a uuid) (`sandbox/registry.rs:Sandbox`, `sandbox/registry.rs:entry_path`)
    - not in the sandbox's own folder: that one is mounted into its container, which must not edit its own entry (say, add a volume the next rebuild would mount)
    - no lock of its own: an entry is written only under its sandbox's lock, and sandboxes never share a file
        - with one file for all, two processes changing different sandboxes could each read, change and write back, losing one change; that needed a registry lock
    - written atomically (aside, then renamed over): the CLI reads it too (`sandbox/registry.rs:add`)
    - no image: never read; the container knows its own
    - `session_id`: the sandbox's last session, for `--resume`
- changed by the daemon (`run`, `update`) and the CLI (`rm`, `prune`); `registry` owns the files: nothing else reads or writes them (`sandbox/registry.rs:find`, `sandbox/registry.rs:list`, `sandbox/registry.rs:add`, `sandbox/registry.rs:remove`)
    - the registry doesn't query `container`: `ls` combines the two (`sandbox/sandbox_process.rs:ls`)
- sandbox names: letters, digits, `.`, `_`, `-`, not starting with `.`, at most 100 (`sandbox/mod.rs:ensure_valid_name`)
    - reason: a name is part of paths (its entry, folders, lock): `../x` or `a/b` would reach outside the app folder
    - checked wherever a name becomes a path (the registry, the lock)
- name vs container id: separate; the name is the user's, the container id a uuid
    - reason: the container can be recreated, and its id can be taken by something else
- one operation at a time per sandbox: `sandbox::lock` (`locks/<name>.lock`), held around changing its container, network and folders (`sandbox/lock.rs:acquire`)
    - taken by `run` (the daemon's prepare), `stop`, `rm`, `prune` (per sandbox), `daemon stop`'s stops
    - reason: e.g. `rm api` while `run api` recreates its container would leave the registry pointing at a container that was just deleted, or the reverse
    - per sandbox: operations on different sandboxes don't wait for each other
    - outside the sandbox's folders, since `rm` deletes those
    - `rm` / `prune` delete it, still holding it; so is a new sandbox's whose creation failed (`sandbox/lock.rs:SandboxLock::delete_file`)
        - a lock is on the file, not the path: a waiter would end up holding a nameless file while a newcomer locks a new one at the path
        - so `lock` checks, once it holds the lock, that the path still is the file it locked (inode); if not, it locks again (`sandbox/lock.rs:lock_at`)
        - tested: holder deletes it while another waits → the waiter relocks the new file, and a third waits for it (fails without the check)
- file locks: exclusive `flock`, across processes and across threads of one (`file_lock.rs:lock_file`); replaces the daemon's in-process operation mutex

## launchd

[Creating Launch Daemons and Agents](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html)

- launchd, macOS's service manager: starts background programs (jobs) and owns their processes
- a job (aka: a MacOS Daemon): a plist describing a program for launchd (Daemon = plist + executable)
    - per user (an agent, runs in the user's session): `~/Library/LaunchAgents/<label>.plist`; system-wide (a daemon): `/Library/LaunchDaemons/`
    - `Label`: the job's name
    - `ProgramArguments`: the command line launchd runs
    - when to run it: `RunAtLoad` (as soon as it's loaded), `KeepAlive` (restarted whenever it exits), `Sockets` (on demand, below); none of them: only when asked
    - `EnvironmentVariables`, `StandardOutPath` / `StandardErrorPath`
- `launchctl`: talks to launchd
    - `bootstrap gui/<uid> <plist>`: load a job; `bootout`: unload it
    - `kickstart`: start it now; `kill <signal>`: signal its process
    - `print`: its state, the pid while it runs
- the process launchd starts has no terminal, and launchd as its parent
- one instance of a job at a time
- socket activation: a job with `Sockets`
    - launchd itself opens the socket and listens on it, before the program runs
    - a connection arrives while the program isn't running → launchd starts it; the connection waits in the socket meanwhile
    - the program takes the listening socket from launchd: `launch_activate_socket(<name in Sockets>)`
    - the program exits → launchd keeps listening; the next connection starts it again
- attention: macOS privacy protection (TCC), aka: prompt for access desktop folder on daemon start.
    - a binary in a protected folder (`~/Desktop`, `~/Documents`, `~/Downloads`) started by launchd waits for permission (tested: stuck in `open()` of its own binary until allowed)
    - from a terminal it inherits the terminal's access; from launchd it doesn't
    - dev builds only: an install (`/opt/homebrew/bin`, `/usr/local/bin`) isn't protected

## Daemon

Daemon on MacOS = Plist

### Overview

- one daemon per machine, like sbx's (`sbx daemon start`)
- same binary as the CLI: launchd runs it as `container-sandbox daemon run` (`main.rs:main`, `daemon/daemon_process.rs:run`)
- CLI ↔ daemon: Unix socket `daemon.sock`, owned by launchd; one connection per CLI command
    - each command: `connect_to_daemon()` → `open_session(connection, request)` … `close_session(session)` (`daemon/daemon_process.rs`)
    - a connection stays open until its CLI is done (an attached run: until the agent exits) (`daemon/daemon_process.rs:serve_connection`)
- owns: egress proxy, host listeners, sandbox containers and networks, registry, Keychain writes (`daemon/daemon_process.rs:handle_request`)
- tested: full flow (daemon, network, proxy, key mode, open-url rejects `file://`, teardown) works
- macOS Local Network privacy: the daemon talks over the container bridge (a local network), so macOS may ask once to allow it. Not seen in tests.
    - sbx never asks: its daemon only listens on `127.0.0.1`; sandboxes reach it through its own VM networking (Unix sockets / vsock), not a bridge

### Its launchd job

- a per-user job: label `itsuki.enjoy.container-sandbox`, `~/Library/LaunchAgents/itsuki.enjoy.container-sandbox.plist` (`daemon/launchd.rs:plist`, `daemon/launchd.rs:plist_path`)
    - `ProgramArguments`: this binary, `daemon run`
    - `Sockets` → `Listeners` → `SockPathName` = `daemon.sock` (mode 600): started on demand, by socket activation
    - no `RunAtLoad` / `KeepAlive`: on demand only
    - `PATH` (for `container`); stdout / stderr → `daemon.log`
- registered by the CLI on first use: `launchctl bootstrap gui/<uid> <plist>` (`daemon/launchd.rs:register_job`)
    - registered as another binary (another build path) → `bootout`, then register this one; otherwise its daemon would answer this CLI
- reason for launchd: it owns the process (no terminal, no parent) and the socket (start on demand, nothing lost while the daemon exits)
- starting from the CLI and launchd are independent: the CLI only registers; launchd starts

### How it starts

1. a CLI command needs the daemon (or `daemon start` asks for it)
    - the launchd job is registered first if it isn't (`daemon/launchd.rs:register_job`)
2. the command connects to `daemon.sock` (`daemon/daemon_process.rs:connect_to_daemon`); `daemon start` instead tells launchd to start the job now: `launchctl kickstart` (`daemon/daemon_process.rs:start_daemon`, `daemon/launchd.rs:kickstart`)
3. no daemon running → launchd runs the job's command, `container-sandbox daemon run`, in a new process with no terminal: that process is the daemon (`main.rs:main`, `daemon/daemon_process.rs:run`)
4. the daemon takes the listening socket from launchd: `launch_activate_socket("Listeners")` (`daemon/launchd.rs:listener`); starts the egress proxy (`egress/proxy.rs:Egress::start`) and the host listeners (`daemon/host_listeners/mod.rs:start`); answers the connection waiting in the socket (`daemon/daemon_process.rs:start_connection`)
5. idle for 2s → it exits; the next connection starts a new one (back to 3) (`daemon/daemon_process.rs:run`)

- why `daemon run` is a subcommand: launchd starts a program with arguments, and the daemon is the same binary as the CLI; `daemon run` is the argument that makes it the daemon
    - hidden from help: run by hand, it fails (`no socket from launchd`): only launchd hands it the socket
- `daemon start` doesn't wait for the daemon: it exits once launchd is asked (`daemon started`); any other command would have started it anyway
- tested: first connection starts the daemon (parent launchd), idle exit (exit code 0), the next connection makes launchd start a new daemon process; a sandbox works through it

### Running sandboxes

- which sandboxes are running: kept in the daemon's memory, followed, not polled (`daemon/daemon_process.rs:RunningSandboxes`)
    - added: when the daemon prepares a start (`daemon/daemon_process.rs:handle_request`)
    - removed: when `start.sh` reports the agent's exit (see [Agent exits](#agent-exits-agent_exitsrs)), or when the daemon stops it (`daemon/host_listeners/agent_exits.rs:serve`, `daemon/daemon_process.rs:forget`)
    - why not `container ls` on a timer: `container` has no events or `wait`; being told is exact and costs nothing while idle
    - why not the CLI session for attached runs: a closed terminal kills the CLI, not the container; `start.sh` knows when the agent really ends
    - read from `container ls` once, at daemon start: sandboxes already running keep the new daemon up (`daemon/daemon_process.rs:run`)
- a run that ends without reporting (`container kill`, a crash): still counted as running, so the daemon stays up; `daemon stop` ends it

### When the daemon exits

- unlike sbx: exits 2s after it's idle (`IDLE_EXIT`)
- idle = no open connection and no sandbox running (see [Running sandboxes](#running-sandboxes)); decided in its accept loop (`daemon/daemon_process.rs:run`)
    - the 2s: a relaunch reuses the daemon; a daemon that never gets a request ends
- stays up while any sandbox is running, attached or detached
    - reason: a detached sandbox still needs the proxy with no CLI connected
- tested
    - up while a detached run works, exits on its own after its agent's exit is reported; the same for an attached run stopped with `stop`
    - CLI 1 starts daemon, CLI 2 joins, CLI 1 exits → daemon stays for CLI 2 (self-started daemon; not rerun under launchd)
    - relaunch 0.5s after the last session → same daemon reused
    - reopen right around the idle exit (1.9s – 2.2s, 7 times) → 7/7 ok (self-started daemon; not rerun under launchd)
    - two CLIs start at once, no daemon → both ok, one daemon (self-started daemon; not rerun under launchd)
    - idle 2s after the last session → daemon exits

### Start and crash recovery

- a sandbox whose container is gone stays in the registry: its next `run` creates the container again (see [Preparing a run](#preparing-a-run))
- every sandbox gets this daemon's CA (`sandboxes/<name>/ca.pem`); its proxy route when it's run (`sandbox/setup.rs:refresh_ca_and_helpers`)
    - sandboxes already running (detached, from a daemon that exited): counted as running and their ports relayed, but no proxy route (`daemon/daemon_process.rs:run`)
    - a sandbox still running from a dead daemon read the old CA at start → relaunch it
- no Keychain reads at start: a denied read must not stop the daemon (tested: it did) (`daemon/daemon_process.rs:run`)
- a container started directly with `container start` has no proxy route: run sandboxes through the CLI
- update: a rebuilt binary at the same path is used from the next daemon start; a running daemon keeps its code until idle

### Egress proxy (`src/egress/`)

- `0.0.0.0:3128`, only accepts registered sandbox subnets (`egress/proxy.rs:Egress::start`)
    - reason for `0.0.0.0`: the gateway IP only exists while a container is attached (tested: doesn't exist before)
- per connection: source IP → sandbox (by subnet) → its auths (`egress/proxy.rs:serve`, `egress/proxy.rs:ProxyState::route_for`)
    - unknown source: dropped
- per CONNECT / plain request: the sandbox's [network policy](#network-policy); refused → `403` (`egress/proxy.rs:handle_proxy_request`, `egress/proxy.rs:may_connect`)
- CONNECT `host:443` + `host` in an auth's `intercepted_hosts` → terminate TLS, run that auth's hooks (`egress/proxy.rs:intercept`, `egress/proxy.rs:forward_intercepted`)
- other CONNECT → tunnel untouched (`egress/proxy.rs:tunnel`)
- plain `http://` → forwarded untouched (credentials only travel over TLS) (`egress/proxy.rs:forward_plain`)
- one CA per daemon run, private key never leaves memory (`egress/ca.rs:Ca::new`)
    - `sandboxes/<name>/ca.pem` is rewritten; the agent reads it at each `start` (`NODE_EXTRA_CA_CERTS`) (`sandbox/setup.rs:write_ca_and_helpers`)
    - an agent still running when the daemon restarts keeps the old CA → relaunch the agent
- TLS: `aws-lc-rs` (rustls deprecates `ring`: no post-quantum key exchange) (`egress/proxy.rs:upstream_tls_connector`)
    - cost: ~1.5 MB, C compiler at build time
- streaming bodies pass through; a hook reads a body only where it must (token endpoint)

#### Credential isolation

```rust
/// A service whose credential the proxy injects. Holds its own credential in memory.
trait ServiceAuth {
    fn service(&self) -> &'static str;          // e.g. "anthropic"; Keychain key
    fn intercepted_hosts(&self) -> &'static [&'static str];   // decided at CONNECT; always reachable
    fn credential(&self) -> Option<Credential>;
    fn set_credential(&self, cred: Credential);
    async fn on_request(&self, req: Request<Body>) -> Result<Request<Body>>;          // placeholder → real
    async fn on_response(&self, uri: &Uri, res: Response<Body>)
        -> Result<(Response<Body>, Option<Credential>)>;                          // real → placeholder
}

/// An agent is its own service's auth, plus how it starts in the container.
trait AgentProvider: ServiceAuth {
    fn image(&self) -> &'static str;
    fn new_session_id(&self) -> String;  // in the agent's format; marks this run as starting a new session
    fn startup_script(&self, mode: &StartMode, session_id: &str) -> String;  // placeholder for its credential, then exec the agent in `mode`, in `session_id` (new or resumed)
}

enum Credential {
    ApiKey(Secret),
    OAuth { access_token: Secret, refresh_token: Secret, expires_at: SystemTime, scopes: Vec<String> },
}
```

- `async` here for reading; in code: boxed futures, so both traits work as `&dyn`
- `agent::get(agent, api_key)`: a new provider per launch (each holds its own credential) (`agent/mod.rs:get`)
- `Claude` implements both; a service like GitHub would implement only `ServiceAuth`
- why a trait, not a config table: provider differences stay in their own code
- why `intercepted_hosts`: once passed through, the proxy never sees a request
    - a list, not a check: a network policy listing one of them (`*.anthropic.com` too) is refused
- credentials: held in memory by each auth
    - Keychain only between launches
        - service `container-sandbox`, account `<sandbox name>/<service>` (`egress/keychain.rs:account`)
        - read once when a sandbox is added (if the auth has no credential) (`egress/proxy.rs:Egress::add`, `egress/keychain.rs:load`)
        - written when a login or refresh issues new tokens (`egress/proxy.rs:forward_intercepted`, `egress/keychain.rs:save`)
        - `rm` deletes them (`egress/proxy.rs:Egress::delete_credential`, `egress/keychain.rs:delete`)
    - one entry per sandbox + service: sandboxes never share a refresh token
    - `api_key: Some` → key mode, key in memory only, never in Keychain
    - `api_key: None` → OAuth; none stored yet → `/login` in the container, captured by the proxy

`Claude` (`src/agent/claude.rs`: the agent and its `ServiceAuth`; `egress` stays generic). The hooks: `agent/claude.rs:on_request`, `agent/claude.rs:on_response`, `agent/claude.rs:Claude::startup_script` (its OAuth file: `agent/claude.rs:credentials_file`):

| hook | host / path | credential | action |
|---|---|---|---|
| `intercepted_hosts` | `api.anthropic.com`, `mcp-proxy.anthropic.com`, `platform.claude.com` | — | — |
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

##### API key vs OAuth

- same experience as running `claude` on the host
- resolved from the CLI's environment on each `run` (`sandbox/sandbox_process.rs:run`)
    - `ANTHROPIC_API_KEY` set → real key to the daemon (memory only, never Keychain); container gets `ANTHROPIC_API_KEY=<placeholder>`
    - not set → OAuth from Keychain, or `/login`
    - exported by `start.sh`, written fresh for each run (`sandbox/setup.rs:prepare`, `agent/claude.rs:Claude::startup_script`)
- interactive, not `-p`: Claude asks once whether to use the detected key
    - approve → key mode; proxy swaps the placeholder `x-api-key` for the real key
    - decline → OAuth: `/login` → token endpoint → `on_response` issues `OAuth` → the auth switches from `ApiKey` to `OAuth`
    - the choice is remembered in the container's `~/.claude.json` → asked once per sandbox
- `Credential` is one-or-the-other: a decline replaces `ApiKey` with the issued `OAuth`
- an OAuth login kept in Keychain isn't used while the shell has a key; declining asks for `/login` again
    - same as the host: `/login` always opens the browser, even with an active credential
- Claude's own order, for reference: `ANTHROPIC_AUTH_TOKEN` > `ANTHROPIC_API_KEY` > `apiKeyHelper` > … > `/login` OAuth
- not `settings.json` `apiKeyHelper`: it skips the approval prompt and outranks OAuth, so it's not the host experience

#### Network policy

- `run -n` / `--network POLICY`: which hosts a sandbox may reach (`egress/network_policy.rs:NetworkPolicy::from_str`)
    - `ACTION:all`, or `ACTION:HOSTS:else-ACTION`: the first action for the listed hosts (comma-separated), the `else` one for the others
    - `ACTION`: `allow`, `deny`, `ask`
    - `all` is the only reserved word; it takes no `else`
    - default `allow:all`
        - why not deny-all, like other sandboxes: the sandbox holds no credential (placeholders only), so an injected agent can't steal one; what can leave is the workspace (and volumes, copied files)
        - an allowlist doesn't stop that: the hosts it always ends up allowing (`github.com`, `npmjs.org`) carry data out too; and it costs a policy edit per install, clone, lookup
        - the policy is printed before every start; a workspace with secrets: `ask:all` or an allowlist
    - e.g. `allow:google.com,github.com:else-deny`, `deny:evil.com:else-allow`, `ask:all`
- why one value, not `--allow-host` / `--deny-host` / a default: an allow list only means something with `deny` / `ask` for the rest, a deny list with `allow`; separate options allow combinations that mean nothing
- refused: the same action twice (`allow:x:else-allow`), `all` in a list or with `else`
- a host matches exactly; `*.example.com` its subdomains only (not `example.com`): Claude Code's sandbox `allowedDomains` and Docker's sandbox host lists work the same (`egress/network_policy.rs:host_matches`)
    - case-insensitive, a trailing `.` ignored
- the agent's credential hosts (`intercepted_hosts`) are always allowed: the agent can't work without them (`egress/proxy.rs:may_connect`)
    - a `deny` or `ask` list naming one is refused (`api.anthropic.com is the agent's credential host: …`) (`egress/network_policy.rs:NetworkPolicy::ensure_lists_none_of`)
- `ask`: an Allow / Deny dialog on the Mac, for that one connection (`daemon/host_listeners/mod.rs:ask_to_connect`)
    - HTTPS: one dialog per CONNECT (a connection), not per request: the requests in it are encrypted
    - one dialog at a time: many connections queue, not stack (`daemon/host_listeners/mod.rs:CONNECT_DIALOG_LOCK`)
    - unanswered for 60 s: denied (like a file request) (`daemon/host_listeners/mod.rs:ask_allow_or_deny`)
    - the same in a detached sandbox: the dialog is on the Mac
- like ports: fixed when `run` creates the sandbox (a later `run` with another: a warning), changed by `update -n`, read when a run starts (its proxy route) (`daemon/daemon_process.rs:handle_request`)
- tested: `allow:example.com:else-deny` → `example.com` 200, `github.com` HTTPS refused at CONNECT, HTTP 403, `api.anthropic.com` intercepted; `deny:api.anthropic.com:else-allow` refused at create; `update` refused while running, `--force` changed it; `ask:example.com:else-allow` → a dialog, Allow → 200

### Host listeners (`src/daemon/host_listeners/`)

- what a sandbox asks of the Mac, outside the agent's internet traffic (that goes through the egress proxy)
    - the container reaches only the Mac (`--internal`): every service the sandbox gets from the Mac is one of these listeners

| listener | port | the sandbox asks | container side |
|---|---|---|---|
| open-url | 3129 | open a URL in the Mac's browser; a login's callback forwarded back | `xdg-open`, `BROWSER` |
| clipboard | 3130 | the Mac clipboard's image; copy text to it | `xclip`, `wl-paste`, `wl-copy`; `clipboard-bridge` |
| file requests | 3131 | files from the Mac a prompt names, after a dialog | `file-request-hook` (prompt hook) |
| agent exits | 3132 | report the agent's exit code | `start.sh` |

- the daemon starts them all, each on its own thread (`daemon/host_listeners/mod.rs:start`)
- each on `0.0.0.0:<port>`: the gateway IP only exists while a container is attached (like the proxy)
- who's asking: the connection's source IP → its sandbox, by subnet, from the proxy's routes (`egress/proxy.rs:Egress::sandbox_of`)
    - unknown source: dropped; so only sandboxes the daemon runs are answered, each knowing which sandbox asked
- the container reaches them at its gateway (`http://<gateway>:<port>`), not through the proxy
- each feature owns its whole path: its listener and port, and its container side, given to `sandbox::setup` as `HostServices` (`sandbox/setup.rs:HostServices`, implemented by `daemon/host_listeners/mod.rs:HostListeners`)
    - `write_helpers`: its helpers in `sandboxes/<name>/bin/` (first on the agent's `PATH`)
    - `container_env`: its environment, set at `container create` (open-url's `BROWSER`)
    - `start_script_lines`: its `start.sh` lines, run before the agent at every start (the clipboard bridge, the file-request hook, the exit report)
    - `run_agent_lines`: the end of `start.sh`, running the agent and reporting its exit (agent exits)
    - why: adding a feature touches one file, and `sandbox` doesn't depend on the daemon
- `http.rs`: the minimal HTTP they all speak; a request refused past its size limit or 5 s (`daemon/host_listeners/http.rs:read_request`)
- their dialogs on the Mac (`osascript`): the file request's (`daemon/host_listeners/file_requests.rs:ask_to_copy`), and the [network policy](#network-policy)'s `ask` for the proxy (`daemon/host_listeners/mod.rs:ask_to_connect`)
    - unanswered for 60 s: closed, as Deny (`daemon/host_listeners/mod.rs:run_applescript_dialog`)

#### Open URL (`open_url.rs`)

- rules from sbx's `open-url@1` spec
- container side
    - `xdg-open` on `PATH` + `BROWSER` → same helper (`sandboxes/<name>/bin/xdg-open`) (`daemon/host_listeners/open_url.rs:write_helpers`, `daemon/host_listeners/open_url.rs:container_env`)
    - exactly one URL argument
    - POSTs to `http://<gateway>:3129` (bypasses the proxy), exit 0 only if accepted
    - fails → prints the URL, exit 1
- daemon side: `0.0.0.0:3129` (`daemon/host_listeners/open_url.rs:serve`)
    - only absolute `http` / `https` with a host
    - rejects: other schemes, file paths, credentials in the URL, whitespace, control characters, backslashes (`daemon/host_listeners/open_url.rs:validate_url`)
    - fixed opener: `/usr/bin/open <url>`, one argument, can't be an option (starts with `http`) (`daemon/host_listeners/open_url.rs:open_in_browser`)
    - bounded: 8 KiB, 5s, one request at a time, at most one launch per second
    - URLs never logged (can hold login codes)
    - reason for the restriction: `open` also runs apps and files → a container could get a script executed on the Mac
- login callback: `redirect_uri=http://localhost:<port>/…` (or `127.0.0.1`) is forwarded into the sandbox (`daemon/host_listeners/open_url.rs:localhost_callback_port`, `daemon/host_listeners/open_url.rs:forward_callback`)
    - reason: the browser on the Mac redirects to the Mac's localhost; the agent's callback server is in the container
    - the agent listens on the container's loopback only (Claude: `127.0.0.1:<port>`) → not reachable by container IP
    - daemon listens on the Mac's `127.0.0.1:<port>` before opening the browser
    - each connection: `container exec -i <id> bash` + `/dev/tcp/127.0.0.1/<port>` into the container's loopback (`daemon/host_listeners/open_url.rs:bridge_into_sandbox`)
        - `exec 4<&0` first: bash gives a background command `/dev/null` as stdin
    - forwarded for 5 min (login window), then closed
    - needs `bash` in the image
    - sbx doesn't do this (its spec: callbacks not forwarded); no paste-code needed here
    - tested: Mac `127.0.0.1:8765` → server on the container's loopback, through the daemon

#### Clipboard (`clipboard.rs`)

- text paste needs nothing: the terminal types it into the session
- what doesn't cross by itself: a program reading or writing the clipboard directly
    - pasting a screenshot into Claude: on Linux, Ctrl+V runs `xclip` / `wl-paste` (`TARGETS`, `--list-types`, then the image); neither is in the image
    - Cmd+V with an image: the terminal has no text to paste, so nothing; on the Mac, Claude then reads the image via `osascript` — the Linux build doesn't
    - copying out from the sandbox
- container: `xclip`, `wl-paste`, `wl-copy` in `bin/` (on `PATH`), one helper answered by the daemon, at the same endpoints as `clipboard-bridge` (`CLIPBOARD_BRIDGE_PROXY_URL`, `CLIPBOARD_BRIDGE_WRITE_PROXY_URL`) (`daemon/host_listeners/clipboard.rs:write_helpers`)
    - list types → `image/png` if the Mac clipboard has an image; read `image/png` → the PNG; write → the Mac clipboard
    - text reads not served: text pastes through the terminal
    - tested: on Claude's `PATH`; with no image on the clipboard, they answer as the real tools do (no types, exit 1)
- container, also: Docker's `clipboard-bridge` (github.com/docker/clipboardbridge, MIT; shipped in `sbx/claude`), for agents that read the clipboard natively over Wayland (`arboard`)
    - listens on the sandbox's Wayland socket (`wlr-data-control`), answers the agent's paste, fetches the image from the host
    - `start.sh` sets `WAYLAND_DISPLAY=wayland-0`, `XDG_RUNTIME_DIR=/tmp/xdg-runtime` (for the bridge and the agent), points the bridge at the daemon, starts it if the image has it (`daemon/host_listeners/clipboard.rs:start_script_lines`)
- daemon: `0.0.0.0:3130` (`daemon/host_listeners/clipboard.rs:serve`)
    - `POST /_sbx/clipboard` `{"type":"image/png"}` → the Mac clipboard's PNG (`osascript`: `the clipboard as «class PNGf»`); empty = no image (`daemon/host_listeners/clipboard.rs:clipboard_png`)
    - `POST /_sbx/clipboard-write` `{"text":…}`, or the text as `text/plain` (from the helpers) → `pbcopy` (`daemon/host_listeners/clipboard.rs:set_clipboard_text`)
    - same endpoints as sbx's proxy, so the bridge works unchanged
    - contents never logged
- Claude's own `/copy` uses OSC 52 (the terminal sets the clipboard): works without the bridge in terminals that support it (iTerm2, Ghostty, kitty, WezTerm)
- attention: a sandbox can read the clipboard's image whenever it asks, not only on Ctrl+V (same as sbx)
- tested: bridge runs, socket created, the agent sees it, image read answers (empty: no image on the clipboard)
- dragged files: see [File requests](#file-requests-file_requestsrs)

#### File requests (`file_requests.rs`)

- a file dragged into the terminal only types its path; outside the workspace that path doesn't exist in the container
- Claude reads a dropped path itself (no tool to stand in for, unlike `xclip`)
- a `UserPromptSubmit` hook, attached runs only (detached runs have no prompts to drop into)
    - registered inline: `claude --settings '{"hooks":{"UserPromptSubmit":…}}'`, on top of the user's settings (theirs are a read-only mirror) (`agent/claude.rs:Claude::startup_script`)
    - `bin/file-request-hook`: sends the hook event (`{"prompt": …}`) to the daemon unchanged, unpacks the response at `/` (`sudo tar -x`); always exits 0, never blocks a prompt (`daemon/host_listeners/file_requests.rs:write_helpers`)
- daemon: `0.0.0.0:3131`, one request at a time (`daemon/host_listeners/file_requests.rs:serve`, `daemon/host_listeners/file_requests.rs:handle_file_request`)
    - absolute paths in the prompt, as terminals type dropped files (`/a/b`, `/a/my\ file`, `'/a/b c'`, `"/a/b c"`); with trailing prose punctuation, whichever spelling exists (`daemon/host_listeners/file_requests.rs:absolute_paths_in`, `daemon/host_listeners/file_requests.rs:mac_paths_in`)
    - kept: paths that exist on the Mac, outside the workspace
        - a file dropped from inside a `-v` mount at the same path exists in the container: no dialog (paths compared as real paths: `/tmp` is `/private/tmp`)
        - a mount at another target: a file dropped from it is copied, after a dialog, as from anywhere else
    - asks on the Mac every time: a dialog listing them (`choose from list`), the user chooses which to copy, none chosen at first; Deny copies none (`daemon/host_listeners/file_requests.rs:ask_to_copy`)
        - one dialog per prompt with a choice per path, not a dialog per path: five paths would take up to 5 × 60 s, past the hook's 120 s
        - `choose from list` can't close itself: the daemon kills it after 60 s, none copied
        - the answer comes back one path per line (a path can contain `, `, AppleScript's list separator) and is matched against the paths offered: only those can be copied
        - no record of earlier answers: the user decides each time, the same way
        - a path the container has of its own that also exists on the Mac (`/etc/hosts`) asks too: Deny
    - the chosen ones → a tar archive of them, a folder whole, up to 512 MiB; unpacked at the same paths in the container (`daemon/host_listeners/file_requests.rs:size_of`, `daemon/host_listeners/file_requests.rs:send_archive`)
        - mentioned again later: asked again, and the Mac's version of now replaces the earlier copy
        - a copy: the container sees only what's mounted, and mounts are fixed at creation
- security: anything in the container can call it, not only the hook; the dialog is the defence
    - an injected agent asking for `~/.ssh/…` shows a dialog the user didn't expect → Deny
    - no denylist: there's no user configuration to edit one yet
- tested: hook registered in Claude; a prompt naming only container paths → no dialog; the same path again after a copy → no dialog; a path with a space, typed escaped → dialog → Allow → the container reads the Mac's content at the same path; Deny → nothing copied, the prompt still goes through (hook exit 0)
- tested (choice per path): two files offered, one of them `b, c.txt` → only the one chosen came back, its name intact; unanswered → closed after 60 s, nothing copied
- not tested: a real dropped file in a logged-in session

#### Agent exits (`agent_exits.rs`)

- daemon: `0.0.0.0:3132`; `start.sh` reports the agent's exit code (`daemon/host_listeners/agent_exits.rs:serve`, `daemon/host_listeners/agent_exits.rs:run_agent_lines`)
- the daemon then no longer counts the sandbox as running (see [Running sandboxes](#running-sandboxes))
- `--notify`: the notification is sent on this report, see [Detached run](#detached-run)
- `--rm`: the sandbox is removed upon receiving this report on the exit code, see [`run`](#run)

### Settings sync

- the read-only mirror and the settings symlinks, every second: see [Config home and global settings](#config-home-and-global-settings) (`daemon/daemon_process.rs:run`, `sandbox/setup.rs:sync_all_settings`)

### Preparing a run

- before each `run`, the container is fetched directly (`container inspect <container id>`): (`sandbox/setup.rs:prepare`, `sandbox/setup.rs:ensure_container`, `sandbox/container.rs:container_image`)
    - no such container (`container rm` by hand) → created again from the registry; the session resumes (it lives on the Mac)
        - lost: the container's own filesystem (things installed in it, files outside the workspace)
        - `ls` meanwhile: `stopped`
        - tested: `container rm` by hand → `ls` shows it stopped; next `run` recreates the container, resumes the session
    - a container with the agent's image (`AgentProvider::image()` vs `configuration.image.reference`) → the sandbox's; started
    - a container with another image → something else took the id: a new container id (uuid), recorded; the other container is left alone (tested)
    - recreating fails → the sandbox stays as it was, recorded; only a half-created container is removed
    - network gone → created again (`sandbox/setup.rs:ensure_network`)
- a new sandbox whose creation fails: everything undone, nothing recorded (`sandbox/setup.rs:create`)
- container stopped outside the CLI → status `stopped`; `run` starts it
    - network gone, container still there: can't happen
        - `container network delete` refuses while any container refers to it, stopped or running (tested)
        - so `rm` deletes the container first, then the network
- the daemon rewrites `sandboxes/<name>/start.sh` and `agent.sh`, then the CLI runs `container start -a -i <id>` (see [Container](#container)) (`sandbox/setup.rs:prepare`, `sandbox/container.rs:start_attached`)

## Storage

### Application Support (`~/Library/Application Support/container-sandbox/`)

- `daemon.sock`, `daemon.log` (`paths.rs:daemon_socket`, `paths.rs:daemon_log`)
- `registry/<name>.json`, `locks/<name>.lock`: see [Registry](#registry)
- `sandboxes/<name>/`: mounted into that sandbox's container at `/mnt/container-sandbox` (`ca.pem`, `bin/`, `start.sh`, `agent.sh`) (`paths.rs:sandbox_dir`)
    - one per sandbox: a sandbox can't read another's `start.sh` (its task)
- `sandbox-settings/<name>/<agent>/`: the sandbox's own config folder (`paths.rs:sandbox_settings_dir`)
- `read-only-mirror/<name>/`: the user's settings, copied (`paths.rs:read_only_mirror_dir`)
- `mount-sources/<name>/`: the mount source symlinks, to the read-write settings folders (`paths.rs:mount_sources_dir`)
- all of a sandbox's removed by `rm` / `prune` (`sandbox/sandbox_process.rs:remove_sandbox`)

### Keychain

- real credentials, per sandbox (`<name>/<service>`): see [Credential isolation](#credential-isolation)

### Config home and global settings

- the agent's host config dir a sandbox uses (Claude: `CLAUDE_CONFIG_DIR` if set (Claude honours it), else `~/.claude` from `home_dir()`) (`agent/claude.rs:Claude::config_home`)
- `AgentProvider::setting_mounts(config_home, workspace)` → `Mount { host, in_config_dir, sharing }` (`agent/mod.rs:AgentProvider::setting_mounts`, `agent/claude.rs:Claude::setting_mounts`)
    - `in_config_dir`: relative to the agent's config dir in the container (`settings.json`, `projects/<encoded workspace>`)
    - `sharing`: `ReadOnly` (one settings symlink for the whole file or folder), `ReadOnlyEntries` (a settings symlink per entry; the sandbox can add its own), `ReadWrite`
    - called by the CLI on every `run`: the current command's environment decides, like `api_key`
- Claude's container dir: resolved inside the container, as Claude resolves it: `AgentProvider::config_dir_in_container()` → `${CLAUDE_CONFIG_DIR:-$HOME/.claude}`, evaluated by `start.sh` (`agent/claude.rs:Claude::config_dir_in_container`)
    - reason: a mount target is fixed on the host at `container create`, before the container's environment exists; so `start.sh` makes the config dir a symlink to the sandbox's own config folder, mounted at a fixed path of ours
    - nothing hardcodes the image's `HOME`
    - `CLAUDE_CONFIG_DIR` not exported: with it set, Claude looks for its main config at `$CLAUDE_CONFIG_DIR/.claude.json`, not the image's `~/.claude.json`
        - the image ships `~/.claude.json` (`autoUpdates`, `installMethod`, …) and a backup of it in `~/.claude/backups/`
        - exported, a new sandbox's first start warned `Claude configuration file not found … A backup file exists`, and the image's settings were ignored
        - tested: no warning, no `CLAUDE_CONFIG_DIR` in Claude's environment, the image's `~/.claude.json` in use
- the sandbox's own config folder: `sandbox-settings/<name>/<agent>/` (the agent's name: `claude`), mounted read-write at `/mnt/container-sandbox-config`
    - the config dir symlink: the agent's config dir in the container → it (made by `start.sh`); the image's own folder, there at the first start, is moved in without overwriting, then replaced by the symlink (`sandbox/setup.rs:config_dir_link_lines`)
        - tested: no configuration warning; the image's `~/.claude.json` still used
    - the sandbox's own files: whatever the agent writes there (sessions, plans, its own skills, …), on the Mac, surviving container recreation
    - the user can add to one sandbox's settings from the Mac (e.g. a skill), without starting it
    - the settings symlinks: in it, one per shared setting, pointing at that setting's mount in the container; made by the daemon at every `run` and every second: live in a running sandbox, the folder being a mount (`sandbox/setup.rs:link_settings`, `sandbox/setup.rs:link_entries`)
        - they point at container paths (`/mnt/container-sandbox-settings/…`), so they resolve only in the container
        - never replaces a file, folder or symlink of the sandbox's own: the sandbox's own wins (`sandbox/setup.rs:place_link`)
        - made before the agent first starts: it creates `plugins/` and `projects/` if missing, and its own folder would win over the settings symlink
    - tested: Mac's `CLAUDE.md` and skill readable, not writable (`Read-only file system`); the sandbox's own skill written, on the Mac in its folder, the Mac's `~/.claude/skills` untouched; a skill added on the Mac appears live in the running sandbox
- Claude
    - read-only, one settings symlink each: `CLAUDE.md`, `settings.json`, `plugins/` (its entries refer to each other: `installed_plugins.json`)
    - read-only, a settings symlink per entry: `rules/`, `agents/`, `commands/`, `skills/`, `output-styles/`
        - the folder itself is the sandbox's: it can add its own entries beside the Mac's; they stay in the sandbox, never reach the Mac
        - a name clash: the sandbox's own wins
        - an entry deleted on the Mac: its settings symlink is removed
        - reason: the host's Claude loads them too, outside the sandbox; writable, a prompt-injected agent could write into them
            - plugins and skills can carry hooks: shell commands → code run on the Mac, unsandboxed
            - `CLAUDE.md`, rules, agents, commands, skills, output styles: instructions → steering the host's Claude
        - so: installing, updating or removing a plugin from inside the sandbox fails; do it on the Mac, the sandbox picks it up within a second
        - `plugins/`: found under Claude's config dir in the container, not at the host paths `installed_plugins.json` records (tested: `claude plugin list` and `plugin details` without them)
        - `plugins/` attention: hooks / MCP servers running macOS binaries don't run in the container; plugins saving their own data (`plugins/data/`) can't
    - read-write: `projects/<encoded workspace>/` → sessions (and auto-memory) shared with the host
        - same folder name on both sides: the workspace has the same path
        - a session started in the sandbox resumes on the host, and the other way round (tested: the sandbox's session file appears on the host)
        - encoding: every UTF-16 unit that isn't an ASCII letter / digit → `-` (tested: `/tmp/a.b_c d` → `-tmp-a-b-c-d`) (`agent/claude.rs:project_dir_name`)
        - attention: two Claudes writing the same session at the same time can corrupt it — any two (two terminals on the host too), not specific to the sandbox
    - not shared: `~/.claude.json` (account, MCP env secrets), `history.jsonl`, `ide/`, `shell-snapshots/`, `todos/`
        - `history.jsonl` (top of `~/.claude`): the prompt history of every project; this project's conversations are already in its session files, which are shared
    - `settings.json` attention: `env` secrets, `apiKeyHelper` (outranks OAuth), hooks / `statusLine` pointing at macOS paths
- read-only settings: mirrored, not mounted one by one
    - reason: a single-file mount breaks on a rename-save (editor writes a temp file, renames it over the original; tested: the container then sees `No such file or directory`); a folder mount follows every save (tested)
    - the daemon copies them into `read-only-mirror/<name>/` (path in the config dir under it), mounted read-only at `/mnt/container-sandbox-settings` (`sandbox/setup.rs:mirror_read_only_settings`, `sandbox/mirror.rs:sync`)
    - settings symlinks to them (above): `CLAUDE.md` → `/mnt/container-sandbox-settings/CLAUDE.md`
        - made even if missing on the host yet: it appears once the host has it
    - checked every second, under each sandbox's lock, skipping one removed meanwhile (otherwise the sync recreated a removed sandbox's folders); add, update, delete; written aside then renamed in (never half-written); symlinks in the user's settings followed (depth ≤ 16 against loops) (`sandbox/setup.rs:sync_settings_locked`, `sandbox/mirror.rs:sync_at`)
    - follows the sandbox's config home (below)
    - tested live in a running sandbox: rename-save shows up, `agents/` added after creation shows up, writes from the sandbox refused, next run with another config switches
- read-write settings (the project folder): mounted through a mount source symlink, repointed before each start (`sandbox/setup.rs:repoint_mount_sources`)
    - folders only: created on the host if missing (a mount source must exist); an existing non-folder → `run` fails (`read-write setting <path> must be a folder`)
        - reason: a single-file mount breaks on a rename-save, and a missing path doesn't say whether to create a file or a folder
    - `-v mount-sources/<name>/projects/<encoded workspace>:/mnt/container-sandbox-read-write-settings/projects/<encoded workspace>`; the mount source → `<config home>/projects/<encoded workspace>`
    - a settings symlink like the read-only ones: `projects/<encoded workspace>` → the mount
    - tested: Claude writes its session through the mount source symlink; it appears on the host
    - why a mount source symlink: every container mount is fixed at `container create` (`container start` takes no options), but the mount source path is resolved at every start (tested: repointed → the same container sees and writes the new target)
    - why not a mirror like the read-only settings: the sandbox writes sessions too; a mirror is one-way
    - so the project folder and the read-only settings follow the same config home: consistent
- different config homes have separate sessions, sandbox or not (e.g. Xcode's bundled Claude vs Homebrew's)
- tested: global settings: read-only mirror live (rename-save, added folder, writes refused, follows the latest run), project folder read-write; sandbox session appears on the host

#### Config home changes

- kept in the registry (`config_home`), not the mount list: the mounts are derived from it, the agent and the workspace
- resolved by the CLI on every `run` (new) and compared with the registry's (old) (`sandbox/sandbox_process.rs:choose_config_home`)

| old vs new | old exists | new exists | action |
|---|---|---|---|
| same | yes | — | use it |
| same | no | — | error, quit |
| different | no | yes | use new, warn: the old sessions can't be resumed |
| different | yes | yes | ask; warn that choosing new: the sandbox no longer sees its sessions |
| different | yes | no | use old, warn |

- asked by the CLI before the container starts, attached or `--detach` alike
- no terminal (stdin not a TTY) when it would ask → error
- switching to new drops the sandbox's last session id: that session lives under the old home
- neither old nor new exists → error (not in the table above)
- `AgentProvider::config_home()` (CLI, this shell's environment) + `setting_mounts(config_home, workspace)` (daemon, derived)
- sandboxes made before `config_home` was kept: the next run adopts this shell's home; their container keeps the project mount it was created with (no mount source symlink)
- tested: create with A; B from no terminal → refused; B from a terminal, `y` → mount source symlink, mirror and new sessions follow B; nonexistent new → warning, keeps old

### Workspace

- the directory `run` is launched from is mounted into the container at the same path, like sbx (`sandbox/setup.rs:create_container`, `sandbox/setup.rs:folder_mount`)
    - and is the container's working directory: the agent starts there
    - parent directories are empty placeholders (tested: a sibling file on the Mac isn't visible)
- `--ro`: mounted read-only (tested: writes fail with `Read-only file system`)
- read-write: the agent writes as `agent`; on the Mac the files belong to the user (tested)
- fixed at create, like the agent: mounts can't change after `container create`
    - `run` from another directory is refused; a different `--ro`: a warning, the sandbox's own used (`update -a` changes it) (`sandbox/setup.rs:prepare`, `sandbox/sandbox_process.rs:warn_creation_settings_ignored`)
- `--mount type=virtiofs,source=<path>,target=<path>[,readonly]` + `-w <path>`
- tested: same-path mount, working directory, `--ro`, refused from another directory / other `--ro`

## Sandbox

### Why persist

- unfinished work lives in the sandbox
    - environment the agent built: dependencies, build outputs, databases, images built inside, services
    - (sbx: unmerged git worktree changes, removed only by `sbx rm`)
- which session to resume: the sandbox's last session id (`session_id`), so its next `run` continues it (`claude --resume`)
    - the conversation itself isn't kept by the sandbox: it's in the project folder shared with the host, which `rm` doesn't touch
- the sandbox's own config folder: what the agent wrote to its config dir (plans, its own skills, …), on the Mac until `rm`
- running without a terminal: detached runs; the sandbox needs its own lifetime, not the CLI's
- setup cost paid once: image unpack, first-run setup, installs
- same reasons sbx keeps sandboxes (`sbx ls`: `my-sandbox  claude  ● running …  8h`; `stop` without removing; `rm` / `prune`)
- a sandbox doesn't depend on its container: the container (and network, folders) belong to the sandbox, which only `rm` / `prune` remove

### Network

- one `--internal` network per sandbox: `container-sandbox-<name>`; created with the sandbox, deleted by `rm` (`sandbox/container.rs:network_name`, `sandbox/setup.rs:create`, `sandbox/sandbox_process.rs:remove_sandbox`)
    - `network create --internal` without `--subnet`: a free subnet picked (tested: `192.168.128.0/24`)
    - the proxy routes by the sandbox's subnet (`sandbox/setup.rs:network_subnet_and_gateway`)
- `--internal`: container reaches only the Mac
    - no internet, no DNS → all traffic must go through the proxy (enforced, not advisory)
    - tested: host gateway reachable; internet / DNS blocked
    - the sandbox network policy is enforced by egress, not the container's `--network` flag
- sandbox ↔ sandbox
    - different networks: blocked (tested: another network's gateway / container)
    - same network: reachable (tested)
- attention: the container reaches any Mac service bound to `0.0.0.0` via the LAN IP (tested). Bind those to `127.0.0.1`.
- `--cap-drop NET_RAW` (`sandbox/setup.rs:create_container`)
    - can't change its address anyway (no `NET_ADMIN`; tested: `sudo ip addr add` / `del` refused)
    - raw sockets could still send single packets with a fake source; dropping removes that
    - cost: `ping`, which can't reach anything on an internal network anyway

### Container

- one agent per sandbox, and it is the container's main process
    - the container runs the agent, not a shell
    - agent exits → container stops; its state stays for the next `run`
    - no keep-alive process needed
- created once: `container create -t -i --name <container id> --network container-sandbox-<name> --cap-drop NET_RAW -v sandboxes/<name>:/mnt/container-sandbox -e … --entrypoint sh <image> /mnt/container-sandbox/start.sh` (`sandbox/setup.rs:create_container`)
    - entrypoint, env, mounts, TTY are fixed at create; `container start` takes no options
    - env fixed at create stays valid: proxy / open-url point at the sandbox's own gateway (network persists with the sandbox); CA path never changes
- our own mounts are explicit (`--mount type=virtiofs`): all folders; only the user's go through `-v`
    - a source that is a symlink (the mount source symlinks) is re-resolved at each start (tested: repointed between two starts → the new folder)
    - `--mount` separates fields with commas: a path with a comma is refused; a user's `-v` path can't contain a colon
- each `run`: the daemon rewrites `sandboxes/<name>/start.sh` and `agent.sh`, then the CLI runs `container start -a -i <id>` (`sandbox/setup.rs:prepare`, `sandbox/container.rs:start_attached`)
    - `agent.sh` = the provider's startup script: placeholder with the current `expiresAt`, `ANTHROPIC_API_KEY` placeholder if the shell has a key, then `exec` the agent (`agent/claude.rs:Claude::startup_script`)
    - `start.sh` = the container's setup (helpers, the config dir symlink), then runs `agent.sh` as its child and reports the agent's exit code to the daemon (`daemon/host_listeners/agent_exits.rs:run_agent_lines`)
        - not `exec`: the exit must be reported; for any agent, attached or detached
        - stdin saved on fd 3 before backgrounding: a background command's stdin is otherwise `/dev/null` (tested: without it the agent had no terminal)
        - `container stop` signals `start.sh` (the main process): passed on to the agent (tested: stopped in 1s, exit code 143 reported)
        - Ctrl+C reaches the agent from the terminal; `start.sh` ignores it
    - reason: fresh credential state every run while the container keeps its filesystem
    - tested: TTY attaches (`/dev/pts/0`), container stops when the main process exits, the next `start` runs the rewritten file
    - untested: typed input at a real keyboard through `start -a -i`
- image update: an existing sandbox keeps its image until `rm`; a new sandbox gets the latest

### Volumes

- `run -v HOST[:TARGET][:ro]` / `-v NAME:TARGET[:ro]` (`--volume`): the user's mounts, like `container create -v` / `docker run -v` (`sandbox/mod.rs:Volume::from_str`)
    - a host file or folder, or a named volume (`container volume create`); `-v` infers which, like `container`'s (`--mount` would need a type, and refuses files)
    - the target defaults to the host path: the same path in the container, like the workspace
        - a file dropped from such a mount: see [File requests](#file-requests-file_requestsrs)
    - host paths made absolute by the CLI (`~`, `.` and `..` too): `container create` runs in the daemon, elsewhere (`sandbox/mod.rs:Volume::resolved`)
    - when the sandbox is created (see [`run`](#run)); given again when its container is recreated
    - refused targets: ours under `/mnt/container-sandbox…`, and the workspace (either inside the other) (`sandbox/setup.rs:ensure_target_is_free`)
    - a named volume's mount point is given to the agent's user by `start.sh` if it can't write there (a new volume's root belongs to root)
    - a mounted file stops following edits saved by renaming (see the settings mirror)
    - not offered: tmpfs (empty again at every stop)
    - tested: a relative folder at the same path (readable, writable, writes on the Mac), a named volume (writable), a file read-only; a refused target; a file from the same-path mount → no dialog

### Ports

- `run -p [HOST_IP:]HOST_PORT:CONTAINER_PORT`: a sandbox's published ports
    - the daemon relays them while the sandbox runs: it listens on the Mac and connects to the container's IP (`daemon/daemon_process.rs:start_port_relays`, `daemon/port_relays.rs:start`, `daemon/port_relays.rs:relay`)
        - the Mac reaches a container on its `--internal` network (tested), so no `container --publish`
        - the container's IP is looked up per connection: it can change between starts (`sandbox/container.rs:container_ipv4`)
        - host IP `0.0.0.0` unless given, Docker's default: reachable from the network
        - TCP only; stopping the sandbox ends them
    - a host port in use: the run fails before the container starts (`can't publish …: Address already in use`)
    - tested: a page served in the container reached from the Mac through the port; stop closed it; a taken port failed the run

### Detached run

- Claude's mode follows the container's: started attached (`-a -i`) → Claude runs as normal; started detached → Claude runs the task with `-p`
- `run … --detach <task>` → `start.sh` runs `claude -p --session-id <uuid> "<task>"` (or `--resume <id>`, see the resume rule); `container start` without `-a` (`agent/claude.rs:Claude::startup_script`)
    - session id: from the agent (`AgentProvider::new_session_id`: its own format), kept in the registry
    - why `-p`: Claude without `-p` and no one attached just waits for input; `-p` works the task and exits → container stops
    - tested: a task, container stops when done; daemon stays while it runs
- `run --detach <task> --notify`: a macOS notification when that task ends by itself (finished / failed with its exit code) (`daemon/host_listeners/agent_exits.rs:notify`)
    - only with `--detach`: attached, the user is at the terminal; `--notify` without `--detach` warns and is ignored
    - a stop the user asks for (`stop`, `rm`, `prune`, `daemon stop --force`, resume here) doesn't notify: the daemon forgets the sandbox (or turns the notification off) before it's stopped (`daemon/daemon_process.rs:forget`)
- attaching to a detached sandbox: stop, then resume
    - why: Apple `container` can't attach a terminal to a running container: it has no `attach`, and `container start -a -i` on a running one fails (tested: `Error: attach is currently unsupported on already running containers`)
    - so the only way to get a terminal on it: stop it, start it attached, and resume the detached run's session
    - `run <agent> --name <name>` on a running detached sandbox: asks before interrupting the task, then `container stop`, then `container start -a -i` with `start.sh` running `claude --resume <session-id>` (`sandbox/sandbox_process.rs:run`)
    - kept: the conversation (Claude writes it to `projects/<encoded workspace>/` as it goes: the project folder shared with the host)
    - lost: in-flight work (a running tool call, a half-applied edit), processes the agent started
    - finished detached sandbox (stopped): `run <agent> --name <name>` resumes the same session attached, no stop needed
    - tested: attach while detached task runs → asks; `n` leaves it; attach after the detached task → `claude --resume <session id>` attached

### Sessions

- resume rule: a run of an existing sandbox, attached or detached, resumes the sandbox's last session, whatever mode that ran in; a new sandbox starts fresh (`sandbox/setup.rs:prepare`)
    - every new session gets a known id from `AgentProvider::new_session_id` (Claude: a uuid, `--session-id <uuid>`); the registry keeps the last one (`agent/claude.rs:Claude::new_session_id`)
    - a detached run resuming: its task continues the last conversation (`claude -p --resume <id> -- "<task>"`)
    - last session not on the host (a task that failed before writing one; deleted) → a new session instead of a failing `--resume`
        - `AgentProvider::session_exists(config_home, workspace, id)`: Claude: `<config home>/projects/<encoded workspace>/<id>.jsonl` (`agent/claude.rs:Claude::session_exists`)
    - a session switched to inside the agent (`/resume`, `/clear`) isn't seen: the next run resumes the last one the sandbox started
    - why by id, not `--continue`: `--continue` takes the most recent session in the project folder, which is shared with the host, so it could pick the host's
    - chosen to match sbx's default behaviour
    - why: convenience — an attached run continues where the sandbox left off, without picking that session from `/resume`'s list (which also has the host's sessions for this project)
        - nothing is lost either way: sessions sit in the shared project folder, so `/resume` (in the sandbox or on the host) always reaches them
- per-agent argv by mode and session, like sbx's `agent-sessions@1` (`prompt: ["-p", "--", "{{.Prompt}}"]`, `resume: ["--resume", "{{.SessionID}}"]`)
    - `AgentProvider::startup_script(mode, session_id)`; mode: interactive / detached prompt; session: new if its id came from `new_session_id` (the agent keeps a flag), else resumed (`agent/claude.rs:Claude::startup_script`)
    - why resume isn't a mode: both modes can start or resume a session
    - each agent has its own (Codex: `codex resume`)



## Code Structure

- `main.rs`: parses arguments (`command.rs`), dispatches
- `sandbox/`: everything about a sandbox; independent of the daemon
    - `sandbox_process.rs`: `run`, `inspect`, `update`, `ls`, `stop`, `rm`, `prune`, as the CLI runs them
    - `setup.rs`: creating a sandbox, recreating its container, its settings and scripts for a run; the host's side in the container comes in as `HostServices`
    - `registry.rs`: `registry/<name>.json`, one per sandbox; `lock.rs`: one operation at a time per sandbox
    - `container.rs`: Apple's `container` CLI (states, inspect, network name, running it)
    - `mirror.rs`: read-only settings mirror
- `file_lock.rs`: the file lock the registry and sandbox locks use
- `daemon/`: the daemon; holds the egress proxy (with each sandbox's route) and which sandboxes run, passed as values to what uses them
    - `mod.rs`: `DaemonRequest` / `DaemonResponse`, re-exports
    - `daemon_process.rs`: the daemon process, both ends: start / stop / status, each command's connection (`connect_to_daemon`, `open_session`, `close_session`), and the process (`run`: connections, requests composed from `sandbox::setup`, the proxy and which sandboxes run, idle exit)
    - `launchd.rs`: everything launchd (plist, registration, `launchctl`, `launch_activate_socket`)
    - `port_relays.rs`: published ports
- `daemon/host_listeners/`: what sandboxes ask of the Mac; each feature owns its listener, its port and its container side (helpers in `bin/`, environment, `start.sh` lines)
    - `open_url.rs`: open-url and login callback forwarding
    - `clipboard.rs`: the Mac's clipboard
    - `file_requests.rs` (+ `file_request_hook.py`): files a prompt names
    - `agent_exits.rs`: the agent's exit, reported by `start.sh`
    - `http.rs`: the minimal HTTP they all speak
- `egress/`: the proxy, its CA, the network policy, `ServiceAuth`, the Keychain
- `agent/`: the agents a sandbox can run (`claude.rs`)
- `paths.rs`: the app's files; `shell.rs`: writing shell scripts
- visibility
    - `pub`: used by the binary (`main.rs`, `command.rs`), or in the signature of something `pub`
    - `pub(crate)`: used by other modules of the library, not the binary
    - `pub(super)`: used only by the parent module
    - nothing: everything else

## CLI

### `run`

- `run <agent> [--name <name>] [--detach <task> [--notify]] [--ro] [-n <policy>]`: create if missing, then start it attached, or detached with `--detach` (`sandbox/sandbox_process.rs:run`)
    - `<agent>`: `agent::get` name (`claude`, …), like `sbx run claude`
    - no `--name` → uuid
    - `--name` has no short form: `-n` is `--network`
    - agent is fixed at create, kept in the registry
    - existing sandbox: `<agent>` must match the registry, otherwise refused (`sandbox/setup.rs:prepare`)
    - reason: the container's image and its credential placeholders belong to that agent
- `--ro`: see [Workspace](#workspace); `-v`: [Volumes](#volumes); `-p`: [Ports](#ports); `-n`: [Network policy](#network-policy)
- `--ro`, `-p`, `-v`, `-n`: count only when `run` creates the sandbox, like `container create`'s options
    - stored in the registry; every later start (and a recreated container) uses them
    - a later `run` giving others: a warning per option, and the sandbox's own are used (`update` changes them) (`sandbox/sandbox_process.rs:warn_creation_settings_ignored`)
    - the agent and the workspace stay errors: they decide which sandbox it is, not how it's set up
    - `run` prints the sandbox's configuration before its container starts (workspace and access, ports, volumes, network); `ls` shows ports, volumes and network, to decide between reusing one and creating one (`sandbox/sandbox_process.rs:print_configuration`)
    - tested: created with a port and a volume; a later run with other `-p`, `-v`, `--ro` → three warnings, the stored ones used; a run with none → the stored ones
- `--detach`: see [Detached run](#detached-run); `--notify`: see [Detached run](#detached-run)
- `--rm`: remove the sandbox when this run's agent exits by itself (its task ends, or the user quits it); a `stop` asked for keeps it
    - in the registry for the whole run: `ls`, `stop`, `rm` see it; the mark (`remove_after_run`) is stored there too, so a restarted daemon still knows
    - removed by the daemon on the agent's exit report (after the `--notify` notification, if any), as `rm --force` does: attached or detached, even if the terminal was closed (`daemon/host_listeners/agent_exits.rs:serve`)
    - per run, like `--notify`: a later run without `--rm` clears it
    - tested: detached → in the registry while it ran, removed after; attached then `stop` → kept; attached, the agent ended inside → removed
- API key or OAuth: resolved from this shell's environment, see [API key vs OAuth](#api-key-vs-oauth)
- config home: resolved from this shell's environment, see [Config home](#config-home-and-global-settings)

### `inspect`

- `inspect <name>`: the sandbox's configuration, the same block `run` prints before starting it; no daemon (`sandbox/sandbox_process.rs:inspect`)

### `update`

- `update <name> [-a ro|rw] [-v …] [-p …] [-n <policy>] [-f]`: change those settings; each replaces the sandbox's own as a whole, what isn't given is kept (`sandbox/sandbox_process.rs:update`, `sandbox/setup.rs:update`)
    - `-a` / `--access ro|rw`: one option with a value, not `--ro` / `--rw`; `run` keeps `--ro` (read-write unless asked)
    - `-v none` / `-p none`: no volumes / ports; alone (with other values: refused); unambiguous, a volume or port mapping always has a `:` (`command.rs:replacement`)
    - the only way to change them: `run` keeps behaving the same (they count when it creates the sandbox)
    - the workspace's access and the volumes are built into the container: changing them rebuilds it now (a note says what's lost: what was installed in it, `~/.claude.json`)
        - a new container is created before the old one is removed: a failure leaves the sandbox as it was
    - ports, network policy: no rebuild; the next start reads them
    - a running sandbox: refused (stop it first, or `--force`, which stops it); not deferred to the next run: errors show where the user made the change, not on a later (maybe detached) run, and nothing is pending
    - through the daemon: rebuilding needs the host listeners' side of the container
    - tested: refused while running; `--force` with ports only → same container, its files kept; a refused volume target → unchanged; `--ro` + `-v` → rebuilt (new container, old removed, files gone), the next run read-only with the volume

### `ls`

- every sandbox, running or stopped: name (what `--name` sets), agent, status, session (resumed by its next `run`), created, access (`rw` / `ro`), ports, volumes, network, workspace (`sandbox/sandbox_process.rs:ls`)
- no daemon: reads the registry and `container ls` itself; doesn't start the daemon

### `stop`, `rm`, `prune`

- `stop <name>`: stop the container, keep it (`sandbox/sandbox_process.rs:stop`)
- `rm <name>…` / `rm --all`: remove container, network, Keychain entries, folders, registry entry (same as `sbx rm`) (`sandbox/sandbox_process.rs:rm`, `sandbox/sandbox_process.rs:remove_sandbox`)
    - one code path: `rm(names, force)`; `--all` only supplies every sandbox's name
    - keeps the images, like `container rm`: the next `run` doesn't download them again; `prune` deletes them
    - the container before its network: `container network delete` refuses while a container refers to it
- `prune`: `rm` of every sandbox that isn't running (a sandbox started meanwhile fails it, like `rm`), then the agents' images no container uses any more (`sandbox/sandbox_process.rs:prune`)
    - the images we ever use are known: each agent's (`AgentProvider::image`), so no need to collect them from the removed containers
    - "in use" checked first, by any container, ours or not: `container image rm` deletes an image a container still uses (tested: no refusal, the container keeps working, the image leaves the list) (`sandbox/container.rs:images_in_use`)
    - not `container image prune`: that deletes every unused image on the Mac
    - tested: `rm` kept the image; `prune` with a sandbox running kept it; `prune` after stopping that one deleted it
- the daemon isn't started for them
    - if it runs, `stop` / `rm` / `prune` first tell it to forget the sandbox (`DaemonRequest::Forget`: its proxy route and running entry, so a stop asked for doesn't notify) (`daemon/daemon_process.rs:forget_sandbox`)
    - not running, it holds nothing of a sandbox

### `daemon`

- `daemon start` / `stop` / `status` / `logs` / `run`, like `sbx daemon`
    - `start`: set up the job if needed, start now (`launchctl kickstart`); it still exits when idle (`daemon/daemon_process.rs:start_daemon`)
    - `stop`: stops the running sandboxes first, then the daemon (`launchctl kill SIGTERM`) (`daemon/daemon_process.rs:stop_daemon`)
        - why: they can't recover: the next daemon has a new CA (the agent read the old one at start), adds a sandbox's route only when it's run, and held their credentials (an API key only in memory)
        - their state is kept, the next `run` resumes the session
        - a running sandbox, attached or detached: nothing is stopped, with a warning (stopping would lose its work in progress); `stop --force` stops it
        - running: from `container ls`, nothing kept in the registry
    - `status`: running (pid) / stopped, socket, log (`main.rs:print_daemon_status`, `daemon/daemon_process.rs:daemon_status`)
    - `run`: the daemon process, what the launchd job runs; hidden from help: run by hand it fails (no socket from launchd)