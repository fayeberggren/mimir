# Mimir
A highly personal web interface to give me the information and tools I need all in 1 place

## Features
- Password-gated local web UI with encrypted stored chat data and bearer-authenticated APIs
- AI chat harness with threaded chats, background task streaming, exact context metering, inline tool-call rendering, settings, themes, and model management
- Supports LM Studio, built-in `llama-server` backends from llama.cpp, HuggingFace GGUF downloads, and MCP tools with approval prompts and built-in calculator, web search, file reading, filesystem, sandboxed CLI, weather, network testing, system inspection, and chat workspace capabilities
- Detailed shipped feature breakdown: [docs/features.md](docs/features.md)
- Planned work: [docs/roadmap.md](docs/roadmap.md)

## Installation

1. Download the source code and install the requirements below.
2. From the repository root, run `./scripts/build.sh`.
3. Run `./target/release/mimir`.
4. In your browser, visit http://127.0.0.1:8080/.
5. Create a password, then configure LM Studio or build a local llama.cpp runtime in Settings.

## About
I just wanted a local web interface to do things in.

### AI chat-box
I started this part of Mimir because corporations are greedy, want your data, want you to pay monthly, and make their AI chat-bots and/or harnesses bad to make you think you need the best of the AI models. On-top of this, I'm seeing a concerningly large amount of movement and acceptance towards age verification and digital ID verification, and I personally feel it wouldn't be long until those are applied to even the AI services that you have to use because you are hooked into their AI ecosystem they make just good enough to make you stay.

I just want a place to use AI that is safe, private, and uses the AI to its full potential.

## Requirements

Mimir's backend lives in `backend/src/` and is written in Rust. The browser frontend in `frontend/` uses HTML, CSS, and JavaScript.

- Stable Rust 1.88 or newer, with Cargo
- A native C compiler and linker for bundled SQLite
- Internet access to fetch the Cargo dependencies on the first build
- Bubblewrap for sandboxed CLI tools on Linux
- Python 3 for the bundled sandboxed batch calculator

Building a managed llama.cpp runtime also requires CMake, a C++ compiler, and internet access to download the official source release. GPU builds need the corresponding development tools:

- CUDA: NVIDIA CUDA toolkit, including `nvcc`
- ROCm: ROCm HIP SDK, including `hipcc` and `hipconfig`
- Vulkan: Vulkan development headers, `glslc`, and SPIRV-Headers

## Building

Run the build script from the repository root:

```bash
./scripts/build.sh
```

The script builds `target/release/mimir` using the checked-in Cargo lockfile. It limits parallel jobs based on available memory and CPU cores. Set `CARGO_BUILD_JOBS` to override that limit.

Use `./scripts/build.sh --clean` to rebuild Mimir's artifacts, `--debug` to build `target/debug/mimir`, or `--test` to run the backend tests before building.

To build or test directly with Cargo:

```bash
cargo build --locked --release --package mimir
cargo test --locked --package mimir
```

The frontend and built-in MCP tool definitions are embedded in the binary, so rebuild after changing those files. Linux is the tested platform. Windows, macOS, and cross-compilation are not validated by this build flow.

### Upgrade an existing installation

Runtime state defaults to `data/` next to the executable. Moving from `backend/build/mimir` to `target/release/mimir` changes that default directory.

To keep the existing settings, encrypted chats, models, and downloaded runtimes, point the new binary at the old data directory:

```bash
MIMIR_DATA_DIR="$(pwd)/backend/build/data" ./target/release/mimir
```

Use the absolute path to your actual data directory if the old executable was installed elsewhere. Stop the previous Mimir process before starting the new one against that directory.

Existing nightly llama.cpp settings migrate to the [official release `v0.5.0`](https://github.com/ggml-org/llama.cpp/releases/tag/v0.5.0). Mimir selects installed runtimes whose recorded official version matches the configured tag. Rebuild each installed backend in Settings to replace its old runtime. Builds stage and test the replacement before installing it; failed or interrupted builds preserve the existing runtime.

Local prompt token counts use llama.cpp's official `/apply-template` and `/tokenize` HTTP endpoints. Counting may start the router and load the selected model, which uses memory and can take time on the first request. Tokenizer sidecar files remain available through the model manager.

## Configuration

The app creates runtime state in `data/` next to the binary on first start. Set `MIMIR_DATA_DIR` to use another directory:

- `data/settings.json`
- `data/mcp.json`
- `data/chats/`, `data/models/`, `data/libs/`, `data/logs/`, `data/build-cache/`, `data/web-search/`, and `data/assistant-workspace/`

The built-in MCP server ships inside Mimir. It needs no external server configuration. Additional servers use the standard `mcpServers` object in `data/mcp.json`, with either `command`, `args`, and optional `env`, or `url` and optional `headers`. External servers are opt-in per chat. `builtin` is reserved for the bundled server.

Mimir uses the [MCP 2026-07-28 specification](https://modelcontextprotocol.io/specification/2026-07-28) and the official stable Rust SDK 3.5.0. The published SDK is vendored with two tested HTTP header fixes; [its patch record](third-party/rmcp/MIMIR-PATCH.md) documents the source, checksum, license, and removal criteria. Servers must support this protocol revision and `server/discover`. Tool discovery and execution use `tools/list` and `tools/call`; custom pack manifests, executor configuration, catalog search, and schema-loading commands have been removed.

Existing built-in pack selections convert to individual MCP tool selections. Existing external pack selections convert to their configured MCP server identity, including temporarily unavailable servers. Ambiguous or removed custom selections produce a migration warning. Replace custom packs with MCP servers. Historical chat events and existing data directories remain intact; old `tooling.json` and `toolpacks/` files are no longer loaded or created. Converted chat selections persist on the next normal save. The old default system prompt migrates; custom prompts remain yours.

Protected `/api/*` requests require a frontend origin matching the port selected at startup, using `127.0.0.1`, `localhost`, or the configured listen host. Browser requests to `/mcp` follow the same origin policy; native MCP clients may omit `Origin` and still require bearer authentication. `/health` remains public for startup and smoke checks. Changing the listen host or port takes effect after a restart.

The built-in MCP web-search tools store their crawl/index state under `data/web-search/` and expose:
- `search_web` for BM25-ranked local web search with snippets and site filters
- `open_result` for opening stored cleaned page text by `doc_id`
- `fetch_url` for robots-aware fetching, indexing, canonicalisation, and deduplication
- `related_results` for graph- and host-based neighbors
- `search_status` for index, queue, and worker health

The built-in MCP server exposes a `read_file` tool for reading bounded exact-text slices from local text files by path, including document versions, EOL state, and compact line metadata for targeted follow-up edits.
The built-in MCP server also exposes tools for listing directories, rendering bounded directory trees, inspecting/changing the AI tool working directory, and checkpointed file editing with version-guarded range, line, and whole-file operations. New tool sessions start in the configured default AI working directory, which defaults to the user's home directory.
The built-in MCP server includes a sandboxed `run_command` tool rooted at the active AI working directory, with automatic approval prompts for touchy commands such as `rm`, output redirects, metadata changes, destructive git operations, and network-enabled runs.
The chat workspace tools store per-chat assistant notes and TODO lists under `data/assistant-workspace/`; it exposes `chat_notes` for durable notes and quick `set_plan` planning, plus `todo_list` for chat-scoped task tracking.

The backend watches `settings.json` and `mcp.json` for changes. The Settings page also polls for external `settings.json` edits so updates show up without restarting the server.

Representative `data/settings.json` keys:

```json
{
    "defaultModel": "",
    "fallbackMaxOutputTokens": 8192,
    "host": "0.0.0.0",
    "port": 8080,
    "lmStudioUrl": "http://localhost:1234",
    "systemPrompt": "You are an AI assistant with access to MCP tools.",
    "temperature": 0.7,
    "logprobHighlightLow": true,
    "messageTimestamps24Hour": true,
    "aiTitleEnabled": true,
    "aiToolsDefaultWorkingDirectory": "/home/alice",
    "panelLoginRateLimitPerMinute": 5,
    "aiTitleModel": "",
    "aiTitleSystemPrompt": "Describe the chat in 1-3 words. Output only the title text. No quotes. No explanation.",
    "llamacppBackend": "auto",
    "llamacppTag": "v0.5.0",
    "llamacppConcurrentGeneration": true,
    "llamacppMaxConcurrentInstances": 4,
    "llamacppMaxLoadedModels": 2,
    "llamacppIdleTimeoutSeconds": 300
}
```

Additional llama.cpp tuning fields are also stored there and can be changed from the Settings page. The Settings page also exposes full backend lifecycle controls so the server can be restarted or stopped without using a terminal.

## API Endpoints

Unless noted otherwise, protected `/api/*` routes and `/mcp` require `Authorization: Bearer <sessionToken>`. Public exceptions are `GET /health`, `GET /api/auth`, `POST /api/auth/setup`, `POST /api/auth/login`, and `GET /api/auth/validate`.

**General**
- `GET /health` - Check backend health status (public)

**Authentication**
- `GET /api/auth` - Check whether a password has been set up (public)
- `POST /api/auth/setup` - Set up the initial panel password using PBKDF2-HMAC-SHA256 at 600,000 iterations (public, fails if already set up)
- `POST /api/auth/login` - Log in with an existing password and receive a session token (public, rate-limited)
- `POST /api/auth/logout` - Revoke the current session
- `GET /api/auth/validate` - Validate a supplied session token and return whether it is still valid (public)
- `POST /api/auth/reauth` - Verify the panel password again and return a short-lived reauth token for protected settings changes

**Chat**
- `POST /api/chat` - Non-streaming chat endpoint
- `POST /api/chat/token-count` - Count prompt tokens for a prepared message list or prompt/system-prompt combo
- `POST /api/chat/stream` - Streaming chat endpoint
- `POST /api/chat/stop` - Stop an active chat stream
- `POST /api/chat/generate-title` - Generate a title for a chat thread

**Task-Based Generation**
- `POST /api/tasks/generate` - Create an async generation task
- `GET /api/tasks` - List all tasks with their statuses
- `GET /api/tasks/by-chat` - Get the most recent task for a given `chat_id`
- `GET /api/tasks/:id` - Get the status/result for a specific task
- `GET /api/tasks/:id/wait` - Wait for a specific task to complete, then return the result
- `GET /api/tasks/:id/stream` - SSE stream that replays accumulated chunks and continues live generation
- `POST /api/tasks/:id/cancel` - Cancel a pending or running task

**Chats**
- `GET /api/chats` - Get the chat index (`chats` summaries plus `currentChatId` and `pins`) without full thread payloads
- `PUT /api/chats` - Save/merge the chat index metadata and chat summaries
- `GET /api/chats/:id` - Get one full saved chat thread
- `PUT /api/chats/:id` - Save/merge one full chat thread
- `DELETE /api/chats/:id` - Delete one saved chat thread

**Models**
- `GET /api/models` - List available models (LM Studio & local llama.cpp)
- `DELETE /api/models` - Delete a downloaded model from disk (body: `model_id`)
- `GET /api/lmstudio/models` - List models from LM Studio only

**Configuration**
- `GET /api/config/settings` - Get current Mimir settings
- `PUT /api/config/settings` - Update Mimir settings, with panel-password reauth for `panelLoginRateLimitPerMinute`

**Application Backend**
- `GET /api/app/backend/status` - Get full backend lifecycle state plus managed llama.cpp router status
- `POST /api/app/backend/restart` - Restart the entire backend process after the current response completes
- `POST /api/app/backend/stop` - Stop the entire backend process after the current response completes

**Tools / Harness**


**llama.cpp Management**
- `GET /api/llamacpp/backend` - Get backend info (available, hardware, active, suggestions)
- `POST /api/llamacpp/backend` - Switch the active llama.cpp backend
- `DELETE /api/llamacpp/backend/:backend` - Remove a built backend runtime from disk (`cpu`, `cuda`, `rocm`, or `vulkan`)
- `POST /api/llamacpp/reload-model` - Reload the managed llama.cpp model/router so config changes apply
- `POST /api/llamacpp/build` - Start building a new backend-specific `llama-server` runtime
- `GET /api/llamacpp/build/status` - Get the status of the current build
- `GET /api/llamacpp/build/log` - Get the latest build log chunk and tail lines (`lines` / `offset` query params supported)
- `POST /api/llamacpp/backend/dismiss` - Dismiss the GPU backend suggestion
- `GET /api/llamacpp/pool/status` - Get managed llama.cpp router status

**HuggingFace Model Hub**
- `GET /api/huggingface/search` - Search HuggingFace for models
- `GET /api/huggingface/model-info` - Get metadata for a specific HuggingFace model (`model_id`)
- `GET /api/huggingface/files` - List GGUF, mmproj, and tokenizer files for a HuggingFace model (`model_id`)
- `POST /api/huggingface/download` - Start an async download of a HuggingFace model
- `GET /api/huggingface/download-status` - Check one download job (`job_id`) or list current known download jobs when omitted
- `POST /api/huggingface/cancel-download` - Cancel an active download
- `POST /api/huggingface/install-tokenizer` - Install tokenizer files into an existing model directory

**MCP (Model Context Protocol)**
- `GET /api/mcp/servers` - List built-in and configured servers, availability, standard tool descriptors, and default tool names
- `GET /api/mcp/config` and `PUT /api/mcp/config` - Read or replace external server configuration
- `POST /api/mcp/reload` - Reload configured servers and return their current status
- `POST /api/mcp/call` - Make an explicit MCP tool call, returning the standard complete or input-required result
- `GET /api/mcp/approvals` - List pending and resolved form elicitation requests for generation tasks
- `POST /api/mcp/approvals/:id/approve` and `POST /api/mcp/approvals/:id/deny` - Resolve a task's elicitation request
- `POST /mcp` - Authenticated MCP 2026-07-28 Streamable HTTP endpoint for all built-in tools

Generation requests carry `tool_scope` as `{ "useDefaultTools": true, "tools": [], "servers": [] }`. Defaults, explicit `{ "server": "builtin", "name": "calculate" }` selections, and selected server IDs are combined. Set `useDefaultTools` to `false` and both arrays empty to disable ordinary tools. Revision mode also exposes its six draft tools. Every selected schema is available before the model starts; external servers can expose tools with the same original name without colliding in model history.

File writes, rollback, configuration changes, and risky CLI calls request approval through MCP form elicitation. The client returns `inputResponses` and the server-issued `requestState`; denied, stale, cancelled, or replayed continuations cannot authorize an effect. The CLI retains Bubblewrap isolation, output and time bounds, and explicit network permission. Checkpoint rollback uses the built-in `rollback_file_edit` MCP tool.

To use the bundled tools from another MCP client over stdio:

```bash
MIMIR_DATA_DIR=/absolute/path/to/mcp-data ./target/release/mimir mcp-server
```

Configure your client to launch that command with the `mcp-server` argument and the same environment variable. Stdio carries only MCP messages on stdout; logs go to stderr. This mode runs the tools without starting the web UI or inference server. Its tools use the configured working directory. External calls use a durable workspace named `mcp` for notes and TODOs. Mimir generation keeps each chat's workspace and draft isolated through private request metadata. Native HTTP clients authenticate with a panel bearer token. Clients must handle MCP form elicitation to approve protected operations.

## Attribution

This project uses icons from [Lucide](https://lucide.dev/), a clean & consistent icon toolkit made by the Lucide community. Thank you to the Lucide team and contributors for providing high-quality, open-source icons that enhance the user interface.

## AI Usage
I do use AI heavily on this project to program.

This does not mean that design choices are dictated by the AI models. This means I'm the one fine tuning and deciding on the UI aspects. If something with the UI is like that, it's either a bug or because I wanted it like that.

I personally care about the result than the code itself. This does not mean I like unoptimised slop. If something doesn't work, that's bad. If something does work, that's good. If a function is optimised to levels that are good, I do not care if it was or wasn't written by AI, I care that it exists. If it works, it works. If it works well, it works well. This is a personal project. I'm not forcing you to use it.
