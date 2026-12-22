
# Container Sandbox CLI Command Reference

## Sandbox commands

### `container-sandbox run`

Runs an agent in a sandbox for the current directory, creating it if needed. Without `--name`, every run creates a new sandbox; to continue one, pass its name or UUID (see `ls`).

The current directory becomes the sandbox's workspace, mounted at the same path. The workspace is fixed when the sandbox is created: running an existing sandbox from another directory is refused. `--ro`, `-p`, `-v` and `-n` count only then: given again with other values, they're ignored with a warning (`update` changes them).

Attached (the default), an existing sandbox resumes its last session. If it's still working on a detached task, you're asked before that task is stopped. With `--detach`, the agent works on the task in the background and the sandbox stops when it's done; a sandbox that's already running is refused.

The agent's settings come from this shell's config. If it differs from the one the sandbox uses, you're asked which to use.

**Usage**

```bash
container-sandbox run [<options>] <agent>
```

**Arguments**

- `<agent>`: The agent to run (possible values: `claude`)

**Options**

- `--name <name>`: Name of the sandbox to create or continue (default: a new UUID)
- `-d, --detach <task>`: Work on the task in the background instead of attaching
- `--notify`: With `--detach`: show a notification when the task ends
- `-p, --publish <ports>`: Publish a port: `[HOST_IP:]HOST_PORT:CONTAINER_PORT` (host IP: `0.0.0.0`). Can be given more than once. When the sandbox is created (default: none, no port is published)
- `-v, --volume <volume>`: Mount a host path or a named volume: `HOST[:TARGET][:ro]` (target: the same path) or `NAME:TARGET[:ro]`. Can be given more than once. When the sandbox is created. A mounted file stops following edits saved by renaming (default: none, nothing outside the workspace is mounted)
- `-n, --network <policy>`: The hosts it may reach: `ACTION:all` or `ACTION:HOSTS:else-ACTION`, `ACTION` being `allow`, `deny` or `ask` (a dialog on this Mac per connection); `HOST` matches only itself (`google.com` isn't `www.google.com`), `*.HOST` only its subdomains: list both for both. The agent's own hosts are always allowed. When the sandbox is created (default: `allow:all`, every host)
- `--rm`: Remove the sandbox when its agent exits (not when it's stopped)
- `-r, --ro`: Mount the workspace read-only. When the sandbox is created (default: read-write)

**Examples**

```bash
# A new sandbox for this directory
container-sandbox run claude

# Create sandbox "api", or continue it (resumes its last session)
container-sandbox run claude --name api

# Create sandbox "docs" with the workspace read-only
container-sandbox run claude --name docs --ro

# Work on a task in the background and notify on finish; run --name api again to attach
container-sandbox run claude --name api --notify --detach "fix the failing tests"

# Publish port 3000 in the sandbox at port 8080 on this Mac
container-sandbox run claude --name web --publish 8080:3000

# Mount ~/data read-only at /data, and named volume "cache" at /cache
container-sandbox run claude --name etl --volume ~/data:/data:ro --volume cache:/cache

# Let it reach only github.com and its subdomains; deny every other host
container-sandbox run claude --name gh --network "allow:github.com,*.github.com:else-deny"

# Ask on this Mac before each connection
container-sandbox run claude --name careful --network ask:all

# Everything at once: a background task with a notification, the workspace read-only, port 8080
# published, ~/data mounted read-only at /data, only github.com and its subdomains reachable, removed when the agent exits
container-sandbox run claude --name api --detach "fix the failing tests" --notify --rm --ro \
    --publish 8080:3000 --volume ~/data:/data:ro --network 'allow:github.com,*.github.com:else-deny'
```

### `container-sandbox stop`

Stops a sandbox without removing it. Its state is kept: run it again (`run <agent> --name <name>`) to continue.

**Usage**

```bash
container-sandbox stop <name>
```

**Arguments**

- `<name>`: The sandbox's name, as shown by `ls`

**Examples**

```bash
# Stop sandbox "api", keeping it: run it again to continue
container-sandbox stop api
```

### `container-sandbox rm`

Removes sandboxes and their stored credentials. Their images stay, so the next run doesn't download them again; `prune` deletes them. Kept: the workspace, and the agent's sessions on this Mac.

While a sandbox to remove is running, nothing is removed: that would lose its work in progress. `--force` stops and removes it.

**Usage**

```bash
container-sandbox rm [<options>] <name> ...
container-sandbox rm [<options>] --all
```

**Arguments**

- `<name>`: The sandboxes' names, as shown by `ls`

**Options**

- `-a, --all`: Remove every sandbox
- `-f, --force`: Remove the sandboxes even if they are running

**Examples**

```bash
# Remove sandbox "api"
container-sandbox rm api

# Remove sandboxes "api" and "web"
container-sandbox rm api web

# Remove sandbox "api" even if it is running
container-sandbox rm api --force

# Remove every sandbox, stopping the running ones first
container-sandbox rm --all --force
```

### `container-sandbox prune`

Removes all stopped sandboxes, as `rm` does for each, then deletes the agents' images that no container uses any more. Running sandboxes are left alone; so are images that aren't an agent's. Kept: their workspaces, and the agent's sessions on this Mac.

**Usage**

```bash
container-sandbox prune
```

**Examples**

```bash
# Remove every stopped sandbox, then the agents' images no container uses
container-sandbox prune
```

### `container-sandbox ls`

Lists sandboxes.

**Usage**

```bash
container-sandbox ls
```

**Examples**

```bash
# List every sandbox, running or stopped, with its settings
container-sandbox ls
```

### `container-sandbox inspect`

Shows a sandbox's configuration.

**Usage**

```bash
container-sandbox inspect <name>
```

**Arguments**

- `<name>`: The sandbox's name, as shown by `ls`

**Examples**

```bash
# Show sandbox "api"'s configuration
container-sandbox inspect api
```

### `container-sandbox update`

Changes a sandbox's workspace access, volumes, ports or network policy; at least one must be given. Each replaces the sandbox's own as a whole; what isn't given is kept.

The workspace's access and the volumes are built into its container: changing them rebuilds it, losing what was installed in it. Ports and the network policy apply from its next start. A running sandbox isn't changed: stop it first, or use `--force`.

**Usage**

```bash
container-sandbox update [<options>] <name>
```

**Arguments**

- `<name>`: The sandbox's name, as shown by `ls`

**Options**

- `-a, --access <access>`: How the workspace is mounted: `ro` (read-only) or `rw` (read-write) (default: unchanged)
- `-v, --volume <volume>`: The volumes, replacing its own: `HOST[:TARGET][:ro]` or `NAME:TARGET[:ro]`; `none` for no volumes. Can be given more than once (default: unchanged)
- `-p, --publish <ports>`: The ports, replacing its own: `[HOST_IP:]HOST_PORT:CONTAINER_PORT`; `none` for no ports. Can be given more than once (default: unchanged)
- `-n, --network <policy>`: The network policy, replacing its own: `ACTION:all` or `ACTION:HOSTS:else-ACTION`; `HOST` matches only itself (`google.com` isn't `www.google.com`), `*.HOST` only its subdomains: list both for both (default: unchanged)
- `-f, --force`: Update the sandbox even if it is running

**Examples**

```bash
# Replace sandbox "api"'s ports with 8080 on this Mac to 3000 in the sandbox
container-sandbox update api -p 8080:3000

# Mount the workspace read-only and replace the volumes with ~/data
container-sandbox update api -a ro -v ~/data

# Remove all of sandbox "api"'s ports
container-sandbox update api -p none

# Let sandbox "api" reach only github.com and its subdomains
container-sandbox update api -n 'allow:github.com,*.github.com:else-deny'

# Change all four at once, stopping the sandbox first if it runs
container-sandbox update api --access rw --volume none --publish 3000:3000 --network ask:all --force
```

## Management commands

### `container-sandbox daemon`

Manages the sandbox daemon. The other commands start it automatically when they need it; it exits when idle.

**Usage**

```bash
container-sandbox daemon <command>
```

**Commands**

- `start`: Start the daemon
- `stop`: Stop the daemon and the running sandboxes
- `status`: Show the daemon's status
- `logs`: Show the daemon's log

### `container-sandbox daemon start`

Starts the daemon.

**Usage**

```bash
container-sandbox daemon start
```

**Examples**

```bash
# Start the daemon now (the other commands start it when they need it)
container-sandbox daemon start
```

### `container-sandbox daemon stop`

Stops the daemon, and the running sandboxes first: they can't work without it. Their state is kept; run them again to continue. The next command starts the daemon again.

While a sandbox is running, nothing is stopped: that would lose its work in progress. `--force` stops it.

**Usage**

```bash
container-sandbox daemon stop [<options>]
```

**Options**

- `-f, --force`: Stop the daemon even if sandboxes are running

**Examples**

```bash
# Stop the daemon, stopping the running sandboxes first
container-sandbox daemon stop --force
```

### `container-sandbox daemon status`

Shows the daemon's status.

**Usage**

```bash
container-sandbox daemon status
```

**Examples**

```bash
# Show whether the daemon runs, its socket and its log file
container-sandbox daemon status
```

### `container-sandbox daemon logs`

Shows the daemon's log.

**Usage**

```bash
container-sandbox daemon logs
```

**Examples**

```bash
# Print the daemon's log
container-sandbox daemon logs
```
