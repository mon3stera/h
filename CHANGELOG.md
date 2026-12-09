# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Click a subagent’s status row to watch its live transcript and send follow-ups
  in an independent TUI tab.
- `/btw <question>` streams a tool-free side answer into a temporary read-only
  TUI tab without adding it to the main conversation.
- `/fork` in the TUI branches the current conversation, including Compartment
  history, into a separately resumable session.
- Optional context sidebar in the TUI (`Ctrl+G`) with estimated token counts
  and shares for the system prompt, memories, active compartments, and other
  parts of the model context.

## [0.5.0] - 2026-12-09

### Added

- **`h-magic-context` plugin**: replaces the legacy Markdown `h-memory` crate
  with a pure `chorda` plugin backed by SQLite (`~/.h/h.db`, WAL mode):
  - Monotonic session paragraph numbers (`§N§`) with `ctx_reduce` (omits
    reduced paragraphs from Organizer input without changing the live context)
    and `ctx_expand` (verbatim recovery from SQLite).
  - Asynchronous Compartment compaction (65% background Organizer emitting
    validated `ORGANIZER_CONTRACT` XML with up to 6 continuity reference
    compartments ≤ 1,800 chars each; 80% seamless swap-in keeping the tail;
    40,000-token active compartment budget with oldest-first archival).
  - Five-category memory store (`ARCHITECTURE`, `CONSTRAINTS`, `CONVENTIONS`,
    `PREFERENCES`, `ENVIRONMENT`) with decay-aware scoring, `< 0.15`
    auto-archival, 4,000-token `<project_memories>` injection at startup and
    compartment swap-in, hybrid recall (bilingual ASCII+CJK FTS5 + optional
    `sqlite-vec` + RRF + optional `/v1/rerank`), and `ctx_memory` /
    `ctx_search` / `ctx_delete` tools.
  - Background Dreamer agent (read-only project inspection + session/memory
    tools) verifying and promoting `session_facts` and resolving stale
    memories, triggered via idle timer, startup sweep with SQLite lease lock,
    `/dream`, or `h dream`.
- **Background subagents**: start independent agents with explicit tool
  access, track progress, wait for results, or send follow-up work without
  losing their context. The TUI shows their status and recent activity.
- **On-demand tools**: use `tool_expand` to load rarely used tool schemas
  when needed instead of sending them on every request.
- **Runtime reasoning effort**: use `/effort` to change thinking effort
  without restarting the session.
- **Richer tool output**: long-running tools stream progress, tool results
  can carry images, and `Ctrl+O` switches between compact and verbose views.
- **Dedicated compaction model**: profiles may set `compact_model` so context
  compaction runs on a different model (typically a cheaper or faster one)
  instead of always using the conversation `model`; it falls back to `model`
  when unset. Both the OpenAI native compact endpoint and the model-based
  fallback, and the Anthropic summary request, run on the compact model.

### Changed

- **Unified `chorda` plugin architecture**: headless runs (`h -p`) now run
  through `AgentLoopPlugin` via `HeadlessPlugin`, sharing session assembly with
  the TUI and `h serve`; built-in startup system prompts (harness rules,
  instruction files, Skills catalog, workspace info) run as slot-ordered
  `chorda` plugins over `PromptSink` so prompt-cache prefixes stay
  deterministic across concurrent startup; and the legacy
  `Agent::with_internal_tools` entry point has been removed.
- **Stricter memory curation**: Dreamer promotes only durable knowledge
  that would be hard to rediscover, and avoids merging unrelated topics.
  The default Dreamer turn limit rises from 20 to 100.
- **Unlimited turn rounds**: a turn no longer stops after 100 provider
  requests; long agentic runs with many tool calls can continue as long as
  they make progress. The previous runaway backstop is removed.
- **Hundredths-precision cache hit rate**: the status-line cache statistic
  shows two decimals when the rate is fractional (`99.15%`), while whole
  rates stay compact (`87%`).
- **Archived session totals**: the session-wide token totals (input, output,
  cache reads, cache writes) are archived with the session and restored on
  resume, so the cache statistic picks up where the session left off instead
  of resetting.

- **Exact context counts from provider usage**: the context indicator and the
  archived token count now use the token usage the provider reports at the
  end of each request (`input_tokens` + `output_tokens`), instead of a local
  estimate of the serialized request. Messages appended after a report are
  estimated locally on top of the measured base, and the local estimator
  remains the fallback until the first report and for providers that do not
  surface usage. Because the same snapshot drives the auto-compact check, the
  pre-request threshold is now measured against near-exact counts too.
- **Prompt cache key for GPT-5.6+**: OpenAI requests now carry a stable
  `prompt_cache_key` (derived from the profile, model, upstream, and working
  directory) when the model supports it, so requests sharing the stable
  system prefix are routed consistently and use GPT-5.6's reliable cache
  matching. Older models and OpenAI-compatible gateways never receive the
  field.
- **Cache observability**: provider-reported cache reads (`cached_tokens`)
  and writes (`cache_write_tokens`) are now recorded per request and summed
  over the session. The status line shows the session cache hit rate plus
  total input, output, and written tokens in the bottom-right corner, next to
  the context indicator. OpenAI's write count is recovered from the raw
  stream event because the SDK type does not model it; Anthropic's
  `cache_read_input_tokens` / `cache_creation_input_tokens` map onto the same
  fields.
- **`--profile` now scopes `--resume`**: the two flags can be combined, so a
  session archived under a non-default profile can be picked and replayed by
  naming that profile (`h --profile deepseek --resume`). The picker filters by
  the selected profile's upstream, and replay is still refused when an explicit
  id does not match it.

### Fixed

- **OpenAI-compatible gateway responses**: tolerate missing metadata in
  streamed responses and missing output-text annotations during compaction.
- **Pipeline extension points in `AgentLoopPlugin`**: `AgentLoopPlugin` now
  attaches its kernel context to `Agent`, so `AgentPreRequest`,
  `AgentToolGate`, and `AgentPostStep` middlewares registered by sibling
  plugins fire during interactive, `h serve`, and headless sessions.
- **macOS `tmux` test path normalization**: trimmed trailing slashes on
  `env::temp_dir()` so the `tmux` shell-state test passes on macOS.

## [0.4.0] - 2026-08-01

### Added

- **IDE integration server**: `h serve` exposes a multi-session JSON-RPC API
  over stdio, including session creation, resume and attachment, streaming
  events, image prompts, cancellation, slash commands, and interactive Ask
  responses.
- **VS Code extension**: use `h` from a dedicated chat panel with streamed
  Markdown, tool cards, image paste, session management, slash-command
  completion, context usage, and configurable font size.
- **Named profiles and `--profile`**: each profile bundles its provider
  protocol, endpoint, model, reasoning effort, and optional context limits.
- **Legacy archive migration utility**: preserve one selected session created
  before upstream identity tracking by patching its profile identity, with a
  dry-run option before the utility prunes the remaining archives.

### Changed

- **Profiles**: `[providers.<id>]` is now `[profiles.<id>]`, and each profile
  carries its own `model` and `reasoning_effort`. `context_window` and
  `auto_compact_token_limit` may be set per profile (optional) and fall back
  to the global values. The top-level `provider` key is renamed to `profile`.
  This is a breaking change: migrate `~/.h/config.toml` by moving `model` and
  `reasoning_effort` into each profile block.
- **Safer session resume**: archived sessions are now tied to the protocol and
  endpoint that created them, preventing provider-native reasoning and tool
  state from being replayed through an incompatible upstream.
- **Richer TUI status**: the status line now shows the active model, reasoning
  effort, and a rainbow remaining-context indicator.
- **Larger retained outputs**: tool-output previews and Memory reads now retain
  up to 16K characters before truncation.

### Fixed

- **Nested file creation**: `write_file` now creates missing parent
  directories before writing a new file.
- **VS Code session switching**: pending Ask state is cleared when moving to a
  different session.

## [0.3.0] - 2026-08-01

### Added

- **Anthropic provider support**: configure a provider with `type = "anthropic"`
  to talk to Anthropic-compatible endpoints, using the same top-level settings
  as OpenAI-compatible ones (`base_url`, `auth_token`, `model`, ...).
- **`--instruction` flag**: replace every default system prompt for a new
  session — the harness prompt, persistent instruction files, Skill catalog,
  Memory snapshot, and workspace information are skipped. It cannot be
  combined with `--resume`.

### Changed

- **Spinner animation**: a gray wave now chases through the spinner word one
  character at a time, and the word sits in the default color with gaps around
  the running indicator.
- **Resume session list**: ages are now compact and column-aligned (`5m ago`
  instead of `5 minutes ago`).
- **Choice lists scroll** when the entries overflow the available height,
  instead of clipping.

### Fixed

- **Text wrapping now follows Unicode line-break rules**, so wrapped text no
  longer breaks in the middle of a word or a CJK run.
