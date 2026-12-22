# From a file to a reviewed result

Use `hk swarm` to schedule read-only work across a pool. A **plan** describes the inputs and eligible models. A **run** records the chosen routes, attempts, results and remaining allowances. Keep both directories private.

## 1. Inspect the prompt offline

From the HK checkout after the [workspace build](../README.md#try-it-without-a-model), try a review of this repository's README.

```sh
umask 077
hk=./target/debug/hk
work=$(mktemp -d)
"$hk" swarm init "$work/plan" --project . --file README.md
"$hk" swarm run "$work/plan" --check
```

The preview should show `review-001` as `local only`. Open `tasks.jsonl`. The path and file contents are embedded in the prompt at initialization. Editing the source later leaves that snapshot unchanged. Repeat `--file` for more inputs, each a project-relative UTF-8 file up to 64 KiB.

`pool.json` selects one Basalt slot at `http://127.0.0.1:9292/v1`. The default `auto` needs a suitable loaded model. Set the exact ID if selection is ambiguous. Each task needs a capability the model advertises in the plan, in this case `review`.

## 2. Check the service and run locally

These commands contact the configured local endpoint. The probe checks availability without sending the prompt.

```sh
"$hk" basalt models
"$hk" swarm run "$work/plan" --check --probe
```

Once the route is ready, the next command sends the prompt. Use a fresh output directory. Add `--wait` to keep the driver in the foreground through busy periods and quota resets.

```sh
"$hk" swarm run "$work/plan" --out "$work/run"
"$hk" swarm status "$work/run" --json
```

While the driver runs, `hk swarm watch RUN` opens a dashboard in another terminal. Closing that dashboard leaves the driver running. After a stop, `hk swarm resume RUN` uses the saved plan and reservations. Only use `--retry-interrupted` after checking the provider's records. Replaying unanswered work can repeat a request.

For a direct `hk basalt run`, use `hk basalt usage --run RUN` to count model response events offline. Without `--run`, usage comes from the loaded model and can include other clients.

## 3. Review before approval

```sh
"$hk" swarm review "$work/run"
"$hk" swarm review "$work/run" --task review-001
```

The first command verifies receipts and reports exceptions. The second exposes the worker's reply as `untrusted_answer`. Check the answer against the file. This example only checks that the answer contains at least eight bytes. A passing check says little about review quality.

A parent process such as Hermes can read the same JSON, follow `next_offset` with `--offset` and fetch individual answers. Once every task passes, the summary includes a digest. After reviewing, record the decision with `hk swarm approve RUN --digest DIGEST --reviewer NAME`. Resolve each disputed group with `--pick GROUP=TASK`. Approval rejects stale evidence and makes no model call.

## Sharing a task

Use `--share-file` in place of `--file` only for material the provider may receive, including the path. Read the generated prompt. A task marked `hk.privacy=shareable` still needs `--allow-cloud` and an eligible provider. File tools or any private ancestor keep it local. The swarm rejects `write_file`. A tool-free task can save its answer in a result file.

### Use RattleRoute

Choose a route when you create the plan. The default plan uses Basalt only. `--gateway-model` selects a single [RattleRoute](https://github.com/jdot-dev/rattleroute) listener without requiring Basalt or OmniRoute. For a mixed plan, add `--with-basalt`. Private `--file` inputs always need a local route.

Preview the synthetic retry example offline. Replace the placeholder with the listener's `RR_MODEL` when preparing a real plan. HK adds the `openrouter/` prefix.

```sh
"$hk" swarm init "$work/gateway" --gateway-model example/model-a:free --requests 4
"$hk" swarm run "$work/gateway" --allow-cloud --check
```

The plan points to `127.0.0.1:20138`. Use `--gateway-port` at initialization for a different port. Add `--require-rattle` to restrict this route to a gateway reporting an active checker. HK trusts the local listener's report.

For [live use](https://github.com/jdot-dev/rattleroute/blob/main/docs/hk.md), supply only `RR_CLIENT_KEY` to HK. Adding `--probe` to the preview checks the catalog without sending a prompt. Replace `--check` with `--out "$work/gateway-run"` to send the example. HK's four-request limit resets after 24 hours by default. The gateway's ledger remains independent and applies to every client.

To keep using OmniRoute alongside Basalt, choose `--router-model openrouter/example/model-a:free --requests 4` in place of `--gateway-model … --requests 4`. Use the full route ID for OmniRoute.

## Running native workers directly

`hk run --tasks INPUT --out RUN` accepts a JSONL file or a directory of JSON and TOML tasks. Choose **one** of the equivalent [JSON](../crates/hsk-types/examples/task.example.json) or [TOML](../crates/hsk-types/examples/task.example.toml) templates. Put it in its own task directory and set its absolute work directory, endpoint, model and key variable. The route receives the task directly, without the swarm's cloud eligibility checks. Start with a dedicated directory containing only disposable inputs.
