<p align="center">
  <img src=".github/media/banner.png" alt="KarryCode CLI" width="800">
</p>

<p align="center">
  <strong>A Rust coding agent for your terminal.</strong><br>
  Connect your model, review changes, and preview your work.
</p>

<p align="center">
  <a href="https://github.com/harzer228/KarryCode/releases/latest"><img alt="Latest GitHub release" src="https://img.shields.io/github/v/release/harzer228/KarryCode?color=76a987"></a>
  <a href="LICENSE"><img alt="MIT license" src="https://img.shields.io/badge/license-MIT-76a987"></a>
  <a href="#requirements"><img alt="Windows and Linux x64" src="https://img.shields.io/badge/platforms-Windows%20%7C%20Linux%20x64-39443f"></a>
  <a href="https://github.com/harzer228/KarryCode/actions/workflows/ci.yml"><img alt="CI status" src="https://github.com/harzer228/KarryCode/actions/workflows/ci.yml/badge.svg?branch=main"></a>
</p>

<p align="center"><strong>English</strong> · <a href="docs/README.ru.md">Русский</a> · <a href="#windows-resource-use">Benchmark</a></p>

## Quick demo

[![KarryCode demo showing installation, project selection, and a site preview](.github/media/demo.gif)](https://harzer228.github.io/KarryCode/demo/)

The demo shows a PowerShell install, `/cd`, model selection, and a local site preview. It uses a test model and compresses waiting time. [Play with sound](https://harzer228.github.io/KarryCode/demo/) · [Смотреть на русском](https://harzer228.github.io/KarryCode/demo/ru.html)
(Video is current as of KarryCode 1.3-beta.)

## Install

**Windows x64** (Windows PowerShell 5.1 or PowerShell 7)

```powershell
irm https://raw.githubusercontent.com/harzer228/KarryCode/main/install.ps1 | iex
karrycode
```

**Linux x64** (Ubuntu or Arch)

```sh
curl -fsSL https://raw.githubusercontent.com/harzer228/KarryCode/main/install.sh | sh
~/.local/bin/karrycode
```

**Cargo** (build from a GitHub release tag with Rust 1.100.0)

```sh
cargo install --git https://github.com/harzer228/KarryCode --tag v1.0 --locked
```

The scripts verify the downloaded file against the release's SHA-256 manifest. Repeat the install command to update. Windows adds `karrycode` to your user PATH. On Linux, add `~/.local/bin` to your PATH if you want to use the shorter command. [Binaries and checksums](https://github.com/harzer228/KarryCode/releases/latest)

## Development build

From a checkout of `main`, build with `cargo build --locked`. The executable is under `target/debug/`. [Changes in 1.0](CHANGELOG.md#10)

## Start a project

1. Run `karrycode` from a project folder or pass its path as the first argument. Use `/cd` to switch folders in the same conversation.
2. On first launch, the setup wizard asks for a provider, a connection and a default model. You can choose from the catalog or enter a model ID and its limits. If you skip setup or use an older release, add these later with `/provider` and `/model`.
3. Ask for a change, review the proposed actions, and open the preview link for a static web project.

| Command | What it does |
| --- | --- |
| `/permissions` | Manage chat mode and action approvals |
| `/plan`, `/code`, `/tasks` | Prepare and approve a plan, then track steps and verification |
| `/compact` | Summarize older messages to free context |
| `/config` | Review profile and project model configuration |
| `/creator`, `/extensions` | Build, test, review and manage local extensions |
| `/theme`, `/panels` | Switch theme, language, appearance packs and custom panels |
| `/setting` | Change language, theme, reply metrics (`Compact`/`Detailed`/`Full`/`Off`), desktop access, subagent limit and parallel requests per connection |
| `/skills` and `/mcp` | Discover skills and manage MCP servers |
| `/temporary`, `/overview`, `/header` | Toggle temporary chat, Overview rail, or compact header |
| `/undo`, `/cd`, `/sessions` | Revert the latest change batch, switch project folders, or switch chats |
| `/help` | List chat commands and key bindings |

### Interactive workspace, tabs, and shortcuts

The interactive TUI uses a unified two-column workspace: conversation feed and composer on the left, live **Overview** rail (Workspace file explorer, active tasks, changed files, and Context bar) on the right when the terminal is at least 100 columns wide.

- **Commands and mentions:** Press `Ctrl+P` (or `/` on an empty prompt) to search commands without erasing your current draft. Type `@` to attach project files, folders, skills (`✦`), built-in tools (`⚙`), or MCP tools as inline chips; click a chip to remove it.
- **Workspace explorer and Tasks:** Always-visible **Tasks** progress tracker in **Overview** automatically collapses a large **Workspace** file tree when tasks need room (or renders a compact `Tasks` dock in chat when `Workspace` is expanded or `Overview` is hidden). Expand folders, click `+` or a file to attach it to the chat (text, folders, images, or binary file references), and right-click any entry to open it in the system file explorer.
- **Sessions and parallel tabs:** Open tabs with `Ctrl+T` (or `+`), switch with `Alt+Left`/`Alt+Right` or `Alt+1`–`Alt+9`, close with `Ctrl+W`, and restore closed tabs with `Ctrl+Shift+T`. Background turns show status badges (`◉` running, `?` needs answer, `!` version conflict, `✓` finished) without stealing focus. While a tab is busy, `Enter` offers an explicit confirmation to queue the next message (click the queue banner to retract it).
- **Views, metrics, and controls:** Every AI reply displays a compact metrics footer (`duration · tok/s · tokens`, customizable in `/setting`), and `/compact` shows a live animated progress banner above the composer. Use left-hand shortcuts with `F`-key aliases: `Alt+D` (`F2`) details, `Alt+E` (`F3`) tools, `Alt+R` reasoning summary, `Alt+S` (`F4`) Overview/Feed, `Alt+A` (`F6`) Access mode (`Ask` / `Approve for me` / `Full Access`, press `Space` to set the default), `Space` in `/model` for default model, `Esc` twice to stop a turn, `Ctrl+A` to select all text, and `Ctrl+V` / `Alt+V` / `Shift+Insert` / `F7` to paste text in dialogs and text/images in the chat composer on Windows.
- **Conflict safety and process boundaries:** Edits check read-time file identity and SHA-256 versions before writing and present a three-way conflict review (`Compare`, `Refresh edit`, `Cancel`) rather than silently overwriting — even in `Full Access`. Write coordination and direct-process leases apply within a single KarryCode instance; external editors and separate KarryCode processes are not locked by the coordinator.
- **Legacy command aliases:** Previous slash names (such as `/providers`, `/models`, `/settings`, `/mode`, `/browser`, `/tools`) continue to work alongside the unified command catalog.

### Context and model tools

If interactive startup fails, KarryCode retries once in recovery mode when it can open the profile. You can also run `karrycode --safe` directly. It opens a temporary Chat only session with the saved default model and built-in UI. It skips TOML overrides, project instructions, extensions and MCP startup. The recovery session leaves saved chat history and snapshots untouched. If the profile cannot be unlocked or the terminal cannot draw the UI, a plain console displays the error and the profile path.

`/compact` asks the active model to summarize older messages. KarryCode can also attempt compaction automatically at about 85% of the estimated input limit or when a request already exceeds its budget. It replaces the older portion of the chat with a summary and keeps recent messages, preserving complete tool-call rounds. A saved chat then stores the compacted history.

The work plan stores a goal, constraints, acceptance criteria and step status separately from the conversation. It survives `/compact` and `/sessions`. `/cd` marks project steps for another check. `read_many` reads several files or ranges, `apply_patch` reviews a batch of unified diffs under the usual permission rules, and `read_tool_result` pages through a recent large result.

To give the agent standing preferences for project work, add a UTF-8 `agent-instructions.md` of up to 16 KiB alongside `models.toml`. KarryCode includes this text in project-work requests to the selected provider.

### Model configuration

Open `/config` to find `models.toml` in the profile directory, usually `%LOCALAPPDATA%/KarryCode` on Windows and `$XDG_DATA_HOME/karrycode` or `~/.local/share/karrycode` on Linux. The CLI can initialize this file from existing connections and models. It keeps credentials in the encrypted profile and uses the same settings in `/provider` and `/model`.

An example for a local OpenAI-compatible server listening on port 11434. Replace `local-model-id` with an installed model.

```toml
version = 1

[default]
provider = "local"
model = "local-model-id"

[providers.local]
name = "Local server"
url = "http://127.0.0.1:11434/v1"
protocol = "chat_completions"  # also responses or anthropic_messages
auth = "none"                  # use "profile" for a key set in /provider

[[models]]
provider = "local"
id = "local-model-id"
context = 32768
output = 4096
reasoning = "default"
```

In a project, put `version = 1`, `provider = "local"` and `model = "local-model-id"` in `.karrycode/models.toml`. Add optional limits and reasoning, then review the file through `/config`. Explicit chat selection takes precedence over the approved project file, then the profile default. `/model default` returns the conversation to that fallback order. Changes take effect on the next message. Editing an endpoint or protocol requires authorization for the new connection.

### Creator

Open `/creator` and describe a tool, skill, theme or panel. KarryCode can prepare a draft package and execute fixture tests after you preview the code. Installation shows the revision, diff, file access and scope. An installed tool is available on the next model call in the chat. Manage or restore approved revisions in `/extensions`. Use `karrycode --safe-ui` to recover the built-in layout and language. [Extension guide and translation-check example](docs/extensions.md)

## Scripts and CI

Use `-p` or `--print` to run one task in a fresh temporary chat. Pass `-` as the task to read it from stdin.

```sh
karrycode path/to/project -p "Add a test for the date parser"
karrycode -p - < task.md
```

PowerShell 7 can pipe a task from a UTF-8 file.

```powershell
Get-Content -Raw task.md | karrycode -p -
```

Set up the profile first. The run uses the approved project model or profile default and Approve for me rules. Progress and errors go to stderr, the final reply goes to stdout, and a completed reply returns exit code 0. Actions requiring confirmation are declined. Sandboxed commands, reversible project edits and eligible approved extensions may run automatically. The temporary chat and its plan stay in memory. `/skill <name> <task>` is available as a task. Menu commands require the interactive console.

On Windows, run under the account that owns the DPAPI profile. On Linux, use an available Secret Service keyring for unattended runs. Password-protected profiles require a terminal to unlock, and recovery from an unreadable snapshot requires interactive approval.

## Requirements

| Platform | Supported tools |
| --- | --- |
| Windows 11 x64 | CLI, browser tools, desktop control |
| Ubuntu and Arch Linux x64 | CLI and browser tools |

Browser automation uses an installed Chromium-based browser. With a cloud model, you need internet access and provider credentials. With a local model, start a compatible server separately, such as Ollama. KarryCode supports OpenAI Chat Completions, OpenAI Responses and Anthropic Messages. It is the standalone terminal agent in the [CarryCode ecosystem](https://github.com/harzer228/CarryCode).

## Tool comparison

Features depend on the platform and client. The Windows benchmark below measures resource use and time to the first interactive prompt.

| Criterion | KarryCode | Claude Code | Aider | Cline |
| --- | --- | --- | --- | --- |
| Implementation and startup | Native Rust executable | Distributed CLI | Python package | TypeScript CLI source and packaged binaries |
| Own or local models | Custom endpoints and compatible local servers | Gateways and compatible local servers such as Ollama | Custom providers and local servers such as Ollama | Custom providers and local models |
| Built-in live preview | Loopback server for static sites and optional Chromium tools | Dev-server preview in Claude Code Desktop | Browser UI for interacting with Aider. Project preview unverified | Browser tools for testing. Integrated CLI preview server unverified |
| Desktop control | Windows | Documented macOS computer use | Unverified | CLI desktop control unverified |
| Key storage | Encrypted local profile with OS-backed unlock or password | macOS Keychain or a permissions-protected credentials file | Environment variables, `.env`, or configuration files | Local secrets file with restricted permissions. CLI encryption unverified |

- [Claude Code gateways](https://code.claude.com/docs/en/llm-gateway) · [Ollama integration](https://github.com/ollama/ollama/blob/main/docs/integrations/claude-code.mdx) · [Desktop preview](https://code.claude.com/docs/en/desktop#preview-your-app) · [Computer use](https://code.claude.com/docs/en/computer-use) · [Authentication](https://code.claude.com/docs/en/authentication)
- [Aider package](https://github.com/Aider-AI/aider/blob/main/pyproject.toml) · [Local models](https://aider.chat/docs/llms/ollama.html) · [Browser UI](https://aider.chat/docs/usage/browser.html) · [API keys](https://aider.chat/docs/config/api-keys.html)
- [Cline CLI](https://github.com/cline/cline/blob/main/apps/cli/README.md) · [Local models](https://docs.cline.bot/running-models-locally/overview) · [Browser tools](https://cline.bot/install) · [Secret storage](https://github.com/cline/cline/blob/main/.clinerules/storage.md#storage-architecture)

## Windows resource use

**KarryCode used 14.1 MiB of RAM while streaming**, the lowest working set among the four CLIs in this test. Saving the encrypted conversation briefly raised its working set to about 270 MiB before it returned to about 14.3 MiB.

| CLI | Idle RAM, MiB | Streaming peak, MiB | Full-turn peak, MiB | Streaming CPU |
| --- | ---: | ---: | ---: | ---: |
| **KarryCode (1.2-beta development build)** | **12.3** | **14.1** | **270.2** | **0.075%** |
| Aider 0.86.2 | 200.2 | 248.2 | 248.4 | 0.387% |
| Claude Code 2.1.328 | 233.8 | 284.3 | 284.3 | 0.248% |
| OpenCode 2.2.5 | 414.7 | 523.0 | 523.0 | 0.326% |

Each value is the median of three runs on Windows 11 with an Intel Core i3-10105F. Every CLI streamed the same reply from a loopback test API. CPU percentages are relative to all eight logical CPUs. [Method, raw runs and reproduction](benchmarks/windows.md)

## Security & Privacy

- **Provider traffic.** KarryCode sends model requests to the connection you selected. Requests can contain the prompt, conversation context, attachments and tool results. The API key authenticates with that connection. Catalog requests go to the same provider.
- **Context compaction.** Automatic compaction and `/compact` send excerpts from the older conversation, including shortened tool results, to the active model to generate the summary.
- **Search, browser and MCP.** Web search sends your query to the search service selected in `/search`. Browser tools connect to the pages they open. Approved MCP servers can make their own requests. The built-in static preview listens on loopback.
- **Local credentials.** Keys and chat history live in an age-encrypted profile. The editable model file contains endpoints and limits. Windows uses DPAPI for the current user. Linux uses Secret Service when available or a profile password. While unlocked, the profile uses a protected local working directory.
- **Extensions.** Approvals bind a package's exact content and scope. Rhai code runs in a separate worker and receives JSON and explicitly listed files. External engines require AppContainer or Bubblewrap. Proposed writes use project permissions and conflict checks.
- **Desktop access.** On Windows, enable or pause desktop tools in `/setting`. Ask and Approve for me modes request consent on first desktop use in each chat. Full access grants consent when desktop tools are enabled. The model may receive window titles, UI elements or screenshots. Press `Ctrl+Alt+Shift+F12` to stop desktop control.

## Contributors

Special thanks to **[@Serj-Kir](https://github.com/Serj-Kir)** for his security, stability, and dialog paste contributions ([#7](https://github.com/harzer228/KarryCode/pull/7), [#9](https://github.com/harzer228/KarryCode/pull/9)) that helped shape KarryCode 1.0!

## Uninstall

On Windows, run:

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/harzer228/KarryCode/main/install.ps1))) -Uninstall
```

On Linux, run:

```sh
curl -fsSL https://raw.githubusercontent.com/harzer228/KarryCode/main/install.sh | sh -s -- --uninstall
```

Uninstalling keeps the encrypted profile for a later install.

[Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Changelog](CHANGELOG.md)
