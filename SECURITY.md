# Security

Report a vulnerability [privately on GitHub](https://github.com/jdot-dev/hk/security/advisories/new). Include the commit, operating system, selected worker and a minimal reproduction using synthetic data. Remove keys, private paths, prompts and real session records. Security fixes target `main`.

## What to trust

- **Task files are executable configuration.** Read the route, tools, work directory, key variable, dependencies and output paths before running one. Use a dedicated directory and the smallest tool list that works. Use an isolated OS account or sandbox for untrusted projects.
- **Choose the client and its scope.** The [MCP and HTTP interfaces](docs/clients.md) let a trusted caller read an entire run’s answers, which may contain private inputs. With `--start-in` it can also consume the authorized budget. Restrict access to the pipes or the HTTP key. Keep the listener on loopback and never proxy it to a public network.
- **External agents control their own permissions.** Hermes and OpenCode may use profiles, tools and credentials that HK's native worker never sees. Review those settings before launch. A subprocess alone does not isolate a worker.
- **Verify the listener on each local port.** Check where it forwards requests. Only point a local route at a service you trust to keep prompts local. The [swarm sharing rules](docs/swarm.md#sharing-a-task) apply to `hk swarm`.
- **Outputs are untrusted.** A receipt helps detect changes to run evidence. It cannot establish correctness or prevent an actor with write access to the whole run from replacing that evidence. Keep plans, runs and environment files private.
- **Live screens can disclose data.** The UI reads configured local sources. Filters cannot recognize all sensitive names or prompt content. Use `hk tui --demo` for public screenshots and inspect exports before sharing.
