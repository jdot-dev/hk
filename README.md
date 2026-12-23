# HK

[![CI](https://github.com/jdot-dev/hk/actions/workflows/ci.yml/badge.svg)](https://github.com/jdot-dev/hk/actions/workflows/ci.yml)

HK runs groups of agent tasks from the terminal. Give each task a prompt, dependencies and a way to check the result. HK limits concurrency, tracks which model answered, and saves per-task receipts so you can inspect the run later.

![HK Compose showing a four-task dependency graph, a worker picker and the prompt for the selected task](docs/compose.png)

*Compose in the Tide theme, rendered from the built-in demo.*

## Try it without a model

Use Linux with stable Rust, a C toolchain and `pkg-config`. Build the workspace so the worker and mock server sit beside `hk`.

```sh
git clone https://github.com/jdot-dev/hk.git
cd hk
cargo build --locked --workspace --bins
hk=./target/debug/hk
"$hk" tui --demo --screen compose --theme tide --size 112x32
```

The demo prints one frame using synthetic data. To run four real worker processes against a local mock, with at most two active at once, use the same shell.

```sh
work=$(mktemp -d)
"$hk" bench --tasks 4 --concurrency 2 --mode subprocess \
  --latency-ms 10 --turns 1 --out "$work/bench.json"
```

Look for `"success":true`, `"total_model_requests":4` and `"receipts_verified":4`. This measures the supervisor and workers. Model quality and provider latency are outside the benchmark.

## Preview your first swarm

```sh
"$hk" swarm init "$work/plan"
"$hk" swarm run "$work/plan" --check
```

Open `pool.json` and `tasks.jsonl` inside the plan directory. The example asks a worker to review an unlimited retry policy. The preview shows which routes can handle it and which content may leave your machine. `unchecked` means the preview skipped network probes.

For a real review, give HK **one decision and the files needed to make it**. The [two-file walkthrough](docs/swarm.md#1-inspect-the-prompt-offline) compares a retry function with its contract. HK checks the lines a worker cites and flags defects and missing evidence. For questions with a known answer, use a [private reference](docs/swarm.md#check-a-known-answer).

| To do this | Start here |
| --- | --- |
| Compose tasks and inspect a dependency graph | `hk tui`, then **2** |
| Check loaded Basalt models and their usage | `hk basalt models` and `hk basalt usage` |
| Run a dependency graph with native workers | `hk run --help`, then `hk status RUN` |
| Schedule a pool, resume work, or review receipts | [Swarm guide](docs/swarm.md) |
| Send approved tasks through a local RattleRoute listener | [Gateway setup](docs/swarm.md#use-rattleroute) |
| Let another agent or script inspect or run a plan | [MCP and local HTTP](docs/clients.md) |
| Use an existing Hermes profile or OpenCode installation | `hk hermes --help` or `hk opencode --help` |

`hk` with no arguments opens the live interface in a terminal. It reads configured local sources, which can include agent session metadata, and can contact local services. See [the terminal guide](docs/terminal.md) before using it on a shared screen.

## Where the boundaries are

The kernel, native worker and terminal UI are Rust. Hermes, OpenCode, Basalt and [RattleRoute](https://github.com/jdot-dev/rattleroute) are optional. HK can run entirely against the mock. It ships without models, keys or a hosted quota.

In `hk swarm`, files are private by default. Cloud routing requires an eligible task, a compatible route and an explicit `--allow-cloud`. Other commands, including external agent launches, have their own permissions. Treat run directories and prompts as private. Read [Security](SECURITY.md) before giving workers access to files.

[Contributing](CONTRIBUTING.md) · [MIT license](LICENSE)
