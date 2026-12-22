# Using the terminal

Use `hk tui --demo` for a single synthetic frame. Use `hk tui` for a live session. The live terminal follows the window size. **?** opens help for the current screen, **F2** changes theme, and **Ctrl+C** leaves the interface.

| Key | Screen | What to look for |
| --- | --- | --- |
| **1** | Fleet | Active workers, recent agent sessions, local inference and items that need attention |
| **2** | Compose | Task intent, work directory, worker, route, context and dependencies |
| **3** | Catalogs | Routes, profiles, skills and boards from the configured sources |
| **4** | Runs | Earlier runs, task status, events and results |
| **5** | Needs you | Items that need a decision or follow-up |

In Compose, use **Tab** to change fields, **Enter** to edit and **F6** to move between sections. **F7** previews the plan. **Ctrl+X** opens the launch review. Inspect the selected worker, route, work directory, context and costs before confirming. Planning with a live model can itself send prompts.

## Local configuration

The live UI creates `~/.config/hsk/tui.toml` on first use. `--config PATH` selects another file. The `hsk` prefix is also used by the Rust crates and the compatible `hsk` command.

The default sources include HK runs, Hermes, tmux, Codex, Claude and OMP session directories, skills and local HTTP catalogs. Missing tools need no installation for the demo. Inspect the generated config to change paths, private prefixes, exclusions, polling intervals and routes. For the complete set of fields, see [UI configuration](../crates/hsk-tui/src/config.rs) and [source settings](../crates/hsk-sources/src/config.rs).

The default local model endpoint is `http://127.0.0.1:9292/v1`. The router endpoint defaults to `http://127.0.0.1:20128/v1`. When the default configuration is generated, an existing `~/.config/environment.d/omniroute.conf` may be included as an environment file. Keep key values out of TOML. Use the configured variable names and keep any environment files private.

## Share a synthetic snapshot

```sh
hk tui --demo --screen compose --theme tide --size 112x32 \
  --snapshot-html compose.html
```

The same renderer powers text and HTML snapshots. Try `--screen fleet-dense` or `--screen compose-dag9` with `--demo` to try a busier layout. Live snapshots may include titles, paths and other private metadata. Inspect them before sharing.
