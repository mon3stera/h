# h

`h` is a small agentic coding CLI written in Rust. It connects an OpenAI
Responses-compatible or Anthropic-compatible model to a local coding
environment, where the model can inspect a repository, edit files, run
commands, search code, fetch web pages, and ask the user for decisions.

The project is under active development, so its configuration and internal APIs
may still change.

## Features

- Interactive terminal UI with streaming Markdown, syntax highlighting, diffs,
  tool activity, token estimates, and context usage.
- Clipboard image attachments for multimodal prompts, including keyboard and
  mouse removal controls.
- Headless mode for running a single prompt and printing the final response.
- Built-in tools for reading, writing, and editing files; searching with grep;
  fetching web pages; running Bash commands; and asking interactive questions.
- Blocking and background Bash commands, with persistent terminal sessions when
  `tmux` is available and a PTY fallback otherwise.
- Bounded tool output: long Bash, grep, and fetch results are saved to temporary
  files and presented as compact previews.
- Session archives and interactive resume support.
- Automatic context compaction and lightweight summaries for older tool output.
- Preservation of provider-native reasoning and tool-call history.
- Slash commands with prefix completion, including `/clear`, `/compact`, and `/fork`.
- Local Skill discovery compatible with h, Codex, Claude Code, and the common
  `.agents/skills` layout.
- Persistent user and project memory with bounded startup indexes and on-demand
  search, read, and write tools.
- Config-driven stdio MCP servers with automatic tool discovery and lifecycle
  management.
- Project and user instruction files for persistent guidance.

## What It Can Do

You can ask `h` to perform tasks such as:

- Explain an unfamiliar repository or trace a bug through the codebase.
- Implement a feature and update the relevant tests.
- Refactor code while preserving existing behavior.
- Run formatters, tests, builds, and other shell commands.
- Search source files and inspect large outputs without filling the context
  window.
- Fetch and summarize technical documentation.

## Requirements

- A recent stable Rust toolchain with Rust 2024 edition support.
- An OpenAI Responses-compatible or Anthropic-compatible API endpoint and
  model.
- A Unix-like operating system. The current Bash implementation uses Unix PTYs.
- `tmux` is optional, but enables the more capable persistent Bash backend.

## Installation

Build and install the binary from the repository:

```bash
cargo install --path .
```

For development, run it directly through Cargo:

```bash
cargo run --release
```

## Configuration

`h` reads its configuration from `~/.h/config.toml`. Create the directory and
configuration file before starting the CLI. Named profiles bundle an endpoint,
its model, and the reasoning effort; `profile` selects the default, and
`--profile <id>` overrides it for one run:

```toml
profile = "openai"
tool_summary_turn_interval = 8

[profiles.openai]
type = "openai"
name = "OpenAI"
base_url = "https://api.openai.com/v1"
bearer_token = "YOUR_API_KEY"
model = "gpt-5.6-sol"
reasoning_effort = "medium"
```

`reasoning_effort` accepts `none`, `minimal`, `low`, `medium`, `high`, `xhigh`,
or `max`. Provider support for individual values depends on the selected model
and endpoint. `context_window` and `auto_compact_token_limit` are optional
globally and per profile; a profile's values win, then the global ones, then
the defaults (`258000` / `220000`).

`compact_model` is optional per profile. When set, context compaction runs on
that model instead of `model` — useful to point the summarization step at a
cheaper or faster model while the conversation itself stays on `model`. It
falls back to `model` when unset.

Anthropic-compatible endpoints use `type = "anthropic"`. Set `base_url` to the
prefix before `/v1/messages`:

```toml
[profiles.deepseek]
type = "anthropic"
name = "DeepSeek"
base_url = "https://api.deepseek.com/anthropic"
auth_token = "YOUR_BEARER_TOKEN"
model = "deepseek-v4-flash"
reasoning_effort = "medium"
```

Use `api_key` instead of `auth_token` for endpoints that authenticate through
the Anthropic `x-api-key` header.

The bearer token is currently stored directly in the configuration file. Keep
the file private and do not commit it to a repository.

### MCP servers

Add stdio MCP servers under `[mcp.servers.<id>]`:

```toml
[mcp.servers.search]
command = "node"
args = ["/path/to/search-server.mjs"]
cwd = "/path/to/server"
tools = ["query", "fetch"]

[mcp.servers.search.env]
API_KEY = "YOUR_API_KEY"
```

Configured servers are enabled by default. Set `enabled = false` in a server
table to keep its configuration without starting it. By default, every
discovered tool is exposed. Set `tools` to an allowlist of remote tool names to
expose only that subset; startup fails if a configured name is not provided by
the server. Exposed tools are registered as `<server>__<tool>`, such as
`search__query`. Server and tool names must therefore contain only ASCII
letters, digits, underscores, and hyphens.

`h` fails startup when an enabled MCP server cannot start or list its tools,
rather than silently ignoring a configured integration. MCP subprocesses are
closed when the interactive or headless session finishes.

## Usage

Start a new interactive session:

```bash
h
```

Run one prompt without opening the TUI:

```bash
h -p "Explain the architecture of this repository"
```

Headless sessions print only the final response and are not archived.

Replace all default system prompt injection for a new session:

```bash
h --instruction "You are a focused Rust reviewer." -p "Review src/main.rs"
```

`--instruction` skips the harness prompt, persistent instruction files, Skill
catalog, Memory snapshot, and workspace information. Built-in and MCP tools
remain available. It cannot be combined with `--resume`.

Choose an archived session to resume:

```bash
h --resume
```

The picker only lists sessions recorded under the selected profile's protocol
and provider; sessions from another upstream are hidden, and resuming one by id
is refused. `--profile` scopes the resume: to pick from or replay a session
archived under another profile, name it explicitly:

```bash
h --profile deepseek --resume
h --profile deepseek --resume <SESSION_ID>
```

Resume a known session directly:

```bash
h --resume <SESSION_ID>
```

Inside the TUI:

- `Alt+Enter` submits the prompt; `Ctrl+Enter` and `Cmd+Enter` also work in
  terminals that support the Kitty keyboard enhancement protocol. Plain Enter
  inserts a newline.
- Paste an image with `Ctrl+V`. Attached images appear below the prompt as
  thumbnails with `[Image N ×]` labels and can be removed with their `×` button
  or with Backspace while the text is empty. Kitty, Sixel, and iTerm2 graphics
  are detected automatically, with Unicode half-blocks as the fallback.
- `Shift+Tab` focuses image attachments; Left/Right selects one, Backspace or
  Delete removes it, and Esc or Tab returns to text input.
- `Ctrl+G` toggles the Context sidebar when the terminal is at least 100 columns
  wide and 16 rows tall. It shows estimated token counts for the active system
  prompt, injected memory index, compartments, conversation, tool history, and
  tool definitions plus request framing. It refreshes at request boundaries
  and after compaction. Each percentage is a share of the estimated context
  in use, not of the model's full window. These estimates can differ from the
  context total anchored to provider usage in the footer.
- The turn indicator alternates between `h-ing...` and `Thinking...`, and
  describes active tool use with `Exploring...`, `Editing...`, or `Running...`.
- `Esc` cancels the active turn.
- `Ctrl+C` exits the application.
- `/clear` archives the current context and starts a new session.
- `/fork` saves the current session and continues in a new branch with the
  same conversation and compaction state. The parent ID is printed so you can
  return with `h --resume <PARENT_ID>`; branches are marked `[fork]` in the
  resume picker. Usage counters start fresh, and running subagents are not
  carried over. Forking a conversation does not fork the Git worktree.
- Submit `/btw <question>` with `Alt+Enter` to open a read-only tab that streams
  one answer using a snapshot of the main conversation at a turn boundary.
  It cannot call tools. The question and answer stay out of the main
  conversation and are not saved in an archive.
  The main conversation can continue while the answer streams. Click a tab or
  use `Ctrl+T` to cycle, `Esc` to return to Main without closing the tab, and
  `Ctrl+W` in a read-only tab to close it and stop any unfinished answer.
- Click a subagent’s bottom status row to open its conversation in a tab.
  The tab shows its recent transcript and live tool output. Type a follow-up
  and submit with `Alt+Enter` once it is idle; the same subagent continues with
  its existing context and tools. `Esc` returns to Main and `Ctrl+W` closes
  the view without stopping the subagent. Direct follow-ups do not wake Main.
- `/compact` manually compacts the current context into a structured Compartment.
- `/dream` runs Dreamer verification and fact promotion for the current session.

You can also run Dreamer directly from the CLI for one session or all idle
sessions with pending facts:

```bash
h dream
h dream --session <SESSION_ID> --profile <PROFILE>
```

## Skills and Instructions

`h` discovers `SKILL.md` packages from user and project directories under:

- `.agents/skills`
- `.claude/skills`
- `.codex/skills`
- `.h/skills`

The same paths under the user's home directory are also searched. Only Skill
metadata is injected initially; the model reads the full `SKILL.md` when a task
matches it.

Persistent instructions can be placed in `.h/AGENTS.md`, `~/.h/AGENTS.md`, or
`~/.claude/CLAUDE.md`.

## Project Structure

```text
.
├── src/                        CLI entry point, chorda session wiring, `h serve`, `h dream`, and logging
├── crates/h-core/              Agent runtime, context, providers, tools, Skills, and core plugins
├── crates/h-magic-context/     SQLite memory, §N§ paragraph control, async Compartments, and Dreamer plugin
├── crates/h-mcp/               MCP configuration, stdio clients, and chorda plugin
├── crates/h-tui/               Interactive terminal UI chorda plugin
└── extensions/h-vscode/        VS Code chat extension backed by `h serve`
```

Subsystems (core tools, startup prompts, `h-magic-context`, MCP servers, the
main agent loop, and the TUI/headless frontends) run as `chorda` plugins so
frontends and extensions can compose and intercept the runtime cleanly.

## Context & Memory (`h-magic-context`)

`h` persists session paragraphs (`§N§`), structured XML Compartments,
candidate `session_facts`, and curated `memories` in SQLite (`~/.h/h.db`, WAL
mode):

- **Paragraph control**: every message carries a session-monotonic `§N§`
  number. The model can fold obsolete messages with `ctx_reduce` (excluded
  from both active context and Organizer input) and recover verbatim original
  text anytime with `ctx_expand`.
- **Async Compartment compaction**: at 65% of `context_window`, a background
  Organizer compiles a structured XML Compartment (using up to 6 recent
  compartments capped at 1,800 chars each for continuity); at 80%, the active
  context swaps seamlessly to
  `[system][<project_memories>][c1..ck][tail]` (active compartments bounded to
  40,000 tokens, oldest archived first).
- **Memory & hybrid recall**: five categories (`ARCHITECTURE`, `CONSTRAINTS`,
  `CONVENTIONS`, `PREFERENCES`, `ENVIRONMENT`; only `PREFERENCES` is shared
  globally across projects) scored with decay-aware LRU/spaced-repetition
  (`S(t) < 0.15` auto-archived on injection; `<project_memories>` injected at
  startup and compartment swap-in with a 4,000-token cap). `ctx_search` runs
  bilingual ASCII+CJK SQLite FTS5 BM25 + optional `sqlite-vec` vector search +
  RRF fusion + optional `/v1/rerank`, restoring any recalled archived entry.
- **Background Dreamer**: verifies pending `session_facts` and stale signals
  using read-only project tools (`read_file`, `grep`) and promotes verified
  facts into `memories` via in-process idle timers, startup sweeps (with a
  multi-process SQLite lease lock), `/dream`, or `h dream`.

Optional `[context]` and `[memory]` tables in `~/.h/config.toml` customize
compaction thresholds, scoring parameters, `[memory.embedding]`,
`[memory.rerank]`, and `[memory.dreamer]`.

## Safety

`h` can execute shell commands and modify files without an approval prompt.
Run it only in directories and with API endpoints that you trust, and review
important changes before committing them.
