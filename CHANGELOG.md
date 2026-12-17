# Changelog

## Unreleased

- Report a sandboxed command that leaves a project file in a form that cannot be applied, instead of dropping that change silently.
- Sync the profile folder after creating `profile-id.json`, so a crash during first setup cannot leave the encrypted profile without its keyring identity.
- Keep the provider's own text when it reports a stream error event that carries `message` instead of `error`.
- Show the provider's HTTP error body when the 8 KiB read ends inside a UTF-8 character.
- Import MCP servers from a Claude Code configuration larger than 1 MiB.
- Keep the tail of an MCP server's stderr when it exceeds 16 KiB and contains non-ASCII text.
- Truncate the header folder path by terminal cells, so wide characters no longer hide the folder name.
- Do not add an empty line to a copied selection when the mouse is released at the start of the next row.
- Do not read a project skill whose `SKILL.md` is a link, so a repository cannot send a file from outside the project to the model.
- Keep the steps of an unapproved plan when a `plan` call carries only `text`.
- Drop preview connections that do not finish their headers within 5 seconds instead of holding a worker and blocking shutdown.
- Show the provider's own text when it answers with a plain body instead of a stream, when a 502–504 response carries a message, and when a reply finishes empty.
- Fail a request with an error instead of panicking when a recorded tool turn no longer matches the chat history.
- Bound an MCP server's unread notifications and one line's size, so a server that floods its output cannot grow memory without limit.
- Count a shadowed MCP server once in the summary instead of once per row.
- Keep installing an extension when another instance installed the same revision first.
- Drop invisible bidi and zero-width characters from skill names and descriptions.
- Keep a skill inside its allowed folder across its whole path, at discovery and at loading, so a link above `.karrycode/skills` cannot pull a skill in from outside the project.
- Turn a tracked file into a deletion only when the isolated copy confirms it is gone, never when it was replaced by a link or cannot be inspected.
- Enforce the preview request deadline between chunks of arriving bytes, so a client trickling its headers is dropped mid-line instead of after it.
- Reject an oversized MCP server message as a whole and resume parsing at the next message, and stop reading the Claude Code configuration one byte past its size limit.
- Paste into dialog fields (provider connection, model settings, catalog search, command picker, questions custom answer, and text prompts) with Ctrl+V or Shift+Insert, not only into the chat prompt.
- Rename `Auto` access mode to `Approve for me`, require explicit confirmation for potentially dangerous shell commands, and persist the default access mode (`Space` in Access mode / `/permissions`) and default model (`Space` in `/model`).
- Fix Windows AppContainer sandbox execution for Windows PowerShell 5.1 (keep `ALL APPLICATION PACKAGES` for shell runs, mount `Work:` PSDrive inside AppContainer, reuse the profile per workspace, and skip >16 MiB binary artifacts and build cache dirs).
- Fix turn cancellation on Windows (process `Esc` key release before filtering events, stop the entire turn on `Esc`/`Ctrl+C` or `Stop turn` in 3-option approval cards, and propagate cancellation from probe/lease/command waits).
- Unify TUI keyboard navigation (`↑`/`↓` on vertical approval buttons, `PgUp`/`PgDn` and `Shift+↑`/`↓` scrolling, fix Russian layout confirmation bug, full cursor editing in forms/prompts, and left-hand `Alt+A/S/D/E/Q/X` shortcuts with F-key aliases).
- Show per-reply metrics (duration, tok/s, tokens) under every AI reply (default `Compact`, configurable in `/setting` as `Compact` / `Detailed` / `Full` / `Off`), parse cached & reasoning tokens across all protocols, and request `stream_options.include_usage` on Chat Completions with automatic fallback.
- Add an animated context compaction banner above the composer for manual `/compact` and auto-compaction with live shrinking progress, `Esc`/`×` cancellation, and a post-compaction savings summary.
- Always show the `Tasks` section in the right `Overview` rail, add collapsible & auto-collapsing `Workspace` file tree when tasks need space, and display a size-capped `Tasks` dock in chat when tasks overflow or `Overview` is hidden.
- Track actual last-round provider context tokens in the `Context` gauge (displaying live tokens + `%`, never stuck at `0%` on 1M-context models), fill the `/compact` progress bar left-to-right on real compaction progress without bogus target percentages on small-percentage contexts, relax `evidence` on unapproved ad-hoc `plan` task updates so `Overview → Tasks` updates reliably, support `Ctrl+A` select-all in the composer and text editors, and improve Windows clipboard image paste (`OpenClipboard` retry, `CF_DIBV5`, `BI_BITFIELDS`, `CF_HDROP`, `Alt+V`, and pasted/dropped local image paths).

## 1.3-beta

- Retry failed interactive startup in a temporary recovery chat. Use `--safe` manually to skip project config, extensions, MCP and tools.
- Keep diagnostics available in a plain console when the profile or terminal cannot open.
- Split the native agent into focused modules for commands, tool actions, files and provider requests.

- Keep a structured work plan through `/compact` and `/sessions`, review it through `/code`, and follow progress in `/tasks`.
- Add profile and project TOML model configuration in `/config` with encrypted, endpoint-bound credentials and per-chat selection.
- Add `read_many`, conflict-checked `apply_patch` and paged `read_tool_result`.
- Create and test local tools and skills with `/creator`. Approve exact revisions, then manage or restore them through `/extensions`.
- Add appearance packs, interface dictionaries, data-only panels and the `--safe-ui` recovery option.
- Run one task with `-p` or `--print`, including tasks read from stdin. The reply goes to stdout, progress goes to stderr, and the chat remains temporary.
- Compact older messages with `/compact` or automatically near the model's input limit. Keep recent messages and complete tool rounds.
- Give each model action its own named tool and argument schema. Continue accepting replies written for the legacy `project` tool.
- Open an explicit project folder even if the terminal's previous working directory was removed.
- Restore blocking mode on accepted preview sockets so Windows reads honor the configured timeouts.

## 1.2-beta

- Refresh the chat header, startup notice and command suggestions immediately when switching languages.
- Set a per-connection parallel request limit in `/setting`. The effective limit also accounts for the subagent setting and any cap observed from the provider.
- Configure a provider and default model with the first-launch wizard. The wizard supports keyless local endpoints and manual model setup.
- Build and verify Windows MSVC, Linux GNU and Linux musl assets automatically on release tags, with per-file SHA-256 checksums.
- Update the application icon, terminal mark and repository artwork.
- Document Windows memory and CPU usage with a reproducible comparison against Aider, Claude Code and OpenCode.

## 1.1-beta

- Continue long tool runs past the previous 24-step limit and clear the resume hint when work starts.
- Approve input on the built-in local preview in Auto mode. Search project text with regular expressions without launching a shell.
- Open chat links with a single click. Drag over the text to select and copy.

## 0.1.0-beta.1

- Standalone Rust agent with the `karrycode` command and one-command installers for Windows and Linux.
- Separate local encrypted profile with Windows DPAPI and Linux Secret Service or password unlock.
- Provider and model selection, workspace switching within a conversation, tools and Windows desktop control.
