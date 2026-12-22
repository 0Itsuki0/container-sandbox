# Container Sandbox

Container Sandboxes creates isolated sandbox environments (VM) for AI agents, powered by Apple container.

- Each sandbox is a container (on its own VM) with the directory it was created from mounted at the same path.
- The agent's credentials stay on the host mac.
- No file access outside of the current directory unless explicitly mounted.
- Custom network control.

## Demo

https://github.com/user-attachments/assets/7ff28858-ff1c-410a-b648-2ab576e844d6


## Mine vs Docker Sandbox

In addition to the differences on
1. the agent supported
2. what it is build on (aka: docker vs container)
3. local vs local + cloud

### Why mine is better

1. Host agent setting reflected (claude.md, agents, hooks, skills, and etc) + sandbox can add their own
    - docker sandbox hard codes their default ones. skills have to be managed manually separately
2. session synced between host and sandbox.
    - a conversation started from host and be continued within the sandbox and vice versa
3. Support file drag & drop into the terminal
4. Allow specific network access on prompt

### Where mine needs to catch up

> Only things I **do** want / think is useful.

1. Sandbox settings configurable thorough some configuration file. (instead of just CLI argument, for example, with JSON or TOML)
2. execute command directly on the sandbox container (`sbx exec`).
    - for example, for git login.
3. add agent config (skills, hooks, plugins) to sandbox without running it
    - I want it per sandbox though.
    - You can actually do it already by editing files in `Application Support/container-sandbox/sandbox-settings`, but I want a little more organized way of doing it.

## Where I am heading

In addition to the things I need to catch up above.

1. OAuth Credential handling for common services such as GitHub.
    - right now, I am only handling the agent login. Other ones still go directly into the sandbox.
2. Allow user to configure their own services for credential handling (oauth and API key) through the configuration file.
3. Credential handling for SigV4. (AWS I like you and hate you at the same time.)
4. Reflect host side highlight / file selection to agent in sandbox
5. Inter-sandbox (agents) talks. (A2A, but among sandboxed agents)
    - daemon-relayed messages (`send_message` / `read_messages`): controlled, logged, networks stay isolated, or
    - cooperating sandboxes share one network (direct, any protocol, exposes every service; attribution by container IP)

Maybe additional agents support?


## Perquisite

1. [`container`](https://github.com/apple/container) installed and is on the path.


## Installation

Download the signed binary directly from the [Releases](https://github.com/0Itsuki0/container-sandbox/releases).

## Basic Usage

For full CLI usage, please refer to the [command reference](./docs/command-reference.md)

### Launch an agent in a Sandbox

```bash
container-sandbox run claude --name my-sandbox
```

After the sandbox starts, sign in to an account with Claude subscription with `/login`.\
API key is also supported. If the host environment has API key configured, those will be read and used as credential.

_**OAuth Credentials or API key always stays on the host Mac.**_

To run detached, pass in the `--detach` flag. (Make sure the credentials are set up before running detached.)

The same command can also used for continuing a sandbox or attaching to a previously detached sandbox.

### Stop the agent / sandbox

For an interactive session, Control+C in the agent input prompt area.

For a detached session, the sandbox / agent will be stopped upon finishing the task. \
You can also stop it (interrupt the task) with

```bash
container-sandbox stop <name>
```


## Architecture

![](./docs/architecture.svg)

[Full architecture reference](./docs/architecture.md)
