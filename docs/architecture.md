# Architecture

How container-sandbox is built: its processes, what each owns, and why.

## Architecture Overview

The pieces on the Mac and in each sandbox, and how they connect.

![](./architecture.svg)

## Sandbox

What a sandbox is, what it keeps, and how a run gets it going.

### Sandbox Registry

Just one JSON file per sandbox (type) as a record.

- The registry records every sandbox, including the ones that exist but aren't running.
- Each sandbox has one file, `registry/<name>.json`, holding `{name, container_id, agent, created, session_id, workspace, read_only, config_home, ports, volumes, network, remove_after_run}`; `name` is what `--name` sets, `container_id` is its container's id, a uuid (`sandbox/mod.rs:Sandbox`, `sandbox/registry.rs:entry_path`).
    - The file isn't in the sandbox's own folder: that folder is mounted into its container, which must not be able to edit its own entry (say, add a volume the next rebuild would mount).
    - The registry has no lock of its own: an entry is written only under its sandbox's lock, and sandboxes never share a file.
        - With one file for all sandboxes, two processes changing different sandboxes could each read, change and write back, losing one change; that would need a registry lock.
    - An entry is written atomically (aside, then renamed over), because the CLI reads it too (`sandbox/registry.rs:add`).
    - The entry has no image: nothing reads it, and the container knows its own.
    - `session_id` is the sandbox's last session, which its next run resumes.
- The CLI (`run` creating a sandbox, `update`, `rm`, `prune`) and the daemon (`run` preparing it) change entries; only the `registry` module reads or writes the files (`sandbox/registry.rs:find`, `sandbox/registry.rs:list`, `sandbox/registry.rs:add`, `sandbox/registry.rs:remove`).
    - The registry doesn't query `container`: `ls` combines the two (`sandbox/sandbox_process.rs:ls`).
- A sandbox name has only letters, digits, `.`, `_` and `-`, doesn't start with `.`, and has at most 100 characters (`sandbox/mod.rs:ensure_valid_name`).
    - The reason: a name is part of paths (its entry, its folders, its lock), so `../x` or `a/b` would reach outside the app folder.
    - It's checked wherever a name becomes a path: in the registry and in the lock.
- A sandbox's name and its container's id are separate: the name is the user's, the container id is a uuid.
    - The reason: the container can be recreated, and its id can be taken by something else.
- Only one operation at a time runs on a sandbox: `sandbox::lock` (`locks/<name>.lock`) is held around changing its container, network and folders (`sandbox/lock.rs:acquire`).
    - It's taken by `run` (the CLI creating, the daemon preparing), `update`, `stop`, `rm`, `prune` (per sandbox), and `daemon stop`'s stops.
    - The reason: for example, `rm api` while `run api` recreates its container would leave the registry pointing at a container that was just deleted, or the reverse.
    - The lock is per sandbox: operations on different sandboxes don't wait for each other.
    - The lock file is outside the sandbox's folders, since `rm` deletes those.
    - `rm` and `prune` delete the lock file while still holding it; so does a new sandbox's creation when it fails (`sandbox/lock.rs:SandboxLock::delete_file`).
        - A lock is on the file, not the path: a waiter would end up holding a nameless file while a newcomer locks a new one at the path.
        - So `lock`, once it holds the lock, checks that the path still is the file it locked (by inode), and locks again if not (`sandbox/lock.rs:lock_at`).
- The file locks are exclusive `flock`s, which work across processes and across the threads of one (`file_lock.rs:lock_file`); they replace the daemon's earlier in-process operation mutex.

### Why persist

Why a sandbox outlives a run, and what it and its container keep.

- Two things persist, with different lifetimes:
    - the sandbox (our concept): its registry entry, its folders on the Mac and its network; only `rm` / `prune` remove it;
    - its container (the VM): its own filesystem; it belongs to the sandbox, and can be recreated, losing what's in it (`container rm` by hand; `update -a` / `-v` rebuild it).
- The sandbox keeps:
    - its settings: the agent, the workspace and its access, ports, volumes and network policy;
    - which session to resume: its last session id (`session_id`), so its next `run` continues it (`claude --resume`);
        - the conversation itself isn't kept by the sandbox: it's in the project folder shared with the host, which `rm` doesn't touch;
    - its own config folder: what the agent wrote to its config dir (plans, its own skills, …), on the Mac until `rm`;
    - its container, which it creates again if it's gone.
- The container keeps unfinished work, and setup paid once:
    - the environment the agent built: dependencies, build outputs, databases, images built inside, services;
        - (sbx: unmerged git worktree changes, removed only by `sbx rm`)
    - setup paid once: the image unpacked, first-run setup, installs;
    - the agent's state in its home folder (`~/.claude.json`).
- A detached run needs the sandbox to have its own lifetime, not the CLI's.
- sbx keeps its sandboxes for the same reasons (`sbx ls`: `my-sandbox  claude  ● running …  8h`; `stop` without removing; `rm` / `prune`).

### Network

Each sandbox's network, and what it can reach.

- Each sandbox has its own `--internal` network, `container-sandbox-<name>`, created with the sandbox and deleted by `rm` (`sandbox/container.rs:network_name`, `sandbox/setup.rs:create`, `sandbox/sandbox_process.rs:remove_sandbox`).
    - `network create --internal` without `--subnet` picks a free subnet (e.g. `192.168.128.0/24`).
    - The egress proxy routes by the sandbox's subnet (`sandbox/setup.rs:network_subnet_and_gateway`).
- An `--internal` network reaches only the Mac.
    - It has no internet and no DNS, so all traffic must go through the egress proxy: enforced, not advisory.
    - The sandbox's network policy is enforced by the egress proxy, not by the container's `--network` flag.
- Between sandboxes:
    - sandboxes on different networks can't reach each other (another network's gateway and containers are blocked);
    - containers on the same network can.
- attention: the container reaches any Mac service bound to `0.0.0.0` via the LAN IP. Bind those to `127.0.0.1`.
- The container is created with `--cap-drop NET_RAW` (`sandbox/setup.rs:create_container`).
    - It can't change its address anyway: it has no `NET_ADMIN`, so `sudo ip addr add` / `del` are refused.
    - Raw sockets could still send single packets with a fake source; dropping `NET_RAW` removes that.
    - The cost is `ping`, which can't reach anything on an internal network anyway.

### Preparing a run

What happens between `run` and the agent starting, and what runs in the container.

- Each sandbox runs one agent, as its container's main process: the container runs the agent, not a shell.
    - When the agent exits, the container stops, and its state stays for the next `run`; no keep-alive process is needed.

1. The CLI makes sure the sandbox and its container exist, under the sandbox's lock (`sandbox/setup.rs:ensure_created`).
    - For a new sandbox, it creates the network, the folders, the container and the registry entry (`sandbox/setup.rs:create`).
        - If creation fails, everything is undone and nothing is recorded.
    - For an existing one, the `<agent>` and the workspace must match, otherwise the run is refused.
    - It fetches the container directly (`container inspect <container id>`) (`sandbox/setup.rs:ensure_container`, `sandbox/container.rs:container_image`):
        - if there's no such container (`container rm` by hand), it's created again from the registry, and the session resumes, since it lives on the Mac;
            - what's lost is the container's own filesystem (things installed in it, files outside the workspace);
            - `ls` shows the sandbox as `stopped` meanwhile;
        - if the container has the agent's image (`AgentProvider::image()` vs `configuration.image.reference`), it's the sandbox's, and is started;
        - if the container has another image, something else took the id: the sandbox gets a new container id (a uuid), recorded, and the other container is left alone;
        - if recreating fails, the sandbox stays as it was, recorded; only a half-created container is removed.
    - If the network is gone, it's created again (`sandbox/setup.rs:ensure_network`).
    - A container is created with `container create -t -i --name <container id> --network container-sandbox-<name> --cap-drop NET_RAW -v sandboxes/<name>:/mnt/container-sandbox -e … --entrypoint sh <image> /mnt/container-sandbox/start.sh` (`sandbox/setup.rs:create_container`).
        - Its entrypoint, environment, mounts and TTY are fixed at create; `container start` takes no options.
        - The environment fixed at create stays valid: the proxy and open-url addresses point at the sandbox's own gateway (the network persists with the sandbox), and the CA's path never changes.
        - Our own mounts are explicit (`--mount type=virtiofs`) and are all folders; only the user's go through `-v`.
            - A mount whose source is a symlink (the mount source symlinks) is re-resolved at each start.
            - `--mount` separates its fields with commas, so a path with a comma is refused; a user's `-v` path can't contain a colon.
        - An existing sandbox keeps its image until `rm`; a new sandbox gets the latest.
    - The CLI does this, not the daemon, because the daemon does only what needs the daemon (the CA and the credentials in its memory, the proxy routes, the host listeners, which sandboxes run); creating a sandbox and its container needs none of it, so it's a sandbox operation, done by the CLI like `stop`, `rm`, `prune` and `update`.
        - Creating needs only the network, the mounts and the image; the host listeners' side of the container is code in the same binary (`daemon/host_listeners/mod.rs:HostListeners`).
        - When the daemon did it, its output couldn't reach the terminal (launchd started it with none), so an image download looked like a hang.
    - `container create` shows its progress, the image download included, on stderr when that's a terminal, and nothing when it's captured; so it runs with stderr on the user's terminal and stdout (the container's name) hidden (`sandbox/setup.rs:create_container`, `sandbox/container.rs:run_container_showing_messages`).
2. The daemon writes what this run needs, under the sandbox's lock (`sandbox/setup.rs:prepare`):
    - this daemon's CA and the helpers; the CA is made fresh by each daemon run, and the agent reads it at each start (`sandbox/setup.rs:write_ca_and_helpers`);
    - the host agent config: mirror, settings symlinks, mount sources (`sandbox/setup.rs:sync_host_agent_config`);
    - the session, which decides which conversation the run continues:
        - a run of an existing sandbox, attached or detached, resumes the sandbox's last session, whatever mode that ran in; a new sandbox starts fresh;
        - every new session gets a known id from `AgentProvider::new_session_id` (Claude: a uuid, `--session-id <uuid>`), and the registry keeps the last one (`agent/claude.rs:Claude::new_session_id`);
        - a detached run that resumes continues the last conversation with its task (`claude -p --resume <id> -- "<task>"`);
        - if the last session isn't on the host (a task that failed before writing one, or a deleted one), a new session starts instead of a failing `--resume`; `AgentProvider::session_exists(config_home, workspace, id)` checks it, for Claude `<config home>/projects/<encoded workspace>/<id>.jsonl` (`agent/claude.rs:Claude::session_exists`);
        - a session switched to inside the agent (`/resume`, `/clear`) isn't seen: the next run resumes the last one the sandbox started;
        - it resumes by id, not with `--continue`, because `--continue` takes the most recent session in the project folder, which is shared with the host, so it could pick the host's;
        - the reason for resuming at all is convenience, and it matches sbx's default: an attached run continues where the sandbox left off, without the user picking that session from `/resume`'s list (which also has the host's sessions for this project); nothing is lost either way, since sessions sit in the shared project folder, so `/resume`, in the sandbox or on the host, always reaches them;
    - `agent.sh`, the agent's startup script: the placeholder with the current `expiresAt`, the `ANTHROPIC_API_KEY` placeholder if the shell has a key, then `exec` of the agent in this run's mode and session (`agent/claude.rs:Claude::startup_script`):
        - each agent builds its command line by mode and session, like sbx's `agent-sessions@1` (`prompt: ["-p", "--", "{{.Prompt}}"]`, `resume: ["--resume", "{{.SessionID}}"]`); each has its own way (Codex: `codex resume`);
        - the mode is interactive or a detached prompt; the session is new if its id came from `new_session_id` (the agent keeps a flag), otherwise resumed;
        - resuming isn't a mode, because both modes can start or resume a session;
    - `start.sh`, the container's entrypoint: the container's setup (helpers, the config dir symlink), then `agent.sh` run as its child, and the agent's exit code reported to the daemon (`daemon/host_listeners/agent_exits.rs:run_agent_lines`):
        - it doesn't `exec` the agent, because the exit must be reported, for any agent, attached or detached;
        - it saves stdin on fd 3 before backgrounding the agent: a background command's stdin is otherwise `/dev/null`, and the agent would have no terminal;
        - `container stop` signals `start.sh` (the main process), which passes it on to the agent; the agent's exit code (143) is reported;
        - Ctrl+C reaches the agent from the terminal; `start.sh` ignores it;
    - then its proxy route with this run's credential, its ports and its running entry (`daemon/daemon_process.rs:handle_request`).
    - The daemon does this because the CA and the credential exist only in its memory.
    - The scripts are rewritten each run to give fresh credential state, while the container keeps its filesystem.
3. The CLI starts the container: attached (`container start -a -i <id>`) or detached (`sandbox/container.rs:start_attached`, `sandbox/sandbox_process.rs:run`).

- A container stopped outside the CLI shows as `stopped`, and `run` starts it.
    - A container still there with its network gone can't happen:
        - `container network delete` refuses while any container refers to the network, stopped or running;
        - so `rm` deletes the container first, then the network.

## launchd

A macOS's service manager to starts background programs (our [Daemon](#daemon)).

[Creating Launch Daemons and Agents](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html)

- launchd is macOS's service manager: it starts background programs (jobs) and owns their processes.
- A job (aka: a MacOS Daemon) is a plist describing a program for launchd (Daemon = plist + executable).
    - A per-user job (an agent, running in the user's session) lives in `~/Library/LaunchAgents/<label>.plist`; a system-wide one (a daemon) in `/Library/LaunchDaemons/`.
    - `Label` is the job's name.
    - `ProgramArguments` is the command line launchd runs.
    - Whether and when launchd runs it: `RunAtLoad` (as soon as it's loaded), `KeepAlive` (restarted whenever it exits), `Sockets` (on demand, below); with none of them, only when asked.
    - `EnvironmentVariables` and `StandardOutPath` / `StandardErrorPath` set its environment and where its output goes.
- `launchctl` is the command that talks to launchd.
    - `bootstrap gui/<uid> <plist>` loads a job; `bootout` unloads it.
    - `kickstart` starts it now; `kill <signal>` signals its process.
    - `print` shows its state, with the pid while it runs.
- A process launchd starts has no terminal, and launchd as its parent.
- launchd runs one instance of a job at a time.
- Socket activation is what a job with `Sockets` gets:
    - launchd itself opens the socket and listens on it, before the program runs.
    - When a connection arrives while the program isn't running, launchd starts it; the connection waits in the socket meanwhile.
    - The program takes the listening socket from launchd with `launch_activate_socket(<name in Sockets>)`.
    - When the program exits, launchd keeps listening, and the next connection starts it again.
- attention: macOS privacy protection (TCC), aka: prompt for access desktop folder on daemon start.
    - A binary in a protected folder (`~/Desktop`, `~/Documents`, `~/Downloads`) started by launchd waits for permission: it's stuck in `open()` of its own binary until allowed.
    - Started from a terminal, a binary inherits the terminal's access; started from launchd, it doesn't.
    - This affects dev builds only: an installed binary (`/opt/homebrew/bin`, `/usr/local/bin`) isn't in a protected folder.

## Daemon

Daemon on MacOS = Plist + executable

### Why a daemon

A running container needs the egress proxy (with the real credential), the host listeners and its port relays for as long as it runs. When no CLI is running, the daemon runs them. That's the case for:

- a detached run: no CLI runs at all while the task works, and its exit report (`--notify`, `--rm`) must reach something;
- an attached run whose terminal is killed: the hang-up ends the CLI, not the container (it runs under `container`'s own services), and the agent keeps working.

### Overview

What the daemon is and what it owns.

- There is one daemon per machine (host), like sbx's (`sbx daemon start`).
- The daemon is the same binary as the CLI: launchd runs it as `container-sandbox daemon run` (`main.rs:main`, `daemon/daemon_process.rs:run`).
    - we need a binary, aka: exec, so that launchd can start it.
- The CLI talks to the daemon over the Unix socket `daemon.sock`, which launchd owns; each CLI command makes one connection.
    - Each command calls `connect_to_daemon()`, then `open_session(connection, request)`, and finally `close_session(session)` (`daemon/daemon_process.rs`).
    - A connection stays open until its CLI command is done; for an attached run, until the agent exits (`daemon/daemon_process.rs:serve_connection`).
- The daemon owns the egress proxy, the host listeners, the record of which sandboxes run, and the Keychain writes; it prepares each run (`daemon/daemon_process.rs:handle_request`).
    - It also keeps running sandboxes' copy of the host agent config in sync with the Mac: see [Host agent config sync](#host-agent-config-sync) (`daemon/host_agent_config_watcher.rs`).
    - The CLI, not the daemon, creates sandboxes, their containers and their networks (see [Preparing a run](#preparing-a-run)).
- macOS Local Network privacy may ask once to allow the daemon, because it talks over the container bridge, a local network; it hasn't been seen to ask.
    - sbx never asks: its daemon only listens on `127.0.0.1`, and its sandboxes reach it through its own VM networking (Unix sockets / vsock), not a bridge.

### Its launchd job

How the daemon is registered with launchd.

- The daemon's job is a per-user job, labelled `itsuki.enjoy.container-sandbox`, in `~/Library/LaunchAgents/itsuki.enjoy.container-sandbox.plist` (`daemon/launchd.rs:plist`, `daemon/launchd.rs:plist_path`).
    - Its `ProgramArguments` are this binary and `daemon run`.
    - Its `Sockets` → `Listeners` → `SockPathName` is `daemon.sock` (mode 600), so launchd starts it on demand, by socket activation.
    - It has no `RunAtLoad` and no `KeepAlive`: it runs on demand only.
    - It sets `PATH` (so the daemon finds `container`) and sends stdout and stderr to `daemon.log`.
- The CLI registers the job on first use, with `launchctl bootstrap gui/<uid> <plist>` (`daemon/launchd.rs:register_job`).
    - If the job is registered for another binary (another build path), the CLI unloads it (`bootout`) and registers this one; otherwise that binary's daemon would answer this CLI.
- The reason for launchd: it owns the process (no terminal, no parent) and the socket (started on demand, nothing lost while the daemon exits).
- The CLI never starts the daemon itself: it only registers the job, and launchd starts it.

### How it starts

The steps from a CLI command to a running daemon.

1. A CLI command needs the daemon, or `daemon start` asks for it.
    - The launchd job is registered first if it isn't (`daemon/launchd.rs:register_job`).
2. The command connects to `daemon.sock` (`daemon/daemon_process.rs:connect_to_daemon`); `daemon start` instead tells launchd to start the job now, with `launchctl kickstart` (`daemon/daemon_process.rs:start_daemon`, `daemon/launchd.rs:kickstart`).
3. If no daemon is running, launchd runs the job's command, `container-sandbox daemon run`, in a new process with no terminal; that process is the daemon (`main.rs:main`, `daemon/daemon_process.rs:run`).
4. The daemon takes the listening socket from launchd with `launch_activate_socket("Listeners")` (`daemon/launchd.rs:listener`), starts the egress proxy (`daemon/egress_proxy/mod.rs:EgressProxy::start`) and the host listeners (`daemon/host_listeners/mod.rs:start`), and answers the connection waiting in the socket (`daemon/daemon_process.rs:start_connection`).
5. After 2 s idle the daemon exits, and the next connection starts a new one (back to step 3) (`daemon/daemon_process.rs:run`).

- `daemon run` is a subcommand because launchd starts a program with arguments, and the daemon is the same binary as the CLI; `daemon run` is the argument that makes it the daemon.
    - It's hidden from help: run by hand, it fails (`no socket from launchd`), because only launchd hands it the socket.
- `daemon start` doesn't wait for the daemon: it exits once launchd is asked (`daemon started`); any other command would have started the daemon anyway.

### Running sandboxes

How the daemon knows which sandboxes are running.

- The daemon keeps the running sandboxes in its memory, and is told about changes rather than polling (`daemon/daemon_process.rs:RunningSandboxes`).
    - A sandbox is added when the daemon prepares its start (`daemon/daemon_process.rs:handle_request`).
    - It's removed when `start.sh` reports the agent's exit (see [Agent exits](#agent-exits-agent_exitsrs)), or when the daemon stops it (`daemon/host_listeners/agent_exits.rs:serve`, `daemon/daemon_process.rs:forget`).
    - The daemon doesn't run `container ls` on a timer: `container` has no events and no `wait`, and being told is exact and costs nothing while idle.
    - It doesn't use the CLI's session for attached runs: a closed terminal kills the CLI, not the container, while `start.sh` knows when the agent really ends.
    - At start, the daemon reads `container ls` once: sandboxes already running keep the new daemon up (`daemon/daemon_process.rs:run`).
- A run that ends without reporting (`container kill`, a crash) still counts as running, so the daemon stays up; `daemon stop` ends it.

### When the daemon exits

When the daemon exits on its own, and what keeps it up.

- Unlike sbx's, the daemon exits 2 s after it's idle (`IDLE_EXIT`).
- The daemon is idle when no connection is open and no sandbox is running (see [Running sandboxes](#running-sandboxes)); its accept loop decides (`daemon/daemon_process.rs:run`).
    - The 2 s let a relaunch reuse the daemon, and end a daemon that never gets a request.
- The daemon stays up while any sandbox is running, attached or detached: see [Why a daemon](#why-a-daemon).

### Start and crash recovery

What a newly started daemon does with sandboxes left from a previous one.

- A sandbox whose container is gone stays in the registry: its next `run` creates the container again (see [Preparing a run](#preparing-a-run)).
- A sandbox gets this daemon's CA (`sandboxes/<name>/ca.pem`) and its proxy route when it's run (`sandbox/setup.rs:prepare`).
    - Sandboxes already running when the daemon starts (detached, from a daemon that exited) count as running and keep their ports relayed, but get no proxy route (`daemon/daemon_process.rs:run`).
    - A sandbox still running from a dead daemon read that daemon's CA when it started, so it has to be relaunched.
- The daemon reads nothing from the Keychain at start: a denied read there stopped the daemon (`daemon/daemon_process.rs:run`).
- A container started directly with `container start` has no proxy route: sandboxes must be run through the CLI.
- A rebuilt binary at the same path is used from the next daemon start; a running daemon keeps its code until it's idle.

### Egress proxy (`src/daemon/egress_proxy/`)

For handling credentials and network policies.

- The egress proxy listens on `0.0.0.0:3128` and accepts only the registered sandboxes' subnets (`daemon/egress_proxy/mod.rs:EgressProxy::start`).
    - It listens on `0.0.0.0` because a network's gateway address only exists while a container is attached.
- For each connection, the proxy finds the sandbox from the source IP, by subnet, and that sandbox's auths (`daemon/egress_proxy/mod.rs:serve`, `daemon/egress_proxy/mod.rs:ProxyState::route_for`).
    - A connection from an unknown source is dropped.
- For each CONNECT or plain request, the proxy applies the sandbox's [network policy](#network-policy), and answers a refused one with `403` (`daemon/egress_proxy/mod.rs:handle_proxy_request`, `daemon/egress_proxy/mod.rs:may_connect`).
- The proxy decides, for each connection, by host, at `CONNECT`, whether to intercept it or tunnel it; that's before any encryption, since the host is in the plain `CONNECT host:443` line (`daemon/egress_proxy/mod.rs:handle_proxy_request`).

| | intercepted | tunnelled |
|---|---|---|
| which hosts | the agent's credential hosts (an auth's `intercepted_hosts`) | every other host |
| TLS | two connections, the proxy in the middle: it decrypts, rewrites, encrypts again | one connection, agent ↔ server, end to end |
| the proxy sees | the requests and responses, in plain text | the host only; then encrypted bytes it copies |
| code | `daemon/egress_proxy/mod.rs:intercept` | `daemon/egress_proxy/mod.rs:tunnel` |

- The proxy intercepts the credential hosts because the credential is inside the encrypted traffic.
    - In requests, it replaces the placeholder token with the real one (`on_request`).
    - In token responses, it replaces the real tokens issued with placeholders before the agent sees them, and keeps the real ones (`on_response`).
    - So the sandbox never holds a real credential: see [Credential isolation](#credential-isolation).
    - Why not tunnel + header for credentials: in a tunnel the headers are encrypted. HTTPS means the agent and api.anthropic.com agree on the encryption keys with each other, end to end. Everything after the CONNECT line, request line, headers and body included, travels as ciphertext that only those two can read or produce. A tunnelling proxy sees only bytes it can't decode.
- The proxy doesn't intercept everything: nothing else needs it, and it would cost.
    - The network policy needs only the host, which `CONNECT` gives in plain text, so a connection is allowed or refused without decrypting.
    - Other programs don't trust our CA: only the agent is told to (`NODE_EXTRA_CA_CERTS`); `curl`, Python, `git` and package managers use their own trust stores, and pinned apps never accept it. `curl` to an intercepted host fails (exit 60) unless given `--cacert`.
    - A decrypting proxy sees everything in plain text: other tokens, `git` credentials, private data; tunnelling, the proxy never holds any of it.
    - Copying bytes is cheaper than decrypting, parsing and encrypting again.
- An intercepted connection is two TLS connections:
    - Agent → proxy: the proxy acts as the server, with a certificate for that host signed by our own CA; the agent accepts it because the sandbox trusts the CA (`daemon/egress_proxy/ca.rs:Ca::server_config`).
    - Proxy → the real server: the proxy acts as a client, trusting the public roots (`webpki_roots`), so it checks that it really reaches that host (`daemon/egress_proxy/mod.rs:upstream_tls_connector`, `daemon/egress_proxy/mod.rs:connect_upstream`).
    - Each daemon run makes one CA, and its private key never leaves memory (`daemon/egress_proxy/ca.rs:Ca::new`).
        - Each run rewrites `sandboxes/<name>/ca.pem`, and the agent reads it at each start (`NODE_EXTRA_CA_CERTS`) (`sandbox/setup.rs:write_ca_and_helpers`); an agent still running when the daemon restarts: see [Start and crash recovery](#start-and-crash-recovery).
- The proxy forwards a plain `http://` request untouched: credentials only travel over TLS (`daemon/egress_proxy/mod.rs:forward_plain`).
- Bodies stream through; a hook reads a body only where it must (the token endpoint).
- The TLS library is `rustls` with `aws-lc-rs` (rustls deprecates `ring`, which has no post-quantum key exchange); it costs ~1.5 MB and a C compiler at build time.
- The features it serves: [Credential isolation](#credential-isolation) and [Network policy](#network-policy).

### Host listeners (`src/daemon/host_listeners/`)

The services the daemon gives sandboxes on the Mac, besides the egress proxy.

- The host listeners serve what a sandbox asks of the Mac, apart from the agent's internet traffic, which goes through the egress proxy.
    - The container reaches only the Mac (`--internal`), so every service the sandbox gets from the Mac is one of these listeners.

| listener | port | the sandbox asks | container side |
|---|---|---|---|
| open-url | 3129 | open a URL in the Mac's browser; a login's callback forwarded back | `xdg-open`, `BROWSER` |
| clipboard | 3130 | the Mac clipboard's image; copy text to it | `xclip`, `wl-paste`, `wl-copy`; `clipboard-bridge` |
| file requests | 3131 | files from the Mac a prompt names, after a dialog | `file-request-hook` (prompt hook) |
| agent exits | 3132 | report the agent's exit code | `start.sh` |

- The daemon starts them all, each on its own thread (`daemon/host_listeners/mod.rs:start`).
- Each listens on `0.0.0.0:<port>`, for the same reason as the egress proxy.
- A listener finds who's asking from the connection's source IP: its sandbox, by subnet, from the proxy's routes (`daemon/egress_proxy/mod.rs:EgressProxy::sandbox_of`).
    - A connection from an unknown source is dropped, so only sandboxes the daemon runs are answered, and each listener knows which sandbox asked.
- The container reaches them at its gateway (`http://<gateway>:<port>`), not through the proxy.
- Each feature owns its whole path: its listener and port, and its container side, which `sandbox::setup` gets as `HostServices` (`sandbox/setup.rs:HostServices`, implemented by `daemon/host_listeners/mod.rs:HostListeners`):
    - `write_helpers` writes its helpers into `sandboxes/<name>/bin/`, first on the agent's `PATH`;
    - `container_env` gives its environment, set at `container create` (open-url's `BROWSER`);
    - `start_script_lines` gives its `start.sh` lines, run before the agent at every start (the clipboard bridge, the file-request hook, the exit report);
    - `run_agent_lines` gives the end of `start.sh`, which runs the agent and reports its exit (agent exits);
    - so adding a feature touches one file.
- `http.rs` is the minimal HTTP they all speak; a request is refused past its size limit or after 5 s (`daemon/host_listeners/http.rs:read_request`).
- Their dialogs on the Mac (`osascript`) are the file request's (`daemon/host_listeners/file_requests.rs:ask_to_copy`) and the [network policy](#network-policy)'s `ask`, for the proxy (`daemon/host_listeners/mod.rs:ask_to_connect`).
    - A dialog unanswered for 60 s is closed, as Deny (`daemon/host_listeners/mod.rs:run_applescript_dialog`).
- The features they serve: [Open URL](#open-url-open_urlrs), [Clipboard](#clipboard-clipboardrs) and [File requests](#file-requests-file_requestsrs); agent exits (below) is the daemon's own.

#### Agent exits (`agent_exits.rs`)

How the daemon learns that a sandbox's agent exited.

- `start.sh` reports the agent's exit code to the daemon's listener on `0.0.0.0:3132` (`daemon/host_listeners/agent_exits.rs:serve`, `daemon/host_listeners/agent_exits.rs:run_agent_lines`).
- The daemon then no longer counts the sandbox as running (see [Running sandboxes](#running-sandboxes)).
- With `--notify`, the notification is sent on this report: see [Detached run](#detached-run).
- With `--rm`, the sandbox is removed on this report: see [`run`](#run).

## Features

What a sandbox gives the user, each across the CLI, the daemon and the container.

### Workspace

How the directory a sandbox is created from is mounted into it.

- The directory `run` is launched from is mounted into the container at the same path, like sbx (`sandbox/setup.rs:create_container`, `sandbox/setup.rs:folder_mount`).
    - It's also the container's working directory: the agent starts there.
    - Its parent directories are empty placeholders: a sibling file on the Mac isn't visible.
- With `--ro`, it's mounted read-only: writes fail with `Read-only file system`.
- Read-write, the agent writes as `agent`, and on the Mac the files belong to the user.
- The workspace is fixed when the sandbox is created, like the agent, because mounts can't change after `container create`.
    - A `run` from another directory is refused; a `run` with a different `--ro` gets a warning, and the sandbox's own access is used (`update -a` changes it) (`sandbox/setup.rs:ensure_created`, `sandbox/sandbox_process.rs:warn_creation_settings_ignored`).
- It's mounted with `--mount type=virtiofs,source=<path>,target=<path>[,readonly]` and `-w <path>`.

### Volumes

Mounting the user's files or named volumes into a sandbox.

- `run -v HOST[:TARGET][:ro]` / `-v NAME:TARGET[:ro]` (`--volume`) adds the user's mounts, like `container create -v` / `docker run -v` (`sandbox/mod.rs:Volume::from_str`).
    - A volume is a host file or folder, or a named volume (`container volume create`); `-v` infers which, like `container`'s (`--mount` would need a type, and refuses files).
    - The target defaults to the host path: the same path in the container, like the workspace.
        - A file dropped from such a mount: see [File requests](#file-requests-file_requestsrs).
    - The CLI makes host paths absolute (`~`, `.` and `..` too), because they're stored in the registry and given again when the container is recreated, from wherever that runs (`update` runs from any directory) (`sandbox/mod.rs:Volume::resolved`).
    - Volumes count when the sandbox is created (see [`run`](#run)), and are given again when its container is recreated.
    - A target under ours (`/mnt/container-sandbox…`) or overlapping the workspace (either inside the other) is refused (`sandbox/setup.rs:ensure_target_is_free`).
    - `start.sh` gives a named volume's mount point to the agent's user if it can't write there (a new volume's root belongs to root).
    - A mounted file stops following edits saved by renaming (see the host agent config's mirror).
    - tmpfs isn't offered: it's empty again at every stop.

### Ports

Publishing a sandbox's ports on the Mac.

- `run -p [HOST_IP:]HOST_PORT:CONTAINER_PORT` publishes a sandbox's port on the Mac.
    - The daemon relays it while the sandbox runs: it listens on the Mac and connects to the container's IP (`daemon/daemon_process.rs:start_port_relays`, `daemon/port_relays.rs:start`, `daemon/port_relays.rs:relay`).
        - The Mac can reach a container on its `--internal` network, so no `container --publish` is needed.
        - The container's IP is looked up per connection, since it can change between starts (`sandbox/container.rs:container_ipv4`).
        - The host IP is `0.0.0.0` unless given, Docker's default, so the port is reachable from the network.
        - Only TCP is relayed, and stopping the sandbox ends the relays.
    - If a host port is in use, the run fails before the container starts (`can't publish …: Address already in use`).

### Network policy

Which hosts a sandbox may reach, and how the egress proxy enforces it.

- `run -n` / `--network POLICY` sets which hosts a sandbox may reach (`sandbox/network_policy.rs:NetworkPolicy::from_str`).
    - A policy is `ACTION:all`, or `ACTION:HOSTS:else-ACTION`: the first action applies to the listed hosts (comma-separated), the `else` one to every other host.
    - An `ACTION` is `allow`, `deny` or `ask`.
    - `all` is the only reserved word, and it takes no `else`.
    - The default is `allow:all`.
        - It isn't deny-all, like other sandboxes, because the sandbox holds no credential (placeholders only), so an injected agent can't steal one; what can leave is the workspace (and volumes, and copied files).
        - An allowlist doesn't stop that: the hosts it always ends up allowing (`github.com`, `npmjs.org`) carry data out too, and it costs a policy edit for each install, clone or lookup.
        - The policy is printed before every start; for a workspace with secrets, use `ask:all` or an allowlist.
    - For example: `allow:google.com,github.com:else-deny`, `deny:evil.com:else-allow`, `ask:all`.
- It's one value, not `--allow-host` / `--deny-host` / a default: an allow list only means something with `deny` or `ask` for the rest, and a deny list with `allow`; separate options would allow combinations that mean nothing.
- A policy is refused if it names the same action twice (`allow:x:else-allow`), or uses `all` in a list or with `else`.
- A listed host matches exactly; `*.example.com` matches its subdomains only, not `example.com`. Claude Code's sandbox `allowedDomains` and Docker's sandbox host lists work the same (`sandbox/network_policy.rs:host_matches`).
    - Matching is case-insensitive, and a trailing `.` is ignored.
- The agent's credential hosts (`intercepted_hosts`) are always allowed, because the agent can't work without them (`daemon/egress_proxy/mod.rs:may_connect`).
    - A `deny` or `ask` list naming one is refused (`api.anthropic.com is the agent's credential host: …`) (`sandbox/network_policy.rs:NetworkPolicy::ensure_lists_none_of`).
- `ask` shows an Allow / Deny dialog on the Mac, for that one connection (`daemon/host_listeners/mod.rs:ask_to_connect`).
    - For HTTPS, that's one dialog per CONNECT (a connection), not per request, because the requests in it are encrypted.
    - Only one dialog shows at a time: many connections queue rather than stack (`daemon/host_listeners/mod.rs:CONNECT_DIALOG_LOCK`).
    - A dialog unanswered for 60 s counts as Deny, like a file request's (`daemon/host_listeners/mod.rs:ask_allow_or_deny`).
    - It's the same for a detached sandbox: the dialog is on the Mac.
- Like ports, the policy is fixed when `run` creates the sandbox (a later `run` giving another one gets a warning), changed by `update -n`, and read when a run starts, for its proxy route (`daemon/daemon_process.rs:handle_request`).

### Credential isolation

How the real credential stays on the Mac while the sandbox only holds placeholders.

- A service auth is one service's credential, plus the rewriting that keeps it out of the sandbox (`credential/service_auth.rs:ServiceAuth`). It has:
    - a name (e.g. `anthropic`), which keys its credential in the Keychain;
    - its intercepted hosts: the hosts the proxy decrypts for it, decided at `CONNECT`; they're always reachable;
    - its credential, held in memory;
    - a request hook, which replaces the placeholder with the real credential on the way out;
    - a response hook, which replaces a credential the server issues with a placeholder on the way back, and returns the real one to be kept.
- An agent is its own service auth, plus how it runs in the container (`agent/mod.rs:AgentProvider`).
    - An agent has an image, a format for its session ids, and a startup script (its credential's placeholder, then the agent in that run's mode and session).
    - It also knows where its config is on the Mac and in the container, and whether a session exists: see [Config home and global settings](#agent-config-home-and-global-settings) and [Preparing a run](#preparing-a-run).
- A credential is an API key, or an OAuth login (access token, refresh token, expiry, scopes) (`credential/mod.rs:Credential`).
    - Its secrets are never printed, even in a debug log (`credential/mod.rs:Secret`).
- `agent::get(agent, api_key)` makes a new provider for each launch, so each holds its own credential (`agent/mod.rs:get`).
- `Claude` implements both traits; a service like GitHub would implement only `ServiceAuth`.
- A trait, not a config table, keeps each provider's differences in its own code.
- `intercepted_hosts` is decided at `CONNECT` because, once a connection is tunnelled, the proxy never sees its requests.
    - It's a list, not a check, so a network policy that lists one of them (`*.anthropic.com` too) can be refused.
- Each auth holds its credential in memory.
    - The Keychain keeps it only between launches:
        - under the service `container-sandbox` and the account `<sandbox name>/<service>` (`credential/keychain.rs:account`);
        - read once when a sandbox is added, if the auth has no credential (`daemon/egress_proxy/mod.rs:EgressProxy::add`, `credential/keychain.rs:load`);
        - written when a login or refresh issues new tokens (`daemon/egress_proxy/mod.rs:forward_intercepted`, `credential/keychain.rs:save`);
        - deleted by `rm` (`credential/keychain.rs:delete_credential`).
    - There's one entry per sandbox and service, so sandboxes never share a refresh token.
    - With `api_key: Some`, the auth is in key mode: the key is in memory only, never in the Keychain.
    - With `api_key: None`, it's OAuth; with nothing stored yet, the user runs `/login` in the container, and the proxy captures the login.

`Claude` (`src/agent/claude.rs`: the agent and its `ServiceAuth`; the egress proxy stays generic). The hooks: `agent/claude.rs:on_request`, `agent/claude.rs:on_response`, `agent/claude.rs:Claude::startup_script` (its OAuth file: `agent/claude.rs:credentials_file`):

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

- The placeholders are `sk-ant-oat01-proxy-managed` and `sk-ant-ort01-proxy-managed`.
- The startup script writes the credentials file rather than mounting it: a mounted file can't be replaced by a rename (`Device or resource busy`).

#### API key vs OAuth

How a run uses the user's API key or an OAuth login.

- It works the same as running `claude` on the host.
- The CLI resolves it from its environment on each `run` (`sandbox/sandbox_process.rs:run`):
    - with `ANTHROPIC_API_KEY` set, the real key goes to the daemon (in memory only, never in the Keychain), and the container gets `ANTHROPIC_API_KEY=<placeholder>`;
    - without it, the daemon uses the OAuth login from the Keychain, or the user runs `/login`;
    - `start.sh` exports the placeholder, written fresh for each run (`sandbox/setup.rs:prepare`, `agent/claude.rs:Claude::startup_script`).
- Interactively (not with `-p`), Claude asks once whether to use the detected key.
    - If the user approves, it's key mode: the proxy swaps the placeholder `x-api-key` for the real key.
    - If the user declines, it's OAuth: `/login` → the token endpoint → `on_response` issues an `OAuth` credential, and the auth switches from `ApiKey` to `OAuth`.
    - Claude remembers the choice in the container's `~/.claude.json`, so it asks once per sandbox.
- A `Credential` is one or the other: a decline replaces `ApiKey` with the issued `OAuth`.
- An OAuth login kept in the Keychain isn't used while the shell has a key; declining asks for `/login` again.
    - That's the same as on the host: `/login` always opens the browser, even with an active credential.
- Claude's own order, for reference: `ANTHROPIC_AUTH_TOKEN` > `ANTHROPIC_API_KEY` > `apiKeyHelper` > … > `/login` OAuth.
- The key isn't passed through `settings.json`'s `apiKeyHelper`: it would skip the approval prompt and outrank OAuth, which isn't the host experience.

### Detached run

Running a task in the background, and attaching to it later.

- Claude's mode follows the container's: started attached (`-a -i`), Claude runs as normal; started detached, Claude runs the task with `-p`.
- With `run … --detach <task>`, `start.sh` runs `claude -p --session-id <uuid> "<task>"` (or `--resume <id>`: see the session in [Preparing a run](#preparing-a-run)), and the container is started without `-a` (`agent/claude.rs:Claude::startup_script`).
    - `-p` is needed because Claude without it, with no one attached, just waits for input; with `-p` it works the task and exits, and the container stops.
- With `run --detach <task> --notify`, a macOS notification is shown when the task ends by itself (finished, or failed with its exit code) (`daemon/host_listeners/agent_exits.rs:notify`).
    - `--notify` works only with `--detach`, because attached, the user is at the terminal; without `--detach`, it warns and is ignored.
    - A stop the user asks for (`stop`, `rm`, `prune`, `daemon stop --force`, resuming here) doesn't notify: the daemon forgets the sandbox (or turns the notification off) before stopping it (`daemon/daemon_process.rs:forget`).
- Attaching to a running detached sandbox means stopping it, then resuming its session.
    - The reason: Apple `container` can't attach a terminal to a running container; it has no `attach`, and `container start -a -i` on a running one fails (`Error: attach is currently unsupported on already running containers`).
    - So the only way to get a terminal on it is to stop it, start it attached, and resume the detached run's session.
    - `run <agent> --name <name>` on a running detached sandbox asks before interrupting the task, then runs `container stop`, then `container start -a -i`, with `start.sh` running `claude --resume <session-id>` (`sandbox/sandbox_process.rs:run`).
    - The conversation is kept: Claude writes it to `projects/<encoded workspace>/` as it goes, the project folder shared with the host.
    - In-flight work is lost (a running tool call, a half-applied edit), and so are the processes the agent started.
    - A finished detached sandbox is stopped, so `run <agent> --name <name>` resumes the same session attached, with no stop needed.

### Agent Config home and global settings

How the host agent config is shared into a sandbox: what is shared, how, and from which config home.

#### Goal

What sharing the host agent config has to achieve.

- The sandbox's agent should work like the user's agent on the Mac: the same instructions (`CLAUDE.md`, rules), settings, skills, agents, commands and plugins, and the same sessions, so a conversation started on one side continues on the other.
- The sandbox must not be able to change the Mac's config: the Mac's agent loads it too, outside the sandbox.
- The sandbox can still have config of its own (its own skills, its plans), kept apart from the Mac's.

#### Design

The agent's config dir in the container is a folder of the sandbox's own, kept on the Mac. The Mac's shared files appear in it as symlinks to a read-only copy, which the daemon keeps in sync with the Mac while the sandbox runs (see [Host agent config sync](#host-agent-config-sync)); the project's sessions appear as a symlink to a read-write mount of the Mac's own project folder.

![](./agent-config.svg)

| what the agent gets | the Mac's config home | kept for the sandbox on the Mac (Application Support) | in the agent's config dir in the container | how it stays current |
|---|---|---|---|---|
| the Mac's, exactly, read-only: a file, or a folder whose files refer to each other (`Sharing::ReadOnly`) | the file or folder | a copy in `read-only-mirror/<name>/`, and a settings symlink to its mount in `sandbox-settings/<name>/<agent>/` | a settings symlink to the copy | the daemon watches the recorded config home, and updates the copy about 0.4 s after a change |
| the Mac's files beside the sandbox's own: a folder whose files stand alone (`Sharing::ReadOnlyPerFile`) | each file in the folder | a copy of each in `read-only-mirror/<name>/<folder>/`; the sandbox's own `<folder>/` in `sandbox-settings/<name>/<agent>/`, holding a settings symlink per Mac file, and the sandbox's own files | the folder: the Mac's files (symlinks, read-only) and the sandbox's own; on a name clash, the sandbox's own | as the first row; a file added or removed on the Mac gains or loses its symlink |
| the Mac's, read-write: a folder (`Sharing::ReadWrite`) | the folder | `mount-sources/<name>/…`, a symlink to it, and a settings symlink to its mount | the Mac's folder itself | the same files: nothing to sync |
| the sandbox's own: everything else in its config dir, including files the agent layers over the Mac's, such as its own settings | not shared | real files in `sandbox-settings/<name>/<agent>/` | the same files | the same files: nothing to sync |
| outside the config dir | not shared | — | the container's own (the image's), in the container's filesystem | lost when the container is recreated |

- The sandbox's own config folder, `sandbox-settings/<name>/<agent>/`, is mounted read-write at `/mnt/container-sandbox-config`, and the agent's config dir in the container is a symlink to it (`sandbox/setup.rs:config_dir_link_lines`).
    - What the agent writes there (plans, its own skills, …) is the sandbox's own: on the Mac, it survives container recreation and goes only with `rm`.
    - The user can add to one sandbox's config from the Mac (e.g. a skill), without starting it.
- The daemon places a settings symlink in that folder for each shared file or folder, pointing at its mount in the container (`sandbox/setup.rs:link_host_agent_config`, `sandbox/setup.rs:link_per_file`).
    - The symlinks point at container paths (`/mnt/container-sandbox-settings/…`), so they resolve only in the container.
    - A settings symlink never replaces a file, folder or symlink of the sandbox's own: the sandbox's own wins (`sandbox/setup.rs:place_link`).
    - They're placed before the agent first starts, because the agent creates `plugins/` and `projects/` if they're missing, and its own folder would then win over the symlink.
- Each agent declares what it shares from its config home: for each file or folder, its path on the Mac, its path in the agent's config dir in the container, and how it's shared (`agent/mod.rs:AgentProvider::host_agent_config_mounts`, `agent/claude.rs:Claude::host_agent_config_mounts`).

#### What is shared, and how

What Claude shares from its config home, how, and why.

| shared | how | why |
|---|---|---|
| `CLAUDE.md`, `settings.json`, `plugins/` | read-only, one symlink for the whole file or folder | the Mac's Claude loads them; the files in `plugins/` refer to each other (`installed_plugins.json`), so the folder goes whole |
| `rules/`, `agents/`, `commands/`, `skills/`, `output-styles/` | read-only, one symlink per file (in `skills/`, per folder) | the folder is the sandbox's, so it can add its own files beside the Mac's |
| `projects/<encoded workspace>/` | read-write | the project's sessions (and auto-memory) continue on either side |
| `settings.sandbox.json`, `plugins.sandbox/` | the sandbox's own; Claude layers the settings over the Mac's `settings.json` (`--settings`), and loads the plugins on top of the Mac's installed ones (`--plugin-dir`) | the sandbox's own settings and plugins (see [The sandbox's own settings](#the-sandboxs-own-settings), [The sandbox's own plugins](#the-sandboxs-own-plugins)) |
| `~/.claude.json`, `history.jsonl`, `ide/`, `shell-snapshots/`, `todos/` | not shared | the account and MCP env secrets; every project's prompt history; the Mac's own state |

- The shared config is read-only because the Mac's Claude loads it too, outside the sandbox; writable, a prompt-injected agent could write into it:
    - plugins and skills can carry hooks: shell commands, i.e. code run on the Mac, unsandboxed;
    - `CLAUDE.md`, rules, agents, commands, skills and output styles are instructions that steer the Mac's Claude.
    - So installing, updating or removing a plugin from inside the sandbox fails; it's done on the Mac, and the sandbox picks it up within a second.
- With one symlink per file, the sandbox's own files stay in the sandbox and never reach the Mac; on a name clash, the sandbox's own wins; a file deleted on the Mac loses its symlink.
- The project folder has the same name on both sides, because the workspace has the same path, so a session started in the sandbox resumes on the Mac, and the other way round.
    - The folder name is the workspace path with every UTF-16 unit that isn't an ASCII letter or digit replaced by `-` (e.g. `/tmp/a.b_c d` → `-tmp-a-b-c-d`), as Claude names it (`agent/claude.rs:project_dir_name`).
- `history.jsonl` isn't shared: it holds the prompt history of every project, and this project's conversations are already in its shared session files.

#### The sandbox's own settings

How a sandbox adds settings of its own over the Mac's `settings.json`.

- A sandbox can have its own settings, in `settings.sandbox.json` in its own config folder (`sandbox-settings/<name>/claude/` on the Mac), which the user edits directly; Claude layers them over the Mac's `settings.json` (`agent/claude.rs:SANDBOX_SETTINGS_FILE`).
    - The reason: a sandbox often needs settings the Mac doesn't, most often permissions (the sandbox exists to give the agent more freedom), or an `env` or hooks of its own.
- Claude layers them itself: they're passed with `--settings`, which Claude merges above the user's `settings.json` by its own rules (permission lists combine across levels, and a deny anywhere wins). We don't merge settings files ourselves.
    - So a sandbox adds to the Mac's settings; it can't remove anything from them, such as their hooks or deny rules.
- Claude reads only the last `--settings` it's given, so each run passes one: the sandbox's own settings, with our file-request hook added to its `hooks.UserPromptSubmit` in attached runs (`agent/claude.rs:Claude::startup_script`).
- The daemon reads the file when it prepares each run, so an edit takes effect at the next run (`sandbox/setup.rs:read_sandbox_settings`).
    - A file that isn't valid JSON, or isn't a JSON object, fails the run, naming the file.

#### The sandbox's own plugins

How a sandbox adds plugins of its own beside the Mac's installed ones.

- A sandbox can have its own plugins, in `plugins.sandbox/` in its own config folder (`sandbox-settings/<name>/claude/` on the Mac): each folder or `.zip` in it is one plugin, which Claude loads on top of the Mac's installed plugins (`agent/claude.rs:SANDBOX_PLUGINS_DIR`).
    - The reason: the Mac's `plugins/` is read-only in the sandbox, so `claude plugin install` there fails; a sandbox that needs a plugin the Mac doesn't have gets it this way.
- Claude loads them itself: the folder is passed with `--plugin-dir`, which loads each plugin in it for that session, without installing it (no `installed_plugins.json` entry).
- `start.sh` runs `agent.sh`, which passes `--plugin-dir` only if the folder exists in the container, checked at each start, so a folder created at any time is used from the next start (`agent/claude.rs:Claude::startup_script`).
    - It's checked in the container because that's where the agent's config dir resolves (see [The config dir: a symlink, resolved in the container](#the-config-dir-a-symlink-resolved-in-the-container)).
- The folder is the sandbox's, so the agent can write to it; a plugin it adds runs only in the sandbox's own Claude, and never reaches the Mac.
- The Mac's installed plugins can be turned on or off for the sandbox in `settings.sandbox.json` (`enabledPlugins`).

#### Read-only files: a mirror

How the read-only files reach the container, and why they're copied.

- The read-only files are copied into a mirror, `read-only-mirror/<name>/`, mounted read-only at `/mnt/container-sandbox-settings` (`sandbox/setup.rs:mirror_read_only_host_agent_config`, `sandbox/mirror.rs:sync`).
- They're copied, not mounted one by one, because a single-file mount breaks on a rename-save: an editor writes a temp file and renames it over the original, and the container then sees `No such file or directory`. A folder mount follows every save.
- They aren't mounted read-only straight from the Mac's config home either, not even as folders:
    - The whole config home can't be mounted, because it holds what isn't shared: every other project's sessions in `projects/`, and `history.jsonl`, the prompts of every project.
    - `CLAUDE.md` and `settings.json` are single files, so a mount of either breaks on a rename-save.
    - A shared folder may be missing at `container create` (e.g. no `rules/` yet), and a mount's source must exist then; created later, it couldn't be mounted.
    - Symlinks in the config home that point outside it (e.g. skills kept in a dotfiles repo) wouldn't resolve in the container, which sees only what's mounted; the mirror copies what they point at.
- The mirror follows the Mac's changes while the sandbox runs: see [Host agent config sync](#host-agent-config-sync).
    - Each sync adds, updates and deletes; a file is written aside, then renamed in, so it's never seen half-written; symlinks in the host agent config are followed, at most 16 levels deep, against loops (`sandbox/mirror.rs:sync_at`).
    - A sync runs under the sandbox's lock, and skips a sandbox removed meanwhile, which it would otherwise create again (`sandbox/setup.rs:sync_host_agent_config_locked`).
- A settings symlink is placed even if its file doesn't exist on the Mac yet: it resolves once the Mac has it.

#### Host agent config sync

How a running sandbox's copy of the host agent config is kept up to date.

- A sandbox's sync updates its mount sources, its read-only mirror and its settings symlinks from its recorded config home; see [Config home and global settings](#agent-config-home-and-global-settings) (`sandbox/setup.rs:sync_host_agent_config_locked`).
- The sync runs once in each run's `prepare`, before the agent starts, and then, while the sandbox runs, on changes (`daemon/host_agent_config_watcher.rs`).
- A watcher only triggers the sync; the sync itself reads everything again.
- There's one watcher in the daemon (FSEvents, through the `notify` crate), sending events to one daemon thread (`daemon/host_agent_config_watcher.rs:HostAgentConfigWatcher::start`).
- The watcher watches each config home a running sandbox uses, and the symlink targets that its shared files lead to outside it (`sandbox/setup.rs:host_agent_config_sources`).
    - It watches the home, not each shared file, because a path that doesn't exist can't be watched, and a shared file may not exist yet.
    - Sandboxes on the same home share one watch.
    - A symlink target outside the home is watched too, because a change inside it isn't under the home.
    - It watches folders by path, not files by descriptor, so a file replaced inside one (a rename-save) keeps being watched.
- Only events under a shared file or folder (what `host_agent_config_mounts` returns: `CLAUDE.md`, `settings.json`, `plugins/`, `skills/`, `rules/`, `agents/`, `commands/`, `output-styles/`) or under a symlink target trigger a sync (`daemon/host_agent_config_watcher.rs:triggers_sync`).
    - The rest of the home (`projects/`, `history.jsonl`, `todos/`) changes on nearly every agent turn, and triggers no sync.
- A sandbox is watched while its running entry lives, because the entry holds its watch (`daemon/host_agent_config_watcher.rs:HostAgentConfigWatch`).
    - When a run is prepared, its sandbox is watched and synced (`daemon/daemon_process.rs:handle_request`).
    - When its agent's exit is reported or it's stopped, its entry is dropped, and with it its watch; its home is unwatched if no other running sandbox uses it.
    - Sandboxes already running when the daemon starts are watched and synced (`daemon/daemon_process.rs:run`).
    - A config home switch, decided by the user in `run`, is read after `prepare` records it, never before.
    - A stopped sandbox isn't watched: its next `run` syncs it in `prepare`.
    - Each sync reads the sandbox's sources again, so a new symlink outside the home gets watched.
- When an event arrives:
    - its path is matched to the sandboxes whose sources it's under;
    - each such sandbox's sync is debounced: it runs 300 ms after the sandbox's last event, because an editor's save is several events (`daemon/host_agent_config_watcher.rs:WatcherState::schedule_sync`);
    - if a path was removed or renamed away and is still missing when the debounce ends, that sandbox's sync waits, rechecking every 50 ms for up to 1 s, because a replace can arrive as a remove and then an add, apart (`daemon/host_agent_config_watcher.rs:WatcherState::run_due_syncs`):
        - if the path comes back, it's synced as an update, and is never missing from the mirror in between;
        - if it's still missing after 1 s, the sync runs and removes it;
    - if FSEvents fell behind (its rescan flag), every watched sandbox is synced.

#### Read-write folders: a mount source symlink

How the project folder reaches the container read-write, and why through a symlink.

- A read-write folder (the project folder) is mounted from a mount source symlink, `mount-sources/<name>/projects/<encoded workspace>`, which points at `<config home>/projects/<encoded workspace>` and is repointed before each start (`sandbox/setup.rs:repoint_mount_sources`).
    - It's mounted at `/mnt/container-sandbox-read-write-settings/projects/<encoded workspace>`, and a settings symlink `projects/<encoded workspace>` points at it, like the read-only ones.
- It's a symlink because every container mount is fixed at `container create` (`container start` takes no options), but a mount's source path is resolved at every start, so repointing the symlink changes what the same container sees.
- It isn't a mirror because the sandbox writes sessions too, and a mirror is one-way.
- Read-write shares are folders only: one missing on the Mac is created (a mount's source must exist); an existing non-folder fails the run (`read-write setting <path> must be a folder`).
    - The reason: a single-file mount breaks on a rename-save, and a missing path doesn't say whether to create a file or a folder.

#### The config dir: a symlink, resolved in the container

How the agent's config dir in the container ends up at the sandbox's own folder.

- The agent's config dir in the container is resolved inside the container, the way the agent resolves it: for Claude, `${CLAUDE_CONFIG_DIR:-$HOME/.claude}`, evaluated by `start.sh` (`agent/claude.rs:Claude::config_dir_in_container`).
    - The reason: a mount's target is fixed on the host at `container create`, before the container's environment exists; so the sandbox's own folder is mounted at a fixed path of ours, and `start.sh` makes the config dir a symlink to it.
    - Nothing hardcodes the image's `HOME`.
- On the first start, the image's own config folder is moved into the sandbox's own folder without overwriting, then replaced by the symlink.
- `CLAUDE_CONFIG_DIR` isn't exported in the container: with it set, Claude looks for its main config at `$CLAUDE_CONFIG_DIR/.claude.json`, not the image's `~/.claude.json`.
    - The image ships `~/.claude.json` (`autoUpdates`, `installMethod`, …) and a backup of it in `~/.claude/backups/`.
    - With it exported, a new sandbox's first start warned `Claude configuration file not found … A backup file exists`, and the image's settings were ignored.

#### Which config home

Which config home a sandbox shares from.

- The config home is the folder on the Mac where the agent keeps its config, which a sandbox shares from; Claude's is `$CLAUDE_CONFIG_DIR` if set, else `~/.claude`, as Claude itself decides (`agent/claude.rs:Claude::config_home`).
- The CLI resolves it from the shell's environment on every `run`, like the API key, and the sandbox records it (`config_home` in its registry entry); the mirror and the project mount both follow the recorded one, so they stay consistent.
- Different config homes have separate sessions, sandbox or not (e.g. Xcode's bundled Claude vs Homebrew's).

##### Config home changes

What happens when a run's config home differs from the one the sandbox recorded.

- The sandbox records its config home, not its mounts: the mounts are derived from the config home, the agent and the workspace.
- The CLI compares this run's config home (new) with the recorded one (old) (`sandbox/sandbox_process.rs:choose_config_home`):

| old vs new | old exists | new exists | action |
|---|---|---|---|
| same | yes | — | use it |
| same | no | — | error, quit |
| different | no | yes | use new, warn: the old sessions can't be resumed |
| different | yes | yes | ask; warn that choosing new: the sandbox no longer sees its sessions |
| different | yes | no | use old, warn |

- The CLI asks before the container starts, attached or `--detach` alike.
- With no terminal (stdin not a TTY) when it would ask, the run fails.
- Switching to the new home drops the sandbox's last session id, because that session lives under the old home.
- If neither the old nor the new home exists, the run fails (not in the table above).
- A sandbox made before `config_home` was recorded adopts this shell's home on its next run; its container keeps the project mount it was created with, without a mount source symlink.

#### Attention

What the sharing can't protect against.

- Two Claudes writing the same session at the same time can corrupt it; that's any two (two terminals on the Mac too), not specific to the sandbox.
- A plugin whose hooks or MCP servers run macOS binaries doesn't work in the container, and a plugin saving its own data (`plugins/data/`) can't.
- `settings.json` is shared as is: secrets in its `env`, an `apiKeyHelper` (which outranks OAuth), and hooks or a `statusLine` pointing at macOS paths come along; [the sandbox's own settings](#the-sandboxs-own-settings) can add to them, not remove them.

### Open URL (`open_url.rs`)

Opening a URL from the sandbox in the Mac's browser, and forwarding a login's callback back into it.

- The rules come from sbx's `open-url@1` spec.
- In the container:
    - `xdg-open` on `PATH` and `BROWSER` point at the same helper (`sandboxes/<name>/bin/xdg-open`) (`daemon/host_listeners/open_url.rs:write_helpers`, `daemon/host_listeners/open_url.rs:container_env`).
    - The helper takes exactly one URL argument.
    - It POSTs the URL to `http://<gateway>:3129`, bypassing the proxy, and exits 0 only if the daemon accepts it.
    - If that fails, it prints the URL and exits 1.
- In the daemon, the listener on `0.0.0.0:3129` (`daemon/host_listeners/open_url.rs:serve`):
    - accepts only an absolute `http` or `https` URL with a host;
    - rejects other schemes, file paths, credentials in the URL, whitespace, control characters and backslashes (`daemon/host_listeners/open_url.rs:validate_url`);
    - opens it with a fixed opener, `/usr/bin/open <url>`: one argument, which can't be an option since it starts with `http` (`daemon/host_listeners/open_url.rs:open_in_browser`);
    - is bounded: 8 KiB, 5 s, one request at a time, at most one launch per second;
    - never logs URLs, which can hold login codes.
    - The restrictions are there because `open` also runs apps and files, so a container could otherwise get a script run on the Mac.
- A login's callback (`redirect_uri=http://localhost:<port>/…`, or `127.0.0.1`) is forwarded into the sandbox (`daemon/host_listeners/open_url.rs:localhost_callback_port`, `daemon/host_listeners/open_url.rs:forward_callback`).
    - The reason: the browser on the Mac redirects to the Mac's localhost, but the agent's callback server is in the container.
    - The agent listens on the container's loopback only (Claude: `127.0.0.1:<port>`), so it can't be reached by the container's IP.
    - The daemon listens on the Mac's `127.0.0.1:<port>` before opening the browser.
    - Each connection is bridged with `container exec -i <id> bash` and `/dev/tcp/127.0.0.1/<port>` into the container's loopback (`daemon/host_listeners/open_url.rs:bridge_into_sandbox`).
        - The bridge runs `exec 4<&0` first, because bash gives a background command `/dev/null` as stdin.
    - The callback is forwarded for 5 min (the login window), then closed.
    - Forwarding needs `bash` in the image.
    - sbx doesn't do this (its spec doesn't forward callbacks); here, no code needs pasting.

### Clipboard (`clipboard.rs`)

Giving the sandbox the Mac clipboard's images, and letting it copy text to the clipboard.

- Pasting text needs nothing: the terminal types it into the session.
- What doesn't cross by itself is a program reading or writing the clipboard directly:
    - pasting a screenshot into Claude: on Linux, Ctrl+V runs `xclip` / `wl-paste` (`TARGETS`, `--list-types`, then the image), and neither is in the image;
    - Cmd+V with an image: the terminal has no text to paste, so nothing happens; on the Mac, Claude then reads the image via `osascript`, which the Linux build doesn't;
    - copying out of the sandbox.
- In the container, `xclip`, `wl-paste` and `wl-copy` in `bin/` (on `PATH`) are one helper the daemon answers, at the same endpoints as `clipboard-bridge` (`CLIPBOARD_BRIDGE_PROXY_URL`, `CLIPBOARD_BRIDGE_WRITE_PROXY_URL`) (`daemon/host_listeners/clipboard.rs:write_helpers`).
    - Listing types gives `image/png` if the Mac clipboard has an image; reading `image/png` gives the PNG; writing sets the Mac clipboard.
    - Text reads aren't served: text pastes through the terminal.
    - With no image on the clipboard, the helpers answer as the real tools do (no types, exit 1).
- Also in the container, Docker's `clipboard-bridge` (github.com/docker/clipboardbridge, MIT; shipped in `sbx/claude`) serves agents that read the clipboard natively over Wayland (`arboard`).
    - It listens on the sandbox's Wayland socket (`wlr-data-control`), answers the agent's paste, and fetches the image from the host.
    - `start.sh` sets `WAYLAND_DISPLAY=wayland-0` and `XDG_RUNTIME_DIR=/tmp/xdg-runtime` (for the bridge and the agent), points the bridge at the daemon, and starts it if the image has it (`daemon/host_listeners/clipboard.rs:start_script_lines`).
- In the daemon, the listener on `0.0.0.0:3130` (`daemon/host_listeners/clipboard.rs:serve`):
    - answers `POST /_sbx/clipboard` `{"type":"image/png"}` with the Mac clipboard's PNG (`osascript`: `the clipboard as «class PNGf»`); an empty answer means no image (`daemon/host_listeners/clipboard.rs:clipboard_png`);
    - sets the Mac clipboard with `pbcopy` for `POST /_sbx/clipboard-write` `{"text":…}`, or the text as `text/plain` from the helpers (`daemon/host_listeners/clipboard.rs:set_clipboard_text`);
    - uses the same endpoints as sbx's proxy, so the bridge works unchanged;
    - never logs the contents.
- Claude's own `/copy` uses OSC 52 (the terminal sets the clipboard), so it works without the bridge in terminals that support it (iTerm2, Ghostty, kitty, WezTerm).
- attention: a sandbox can read the clipboard's image whenever it asks, not only on Ctrl+V (same as sbx).
- Dragged files are handled by [File requests](#file-requests-file_requestsrs).

### File requests (`file_requests.rs`)

Copying the Mac's files that a prompt names into the sandbox, after a dialog.

- A file dragged into the terminal only types its path, and outside the workspace that path doesn't exist in the container.
- Claude reads a dropped path itself, so there's no tool to stand in for, unlike `xclip`.
- A `UserPromptSubmit` hook handles it, in attached runs only (detached runs have no prompts to drop into).
    - The hook is registered through `claude --settings`, together with the sandbox's own settings (see [The sandbox's own settings](#the-sandboxs-own-settings)) (`agent/claude.rs:Claude::startup_script`).
    - `bin/file-request-hook` sends the hook event (`{"prompt": …}`) to the daemon unchanged and unpacks the response at `/` (`sudo tar -x`); it always exits 0, so it never blocks a prompt (`daemon/host_listeners/file_requests.rs:write_helpers`).
- In the daemon, the listener on `0.0.0.0:3131` handles one request at a time (`daemon/host_listeners/file_requests.rs:serve`, `daemon/host_listeners/file_requests.rs:handle_file_request`):
    - It finds the absolute paths in the prompt, as terminals type dropped files (`/a/b`, `/a/my\ file`, `'/a/b c'`, `"/a/b c"`); with trailing prose punctuation, it takes whichever spelling exists (`daemon/host_listeners/file_requests.rs:absolute_paths_in`, `daemon/host_listeners/file_requests.rs:mac_paths_in`).
    - It keeps the paths that exist on the Mac, outside the workspace.
        - A file dropped from inside a `-v` mount at the same path exists in the container, so it gets no dialog (paths are compared as real paths: `/tmp` is `/private/tmp`).
        - A file dropped from a mount at another target is copied, after a dialog, as from anywhere else.
    - It asks on the Mac every time: a dialog lists the paths (`choose from list`), the user chooses which to copy, none chosen at first, and Deny copies none (`daemon/host_listeners/file_requests.rs:ask_to_copy`).
        - It's one dialog per prompt with a choice per path, not a dialog per path: five paths would take up to 5 × 60 s, past the hook's 120 s.
        - `choose from list` can't close itself, so the daemon kills it after 60 s, and nothing is copied.
        - The answer comes back one path per line (a path can contain `, `, AppleScript's list separator) and is matched against the paths offered, so only those can be copied.
        - Earlier answers aren't remembered: the user decides each time, the same way.
        - A path the container has of its own that also exists on the Mac (`/etc/hosts`) asks too: answer Deny.
    - It sends the chosen ones as a tar archive, a folder whole, up to 512 MiB; the hook unpacks them at the same paths in the container (`daemon/host_listeners/file_requests.rs:size_of`, `daemon/host_listeners/file_requests.rs:send_archive`).
        - A path mentioned again later is asked again, and the Mac's current version replaces the earlier copy.
        - It's a copy because the container sees only what's mounted, and mounts are fixed when the container is created.
- Anything in the container can call the listener, not only the hook, so the dialog is the defence.
    - An injected agent asking for `~/.ssh/…` shows a dialog the user didn't expect: answer Deny.
    - There's no denylist: there's no user configuration to edit one in yet.

## Storage

What container-sandbox stores on the Mac.

### Application Support (`~/Library/Application Support/container-sandbox/`)

The app's own files: the daemon's, and each sandbox's.

- `daemon.sock` is the daemon's socket, and `daemon.log` its log (`paths.rs:daemon_socket`, `paths.rs:daemon_log`).
- `registry/<name>.json` and `locks/<name>.lock` are each sandbox's registry entry and lock: see [Sandbox Registry](#sandbox-registry).
- `sandboxes/<name>/` is mounted into that sandbox's container at `/mnt/container-sandbox`, and holds `ca.pem`, `bin/`, `start.sh` and `agent.sh` (`paths.rs:sandbox_dir`).
    - There's one per sandbox, so a sandbox can't read another's `start.sh`, which holds its task.
- `sandbox-settings/<name>/<agent>/` is the sandbox's own config folder (`paths.rs:sandbox_settings_dir`).
- `read-only-mirror/<name>/` holds the copy of the host agent config (`paths.rs:read_only_mirror_dir`).
- `mount-sources/<name>/` holds the mount source symlinks to the read-write folders of the host agent config (`paths.rs:mount_sources_dir`).
- `rm` and `prune` remove all of a sandbox's files (`sandbox/sandbox_process.rs:remove_sandbox`).

### Keychain

Where real credentials are kept between launches.

- The Keychain holds the real credentials, one entry per sandbox and service (`<name>/<service>`): see [Credential isolation](#credential-isolation).

## Code Structure

Where things are in the source, and the rules for placing them.

- `main.rs` parses the arguments (`command.rs`) and dispatches.
- `sandbox/` has everything about a sandbox; running one uses the daemon (its requests, the egress proxy's address, the host listeners' side of the container).
    - `sandbox_process.rs` runs `run`, `inspect`, `update`, `ls`, `stop`, `rm` and `prune`, as the CLI does them.
    - `setup.rs` creates a sandbox, recreates its container, and writes its host agent config and scripts for a run; the host's side in the container comes in as `HostServices`.
    - `registry.rs` reads and writes `registry/<name>.json`, one per sandbox; `lock.rs` allows one operation at a time per sandbox.
    - `container.rs` runs Apple's `container` CLI (states, inspect, network name).
    - `mirror.rs` keeps the read-only mirror of the host agent config.
    - `network_policy.rs` parses and matches the network policy (`--network`).
- `file_lock.rs` is the file lock the registry and sandbox locks use.
- `daemon/` is the daemon; it holds the egress proxy (with each sandbox's route) and which sandboxes run, passed as values to what uses them.
    - `mod.rs` has `DaemonRequest` / `DaemonResponse` and the re-exports.
    - `daemon_process.rs` is the daemon process, both ends: start, stop and status, each command's connection (`connect_to_daemon`, `open_session`, `close_session`), and the process itself (`run`: connections, requests composed from `sandbox::setup`, the egress proxy and which sandboxes run, idle exit).
    - `launchd.rs` does everything with launchd (the plist, registration, `launchctl`, `launch_activate_socket`).
    - `port_relays.rs` relays published ports.
    - `host_agent_config_watcher.rs` keeps running sandboxes' host agent config in sync with the Mac, on changes.
- `daemon/egress_proxy/` is the egress proxy every sandbox's traffic goes out through (`mod.rs`), and the CA it intercepts with (`ca.rs`).
- `daemon/host_listeners/` serves what sandboxes ask of the Mac; each feature owns its listener, its port and its container side (helpers in `bin/`, environment, `start.sh` lines).
    - `open_url.rs` opens URLs and forwards login callbacks.
    - `clipboard.rs` serves the Mac's clipboard.
    - `file_requests.rs` (with `file_request_hook.py`) copies files a prompt names.
    - `agent_exits.rs` receives the agent's exit, reported by `start.sh`.
    - `http.rs` is the minimal HTTP they all speak.
- `credential/` has credentials (`mod.rs`), a service whose credential the proxy injects (`service_auth.rs`), and the Keychain (`keychain.rs`).
- `agent/` has the agents a sandbox can run (`claude.rs`).
- `paths.rs` names the app's files; `shell.rs` writes shell scripts.
- A type lives with what owns it, wherever it's used: the module's own type in its `mod.rs` (`Sandbox` in `sandbox/mod.rs`, `EgressProxy` in `daemon/egress_proxy/mod.rs`, `Credential` in `credential/mod.rs`); a submodule's in its file (`Ca` in `daemon/egress_proxy/ca.rs`, `NetworkPolicy` in `sandbox/network_policy.rs`, `ServiceAuth` in `credential/service_auth.rs`).
    - Its `impl` blocks stay with the job they do.
- Visibility:
    - `pub`: used by the binary (`main.rs`, `command.rs`), or in the signature of something `pub`;
    - `pub(crate)`: used by other modules of the library, not the binary;
    - `pub(super)`: used only by the parent module;
    - nothing: everything else.

## CLI

Each command's behaviour, and why.

### `run`

Create a sandbox if needed and run its agent, attached or detached.

- `run <agent> [--name <name>] [--detach <task> [--notify]] [--ro] [-n <policy>]` creates the sandbox if it's missing, then starts it attached, or detached with `--detach` (`sandbox/sandbox_process.rs:run`).
    - `<agent>` is an `agent::get` name (`claude`, …), like `sbx run claude`.
    - Without `--name`, the sandbox's name is a new uuid.
    - `--name` has no short form, because `-n` is `--network`.
    - The agent is fixed when the sandbox is created, and kept in the registry.
    - For an existing sandbox, `<agent>` must match the registry, otherwise the run is refused (`sandbox/setup.rs:ensure_created`).
    - The reason: the container's image and its credential placeholders belong to that agent.
- `--ro`: see [Workspace](#workspace); `-v`: [Volumes](#volumes); `-p`: [Ports](#ports); `-n`: [Network policy](#network-policy).
- `--ro`, `-p`, `-v` and `-n` count only when `run` creates the sandbox, like `container create`'s options.
    - They're stored in the registry, and every later start (and a recreated container) uses them.
    - A later `run` giving other values gets a warning per option, and the sandbox's own are used; `update` changes them (`sandbox/sandbox_process.rs:warn_creation_settings_ignored`).
    - A different agent or workspace stays an error, because those decide which sandbox it is, not how it's set up.
    - `run` prints the sandbox's configuration (workspace and access, ports, volumes, network) before its container starts, and `ls` shows ports, volumes and network, so the user can decide between reusing a sandbox and creating one (`sandbox/sandbox_process.rs:print_configuration`).
- `--detach`: see [Detached run](#detached-run); `--notify`: see [Detached run](#detached-run).
- `--rm` removes the sandbox when this run's agent exits by itself (its task ends, or the user quits it); a `stop` the user asks for keeps it.
    - The sandbox is in the registry for the whole run, so `ls`, `stop` and `rm` see it; the mark (`remove_after_run`) is stored there too, so a restarted daemon still knows.
    - The daemon removes it on the agent's exit report (after the `--notify` notification, if any), as `rm --force` does: attached or detached, even if the terminal was closed (`daemon/host_listeners/agent_exits.rs:serve`).
    - It applies per run, like `--notify`: a later run without `--rm` clears it.
- The API key or OAuth login is resolved from this shell's environment: see [API key vs OAuth](#api-key-vs-oauth).
- The config home is resolved from this shell's environment: see [Which config home](#which-config-home).

### `inspect`

Show a sandbox's configuration.

- `inspect <name>` prints the sandbox's configuration, the same block `run` prints before starting it, without the daemon (`sandbox/sandbox_process.rs:inspect`).

### `update`

Change a sandbox's workspace access, volumes, ports or network policy.

- `update <name> [-a ro|rw] [-v …] [-p …] [-n <policy>] [-f]` changes those settings; each given one replaces the sandbox's own as a whole, and what isn't given is kept (`sandbox/sandbox_process.rs:update`, `sandbox/setup.rs:update`).
    - `-a` / `--access ro|rw` is one option with a value, not `--ro` / `--rw`; `run` keeps `--ro` (read-write unless asked).
    - `-v none` / `-p none` means no volumes / no ports; it must be alone (with other values, it's refused), and it's unambiguous, since a volume or port mapping always has a `:` (`command.rs:replacement`).
    - `update` is the only way to change them: `run` keeps behaving the same (they count when it creates the sandbox).
    - The workspace's access and the volumes are built into the container, so changing them rebuilds it now; a note says what's lost (what was installed in it, `~/.claude.json`).
        - A new container is created before the old one is removed, so a failure leaves the sandbox as it was.
    - Ports and the network policy need no rebuild: the next start reads them.
    - A running sandbox is refused (stop it first, or use `--force`, which stops it); the change isn't deferred to the next run, so errors show where the user made the change, not on a later (maybe detached) run, and nothing is left pending.
    - The CLI does it, without the daemon, so a rebuild's image download shows in the terminal (see [Preparing a run](#preparing-a-run)).

### `ls`

List every sandbox, with its settings.

- `ls` lists every sandbox, running or stopped: name (what `--name` sets), agent, status, session (resumed by its next `run`), created, access (`rw` / `ro`), ports, volumes, network and workspace (`sandbox/sandbox_process.rs:ls`).
- It reads the registry and `container ls` itself, and doesn't start the daemon.

### `stop`, `rm`, `prune`

Stop sandboxes, remove them, or clean up the stopped ones.

- `stop <name>` stops the container and keeps it (`sandbox/sandbox_process.rs:stop`).
- `rm <name>…` / `rm --all` removes the container, the network, the Keychain entries, the folders and the registry entry, as `sbx rm` does (`sandbox/sandbox_process.rs:rm`, `sandbox/sandbox_process.rs:remove_sandbox`).
    - There's one code path, `rm(names, force)`; `--all` only supplies every sandbox's name.
    - It keeps the images, like `container rm`, so the next `run` doesn't download them again; `prune` deletes them.
    - It deletes the container before its network, because `container network delete` refuses while a container refers to the network.
- `prune` runs `rm` on every sandbox that isn't running (a sandbox started meanwhile fails it, like `rm`), then deletes the agents' images no container uses any more (`sandbox/sandbox_process.rs:prune`).
    - The images we ever use are known, each agent's (`AgentProvider::image`), so they needn't be collected from the removed containers.
    - Whether an image is in use is checked first, against every container, ours or not, because `container image rm` deletes an image a container still uses: no refusal, the container keeps working, the image leaves the list (`sandbox/container.rs:images_in_use`).
    - It doesn't use `container image prune`, which deletes every unused image on the Mac.
- These commands don't start the daemon.
    - If it runs, `stop`, `rm` and `prune` first tell it to forget the sandbox (`DaemonRequest::Forget`: its proxy route and running entry), so a stop the user asked for doesn't notify (`daemon/daemon_process.rs:forget_sandbox`).
    - If it doesn't run, it holds nothing of the sandbox.

### `daemon`

Manage the daemon directly.

- `daemon start` / `stop` / `status` / `logs` / `run` work like `sbx daemon`.
    - `start` sets up the job if needed and starts the daemon now (`launchctl kickstart`); it still exits when idle (`daemon/daemon_process.rs:start_daemon`).
    - `stop` stops the running sandboxes first, then the daemon (`launchctl kill SIGTERM`) (`daemon/daemon_process.rs:stop_daemon`).
        - The sandboxes are stopped because they can't recover: the next daemon has a new CA (the agent read the old one at start), adds a sandbox's route only when it's run, and they held their credentials (an API key only in memory).
        - Their state is kept, and the next `run` resumes the session.
        - If a sandbox is running, attached or detached, nothing is stopped, with a warning (stopping would lose its work in progress); `stop --force` stops it.
        - Which sandboxes are running comes from `container ls`; nothing is kept in the registry.
    - `status` shows whether the daemon runs (its pid), its socket and its log (`daemon/daemon_process.rs:print_daemon_status`).
    - `run` is the daemon process, what the launchd job runs; it's hidden from help, because run by hand it fails (no socket from launchd).
