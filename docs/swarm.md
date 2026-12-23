# From a file to a reviewed result

Use `hk swarm` to schedule read-only work across a pool. A **plan** describes the inputs and eligible models. A **run** records the chosen routes, attempts, results and remaining allowances. Keep both directories private.

## 1. Inspect the prompt offline

From the HK checkout after the [workspace build](../README.md#try-it-without-a-model), give a worker a rule and the code that should enforce it.

```sh
umask 077
hk=./target/debug/hk
work=$(mktemp -d)
printf '%s\n' 'At most three attempts in total.' > "$work/contract.md"
printf '%s\n' 'def may_dispatch(used, limit):' '    return used <= limit' > "$work/retry.py"
"$hk" swarm init "$work/plan" --project "$work" \
  --goal 'When used and limit are both three, does may_dispatch enforce the contract?' \
  --file retry.py --file contract.md
"$hk" swarm run "$work/plan" --check
```

The preview should show one local task, `review-001`, with an evidence check. Open `tasks.jsonl` to see the question and both snapshots. A fourth attempt is possible because the function accepts equality. A useful review should catch the mismatch and propose `assert not may_dispatch(3, 3)`.

- Repeat `--file` for related inputs. Editing a source after initialization leaves its snapshot unchanged. Use `--separate` for unrelated reviews, one task per file with the same goal.
- Each file must be nonblank UTF-8 under the project directory, up to 64 KiB. Each brief allows up to 16 sources and 120 KiB after line labels and JSON encoding. Use a short excerpt when the whole file would exceed those limits.
- New review plans label each file line in the worker prompt. For `12|return value` the worker cites line `12` and quotes `return value`. HK checks the quote against the original line and shows the original text with `--with-brief`. Exact-answer tasks keep the raw text. Existing plans still work. Run `swarm init` in a new directory to add labels.
- With a goal alone, put the facts in the goal. A worker can cite a line of that text using the path `goal`. With no goal or files, HK creates a synthetic retry example.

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

The summary verifies receipts and lists exceptions without printing the file contents or worker answers. The second command exposes one reply as `untrusted_answer`. Add `--with-brief` to see `untrusted_brief` with the exact question and frozen inputs. Treat both fields as data, including when passing them to another agent.

| Worker verdict | What HK checked | What the parent should do |
| --- | --- | --- |
| `PASS` | Every source has a matching line and verbatim quote. The answer describes actual and expected behavior and a verification step. | Check whether the evidence supports the conclusion. |
| `FAIL` | The same checks passed and the worker reports different actual and expected behavior. | Inspect the finding in the exception list. The review can be accepted while the code has a defect. |
| `UNKNOWN` | The worker describes the missing evidence. Any supplied citations must match. | Supply the missing fact or acknowledge the gap. Acceptance stays `null`. |
| No valid verdict | A required field or citation failed validation. | Inspect the rejected answer. Dependent work stays blocked. |

A citation must include the original path, a one-based line number and at least four consecutive characters from that line, or the entire shorter line. A valid quote can still support a wrong conclusion. HK does not run model-proposed commands or tests.

For custom tasks, `check_scope` distinguishes unchecked work, basic file or length checks, Markdown format, patterns, cited evidence and exact answers. Basic, format and pattern checks stay on the review list even if workers agree. With quality routing enabled, only exact answers and explicitly marked calibration patterns can affect routing. Holdouts, corrected tasks and citation checks never train the ranking.

A [client](clients.md) can follow `next_offset` with `--offset` and fetch individual answers. When every task finishes without rejection or execution failure, the summary includes a digest. Review any findings, gaps and disputes before recording a decision with `hk swarm approve RUN --digest DIGEST --reviewer NAME`. Resolve each disputed group with `--pick GROUP=TASK`. Approval rejects stale receipts and makes no model call.

## Check a known answer

```sh
printf '5\n' > "$work/expected.txt"
"$hk" swarm init "$work/quiz" --project "$work" \
  --goal 'What is two plus three? Return a single digit.' --expect-file expected.txt
"$hk" swarm run "$work/quiz" --check --repair-once
```

An exact check compares the entire reply with the reference after trimming outer whitespace. It suits short answers with one valid spelling. The reference stays out of the worker messages and correction hints. The local plan and supervisor artifacts **contain the reference**. Protect these directories and keep them away from other tasks with file access. HK rejects selecting the same file as both the reference and a source. Keep the answer out of the question and other inputs too.

`--repair-once` on **run** allows one more model request after an invalid citation, a malformed review or a wrong exact answer. Preview the extra allowance with `--check`. Pass the flag again on the actual run. Each attempt uses the normal route limits and a separate receipt. A correction receives a brief explanation of the failed check. A valid finding or evidence gap never triggers a rewrite. This option applies only to tool-free tasks with a single review or exact check outside evaluation sets. Resume honors the saved choice.

Dependent workers see each predecessor's check status, any validated review verdict, and a bounded excerpt. Long answers retain their beginning and end. When space allows, a clipped review also carries a short summary with citations and a verification step or the specific missing evidence. The middle can be missing. Inspect the original receipt before relying on a clipped handoff.

## Sharing a task

Use `--share-goal` and `--share-file` only for material the provider may receive, including paths. A private `--goal` or a single private file keeps the combined task local. Read the generated prompt. A task marked `hk.privacy=shareable` still needs `--allow-cloud` and an eligible provider. File tools or any private ancestor keep it local. The swarm rejects `write_file`. A tool-free task can save its answer in a result file.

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
