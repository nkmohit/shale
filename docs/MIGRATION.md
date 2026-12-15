# Migrating to Shale

Switching from a browser tab, Electron wrapper, or IDE chat panel to Shale takes only a few minutes. Shale stores your entire workspace in a single local SQLite database (`shale.db`), keeps every API key and MCP secret in your **OS Keychain**, auto-detects local **Ollama** and **LM Studio** runtimes, imports **ChatGPT** branch trees natively, and loads **Zed** themes directly.

---

## Quick Migration Matrix

| Migrating From | Chat History | Providers & Keys | MCP Servers | Prompts / Personas | Local Docs / Code | Themes |
| --- | --- | --- | --- | --- | --- | --- |
| **ChatGPT** | Direct streaming import (`conversations.json`, branches preserved) | OpenAI key (`OPENAI_API_KEY` / Keychain) | — | Assistant Presets (`⌘1`–`⌘5`) | Local Knowledge Base | 6 built-in + Zed JSON |
| **Claude (claude.ai)** | Export archive / Markdown notes | Anthropic key (`ANTHROPIC_API_KEY` / Keychain) | — | Projects & Custom Instructions → Presets | Project files → Knowledge Base | 6 built-in + Zed JSON |
| **Cherry Studio** | ChatGPT-compatible JSON or Markdown exports | Native + Built-in Presets (Groq, DeepSeek, Together, Mistral) | `McpServerConfig` (stdio / HTTP) | Assistants → `AssistantPreset` | Folders → Local Knowledge Base | 6 built-in + Zed JSON |
| **Chatbox** | Markdown / JSON archives | Native + OpenAI-Compatible + Ollama/LM Studio auto-detect | `McpServerConfig` (stdio / HTTP) | Copilots → `AssistantPreset` | Folders → Local Knowledge Base | 6 built-in + Zed JSON |
| **Open WebUI** | JSON / Markdown exports | Same Ollama `:11434` / vLLM / LiteLLM + Cloud keys | Streamable HTTP / stdio MCP | Modelfiles / Prompts → `AssistantPreset` | Collections → Local Knowledge Base | 6 built-in + Zed JSON |
| **Claude Desktop** | — | Anthropic key (`ANTHROPIC_API_KEY` / Keychain) | Direct `claude_desktop_config.json` → `McpServerConfig` | Custom prompts → `AssistantPreset` | Local Knowledge Base | 6 built-in + Zed JSON |
| **Cursor** | — | OpenAI / Anthropic / Gemini / OpenRouter / Presets | `.cursor/mcp.json` → `McpServerConfig` | `.cursorrules` → `AssistantPreset` | Repo folder → Knowledge Base (`[1]` file:line) | 6 built-in + Zed JSON |
| **VS Code (Copilot / Cline / Roo)** | — | Same provider keys (moved to OS Keychain) | `.vscode/mcp.json` → `McpServerConfig` | Custom instructions → `AssistantPreset` | Repo folder → Knowledge Base | 6 built-in + Zed JSON |
| **Zed** | — | Same provider keys / env vars | `context_servers` → `McpServerConfig` | Assistant profiles → `AssistantPreset` | Repo folder → Knowledge Base | **Direct Zed Theme JSON import** |
| **Continue** | — | `~/.continue/config.yaml` models → Providers & Presets | `mcpServers` → `McpServerConfig` | Rules / slash prompts → `AssistantPreset` | `@codebase`/`@folder` → Knowledge Base | 6 built-in + Zed JSON |

---

## 1. Migrating from ChatGPT

Shale ships a **streaming, zero-OOM ChatGPT archive importer** (`shale_store::import_chatgpt_export` / `AppCommand::ImportChatGpt`) that preserves your full conversation tree—including every edited prompt and regenerated answer as `< 2/3 >` sibling branches.

### Step-by-Step

1. **Export from ChatGPT**: In ChatGPT, go to **Settings → Data Controls → Export data** and download the `.zip` archive sent to your email.
2. **Unzip the archive**: Extract the `.zip` file so you have `conversations.json` (or sharded `conversations-000.json`, `conversations-001.json`, … inside the extracted folder).
   > **Note:** Shale does not read `.zip` archives directly—unzip first and point Shale at `conversations.json` or the extracted folder.
3. **Import into Shale**:
   - Open **Settings → Data & Portability** (`⌘,` / `Ctrl+,` → **Data**).
   - Click **Import conversations.json** (`AppCommand::ImportChatGpt`).
   - Shale streams one conversation at a time (`serde` `Visitor::visit_seq`), commits each conversation in its own SQLite transaction, re-parents surviving messages across hidden system/tool nodes, preserves reasoning summaries (`thoughts` / `analysis` channels), strips ChatGPT private-use citation markers (`U+E200..U+E2FF`), and optimizes the SQLite FTS5 index automatically.
   - **Idempotent re-imports**: Conversation UUIDs are deterministic—re-running an import skips conversations that already exist locally without overwriting them.
4. **Connect OpenAI**: Open **Settings → Providers → OpenAI** and save your OpenAI API key (stored exclusively in your OS Keychain), or export `OPENAI_API_KEY` in your shell.

---

## 2. Migrating from Claude (claude.ai)

1. **Connect Anthropic**: Open **Settings → Providers → Anthropic** and enter your Anthropic API key (or set `ANTHROPIC_API_KEY`). Shale streams `/v1/messages` directly with `x-api-key`, normalizes cached token billing, and supports **Extended Thinking** (`low` = 2,048 / `medium` = 8,192 / `high` = 16,384 thinking tokens) from the right Inspector (`⌘I` / `Ctrl+I`).
2. **Move Claude Projects to Shale**:
   - **Project Instructions** → Create an `AssistantPreset` in **Settings → Presets** with your system prompt, default Claude model (for example `claude-sonnet-4-20250514`), temperature, and `ReasoningEffort`. Bind it to a quick-switch slot (`⌘1`–`⌘5` / `Ctrl+1`–`Ctrl+5`).
   - **Project Knowledge Files** → Place your project docs/Markdown/code in a local directory and index it with Shale's [Local Folder Knowledge Base](KNOWLEDGE.md). Queries run 100% locally with hybrid BM25 + 256-dim `i8` retrieval and inject exact `[1]` file:line citations.
3. **Preserve Past Threads**: Export your Claude data archive from **claude.ai → Settings → Privacy → Export Data**; keep any reference conversations as Markdown/JSON files inside an indexed local Knowledge Base folder so they remain instantly searchable alongside your active Shale threads.

---

## 3. Migrating from Cherry Studio

Cherry Studio users rely on multi-provider routing, local knowledge folders, MCP servers, and assistant personas—all first-class in Shale without Electron's multi-process RAM overhead (`< 50 MB` idle RSS vs. 300–600 MB):

1. **Providers & Built-In Presets**:
   - Configure **OpenAI**, **Anthropic**, **Google Gemini**, and **OpenRouter** in **Settings → Providers** (keys move out of app config files into your OS Keychain).
   - For **Groq**, **DeepSeek**, **Together AI**, and **Mistral**, use Shale's curated [Built-In Provider Presets](PROVIDERS.md#built-in-provider-presets) (`groq`, `deepseek`, `together`, `mistral`) with pre-validated `https://` URLs, keychain slots, and default model pricing.
   - Local **Ollama** (`:11434`) and **LM Studio** (`:1234`) servers are auto-detected on startup with a `300 ms` loopback probe.
2. **Knowledge Bases**: Point Shale's [Local Folder Knowledge Base](KNOWLEDGE.md) directly at the same local document folders—no separate embedding model download or external vector DB required.
3. **Assistants → Presets**: Copy your Cherry Studio assistant system prompts and temperature/model settings into Shale's `AssistantPreset` profiles (`⌘1`–`⌘5` / `Ctrl+1`–`Ctrl+5`).
4. **MCP Servers**: Transfer stdio and HTTP MCP definitions into **Settings → MCP Servers** (see [MCP Guide](MCP.md)). Every secret `env` value or HTTP header is automatically stripped from SQLite and stored in your OS Keychain.
5. **Multi-Model Comparison**: Replace split chats with Shale's **4-Model Arena** (`⌘⇧A` / `Ctrl+Shift+A`) to race up to 4 providers side-by-side with live TTFT, `tok/s`, and USD cost telemetry.

---

## 4. Migrating from Chatbox

1. **Providers & Local Models**:
   - Enter your OpenAI, Anthropic, Gemini, or OpenRouter keys in **Settings → Providers** (or reuse existing `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `GEMINI_API_KEY` / `OPENROUTER_API_KEY` environment variables).
   - If you use **Ollama** or **LM Studio** in Chatbox, start the local server as usual—Shale auto-detects `127.0.0.1:11434` and `127.0.0.1:1234` with zero configuration and bills local runs at `$0.00`.
   - For custom endpoints (vLLM, `llama-server`, LiteLLM, Fireworks), configure **Settings → Providers → OpenAI-Compatible** (see [Providers Guide](PROVIDERS.md#custom-openai-compatible-endpoints)).
2. **Copilots → Assistant Presets**: Move your Chatbox Copilot system prompts into **Settings → Presets** so you can switch personas instantaneously with `⌘1`–`⌘5` / `Ctrl+1`–`Ctrl+5`.
3. **MCP Tools**: Migrate Chatbox MCP server entries into Shale's `McpServerConfig` format (`stdio` or Streamable `http`) and benefit from Shale's deny-by-default approval gate and `.env_clear()` subprocess isolation.
4. **Quick Access**: Replace tray popups with Shale's floating **Quick Ask** (`⌘⇧Space` / `Ctrl+Shift+Space`, or bind your OS launcher to `shale --quick-ask`).

---

## 5. Migrating from Open WebUI

If you run Open WebUI locally for Ollama, vLLM, or LiteLLM and want a single `< 30 MB` native binary with zero Docker containers, Python virtualenvs, or browser tabs:

1. **Connect Directly to Your Existing Local Runtime**:
   - **Ollama (`:11434`)**: Already auto-detected on startup—no Docker networking (`host.docker.internal`) workarounds needed. Remember to keep `OLLAMA_CONTEXT_LENGTH` raised (e.g., `32768`) if you rely on long multi-turn context.
   - **vLLM / llama.cpp / LiteLLM**: Add your loopback endpoint (e.g., `http://127.0.0.1:8080/v1` or `http://127.0.0.1:4000/v1`) under **Settings → Providers → OpenAI-Compatible**.
2. **Replace Open WebUI Documents / RAG Collections**:
   - Register the underlying local directories in Shale's [Local Folder Knowledge Base](KNOWLEDGE.md). Incremental 128-bit FNV-1a hashing re-indexes only modified files, and hybrid BM25 + 256-dim `i8` RRF search runs directly in SQLite WAL.
3. **Modelfile System Prompts → Assistant Presets**: Copy workspace prompts and sampling parameters (`temperature`, `top_p`, `max_tokens`) into `AssistantPreset` profiles; use `⌘5` / `Ctrl+5` (**Local Private**) for instant 100% offline Ollama sessions.
4. **Keep Credentials Out of `.env` Files**: Move cloud API keys from Open WebUI's Docker environment variables into Shale's OS Keychain (`Settings → Providers`).

---

## 6. Migrating from Claude Desktop

Claude Desktop's biggest workflow investment is usually its `claude_desktop_config.json` MCP server definitions (located at `~/Library/Application Support/Claude/claude_desktop_config.json` on macOS or `%APPDATA%\Claude\claude_desktop_config.json` on Windows).

### Translating `claude_desktop_config.json` to Shale `McpServerConfig`

**Claude Desktop (`claude_desktop_config.json`):**

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/workspace"],
      "env": {
        "NODE_ENV": "production"
      }
    }
  }
}
```

**Shale (`shale_core::mcp::McpServerConfig`):**

```json
{
  "id": "filesystem",
  "name": "Filesystem",
  "enabled": true,
  "transport": {
    "type": "stdio",
    "command": "npx",
    "args": ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/workspace"],
    "env": {
      "NODE_ENV": "production"
    }
  }
}
```

### Security Upgrades You Gain Automatically

- **OS Keychain secret stripping**: Unlike `claude_desktop_config.json` (which stores tokens like `GITHUB_PERSONAL_ACCESS_TOKEN` in plaintext JSON), Shale strips every value in `env` and `headers` before writing to SQLite and stores them in your OS Keychain under `mcp:<id>:env:<KEY>` / `mcp:<id>:header:<KEY>`.
- **Zero LLM key leakage**: Shale runs `.env_clear()` on every stdio child process so `ANTHROPIC_API_KEY` or `OPENAI_API_KEY` in your shell can never be read by third-party MCP servers.
- **Strict deny-by-default approval**: Every `tools/call` pauses in `ToolApprovalState::Pending` with full pretty-printed JSON arguments until you explicitly click **Approve**—ignoring untrusted server `readOnlyHint` annotations.

---

## 7. Migrating from Cursor

Many developers keep Cursor for inline editor edits while moving deep architectural research, multi-model comparisons, and long branching discussions to Shale:

1. **Reuse `.cursor/mcp.json` / `~/.cursor/mcp.json`**:
   - Stdio servers (`command`, `args`, `env`) map 1-to-1 to Shale's `"transport": { "type": "stdio", ... }`.
   - Remote HTTP/SSE servers (`url`, `headers`) map to Shale's Streamable HTTP transport `"transport": { "type": "http", "url": "...", "headers": { ... } }`.
2. **Codebase Q&A with Exact Citations**: Register your project repository folder in Shale's [Local Folder Knowledge Base](KNOWLEDGE.md). Shale skips `.git`, `target`, `node_modules`, `dist`, `build`, and `vendor` automatically, splits code cleanly at symbol boundaries (`fn`, `struct`, `class`, `export function`, `def`), and returns `[1] src/path/file.rs:12-48` citations.
3. **`.cursorrules` / `.cursor/rules/` → Assistant Presets**: Paste your repository guidelines into a dedicated `AssistantPreset` (or keep `.cursorrules` / architecture Markdown files inside your indexed Knowledge Base folder).
4. **Side-by-Side Model Benchmarking**: Use **4-Model Arena** (`⌘⇧A` / `Ctrl+Shift+A`) to compare Claude, GPT-4.1/o3, Gemini 2.5 Pro, and local Qwen/Llama on the same design prompt before choosing a model for your sprint.

---

## 8. Migrating from VS Code (Copilot Chat / Cline / Roo Code)

1. **Migrate `.vscode/mcp.json`**:
   VS Code stores MCP servers under `"servers"` with `"type": "stdio"` or `"type": "http"`. Remove `${input:...}` placeholders and save the server in Shale's `McpServerConfig` format—Shale moves all `env` and `headers` values directly into your OS Keychain:

   ```json
   {
     "id": "docs-http",
     "name": "Internal Docs MCP",
     "enabled": true,
     "transport": {
       "type": "http",
       "url": "https://mcp.internal.example.com/v1/mcp",
       "headers": {
         "Authorization": "Bearer YOUR_TOKEN"
       }
     }
   }
   ```

2. **Reuse Cline / Roo Code Provider Keys**: If you already use OpenRouter, Anthropic, OpenAI, Google Gemini, DeepSeek, Groq, or Ollama in Cline or Roo Code, configure the same provider (or [Built-In Preset](PROVIDERS.md#built-in-provider-presets)) in **Settings → Providers**—Shale tracks real-time USD cost per model and cached-token savings in **Settings → Usage & Cost**.
3. **Custom Instructions → Assistant Presets**: Copy your `.github/copilot-instructions.md` or Cline custom instructions into an `AssistantPreset` bound to a hotkey slot (`⌘1`–`⌘5` / `Ctrl+1`–`Ctrl+5`).
4. **Workspace Docs → Local Knowledge Base**: Index your repository folder locally (24 code/doc extensions + PDF text extraction, `2 MiB` file cap) without loading a separate extension host.

---

## 9. Migrating from Zed

Shale is built on GPUI (`gpui = "=0.3.0"` via `gpui-kit`), so Zed users will feel immediately at home—including **direct reuse of Zed theme files**:

1. **Bring Your Exact Zed Theme**:
   - Copy the JSON contents of any theme from `~/.config/zed/themes/` (or the Zed theme gallery).
   - Open **Settings → Appearance** (`⌘,` / `Ctrl+,` → **Appearance**), paste the JSON into **Import Zed Theme JSON**, and click **Apply Zed Theme** (`shale_core::theme::import_zed_theme_json`).
   - Prefer a popular built-in? **Catppuccin Mocha**, **Gruvbox Dark**, **Tokyo Night**, and **Rosé Pine Dawn** already ship built into Shale alongside **Shale Dark** and **Shale Light** (see [Themes Guide](THEMES.md)).
2. **Migrate Zed `context_servers` (`~/.config/zed/settings.json`)**:
   Zed configures MCP servers under `"context_servers"`:
   ```json
   // Zed settings.json
   "context_servers": {
     "my-server": {
       "command": {
         "path": "uvx",
         "args": ["mcp-server-fetch"],
         "env": {}
       }
     }
   }
   ```
   Map `command.path` → `transport.command`, `command.args` → `transport.args`, and `command.env` → `transport.env` in Shale's `McpServerConfig` (`"type": "stdio"`).
3. **Reuse Environment Variables & Shortcuts**: Shale reads the same standard shell variables (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`) as fallback when no OS Keychain entry is set, and shares familiar keyboard-first navigation (`⌘K` / `Ctrl+K` Command Palette, `⌘,` / `Ctrl+,` Settings, `⌘B` / `Ctrl+B` Sidebar). Global search has no shortcut: open it from the sidebar search button or the Command Palette.

---

## 10. Migrating from Continue

Continue stores models, rules, and MCP servers in `~/.continue/config.yaml` (or legacy `~/.continue/config.json`).

1. **Models & Providers**:
   - `provider: openai`, `anthropic`, `gemini`, `openrouter` → **Settings → Providers** (native backends).
   - `provider: groq`, `deepseek`, `together`, `mistral` → Shale's [Built-In Provider Presets](PROVIDERS.md#built-in-provider-presets) (`GROQ_API_KEY`, `DEEPSEEK_API_KEY`, `TOGETHER_API_KEY`, `MISTRAL_API_KEY`).
   - `provider: ollama` / `lmstudio` → Auto-detected on `127.0.0.1:11434` and `127.0.0.1:1234` with zero config.
   - `provider: openai` with custom `apiBase` (vLLM, LiteLLM, `llama.cpp`) → **Settings → Providers → OpenAI-Compatible**.
2. **Continue `mcpServers` → Shale `McpServerConfig`**:
   Translate each YAML entry in `mcpServers:` (`name`, `command`, `args`, `env`, or `url` / `headers`) into Shale's `stdio` or `http` `McpServerConfig`.
3. **Continue Rules & Custom Prompts → Assistant Presets**: Move your `.continue/rules/*.md` or custom system prompts into `AssistantPreset` profiles (`⌘1`–`⌘5` / `Ctrl+1`–`Ctrl+5`).
4. **`@codebase` / `@folder` → Local Folder Knowledge Base**: Register your repository directory in Shale's [Local Folder Knowledge Base](KNOWLEDGE.md) to replace Continue's local embedding index with Shale's zero-dependency 256-dim `i8` + SQLite FTS5 hybrid search and `[1]` inline citations.

---

## Verifying Your Migration

After moving your keys, history, MCP servers, and folders into Shale, run through this quick checklist:

1. **Verify OS Keychain credentials**: Open **Settings → Providers** (`⌘,` / `Ctrl+,`) and confirm configured cloud providers show `Keychain · <N> models` and local Ollama/LM Studio show `Local · <N> models`.
2. **Test instant global search**: Open global search from the sidebar search button or the Command Palette (there is no shortcut) and query your imported ChatGPT archive across all threads via SQLite FTS5 (`< 50 ms` p50 even at 100k messages).
3. **Verify branch preservation**: Open an imported thread that had edited prompts or regenerated replies and confirm the `< 2/3 >` branch controls and Inspector **Branch Map** (`⌘I` / `Ctrl+I`) display every fork.
4. **Test an MCP approval card**: Enable one server in **Settings → MCP Servers**, ask a question that triggers a tool call, and verify the inline **Pending** approval card displays the full JSON arguments before execution.
5. **Confirm portable backups**: Open **Settings → Data & Portability** to export any thread as clean **Markdown** (active branch with branch labels) or lossless **JSON** (`shale.conversation` v1, preserving the entire branch tree).
6. **Optional isolated profiles**: Launch Shale against a separate database file at any time with `shale --db /path/to/work.db` (or `shale --db :memory:` for ephemeral testing).
