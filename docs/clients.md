# Run HK from another client

An MCP host can launch `hk mcp` over stdio. A script can call `hk serve` over loopback HTTP. Both work without a particular agent, profile or shared daemon. Each process serves **one trusted swarm plan or one existing run**.

## Choose what to share

| Launch arguments | MCP tools | HTTP routes under `/v1` |
| --- | --- | --- |
| `--plan PLAN` | `hk_preview` | `GET /preview` |
| `--run RUN` | `hk_status`, `hk_review` | `GET /status`, `GET /review` |
| `--plan PLAN --start-in NEW_RUN` | All three plus `hk_start` | All three plus `POST /start` |

Start with a [local plan](swarm.md#1-inspect-the-prompt-offline). HK loads the plan once at startup. Preview lists task IDs, eligibility and limits without probing models or returning the prompt. Restart the server to pick up plan changes.

`--start-in` grants permission to run a tool-free plan once and read the resulting answers. Choose a fresh directory in a private parent. Use `--wait` to keep waiting through busy periods or quota resets. The operator can enable [cloud sharing](swarm.md#sharing-a-task) with `--allow-cloud` or allow a budgeted correction with `--repair-once`. Clients cannot change these settings, choose paths, edit prompts, resume work or approve results.

## Connect over MCP

Set the command to the absolute path of `hk`. For offline preview, use the following arguments in a stdio client. Replace the example path with a plan you control.

```json
["mcp", "--plan", "/work/plan"]
```

Call `hk_preview` with `{}`. To grant one run, restart with `["mcp", "--plan", "/work/plan", "--start-in", "/work/run-1"]`. Call `hk_start` with `{}` and keep the session open. A first start returns `{"started":true}`. A repeated call on that session returns `{"started":false}` without submitting again.

Poll `hk_status` with `{}` until `active` is false. Check `phase` and `counts`. A stopped driver may have paused or encountered failures. Request `hk_review` with `{}` for a verified summary. Follow `next_offset` with e.g. `{"offset":25,"limit":25}`, or use `{"task":"review-001"}` to read one settled answer. The default page size is 25 and the maximum is 100. Each successful call returns structured JSON.

## Connect over HTTP

Supply a fresh random `HK_CLIENT_KEY` to the server and the trusted client through their environments. Use 32–512 ASCII letters, digits or characters from `-._~+/=`. Keep provider keys separate. Omit `--port` to let the OS choose one. HK reports its loopback URL on stderr.

```sh
hk serve --plan /work/plan --start-in /work/run-1 --port 18741
```

In the client shell, verify the listener and preview the plan before starting it. The helper keeps the key out of the command line. HTTP uses the same response fields as MCP.

```sh
base=http://127.0.0.1:18741/v1
hk_request() {
  printf 'Authorization: Bearer %s\n' "$HK_CLIENT_KEY" |
    curl --noproxy '*' --silent --show-error --fail-with-body --header @- "$@"
}
hk_request "$base/preview"
# Starts real work. Send an empty JSON object.
hk_request --json '{}' "$base/start"
hk_request "$base/status"
# After the driver stops
hk_request "$base/review?offset=0&limit=25"
hk_request "$base/review?task=review-001"
```

Use a non-browser client. Requests with `Origin` are rejected. A missing or invalid bearer key returns 401. A disabled route returns 404. A 409 can mean that the run has not started or that HK could not verify the requested evidence. Check the response and inspect the run before acting on a timeout.

## Disconnect and recover

Closing MCP stdin or stopping the server requests cancellation of its own active run. Closing an HTTP connection leaves the server running. Reconnect with `--run RUN` for read-only access. Use [the CLI](swarm.md#3-review-before-approval) to check interrupted attempts, resume deliberately or record approval.

Only grant run access to a client trusted with **all answers**, including private ones. An answer can repeat the input or contain malicious instructions. Treat `untrusted_answer` as data. Original briefs stay behind the CLI’s explicit `--with-brief` option.
