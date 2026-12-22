# Working on HK

Build from the repository root on Linux with stable Rust. Keep the worker and mock binaries beside `hk` so subprocess tests exercise the same checkout.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --bins --locked
cargo test --workspace --locked
```

For a focused change, try `cargo test --locked -p hsk-super` with the affected crate. The three optional timing tests need an idle machine and an optimized build.

```sh
cargo test --workspace --release --locked -- --ignored --nocapture --test-threads=1
```

| If the change affects | Start in |
| --- | --- |
| Task formats, acceptance checks or dependencies | `hsk-types` and `hsk-plan` |
| Worker execution and model traffic | `hsk-leaf`, `hsk-llm` and `hsk-mock` |
| Scheduling, cancellation or receipts | `hsk-super` and `hsk-cli/src/swarm` |
| Profiles, session discovery or terminal screens | `hsk-hermes`, `hsk-sources` and `hsk-tui` |

Reproduce bugs with a temporary directory, synthetic inputs and a mock bound to an ephemeral loopback port. Keep tests independent of local profiles, provider accounts and installed agents. For a UI change, include a small demo snapshot or a rendering assertion. For a scheduling change, show what happens when a worker fails or the run resumes.

Describe the user-visible effect and the checks you ran in the pull request. Use [private reporting](SECURITY.md) for security issues.
