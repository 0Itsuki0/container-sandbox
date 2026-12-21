# Container Sandbox

A sandbox for AI-agents build on top of Apple Container.

An analog of docker sandbox.

## Mine vs Docker Sandbox

In addition to
1. the agent supported
2. what it is build on (aka: docker vs container)
3. local vs local + cloud

### Where mine is better

1. Host agent setting reflected (claude.md, agents, hooks, skills, and etc) + sandbox can add their own
    - docker sandbox hard codes their default ones. skills have to be managed manually separately
2. session synced between host and sandbox.
    - a conversation started from host and be continued within the sandbox and vice versa
3. Support file drag & drop into the terminal

### Where mine needs to catch up

> Only things I do want / think is useful.

1. Sandbox settings configurable thorough some configuration file. (instead of just CLI arguments)
2. execute command directly on the sandbox container (`sbx exec`).
    - for example, for git login.
3. add agent config (skills, hooks, plugins) to sandbox without running it
    - I want it per sandbox though.
