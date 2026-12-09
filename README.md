# Zeda

**Zeda is a fork of [Zed](https://github.com/zed-industries/zed) focused on one thing: keeping track of many AI coding agents running in parallel across many projects.**

If you run Claude Code (or another CLI agent) in several terminals across a dozen open projects, it is easy to lose track of which agent is still working, which one finished, and which one is stuck waiting for your permission. Zeda reworks the Threads sidebar so that this is visible at a glance. Everything else is stock Zed.

### What's different from Zed

**Live status for CLI agents in agent panel terminals** (available now)

Stock Zed only knows that a terminal exists. Zeda knows what the agent inside it is doing:

| Sidebar | Meaning |
|---|---|
| Spinner | The agent is working on a turn |
| Yellow warning | The agent is waiting for you (permission prompt or question). Hover to see what it asks for |
| Red cross | The turn failed (rate limit, API error, ...) |
| Accent dot | The agent finished while you were looking elsewhere |

- Rows show how long the agent has been in its current state (e.g. waiting for 4m), not the terminal's age.
- Hover a row to see what the agent is doing right now (e.g. `Now: Bash: cargo test -p agent_ui · 8m`), your last prompt and the agent's last reply.
- Statuses avoid false alarms: a turn that ends while background subagents still run stays "working"; a long-running tool (a build, a test run) is not flagged as stalled; an agent that crashes or is killed mid-turn shows as failed ("The agent exited in the middle of a turn"); a Codex permission request that Auto Review approves on its own never shows as waiting.
- A session started before the hooks were installed shows "No status" instead of looking idle.
- Collapsed projects show a spinner and a count of agents waiting for you, so a busy project is visible even when folded.
- You get a system notification and a sound when an agent starts waiting for you or finishes in the background. The notification is dismissed automatically once the agent resumes.
- Opening the terminal acknowledges a finished turn.

Status is reported by the agent itself through lifecycle hooks, not guessed from terminal output, so it is exact. Subagents and nested agents (e.g. `claude -p` run from a tool call) don't overwrite the status of the main agent.

**Setup (Claude Code and Codex):** click "Install Hooks" in the sidebar banner, or run `agent: install claude code status hooks` from the command palette, once. It adds a hook to `~/.claude/settings.json` that forwards Claude Code's lifecycle events to Zeda, and, if Codex is set up (`~/.codex` or `$CODEX_HOME`), the same hooks to the end of `~/.codex/config.toml`. Codex asks you to approve new hooks once ("Hooks need review", or `/hooks`). A Codex config that already defines its own `hooks` is left alone; the toast shows the command to add by hand. The hook does nothing outside of Zeda's agent panel terminals, never prints anything and never fails, so it is safe to keep when you also use other editors. Restart running Claude Code sessions afterwards. Open agents with "New Terminal" in the agent panel.

<details>
<summary>How it works</summary>

Every agent panel terminal gets `ZED_AGENT_TERMINAL_ID`, `ZED_AGENT_SOCKET` and `ZED_AGENT_CLI` in its environment. Claude Code hooks run `"$ZED_AGENT_CLI" --agent-hook`, which writes the hook payload to the instance's socket (inside the data directory, so separate instances never mix). `crates/agent_ui/src/terminal_agent_status.rs` maps events to states:

- `UserPromptSubmit`, `PreToolUse`, `PostToolUse` → working (tool calls in flight are tracked by `tool_use_id`)
- `PermissionRequest`, `Notification` (`permission_prompt`, `elicitation_dialog`, `agent_needs_input`), `PreToolUse` of `AskUserQuestion` → waiting for you
- `Stop` → done, or still working while `background_tasks` has running subagents or workflows (if they stay quiet for 5 minutes, the row says they may have finished)
- `StopFailure` → error
- `SessionStart`, `SessionEnd` → idle

Remote (SSH) projects don't get the hook environment yet: hooks running on the remote host can't reach the local socket.

</details>

**Runs next to stock Zed**

Zeda is a separate app (`Zeda.app`, bundle id `dev.zeda.Zeda`) with its own config (`~/.config/zeda`) and data (`~/Library/Application Support/Zeda`) directories, so it never touches your Zed settings, threads or extensions. On the first launch it copies your Zed settings, keymap, tasks, snippets, themes and prompts once; after that the two are independent. It is built from the dev channel, so it never auto-updates to an official Zed release ("Check for Updates" explains this instead). To update Zeda, pull the latest `main` and run `script/bundle-mac -i` again. A dev-channel build cannot download the remote server for SSH projects; status for remote agents is not supported yet anyway.

Build and install on macOS:

```sh
./script/bundle-mac -i   # builds a release bundle and installs /Applications/Zeda.app
```

**Needs Attention**

Above all projects, the sidebar lists every agent that needs you, in every window: agents waiting for your answer (longest wait first), failed turns, and agents that finished while you were elsewhere (newest first). Each row names its project; agents from other windows are marked and open their window on click.

- Each row previews the last exchange: `"fix the flaky sync test" → Fixed it, 3 tests pass.` A turn that ends with a question for you is marked "asked a question" and sorts above other finished turns (without an extra sound).
- Hover a row for actions: **Allow** / **Deny** answer a yes/no permission prompt without switching to the terminal (they press Enter / Escape in it, and only while the prompt is still on screen; otherwise they open the terminal), and **Not Now** puts the agent off until its state changes (for a finished turn: marks it as seen). The double check mark in the section header marks every finished turn as seen.
- System notifications include the permission asked for or the first words of the agent's reply.
- `cmd-alt-]` / `cmd-alt-[` (`ctrl-alt-shift-]` / `[` on Linux and Windows) jump to the next / previous agent that needs attention, from anywhere in the window.
- Coming back to Zeda after a few minutes away shows a summary, e.g. "While you were away: 2 finished, 1 waiting for you".
- Pressing Esc in Claude Code ends the turn without a hook; Zeda notices it from the terminal title and stops showing the agent as working. An agent that reports nothing for 5 minutes while working is flagged, in case it hung.

**Continue the conversation after a restart**

Zeda restores agent panel terminals after a restart, but a restored terminal starts a fresh shell, and `claude --continue` or `codex resume --last` pick the latest conversation in the folder, which is the wrong one when a project has several. Zeda remembers which conversation ran in each terminal (from the hooks) and, when you open the terminal again, offers it above the shell: "A Claude Code conversation was running here" with a **Resume** button that runs `claude --resume <id>` or `codex resume <id>`.

The `agent.terminal_session_resume` setting picks the behavior: `"prompt"` (default) shows the button, `"auto"` resumes as soon as the terminal opens (instead of `terminal_init_command`), `"off"` starts a plain shell. Exiting the agent yourself (`/exit`, Ctrl-D) forgets the conversation; quitting Zeda doesn't. For Claude Code terminals saved before Zeda remembered conversations, it looks the conversation up by the title Claude gave it (the terminal title, e.g. "✳ Fix login") in Claude's transcripts for that folder; a terminal whose title never got a conversation title (just "Claude Code") can't be matched.

**Pinned and colored projects**

Hover a project header and click the pin button (next to "+") to pin it to the top; right-click the header to pick one of eight colors from a row of swatches. Drag a project header onto another to reorder projects. Pinned projects come first; everything else keeps your manual order, so rows never jump around when an agent changes state. The color marks the header and every row of the project. Pins and colors follow the project into every window.

### Not done (yet)

- OSC 9 / 777 terminal notifications as a fallback for agents without hooks. The terminal parser Zed uses drops these sequences, so this needs a parser patch.
- Status for agents in remote (SSH) projects.
- Hooks for CLI agents other than Claude Code and Codex.

### Staying in sync with Zed

Fork changes are kept small and mostly in new files, so upstream Zed can be merged regularly:

```sh
git remote add upstream https://github.com/zed-industries/zed.git  # once
git fetch upstream
git merge upstream/main
```

---

## Zed

[![Zed](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/zed-industries/zed/main/assets/badge/v0.json)](https://zed.dev)
[![CI](https://github.com/zed-industries/zed/actions/workflows/run_tests.yml/badge.svg)](https://github.com/zed-industries/zed/actions/workflows/run_tests.yml)

Welcome to Zed, a high-performance, multiplayer code editor from the creators of [Atom](https://github.com/atom/atom) and [Tree-sitter](https://github.com/tree-sitter/tree-sitter).

---

### Installation

On macOS, Linux, and Windows you can [download Zed directly](https://zed.dev/download) or install Zed via your local package manager ([macOS](https://zed.dev/docs/installation#macos)/[Linux](https://zed.dev/docs/linux#installing-via-a-package-manager)/[Windows](https://zed.dev/docs/windows#package-managers)).

Other platforms are not yet available:

- Web ([tracking discussion](https://github.com/zed-industries/zed/discussions/26195))

### Developing Zed

- [Building Zed for macOS](./docs/src/development/macos.md)
- [Building Zed for Linux](./docs/src/development/linux.md)
- [Building Zed for Windows](./docs/src/development/windows.md)

### Contributing

See [CONTRIBUTING.md](./CONTRIBUTING.md) for ways you can contribute to Zed.

Also... we're hiring! Check out our [jobs](https://zed.dev/jobs) page for open roles.

### Licensing

Zed source code is licensed primarily under GPL-3.0-or-later, with Apache-2.0 components where marked.

License information for third party dependencies must be correctly provided for CI to pass.

We use [`cargo-about`](https://github.com/EmbarkStudios/cargo-about) to automatically comply with open source licenses. If CI is failing, check the following:

- Is it showing a `no license specified` error for a crate you've created? If so, add `publish = false` under `[package]` in your crate's Cargo.toml.
- Is the error `failed to satisfy license requirements` for a dependency? If so, first determine what license the project has and whether this system is sufficient to comply with this license's requirements. If you're unsure, ask a lawyer. Once you've verified that this system is acceptable add the license's SPDX identifier to the `accepted` array in `script/licenses/zed-licenses.toml`.
- Is `cargo-about` unable to find the license for a dependency? If so, add a clarification field at the end of `script/licenses/zed-licenses.toml`, as specified in the [cargo-about book](https://embarkstudios.github.io/cargo-about/cli/generate/config.html#crate-configuration).

## Sponsorship

Zed is developed by **Zed Industries, Inc.**, a for-profit company.

If you’d like to financially support the project, you can do so via GitHub Sponsors.
Sponsorships go directly to Zed Industries and are used as general company revenue.
There are no perks or entitlements associated with sponsorship.
