# Container Sandbox

A sandbox for AI-agents build on top of Apple Container.

An analog of docker sandbox.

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




フォルダがどのように扱われるのか
Clone	読み取り専用	Sandbox内の専用clone
デフォルト	読み書き	マウントされたホストファイルを直接扱う

ネットワークアクセスがどのように制御されるのか
サンドボックス内でDockerコンテナを起動した場合、どこで動くのか



### Docker Reference

- docker sandbox: https://docs.docker.com/sandboxes/
- sandbox CLI: https://docs.docker.com/sandboxes-cli/
