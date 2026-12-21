# Itsuki's Development Memo

## Architecture Overview

![](./architecture.svg)


## Build & signing

- signed with an Apple Development identity (the first in the keychain, any account), identifier `itsuki.enjoy.container-sandbox`
    - reason: the daemon reads Keychain; an ad-hoc signature changes every build → macOS asks for Keychain access again after every rebuild
    - signed: the Keychain trusts identity + identifier, stable across rebuilds → "Always Allow" once
    - sbx never asks: it's signed by a registered developer (team `9BNSXJN65R`)
- `scripts/codesign.sh <binary>`: the signing
- `cargo run` / `cargo test`: `.cargo/config.toml` runner → `scripts/sign-and-run.sh` signs `container-sandbox`, then runs it (test binaries unsigned: no Keychain)
- `scripts/build.sh [--release]`: `cargo build`, then sign — for running the binary directly
- plain `cargo build` leaves it unsigned

## Code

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

- clap subcommands; `daemon` is hidden (started by the CLI)
- all in `sandbox/sandbox_process.rs`; `main.rs` only parses and dispatches
- tested: `ls` / `prune` / agent mismatch refused

### `run`

- `run <agent> [--name <name>] [--detach <task> [--notify]] [--ro] [-n <policy>]`: create if missing, then start it attached, or detached with `--detach`
    - `<agent>`: `agent::get` name (`claude`, …), like `sbx run claude`
    - no `--name` → uuid
    - `--name` has no short form: `-n` is `--network`
    - agent is fixed at create, kept in the registry
    - existing sandbox: `<agent>` must match the registry, otherwise refused
    - reason: the container's image and its credential placeholders belong to that agent
- `--ro`: see [Workspace](#workspace); `-v`: [Volumes](#volumes); `-p`: [Ports](#ports); `-n`: [Network policy](#network-policy)
- `--ro`, `-p`, `-v`, `-n`: count only when `run` creates the sandbox, like `container create`'s options
    - stored in the registry; every later start (and a recreated container) uses them
    - a later `run` giving others: a warning per option, and the sandbox's own are used (`update` changes them)
    - the agent and the workspace stay errors: they decide which sandbox it is, not how it's set up
    - `run` prints the sandbox's configuration before its container starts (workspace and access, ports, volumes, network); `ls` shows ports, volumes and network, to decide between reusing one and creating one
    - tested: created with a port and a volume; a later run with other `-p`, `-v`, `--ro` → three warnings, the stored ones used; a run with none → the stored ones
- `--detach`: see [Detached run](#detached-run); `--notify`: see [Agent exits](#agent-exits-agent_exitsrs)
- `--rm`: remove the sandbox when this run's agent exits by itself (its task ends, or you quit it); a `stop` asked for keeps it
    - in the registry for the whole run: `ls`, `stop`, `rm` see it; the mark (`remove_after_run`) is stored there too, so a restarted daemon still knows
    - removed by the daemon on the agent's exit report (after the `--notify` notification, if any), as `rm --force` does: attached or detached, even if the terminal was closed
    - per run, like `--notify`: a later run without `--rm` clears it
    - tested: detached → in the registry while it ran, removed after; attached then `stop` → kept; attached, the agent ended inside → removed
- API key or OAuth: resolved from this shell's environment, see [API key vs OAuth](#api-key-vs-oauth)
- config home: resolved from this shell's environment, see [Config home](#config-home-and-global-settings)

### `inspect`

- `inspect <name>`: the sandbox's configuration, the same block `run` prints before starting it; no daemon

### `update`

- `update <name> [-a ro|rw] [-v …] [-p …] [-n <policy>] [-f]`: change those settings; each replaces the sandbox's own as a whole, what isn't given is kept
    - `-a` / `--access ro|rw`: one option with a value, not `--ro` / `--rw`; `run` keeps `--ro` (read-write unless asked)
    - `-v none` / `-p none`: no volumes / ports; alone (with other values: refused); unambiguous, a volume or port mapping always has a `:`
    - the only way to change them: `run` keeps behaving the same (they count when it creates the sandbox)
    - the workspace's access and the volumes are built into the container: changing them rebuilds it now (a note says what's lost: what was installed in it, `~/.claude.json`)
        - a new container is created before the old one is removed: a failure leaves the sandbox as it was
    - ports, network policy: no rebuild; the next start reads them
    - a running sandbox: refused (stop it first, or `--force`, which stops it); not deferred to the next run: errors show where you made the change, not on a later (maybe detached) run, and nothing is pending
    - through the daemon: rebuilding needs the host listeners' side of the container
    - tested: refused while running; `--force` with ports only → same container, its files kept; a refused volume target → unchanged; `--ro` + `-v` → rebuilt (new container, old removed, files gone), the next run read-only with the volume

### `ls`

- every sandbox, running or stopped: name (what `--name` sets), agent, status, session (resumed by its next `run`), created, access (`rw` / `ro`), ports, volumes, network, workspace
- no daemon: reads the registry and `container ls` itself; doesn't start the daemon

### `stop`, `rm`, `prune`

- `stop <name>`: stop the container, keep it
- `rm <name>…` / `rm --all`: remove container, network, Keychain entries, folders, registry entry (same as `sbx rm`)
    - one code path: `rm(names, force)`; `--all` only supplies every sandbox's name
    - keeps the images, like `container rm`: the next `run` doesn't download them again; `prune` deletes them
    - the container before its network: `container network delete` refuses while a container refers to it
- `prune`: `rm` of every sandbox that isn't running (a sandbox started meanwhile fails it, like `rm`), then the agents' images no container uses any more
    - the images we ever use are known: each agent's (`AgentProvider::image`), so no need to collect them from the removed containers
    - "in use" checked first, by any container, ours or not: `container image rm` deletes an image a container still uses (tested: no refusal, the container keeps working, the image leaves the list)
    - not `container image prune`: that deletes every unused image on the Mac
    - tested: `rm` kept the image; `prune` with a sandbox running kept it; `prune` after stopping that one deleted it
- the daemon isn't started for them
    - if it runs, `stop` / `rm` / `prune` first tell it to forget the sandbox (`DaemonRequest::Forget`: its proxy route and running entry, so a stop asked for doesn't notify)
    - not running, it holds nothing of a sandbox

### `daemon`

- `daemon start` / `stop` / `status` / `logs` / `run`, like `sbx daemon`
    - `start`: set up the job if needed, start now (`launchctl kickstart`); it still exits when idle
    - `stop`: stops the running sandboxes first, then the daemon (`launchctl kill SIGTERM`)
        - why: they can't recover: the next daemon has a new CA (the agent read the old one at start), adds a sandbox's route only when it's run, and held their credentials (an API key only in memory)
        - their state is kept, the next `run` resumes the session
        - a running sandbox, attached or detached: nothing is stopped, with a warning (stopping would lose its work in progress); `stop --force` stops it
        - running: from `container ls`, nothing kept in the registry
    - `status`: running (pid) / stopped, socket, log
    - `run`: the daemon in this process; what the job runs

## Registry

- the only record of sandboxes that exist but aren't running
- `registry/<name>.json`: one file per sandbox `{name, container_id, agent, created, session_id, workspace, read_only, config_home, ports, volumes, network, remove_after_run}`; `name` is what `--name` sets, `container_id` its container's (a uuid)
    - not in the sandbox's own folder: that one is mounted into its container, which must not edit its own entry (say, add a volume the next rebuild would mount)
    - no lock of its own: an entry is written only under its sandbox's lock, and sandboxes never share a file
        - with one file for all, two processes changing different sandboxes could each read, change and write back, losing one change; that needed a registry lock
    - written atomically (aside, then renamed over): the CLI reads it too
    - no image: never read; the container knows its own
    - `session_id`: the sandbox's last session, for `--resume`
- changed by the daemon (`run`, `update`) and the CLI (`rm`, `prune`); `registry` owns the files: nothing else reads or writes them
    - the registry doesn't query `container`: `ls` combines the two (`sandbox::sandbox_process`)
- sandbox names: letters, digits, `.`, `_`, `-`, not starting with `.`, at most 100
    - reason: a name is part of paths (its entry, folders, lock): `../x` or `a/b` would reach outside the app folder
    - checked wherever a name becomes a path (the registry, the lock)
- name vs container id: separate; the name is the user's, the container id a uuid
    - reason: the container can be recreated, and its id can be taken by something else
- one operation at a time per sandbox: `sandbox::lock` (`locks/<name>.lock`), held around changing its container, network and folders
    - taken by `run` (the daemon's prepare), `stop`, `rm`, `prune` (per sandbox), `daemon stop`'s stops
    - reason: e.g. `rm api` while `run api` recreates its container would leave the registry pointing at a container that was just deleted, or the reverse
    - per sandbox: operations on different sandboxes don't wait for each other
    - outside the sandbox's folders, since `rm` deletes those
    - `rm` / `prune` delete it, still holding it; so is a new sandbox's whose creation failed
        - a lock is on the file, not the path: a waiter would end up holding a nameless file while a newcomer locks a new one at the path
        - so `lock` checks, once it holds the lock, that the path still is the file it locked (inode); if not, it locks again
        - tested: holder deletes it while another waits → the waiter relocks the new file, and a third waits for it (fails without the check)
- file locks: exclusive `flock`, across processes and across threads of one (`file_lock.rs`); replaces the daemon's in-process operation mutex

## launchd

- one daemon per machine, like sbx (`sbx daemon start`): a launchd job (`itsuki.enjoy.container-sandbox`), started on demand by socket activation
- registered by the CLI on first use: `~/Library/LaunchAgents/itsuki.enjoy.container-sandbox.plist`
    - plist: `ProgramArguments` (this binary, `daemon run`), `Sockets` → `Listeners` → `SockPathName` = `daemon.sock` (mode 600), `PATH` (for `container`), stdout / stderr → `daemon.log`
    - no `RunAtLoad` / `KeepAlive`: on demand only
    - `launchctl bootstrap gui/<uid> <plist>`
    - registered as another binary (another build path) → `bootout`, then register this one; otherwise its daemon would answer this CLI
    - reason for launchd: it owns the process (no terminal, no parent) and the socket (start on demand, nothing lost while the daemon exits)
    - starting from the CLI and launchd are independent: the CLI only registers; launchd starts
- start: the first connection to `daemon.sock` makes launchd start the daemon
    - the daemon takes the listening socket from launchd: `launch_activate_socket("Listeners")`
    - one instance at a time: launchd's
- a connection arriving while the daemon exits waits in launchd's socket; launchd starts a new instance for it
- tested: first connection starts the daemon (parent launchd), idle exit (exit code 0), next connection starts a new run; a sandbox works through it
- attention: macOS privacy protection (TCC)
    - a binary in a protected folder (`~/Desktop`, `~/Documents`, `~/Downloads`) started by launchd waits for permission (tested: stuck in `open()` of its own binary until allowed)
    - from a terminal it inherits the terminal's access; from launchd it doesn't
    - dev builds only: an install (`/opt/homebrew/bin`, `/usr/local/bin`) isn't protected

## Daemon

### Overview

- same binary: `container-sandbox daemon`
- CLI ↔ daemon: Unix socket `daemon.sock`, owned by launchd; one connection per CLI command
    - each command: `connect_to_daemon()` → `open_session(connection, request)` … `close_session(session)`
    - a connection stays open until its CLI is done (an attached run: until the agent exits)
- owns: egress proxy, host listeners, sandbox containers and networks, registry, Keychain writes
- tested: full flow (daemon, network, proxy, key mode, open-url rejects `file://`, teardown) works
- macOS Local Network privacy: the daemon talks over the container bridge (a local network), so macOS may ask once to allow it. Not seen in tests.
    - sbx never asks: its daemon only listens on `127.0.0.1`; sandboxes reach it through its own VM networking (Unix sockets / vsock), not a bridge

### Running sandboxes

- which sandboxes are running: kept in the daemon's memory, followed, not polled
    - added: when the daemon prepares a start
    - removed: when `start.sh` reports the agent's exit (see [Agent exits](#agent-exits-agent_exitsrs)), or when the daemon stops it
    - why not `container ls` on a timer: `container` has no events or `wait`; being told is exact and costs nothing while idle
    - why not the CLI session for attached runs: a closed terminal kills the CLI, not the container; `start.sh` knows when the agent really ends
    - read from `container ls` once, at daemon start: sandboxes already running keep the new daemon up
- a run that ends without reporting (`container kill`, a crash): still counted as running, so the daemon stays up; `daemon stop` ends it

### When the daemon exits

- unlike sbx: exits 2s after it's idle (`IDLE_EXIT`)
- idle = no open connection and no sandbox running (see [Running sandboxes](#running-sandboxes)); decided in its accept loop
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

- registry entries whose container is gone are dropped (network, Keychain, files)
- every sandbox gets this daemon's CA (`sandboxes/<name>/ca.pem`); its proxy route when it's run
    - routes for sandboxes already running (detached)
    - a sandbox still running from a dead daemon read the old CA at start → relaunch it
- no Keychain reads at start: a denied read must not stop the daemon (tested: it did)
- a container started directly with `container start` has no proxy route: run sandboxes through the CLI
- update: a rebuilt binary at the same path is used from the next daemon start; a running daemon keeps its code until idle

### Egress proxy (`src/egress/`)

- `0.0.0.0:3128`, only accepts registered sandbox subnets
    - reason for `0.0.0.0`: the gateway IP only exists while a container is attached (tested: doesn't exist before)
- per connection: source IP → sandbox (by subnet) → its auths
    - unknown source: dropped
- per CONNECT / plain request: the sandbox's [network policy](#network-policy); refused → `403`
- CONNECT `host:443` + `host` in an auth's `intercepted_hosts` → terminate TLS, run that auth's hooks
- other CONNECT → tunnel untouched
- plain `http://` → forwarded untouched (credentials only travel over TLS)
- one CA per daemon run, private key never leaves memory
    - `sandboxes/<name>/ca.pem` is rewritten; the agent reads it at each `start` (`NODE_EXTRA_CA_CERTS`)
    - an agent still running when the daemon restarts keeps the old CA → relaunch the agent
- TLS: `aws-lc-rs` (rustls deprecates `ring`: no post-quantum key exchange)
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
- `agent::get(agent, api_key)`: a new provider per launch (each holds its own credential)
- `Claude` implements both; a service like GitHub would implement only `ServiceAuth`
- why a trait, not a config table: provider differences stay in their own code
- why `intercepted_hosts`: once passed through, the proxy never sees a request
    - a list, not a check: a network policy listing one of them (`*.anthropic.com` too) is refused
- credentials: held in memory by each auth
    - Keychain only between launches
        - service `container-sandbox`, account `<sandbox name>/<service>`
        - read once when a sandbox is added (if the auth has no credential)
        - written when a login or refresh issues new tokens
        - `rm` deletes them
    - one entry per sandbox + service: sandboxes never share a refresh token
    - `api_key: Some` → key mode, key in memory only, never in Keychain
    - `api_key: None` → OAuth; none stored yet → `/login` in the container, captured by the proxy

`Claude` (`src/agent/claude.rs`: the agent and its `ServiceAuth`; `egress` stays generic):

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
- resolved from the CLI's environment on each `run`
    - `ANTHROPIC_API_KEY` set → real key to the daemon (memory only, never Keychain); container gets `ANTHROPIC_API_KEY=<placeholder>`
    - not set → OAuth from Keychain, or `/login`
    - exported by `start.sh`, written fresh for each run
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

- `run -n` / `--network POLICY` (`egress/network_policy.rs`): which hosts a sandbox may reach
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
- a host matches exactly; `*.example.com` its subdomains only (not `example.com`): Claude Code's sandbox `allowedDomains` and Docker's sandbox host lists work the same
    - case-insensitive, a trailing `.` ignored
- the agent's credential hosts (`intercepted_hosts`) are always allowed: the agent can't work without them
    - a `deny` or `ask` list naming one is refused (`api.anthropic.com is the agent's credential host: …`)
- `ask`: an Allow / Deny dialog on the Mac, for that one connection
    - HTTPS: one dialog per CONNECT (a connection), not per request: the requests in it are encrypted
    - one dialog at a time: many connections queue, not stack
    - unanswered for 60 s: denied (like a file request)
    - the same in a detached sandbox: the dialog is on the Mac
- like ports: fixed when `run` creates the sandbox (a later `run` with another: a warning), changed by `update -n`, read when a run starts (its proxy route)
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

- the daemon starts them all, each on its own thread (`host_listeners::start`)
- each on `0.0.0.0:<port>`: the gateway IP only exists while a container is attached (like the proxy)
- who's asking: the connection's source IP → its sandbox, by subnet (`Egress::sandbox_of`, the proxy's routes)
    - unknown source: dropped; so only sandboxes the daemon runs are answered, each knowing which sandbox asked
- the container reaches them at its gateway (`http://<gateway>:<port>`), not through the proxy
- each feature owns its whole path: its listener and port, and its container side, given to `sandbox::setup` as `HostServices`
    - `write_helpers`: its helpers in `sandboxes/<name>/bin/` (first on the agent's `PATH`)
    - `container_env`: its environment, set at `container create` (open-url's `BROWSER`)
    - `start_script_lines`: its `start.sh` lines, run before the agent at every start (the clipboard bridge, the file-request hook, the exit report)
    - `run_agent_lines`: the end of `start.sh`, running the agent and reporting its exit (agent exits)
    - why: adding a feature touches one file, and `sandbox` doesn't depend on the daemon
- `http.rs`: the minimal HTTP they all speak; a request refused past its size limit or 5 s
- their dialogs on the Mac (`osascript`): the file request's, and the [network policy](#network-policy)'s `ask` for the proxy (`ask_to_connect`)
    - unanswered for 60 s: closed, as Deny

#### Open URL (`open_url.rs`)

- rules from sbx's `open-url@1` spec
- container side
    - `xdg-open` on `PATH` + `BROWSER` → same helper (`sandboxes/<name>/bin/xdg-open`)
    - exactly one URL argument
    - POSTs to `http://<gateway>:3129` (bypasses the proxy), exit 0 only if accepted
    - fails → prints the URL, exit 1
- daemon side: `0.0.0.0:3129`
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

#### Clipboard (`clipboard.rs`)

- text paste needs nothing: the terminal types it into the session
- what doesn't cross by itself: a program reading or writing the clipboard directly
    - pasting a screenshot into Claude: on Linux, Ctrl+V runs `xclip` / `wl-paste` (`TARGETS`, `--list-types`, then the image); neither is in the image
    - Cmd+V with an image: the terminal has no text to paste, so nothing; on the Mac, Claude then reads the image via `osascript` — the Linux build doesn't
    - copying out from the sandbox
- container: `xclip`, `wl-paste`, `wl-copy` in `bin/` (on `PATH`), one helper answered by the daemon, at the same endpoints as `clipboard-bridge` (`CLIPBOARD_BRIDGE_PROXY_URL`, `CLIPBOARD_BRIDGE_WRITE_PROXY_URL`)
    - list types → `image/png` if the Mac clipboard has an image; read `image/png` → the PNG; write → the Mac clipboard
    - text reads not served: text pastes through the terminal
    - tested: on Claude's `PATH`; with no image on the clipboard, they answer as the real tools do (no types, exit 1)
- container, also: Docker's `clipboard-bridge` (github.com/docker/clipboardbridge, MIT; shipped in `sbx/claude`), for agents that read the clipboard natively over Wayland (`arboard`)
    - listens on the sandbox's Wayland socket (`wlr-data-control`), answers the agent's paste, fetches the image from the host
    - `start.sh` sets `WAYLAND_DISPLAY=wayland-0`, `XDG_RUNTIME_DIR=/tmp/xdg-runtime` (for the bridge and the agent), points the bridge at the daemon, starts it if the image has it
- daemon: `0.0.0.0:3130`
    - `POST /_sbx/clipboard` `{"type":"image/png"}` → the Mac clipboard's PNG (`osascript`: `the clipboard as «class PNGf»`); empty = no image
    - `POST /_sbx/clipboard-write` `{"text":…}`, or the text as `text/plain` (from the helpers) → `pbcopy`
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
    - registered inline: `claude --settings '{"hooks":{"UserPromptSubmit":…}}'`, on top of the user's settings (theirs are a read-only mirror)
    - `bin/file-request-hook`: sends the hook event (`{"prompt": …}`) to the daemon unchanged, unpacks the response at `/` (`sudo tar -x`); always exits 0, never blocks a prompt
- daemon: `0.0.0.0:3131`, one request at a time
    - absolute paths in the prompt, as terminals type dropped files (`/a/b`, `/a/my\ file`, `'/a/b c'`, `"/a/b c"`); with trailing prose punctuation, whichever spelling exists
    - kept: paths that exist on the Mac, outside the workspace
        - a file dropped from inside a `-v` mount at the same path exists in the container: no dialog (paths compared as real paths: `/tmp` is `/private/tmp`)
        - a mount at another target: a file dropped from it is copied, after a dialog, as from anywhere else
    - asks on the Mac every time: a dialog listing them (`choose from list`), you choose which to copy, none chosen at first; Deny copies none
        - one dialog per prompt with a choice per path, not a dialog per path: five paths would take up to 5 × 60 s, past the hook's 120 s
        - `choose from list` can't close itself: the daemon kills it after 60 s, none copied
        - the answer comes back one path per line (a path can contain `, `, AppleScript's list separator) and is matched against the paths offered: only those can be copied
        - no record of earlier answers: you decide each time, the same way
        - a path the container has of its own that also exists on the Mac (`/etc/hosts`) asks too: Deny
    - the chosen ones → a tar archive of them, a folder whole, up to 512 MiB; unpacked at the same paths in the container
        - mentioned again later: asked again, and the Mac's version of now replaces the earlier copy
        - a copy: the container sees only what's mounted, and mounts are fixed at creation
- security: anything in the container can call it, not only the hook; the dialog is the defence
    - an injected agent asking for `~/.ssh/…` shows a dialog you didn't expect → Deny
    - no denylist: there's no user configuration to edit one yet
- tested: hook registered in Claude; a prompt naming only container paths → no dialog; the same path again after a copy → no dialog; a path with a space, typed escaped → dialog → Allow → the container reads the Mac's content at the same path; Deny → nothing copied, the prompt still goes through (hook exit 0)
- tested (choice per path): two files offered, one of them `b, c.txt` → only the one chosen came back, its name intact; unanswered → closed after 60 s, nothing copied
- not tested: a real dropped file in a logged-in session

#### Agent exits (`agent_exits.rs`)

- daemon: `0.0.0.0:3132`; `start.sh` reports the agent's exit code
- the daemon then no longer counts the sandbox as running (see [Running sandboxes](#running-sandboxes))
- `run --detach <task> --notify`: a macOS notification when that task ends by itself (finished / failed with its exit code)
    - only with `--detach`: attached, you're at the terminal; `--notify` without `--detach` warns and is ignored
    - a stop you ask for (`stop`, `rm`, `prune`, `daemon stop --force`, resume here) doesn't notify: the daemon forgets the sandbox (or turns the notification off) before it's stopped
- `--rm`: the sandbox is removed on this report, see [`run`](#run)

### Settings sync

- the read-only mirror and the settings symlinks, every second: see [Config home and global settings](#config-home-and-global-settings)

### Preparing a run

- before each `run`, the container is fetched directly (`container inspect <container id>`):
    - no such container (`container rm` by hand) → created again from the registry; the session resumes (it lives on the Mac)
        - lost: the container's own filesystem (things installed in it, files outside the workspace)
        - `ls` meanwhile: `stopped`
        - tested: `container rm` by hand → `ls` shows it stopped; next `run` recreates the container, resumes the session
    - a container with the agent's image (`AgentProvider::image()` vs `configuration.image.reference`) → the sandbox's; started
    - a container with another image → something else took the id: a new container id (uuid), recorded; the other container is left alone (tested)
    - recreating fails → the sandbox stays as it was, recorded; only a half-created container is removed
    - network gone → created again
- a new sandbox whose creation fails: everything undone, nothing recorded
- container stopped outside the CLI → status `stopped`; `run` starts it
    - network gone, container still there: can't happen
        - `container network delete` refuses while any container refers to it, stopped or running (tested)
        - so `rm` deletes the container first, then the network
- the daemon rewrites `sandboxes/<name>/start.sh` and `agent.sh`, then the CLI runs `container start -a -i <id>` (see [Container](#container))

## Storage

### Application Support (`~/Library/Application Support/container-sandbox/`)

- `daemon.sock`, `daemon.log`
- `registry/<name>.json`, `locks/<name>.lock`: see [Registry](#registry)
- `sandboxes/<name>/`: mounted into that sandbox's container at `/mnt/container-sandbox` (`ca.pem`, `bin/`, `start.sh`, `agent.sh`)
    - one per sandbox: a sandbox can't read another's `start.sh` (its task)
- `sandbox-settings/<name>/<agent>/`: the sandbox's own config folder
- `read-only-mirror/<name>/`: your settings, copied
- `mount-sources/<name>/`: the mount source symlinks, to the read-write settings folders
- all of a sandbox's removed by `rm` / `prune`

### Keychain

- real credentials, per sandbox (`<name>/<service>`): see [Credential isolation](#credential-isolation)

### Config home and global settings

- the agent's host config dir a sandbox uses (Claude: `CLAUDE_CONFIG_DIR` if set (Claude honours it), else `~/.claude` from `home_dir()`)
- `AgentProvider::setting_mounts(config_home, workspace)` → `Mount { host, in_config_dir, sharing }`
    - `in_config_dir`: relative to the agent's config dir in the container (`settings.json`, `projects/<encoded workspace>`)
    - `sharing`: `ReadOnly` (one settings symlink for the whole file or folder), `ReadOnlyEntries` (a settings symlink per entry; the sandbox can add its own), `ReadWrite`
    - called by the CLI on every `run`: the current command's environment decides, like `api_key`
- Claude's container dir: resolved inside the container, as Claude resolves it: `AgentProvider::config_dir_in_container()` → `${CLAUDE_CONFIG_DIR:-$HOME/.claude}`, evaluated by `start.sh`
    - reason: a mount target is fixed on the host at `container create`, before the container's environment exists; so `start.sh` makes the config dir a symlink to the sandbox's own config folder, mounted at a fixed path of ours
    - nothing hardcodes the image's `HOME`
    - `CLAUDE_CONFIG_DIR` not exported: with it set, Claude looks for its main config at `$CLAUDE_CONFIG_DIR/.claude.json`, not the image's `~/.claude.json`
        - the image ships `~/.claude.json` (`autoUpdates`, `installMethod`, …) and a backup of it in `~/.claude/backups/`
        - exported, a new sandbox's first start warned `Claude configuration file not found … A backup file exists`, and the image's settings were ignored
        - tested: no warning, no `CLAUDE_CONFIG_DIR` in Claude's environment, the image's `~/.claude.json` in use
- the sandbox's own config folder: `sandbox-settings/<name>/<agent>/` (the agent's name: `claude`), mounted read-write at `/mnt/container-sandbox-config`
    - the config dir symlink: the agent's config dir in the container → it (made by `start.sh`); the image's own folder, there at the first start, is moved in without overwriting, then replaced by the symlink
        - tested: no configuration warning; the image's `~/.claude.json` still used
    - the sandbox's own files: whatever the agent writes there (sessions, plans, its own skills, …), on the Mac, surviving container recreation
    - you can add to one sandbox's settings from the Mac (e.g. a skill), without starting it
    - the settings symlinks: in it, one per shared setting, pointing at that setting's mount in the container; made by the daemon at every `run` and every second: live in a running sandbox, the folder being a mount
        - they point at container paths (`/mnt/container-sandbox-settings/…`), so they resolve only in the container
        - never replaces a file, folder or symlink of the sandbox's own: the sandbox's own wins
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
        - encoding: every UTF-16 unit that isn't an ASCII letter / digit → `-` (tested: `/tmp/a.b_c d` → `-tmp-a-b-c-d`)
        - attention: two Claudes writing the same session at the same time can corrupt it — any two (two terminals on the host too), not specific to the sandbox
    - not shared: `~/.claude.json` (account, MCP env secrets), `history.jsonl`, `ide/`, `shell-snapshots/`, `todos/`
        - `history.jsonl` (top of `~/.claude`): the prompt history of every project; this project's conversations are already in its session files, which are shared
    - `settings.json` attention: `env` secrets, `apiKeyHelper` (outranks OAuth), hooks / `statusLine` pointing at macOS paths
- read-only settings: mirrored, not mounted one by one
    - reason: a single-file mount breaks on a rename-save (editor writes a temp file, renames it over the original; tested: the container then sees `No such file or directory`); a folder mount follows every save (tested)
    - the daemon copies them into `read-only-mirror/<name>/` (path in the config dir under it), mounted read-only at `/mnt/container-sandbox-settings`
    - settings symlinks to them (above): `CLAUDE.md` → `/mnt/container-sandbox-settings/CLAUDE.md`
        - made even if missing on the host yet: it appears once the host has it
    - checked every second, under each sandbox's lock, skipping one removed meanwhile (otherwise the sync recreated a removed sandbox's folders); add, update, delete; written aside then renamed in (never half-written); symlinks in your settings followed (depth ≤ 16 against loops)
    - follows the sandbox's config home (below)
    - tested live in a running sandbox: rename-save shows up, `agents/` added after creation shows up, writes from the sandbox refused, next run with another config switches
- read-write settings (the project folder): mounted through a mount source symlink, repointed before each start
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
- resolved by the CLI on every `run` (new) and compared with the registry's (old)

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

- the directory `run` is launched from is mounted into the container at the same path, like sbx
    - and is the container's working directory: the agent starts there
    - parent directories are empty placeholders (tested: a sibling file on the Mac isn't visible)
- `--ro`: mounted read-only (tested: writes fail with `Read-only file system`)
- read-write: the agent writes as `agent`; on the Mac the files belong to you (tested)
- fixed at create, like the agent: mounts can't change after `container create`
    - `run` from another directory is refused; a different `--ro`: a warning, the sandbox's own used (`update -a` changes it)
- `--mount type=virtiofs,source=<path>,target=<path>[,readonly]` + `-w <path>`
- tested: same-path mount, working directory, `--ro`, refused from another directory / other `--ro`

## Sandbox

### Why persist

- unfinished work lives in the sandbox
    - environment the agent built: dependencies, build outputs, databases, images built inside, services
    - (sbx: unmerged git worktree changes, removed only by `sbx rm`)
- the agent's memory of the task: conversation history, plans → `claude --resume` next day
- running without a terminal: detached runs; the sandbox needs its own lifetime, not the CLI's
- setup cost paid once: image unpack, first-run setup, installs
- same reasons sbx keeps sandboxes (`sbx ls`: `my-sandbox  claude  ● running …  8h`; `stop` without removing; `rm` / `prune`)
- a sandbox doesn't depend on its container: the container (and network, folders) belong to the sandbox, which only `rm` / `prune` remove

### Network

- one `--internal` network per sandbox: `container-sandbox-<name>`; created with the sandbox, deleted by `rm`
    - `network create --internal` without `--subnet`: a free subnet picked (tested: `192.168.128.0/24`)
    - the proxy routes by the sandbox's subnet
- `--internal`: container reaches only the Mac
    - no internet, no DNS → all traffic must go through the proxy (enforced, not advisory)
    - tested: host gateway reachable; internet / DNS blocked
- sandbox ↔ sandbox
    - different networks: blocked (tested: another network's gateway / container)
    - same network: reachable (tested)
- attention: the container reaches any Mac service bound to `0.0.0.0` via the LAN IP (tested). Bind those to `127.0.0.1`.
- `--cap-drop NET_RAW`
    - can't change its address anyway (no `NET_ADMIN`; tested: `sudo ip addr add` / `del` refused)
    - raw sockets could still send single packets with a fake source; dropping removes that
    - cost: `ping`, which can't reach anything on an internal network anyway

### Container

- one agent per sandbox, and it is the container's main process
    - the container runs the agent, not a shell
    - agent exits → container stops; its state stays for the next `run`
    - no keep-alive process needed
- created once: `container create -t -i --name <container id> --network container-sandbox-<name> --cap-drop NET_RAW -v sandboxes/<name>:/mnt/container-sandbox -e … --entrypoint sh <image> /mnt/container-sandbox/start.sh`
    - entrypoint, env, mounts, TTY are fixed at create; `container start` takes no options
    - env fixed at create stays valid: proxy / open-url point at the sandbox's own gateway (network persists with the sandbox); CA path never changes
- our own mounts are explicit (`--mount type=virtiofs`): all folders; only the user's go through `-v`
    - a source that is a symlink (the mount source symlinks) is re-resolved at each start (tested: repointed between two starts → the new folder)
    - `--mount` separates fields with commas: a path with a comma is refused; a user's `-v` path can't contain a colon
- each `run`: the daemon rewrites `sandboxes/<name>/start.sh` and `agent.sh`, then the CLI runs `container start -a -i <id>`
    - `agent.sh` = the provider's startup script: placeholder with the current `expiresAt`, `ANTHROPIC_API_KEY` placeholder if the shell has a key, then `exec` the agent
    - `start.sh` = the container's setup (helpers, the config dir symlink), then runs `agent.sh` as its child and reports the agent's exit code to the daemon
        - not `exec`: the exit must be reported; for any agent, attached or detached
        - stdin saved on fd 3 before backgrounding: a background command's stdin is otherwise `/dev/null` (tested: without it the agent had no terminal)
        - `container stop` signals `start.sh` (the main process): passed on to the agent (tested: stopped in 1s, exit code 143 reported)
        - Ctrl+C reaches the agent from the terminal; `start.sh` ignores it
    - reason: fresh credential state every run while the container keeps its filesystem
    - tested: TTY attaches (`/dev/pts/0`), container stops when the main process exits, the next `start` runs the rewritten file
    - untested: typed input at a real keyboard through `start -a -i`
- image update: an existing sandbox keeps its image until `rm`; a new sandbox gets the latest

### Volumes

- `run -v HOST[:TARGET][:ro]` / `-v NAME:TARGET[:ro]` (`--volume`): the user's mounts, like `container create -v` / `docker run -v`
    - a host file or folder, or a named volume (`container volume create`); `-v` infers which, like `container`'s (`--mount` would need a type, and refuses files)
    - the target defaults to the host path: the same path in the container, like the workspace
        - a file dropped from such a mount: see [File requests](#file-requests-file_requestsrs)
    - host paths made absolute by the CLI (`~`, `.` and `..` too): `container create` runs in the daemon, elsewhere
    - when the sandbox is created (see [`run`](#run)); given again when its container is recreated
    - refused targets: ours under `/mnt/container-sandbox…`, and the workspace (either inside the other)
    - a named volume's mount point is given to the agent's user by `start.sh` if it can't write there (a new volume's root belongs to root)
    - a mounted file stops following edits saved by renaming (see the settings mirror)
    - not offered: tmpfs (empty again at every stop)
    - tested: a relative folder at the same path (readable, writable, writes on the Mac), a named volume (writable), a file read-only; a refused target; a file from the same-path mount → no dialog

### Ports

- `run -p [HOST_IP:]HOST_PORT:CONTAINER_PORT`: a sandbox's published ports
    - the daemon relays them (`daemon/port_relays.rs`) while the sandbox runs: it listens on the Mac and connects to the container's IP
        - the Mac reaches a container on its `--internal` network (tested), so no `container --publish`
        - the container's IP is looked up per connection: it can change between starts
        - host IP `0.0.0.0` unless given, Docker's default: reachable from the network
        - TCP only; stopping the sandbox ends them
    - a host port in use: the run fails before the container starts (`can't publish …: Address already in use`)
    - tested: a page served in the container reached from the Mac through the port; stop closed it; a taken port failed the run

### Detached run

- Claude's mode follows the container's: started attached (`-a -i`) → Claude runs as normal; started detached → Claude runs the task with `-p`
- `run … --detach <task>` → `start.sh` runs `claude -p --session-id <uuid> "<task>"` (or `--resume <id>`, see the resume rule); `container start` without `-a`
    - session id: from the agent (`AgentProvider::new_session_id`: its own format), kept in the registry
    - why `-p`: Claude without `-p` and no one attached just waits for input; `-p` works the task and exits → container stops
    - tested: a task, container stops when done; daemon stays while it runs
- attaching to a detached sandbox: stop, then resume
    - why: Apple `container` can't attach a terminal to a running container: it has no `attach`, and `container start -a -i` on a running one fails (tested: `Error: attach is currently unsupported on already running containers`)
    - so the only way to get a terminal on it: stop it, start it attached, and resume the detached run's session
    - `run <agent> --name <name>` on a running detached sandbox: asks before interrupting the task, then `container stop`, then `container start -a -i` with `start.sh` running `claude --resume <session-id>`
    - kept: the conversation (Claude writes it to `~/.claude/projects/…` as it goes, in the persisted filesystem)
    - lost: in-flight work (a running tool call, a half-applied edit), processes the agent started
    - finished detached sandbox (stopped): `run <agent> --name <name>` resumes the same session attached, no stop needed
    - tested: attach while detached task runs → asks; `n` leaves it; attach after the detached task → `claude --resume <session id>` attached

### Sessions

- resume rule: a run of an existing sandbox, attached or detached, resumes the sandbox's last session, whatever mode that ran in; a new sandbox starts fresh
    - every new session gets a known id from `AgentProvider::new_session_id` (Claude: a uuid, `--session-id <uuid>`); the registry keeps the last one
    - a detached run resuming: its task continues the last conversation (`claude -p --resume <id> -- "<task>"`)
    - last session not on the host (a task that failed before writing one; deleted) → a new session instead of a failing `--resume`
        - `AgentProvider::session_exists(config_home, workspace, id)`: Claude: `<config home>/projects/<encoded workspace>/<id>.jsonl`
    - a session switched to inside the agent (`/resume`, `/clear`) isn't seen: the next run resumes the last one the sandbox started
    - why by id, not `--continue`: `--continue` takes the most recent session in the project folder, which is shared with the host, so it could pick the host's
    - chosen to match sbx's default behaviour
    - why: convenience — an attached run continues where the sandbox left off, without picking that session from `/resume`'s list (which also has the host's sessions for this project)
        - nothing is lost either way: sessions sit in the shared project folder, so `/resume` (in the sandbox or on the host) always reaches them
- per-agent argv by mode and session, like sbx's `agent-sessions@1` (`prompt: ["-p", "--", "{{.Prompt}}"]`, `resume: ["--resume", "{{.SessionID}}"]`)
    - `AgentProvider::startup_script(mode, session_id)`; mode: interactive / detached prompt; session: new if its id came from `new_session_id` (the agent keeps a flag), else resumed
    - why resume isn't a mode: both modes can start or resume a session
    - each agent has its own (Codex: `codex resume`)

## Open questions

- agents talking to each other
    - daemon-relayed messages (MCP server: `send_message` / `read_messages`): controlled, logged, networks stay isolated
    - or: cooperating sandboxes share one network (direct, any protocol, exposes every service; attribution by container IP)
- containers without `curl` can't use the open-url helper
- containers without `bash` can't receive login callbacks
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
