# Migrating to Shale

Switching from a browser tab, Electron wrapper, or IDE chat panel to Shale takes only a few minutes. Shale stores your entire workspace in a single local SQLite database (`shale.db`), keeps every API key and MCP secret in your **OS Keychain**, auto-detects **Ollama** and **LM Studio** at startup and can discover 6 more local runtimes on demand, imports chat history from **8 formats** via **Settings → Data → Universal chat import (8 formats)**, imports MCP/provider configs from **5 desktop apps & IDEs** via **Settings → Data** and **Settings → MCP Servers**, and loads **Zed** themes directly.

---

## Quick Migration Matrix

| Migrating From | Chat History | Providers & Keys | MCP Servers | Prompts / Personas | Local Docs / Code | Themes |
| --- | --- | --- | --- | --- | --- | --- |
| **ChatGPT** | **Settings → Data → Universal Chat Import** (`conversations.json`, branches preserved) | OpenAI key (`OPENAI_API_KEY` / Keychain) | — | Assistant Presets (`⌘1`–`⌘9`) | **Settings → Data → Local knowledge** | 8 built-in + Zed JSON |
| **Claude (claude.ai)** | **Settings → Data → Universal Chat Import** (`conversations.json` / Markdown) | Anthropic key (`ANTHROPIC_API_KEY` / Keychain) | — | Projects & Custom Instructions → Presets | Project files → Local Knowledge Base | 8 built-in + Zed JSON |
| **Cherry Studio** | **Settings → Data → Universal Chat Import** (Cherry Studio JSON / Markdown) | Native + Built-in Presets (Groq, DeepSeek, Together, Mistral, …) | `McpServerConfig` (**Settings → MCP Servers**) | Assistants → `AssistantPreset` | Folders → Local Knowledge Base | 8 built-in + Zed JSON |
| **Chatbox** | **Settings → Data → Universal Chat Import** (Chatbox ZIP / JSON / Markdown) | Native + OpenAI-Compatible + local runtime auto-detect | `McpServerConfig` (**Settings → MCP Servers**) | Copilots → `AssistantPreset` | Folders → Local Knowledge Base | 8 built-in + Zed JSON |
| **Open WebUI** | **Settings → Data → Universal Chat Import** (branching JSON / Markdown) | Same Ollama `:11434` / vLLM / LiteLLM + Cloud keys | Streamable HTTP / stdio MCP | Modelfiles / Prompts → `AssistantPreset` | Collections → Local Knowledge Base | 8 built-in + Zed JSON |
| **Claude Desktop** | — | Anthropic key (`ANTHROPIC_API_KEY` / Keychain) | **Settings → MCP Servers → Claude Desktop** (one-click) or **Settings → Data → Import external IDE / app config** (`claude_desktop_config.json`) | Custom prompts → `AssistantPreset` | Local Knowledge Base | 8 built-in + Zed JSON |
| **Cursor** | — | OpenAI / Anthropic / Gemini / OpenRouter / Presets | **Settings → MCP Servers → Cursor** (one-click) or **Settings → Data** (`.cursor/mcp.json`) | `.cursorrules` → `AssistantPreset` | Repo folder → Knowledge Base (`[1]` file:line) | 8 built-in + Zed JSON |
| **VS Code (Copilot / Cline / Roo)** | — | Same provider keys (moved to OS Keychain) | **Settings → MCP Servers → VS Code** (one-click) or **Settings → Data** (`.vscode/mcp.json`) | Custom instructions → `AssistantPreset` | Repo folder → Knowledge Base | 8 built-in + Zed JSON |
| **Zed** | — | **Settings → MCP Servers → Zed** or **Settings → Data** (`settings.json` providers) + env vars | **Settings → MCP Servers → Zed** (one-click) or **Settings → Data** (`context_servers`) | Assistant profiles → `AssistantPreset` | Repo folder → Knowledge Base | **Direct Zed Theme JSON import** |
| **Continue** | — | **Settings → Data → Import external IDE / app config** (`~/.continue/config.yaml` or `config.json`) | **Settings → Data → Import external IDE / app config** (same file, or `.continue/mcpServers/*.yaml`) | Rules / slash prompts → `AssistantPreset` | `@codebase`/`@folder` → Knowledge Base | 8 built-in + Zed JSON |

---

## 1. Migrating from ChatGPT

Shale's **Universal Chat Import** (`shale_store::import_auto_file` / `AppCommand::ImportAuto`) auto-detects ChatGPT exports and delegates to its **streaming, zero-OOM ChatGPT archive importer** (`shale_store::import_chatgpt_export`), preserving your full conversation tree—including every edited prompt and regenerated answer as `< 2/3 >` sibling branches.

### Step-by-Step

1. **Export from ChatGPT**: In ChatGPT, go to **Settings → Data Controls → Export data** and download the `.zip` archive sent to your email.
2. **Unzip the archive**: Extract the `.zip` file so you have `conversations.json` (or sharded `conversations-000.json`, `conversations-001.json`, … inside the extracted folder).
   > **Note:** Shale does not read ChatGPT `.zip` archives directly—unzip first and point Shale at `conversations.json` or the extracted folder.
3. **Import into Shale**:
   - Open **Settings → Data** (`⌘,` / `Ctrl+,` → **Data**, or click **Import chats** on the empty start screen).
   - Under **Universal chat import (8 formats)**, click **Browse…** and choose `conversations.json` (or enter the path to it or to the extracted folder), then click **Import** (`AppCommand::ImportAuto`).
   - Shale streams one conversation at a time, commits each conversation in its own SQLite transaction, re-parents surviving messages across hidden system/tool nodes, preserves reasoning summaries (`thoughts` / `analysis` channels), strips ChatGPT private-use citation markers (`U+E200..U+E2FF`), and optimizes the SQLite FTS5 index automatically.
   - **Canvas and images**: Canvas documents are imported as titled code blocks on the assistant side, so their text is searchable. Partial Canvas edits keep only the changed text, and each one is a separate code block such as `tool.py (edit 1)`. Generated images are not part of `conversations.json`: Shale leaves an `*[generated image omitted]*` placeholder. Other tool calls, such as Code Interpreter runs, are not imported. The import card lists partial edits, omitted images and the number of missing tool calls for each chat after the import.
   - **Idempotent re-imports**: Conversation UUIDs are deterministic—re-running an import skips conversations that already exist locally without overwriting them.
   - **No archive size limit**: Only a short prefix is read to detect the format, so exports of several hundred megabytes work, as a single file or as shards. Progress is shown during the import. One conversation may hold up to 32 MiB of text, 500,000 JSON values and 10,000 messages; a larger one is skipped, and the import summary names it. If you quit Shale during an import, the conversations saved so far are kept, and running the import again adds the rest. A damaged file (for example a download that was cut off) or JSON nested more than 64 levels deep stops the import at that point: the conversations before it are kept, but running the same file again stops at the same place. The other chat formats are limited to 128 MiB per file. Shale loads the text of such a file, but parses its chats one at a time. If a JSON export is cut off or is not valid JSON, nothing is saved. In JSONL files and Chatbox backups, damaged lines or sessions are skipped and listed in the import summary.
4. **Connect OpenAI**: Open **Settings → Providers → OpenAI** and save your OpenAI API key (stored exclusively in your OS Keychain), or export `OPENAI_API_KEY` in your shell.

---

## 2. Migrating from Claude (claude.ai)

1. **Connect Anthropic**: Open **Settings → Providers → Anthropic** and enter your Anthropic API key (or set `ANTHROPIC_API_KEY`). Shale streams `/v1/messages` directly with `x-api-key`, normalizes cached token billing, and supports **Extended Thinking** (`low` = 2,048 / `medium` = 8,192 / `high` = 16,384 thinking tokens) from the right Inspector (`⌘I` / `Ctrl+I`).
2. **Import Past Threads**:
   - Export your Claude data archive from **claude.ai → Settings → Privacy → Export Data** and unzip `conversations.json`.
   - Open **Settings → Data** (`⌘,` / `Ctrl+,` → **Data**), click **Browse…** under **Universal chat import (8 formats)** and choose your Claude `conversations.json` or Markdown export (or paste its path), then click **Import** (`AppCommand::ImportAuto`).
   - Artifacts are imported as titled code blocks, and text that Claude extracted from pastes and uploaded files is appended to your message as an "Attached: name" section, so both are searchable. Artifact updates that only replace part of a document keep only the changed text, as a separate block such as `Landing Page (edit 1)`. Other tool calls are not imported. The import card lists both after the import, for each chat. The export does not contain the files themselves, so a message that holds only a file is kept with its name, for example `*[attachment: scan.pdf]*`. When several attached files in one conversation share a name, the later ones get a number, such as `paste.txt (2)`.
3. **Move Claude Projects to Shale**:
   - **Project Instructions** → Create a sidebar folder, open its settings (hover the folder) and paste them under **Instructions**. Chats started in the folder use them, together with the folder's default preset. To share a persona outside one project, create an `AssistantPreset` in **Settings → Presets** with your system prompt, default Claude model (for example `claude-sonnet-5-5`), temperature, and `ReasoningEffort`. Bind it to a quick-switch slot (`⌘1`–`⌘9` / `Ctrl+1`–`Ctrl+9`).
   - **Project Knowledge Files** → Open **Settings → Data → Local knowledge**, enter your project directory path, and click **Add folder** (see [Local Folder Knowledge Base](KNOWLEDGE.md)). Queries run 100% locally with hybrid BM25 + 256-dim `i8` retrieval and inject exact `[1]` file:line citations.

---

## 3. Migrating from Cherry Studio

Cherry Studio users rely on multi-provider routing, local knowledge folders, MCP servers, and assistant personas—all first-class in Shale without Electron's multi-process RAM overhead:

1. **Import Chat History**: Export your conversations from Cherry Studio (JSON or Markdown), open **Settings → Data → Universal chat import (8 formats)**, choose the file with **Browse…** or enter its path, and click **Import** (`AppCommand::ImportAuto`).
2. **Providers & Built-In Presets**:
   - Configure **OpenAI**, **Anthropic**, **Google Gemini**, and **OpenRouter** in **Settings → Providers** (keys move out of app config files into your OS Keychain).
   - For **Groq**, **DeepSeek**, **Together AI**, **Mistral**, and 17 other cloud providers and gateways, use Shale's curated [Built-In Provider Presets](PROVIDERS.md#built-in-provider-presets), which list the base URL and environment variable for each one.
   - Local **Ollama** (`:11434`) and **LM Studio** (`:1234`) are auto-detected on startup with a `300 ms` loopback probe. Click **Discover local models** in **Settings → Providers** to find [6 more local runtimes](PROVIDERS.md#local-runtime-discovery-8-runtimes-on-demand).
3. **Knowledge Bases**: Add your local document folders under **Settings → Data → Local knowledge** (see [Local Folder Knowledge Base](KNOWLEDGE.md))—no separate embedding model download or external vector DB required.
4. **Assistants → Presets**: Copy your Cherry Studio assistant system prompts and temperature/model settings into Shale's `AssistantPreset` profiles (`⌘1`–`⌘9` / `Ctrl+1`–`Ctrl+9`).
5. **MCP Servers**: Transfer stdio and HTTP MCP definitions into **Settings → MCP Servers** (see [MCP Guide](MCP.md)). Every secret `env` value or HTTP header is automatically stripped from SQLite and stored in your OS Keychain.
6. **Multi-Model Comparison**: Replace split chats with Shale's **4-Model Arena** (`⌘⇧A` / `Ctrl+Shift+A`) to race up to 4 providers side-by-side with live TTFT, `tok/s`, and USD cost telemetry.

---

## 4. Migrating from Chatbox

1. **Import Chat History**: Export your Chatbox history, open **Settings → Data → Universal chat import (8 formats)**, choose the file with **Browse…** or enter its path, and click **Import** (`AppCommand::ImportAuto`).
   - Shale reads the backup `.zip` in its current (V3, `sessions/<id>.jsonl`) and older (V2, `session.json` for each chat) form, also as an extracted folder, as well as the `-v1.json` file, older `chat-sessions` JSON, and Markdown. `settings.json` and API keys are never read.
   - From V1 and V2 files, message forks become `< 2/3 >` sibling branches, and archived threads become earlier branches of the same chat.
   - For V3 backups, Chatbox documents only the outline of the file. Shale follows the links between messages and the order of threads where it recognizes them. If it does not, it imports the messages in the order of the file. The import card says so for each chat, and also counts the records that it does not know. A damaged or encrypted chat in the `.zip` is skipped and named, and the others are imported. Which branch was selected in Chatbox is not read. This has not been tried with a real V3 backup yet.
   - Images and files are imported by name and type only, without their contents.
2. **Providers & Local Models**:
   - Enter your OpenAI, Anthropic, Gemini, or OpenRouter keys in **Settings → Providers** (or reuse existing `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `GEMINI_API_KEY` / `OPENROUTER_API_KEY` environment variables).
   - If you use **Ollama** or **LM Studio** in Chatbox, start the local server as usual—Shale auto-detects `127.0.0.1:11434` and `127.0.0.1:1234` with zero configuration and bills local runs at `$0.00`.
   - For **Fireworks**, use its one-click card in **Settings → Providers**. For **vLLM** and `llama-server`, click **Discover local models** there. For LiteLLM and other custom endpoints, fill in the **OpenAI-Compatible** card (see [Providers Guide](PROVIDERS.md#custom-openai-compatible-endpoints)).
3. **Copilots → Assistant Presets**: Move your Chatbox Copilot system prompts into **Settings → Presets** so you can switch personas instantaneously with `⌘1`–`⌘9` / `Ctrl+1`–`Ctrl+9`.
4. **MCP Tools**: Migrate Chatbox MCP server entries into **Settings → MCP Servers** (`stdio` or Streamable `http`) and benefit from Shale's deny-by-default approval gate and `.env_clear()` subprocess isolation.
5. **Quick Access**: Replace tray popups with Shale's floating **Quick Ask** (`⌘⇧Space` / `Ctrl+Shift+Space`, or bind your OS launcher to `shale --quick-ask`).

---

## 5. Migrating from Open WebUI

If you run Open WebUI locally for Ollama, vLLM, or LiteLLM and want a single native binary (a ~24 MB download, 56 MB on disk) with zero Docker containers, Python virtualenvs, or browser tabs:

1. **Import Chat History**: Export your Open WebUI conversations as JSON (preserving branching trees) or Markdown, open **Settings → Data → Universal chat import (8 formats)**, choose the file with **Browse…** or enter its path, and click **Import** (`AppCommand::ImportAuto`). Inline reasoning moves to the Reasoning panel; images and files are imported by name and type only, without their contents.
2. **Connect Directly to Your Existing Local Runtime**:
   - **Ollama (`:11434`)**: Already auto-detected on startup—no Docker networking (`host.docker.internal`) workarounds needed. For long multi-turn chats, raise **Context size** on the Ollama card in **Settings → Providers**.
   - **vLLM / llama.cpp**: Click **Discover local models** in **Settings → Providers**, then **Add** next to the detected runtime.
   - **LiteLLM, or a runtime on a non-default port**: Enter its endpoint (e.g., `http://127.0.0.1:4000/v1`) in the **OpenAI-Compatible** card in **Settings → Providers**.
3. **Replace Open WebUI Documents / RAG Collections**:
   - Register the underlying local directories in **Settings → Data → Local knowledge** (see [Local Folder Knowledge Base](KNOWLEDGE.md)). Incremental 128-bit FNV-1a hashing re-indexes only modified files, and hybrid BM25 + 256-dim `i8` RRF search runs directly in SQLite WAL.
4. **Modelfile System Prompts → Assistant Presets**: Copy workspace prompts and sampling parameters (`temperature`, `top_p`, `max_tokens`) into `AssistantPreset` profiles; use `⌘5` / `Ctrl+5` (**Local Private**) for instant local Ollama sessions (web search, `@url`, and MCP servers can still go online).
5. **Keep Credentials Out of `.env` Files**: Move cloud API keys from Open WebUI's Docker environment variables into Shale's OS Keychain (`Settings → Providers`).

---

## 6. Migrating from Claude Desktop

Claude Desktop's biggest workflow investment is usually its `claude_desktop_config.json` MCP server definitions (located at `~/Library/Application Support/Claude/claude_desktop_config.json` on macOS, `$XDG_CONFIG_HOME/Claude/claude_desktop_config.json` on Linux (`~/.config` when `XDG_CONFIG_HOME` is unset), or `%APPDATA%\Claude\claude_desktop_config.json` on Windows).

### Importing Directly in the UI

- **One-click platform import**: Open **Settings → MCP Servers** (`⌘,` / `Ctrl+,` → **MCP Servers**) and click **Claude Desktop** to import directly from your OS's default `claude_desktop_config.json` location (`AppCommand::ImportDefaultExternalConfig`).
- **Custom path**: Enter any file path in **Settings → MCP Servers → Import file** or **Settings → Data → Import external IDE / app config → Import config**.

### How `claude_desktop_config.json` Maps to Shale `McpServerConfig`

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
- **No inherited LLM keys**: Shale runs `.env_clear()` on every stdio child process so third-party MCP servers do not inherit `ANTHROPIC_API_KEY` or `OPENAI_API_KEY` from your shell. This is not a sandbox: see [Install Only Servers That You Trust](MCP.md#install-only-servers-that-you-trust).
- **Strict deny-by-default approval**: Every `tools/call` pauses in `ToolApprovalState::Pending` with full pretty-printed JSON arguments until you explicitly click **Approve**, unless you chose [**Always allow**](MCP.md#always-allow) for that tool. Untrusted server annotations such as `readOnlyHint` never approve a call. They add badges to the card and decide whether an **Always allow** grant [stays active beside text from outside](MCP.md#gate-guarantees).

---

## 7. Migrating from Cursor

Many developers keep Cursor for inline editor edits while moving deep architectural research, multi-model comparisons, and long branching discussions to Shale:

1. **Import `.cursor/mcp.json` / `~/.cursor/mcp.json`**:
   - Open **Settings → MCP Servers** and click **Cursor** for one-click import from `~/.cursor/mcp.json`, or enter a project `.cursor/mcp.json` path in **Settings → MCP Servers → Import file** or **Settings → Data → Import external IDE / app config → Import config** (`AppCommand::ImportExternalConfig`).
   - Stdio servers (`command`, `args`, `env`) map 1-to-1 to Shale's `"transport": { "type": "stdio", ... }`, and remote HTTP servers (`url`, `headers`) map to Shale's Streamable HTTP transport.
2. **Codebase Q&A with Exact Citations**: Register your project repository folder in **Settings → Data → Local knowledge** (see [Local Folder Knowledge Base](KNOWLEDGE.md)). Shale respects `.gitignore`/`.shaleignore`, skips `.git`, `target`, `node_modules`, `dist`, `build`, and `vendor` automatically, splits code cleanly at symbol boundaries (`fn`, `struct`, `class`, `export function`, `def`), and returns `[1] src/path/file.rs:12-48` citations.
3. **`.cursorrules` / `.cursor/rules/` → Assistant Presets**: Paste your repository guidelines into a dedicated `AssistantPreset` (or keep `.cursorrules` / architecture Markdown files inside your indexed Knowledge Base folder).
4. **Side-by-Side Model Benchmarking**: Use **4-Model Arena** (`⌘⇧A` / `Ctrl+Shift+A`) to compare Claude, GPT-4.1/o3, Gemini 2.5 Pro, and local Qwen/Llama on the same design prompt before choosing a model for your sprint.

---

## 8. Migrating from VS Code (Copilot Chat / Cline / Roo Code)

1. **Import `.vscode/mcp.json`**:
   - Open **Settings → MCP Servers** and click **VS Code** for one-click import from your default user MCP config path, or enter a workspace `.vscode/mcp.json` path in **Settings → MCP Servers → Import file** or **Settings → Data → Import external IDE / app config → Import config** (`AppCommand::ImportExternalConfig`).
   - VS Code stores MCP servers under `"servers"` with `"type": "stdio"` or `"type": "http"`. Replace any `${input:...}` placeholders with concrete values or update them in **Settings → MCP Servers**—Shale moves all `env` and `headers` values directly into your OS Keychain:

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
3. **Custom Instructions → Assistant Presets**: Copy your `.github/copilot-instructions.md` or Cline custom instructions into an `AssistantPreset` bound to a hotkey slot (`⌘1`–`⌘9` / `Ctrl+1`–`Ctrl+9`).
4. **Workspace Docs → Local Knowledge Base**: Index your repository folder in **Settings → Data → Local knowledge** (24 code/doc extensions + PDF text extraction, `2 MiB` file cap) without loading a separate extension host.

---

## 9. Migrating from Zed

Shale is built on GPUI (`gpui = "=0.3.0"` via `gpui-kit`), so Zed users will feel immediately at home—including **direct reuse of Zed theme files**:

1. **Bring Your Exact Zed Theme**:
   - Copy the JSON contents of any theme from `~/.config/zed/themes/` (or the Zed theme gallery).
   - Open **Settings → Appearance** (`⌘,` / `Ctrl+,` → **Appearance**), paste the JSON into **Import Zed Theme JSON**, and click **Apply Zed Theme** (`shale_core::theme::import_zed_theme_json`).
   - Prefer a popular built-in? **Catppuccin Mocha**, **Gruvbox Dark**, **Tokyo Night**, and **Rosé Pine Dawn** already ship built into Shale alongside **Shale Dark**, **Shale Light**, **Shale High-Contrast Dark**, and **Shale High-Contrast Light** (see [Themes Guide](THEMES.md)).
2. **Import Zed `context_servers` & Providers (`~/.config/zed/settings.json`)**:
   - Open **Settings → MCP Servers** and click **Zed** for one-click import from `~/.config/zed/settings.json` (`$XDG_CONFIG_HOME/zed/settings.json` on Linux when set, `%APPDATA%\Zed\settings.json` on Windows), or enter a custom path in **Settings → Data → Import external IDE / app config → Import config** (`AppCommand::ImportExternalConfig`). Shale imports both `"context_servers"` (MCP stdio servers) and supported provider/model definitions automatically.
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
3. **Reuse Environment Variables & Shortcuts**: Shale reads the same standard shell variables (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`) as fallback when no OS Keychain entry is set, and shares familiar keyboard-first navigation (`⌘K` / `Ctrl+K` Command Palette, `⌘,` / `Ctrl+,` Settings, `⌘B` / `Ctrl+B` Sidebar). Global search has no shortcut: open it from the sidebar search button or the Command Palette.

---

## 10. Migrating from Continue

1. **Import Models, Providers & MCP Servers from `~/.continue/config.yaml`**:
   - Open **Settings → Data → Import external IDE / app config**, enter the path to `~/.continue/config.yaml`, and click **Import config** (`AppCommand::ImportExternalConfig` / `import_continue_config`). Shale imports the `models` and `mcpServers` entries and isolates any API keys into your OS Keychain.
   - The deprecated `~/.continue/config.json` also works, including its `experimental.modelContextProtocolServers` entries. Continue ignores it when `config.yaml` exists, so prefer the YAML file.
   - Imported MCP servers are turned off. Check what each one runs, then enable it in **Settings → MCP Servers**.
   - Shale cannot read Continue's secrets. An API key, environment variable, or header that contains a `${{ secrets.NAME }}` reference is left unset, and a notification names it so you can enter the value in Shale. A model with such a reference in `apiBase`, and an MCP server with one in `url`, `command` or `args`, is skipped.
   - Models whose `roles` do not include `chat`, and Continue Hub blocks (`uses: owner/block`), are skipped with a warning.
   - A file may list up to 500 models and 500 MCP servers. The other rules are the same as for every [MCP and provider import](MCP.md#configuring-mcp-servers).
2. **Standalone MCP server files**:
   Import each `.continue/mcpServers/*.yaml` file the same way, one path at a time.
3. **Continue Rules & Custom Prompts → Assistant Presets**: Move your `.continue/rules/*.md` or custom system prompts into `AssistantPreset` profiles (`⌘1`–`⌘9` / `Ctrl+1`–`Ctrl+9`).
4. **`@codebase` / `@folder` → Local Folder Knowledge Base**: Register your repository directory in **Settings → Data → Local knowledge** (see [Local Folder Knowledge Base](KNOWLEDGE.md)) to replace Continue's local embedding index with Shale's zero-dependency 256-dim `i8` + SQLite FTS5 hybrid search and `[1]` inline citations.

---

## Verifying Your Migration

After moving your keys, history, MCP servers, and folders into Shale, run through this quick checklist:

1. **Verify OS Keychain credentials**: Open **Settings → Providers** (`⌘,` / `Ctrl+,`) and confirm configured cloud providers show `Keychain · <N> models` and local Ollama/LM Studio show `Local · <N> models`.
2. **Test instant global search**: Open global search from the sidebar search button or the Command Palette (there is no shortcut) and query your imported chat archive across all threads via SQLite FTS5 (`< 50 ms` p50 even at 100k messages).
3. **Verify branch preservation**: Open an imported thread that had edited prompts or regenerated replies and confirm the `< 2/3 >` branch controls and Inspector **Branch Map** (`⌘I` / `Ctrl+I`) display every fork.
4. **Test an MCP approval card**: Enable one server in **Settings → MCP Servers**, ask a question that triggers a tool call, and verify the inline **Pending** approval card displays the full JSON arguments before execution.
5. **Confirm portable backups**: Open **Settings → Data → Export current chat** to export any thread as clean **Markdown** (**Export as Markdown**, active branch with branch labels; hidden `<!-- shale:… -->` comments mark where each message starts and ends, so keep them if you plan to import the file again) or lossless **JSON** (**Export JSON**, `shale.conversation` v1 preserving the entire branch tree; local attachment paths are left out, `@url` addresses are reduced to their host, and Local Knowledge sources are named by folder and path below it. JSON also contains short excerpts of the Local Knowledge files and web pages used in replies, and a reply you rated has an optional `rating` with your thumb and note, which Shale restores when you import the file. The model, system prompt and other parameters of the chat are left out. The file only says, as `local_only`, if the chat must stay on your computer or local network), or as one **HTML** file to share with people who do not have Shale (**Export HTML**), with an optional custom destination path (type it or click **Browse…**; a destination chosen with **Browse…** is used for one export and then cleared). See [Sharing a conversation](ARCHITECTURE.md#sharing-a-conversation) for what the HTML file contains. To move everything into another profile, use a library file (next section). To back up everything at once, use **Settings → Data → Back up database** or `shale --backup-db <new file>`. To get the same state on another computer, restore that file there with **Restore backup…** or, with Shale closed, `shale --restore-db <file>`, then enter your API keys again. The backup is not encrypted and has no API keys in it.
   To carry a thread between two profiles or machines, export it as JSON and import the file under **Universal Chat Import**. Importing a newer export of the same thread adds the messages that are missing and keeps everything already there, including your local title. A chat that must stay on your computer or local network stays so after the import. If the thread is here already, an import never removes that choice. It adds it together with new messages and says so. Files of older versions do not hold it. A JSON export can be up to 1 GiB, with attachments embedded; larger threads are refused at export time. A reply that was still being generated when the file was exported is imported as cancelled, and it keeps its partial text even if you later import an export with the finished reply. The import summary says how many replies were cut off this way and gives the first reasons why threads were skipped. A chat that you import again from such a file counts as an [imported chat](../SECURITY.md#text-from-outside), so tools with **Always allow** ask again in it.
6. **Optional isolated profiles**: Launch Shale against a separate database file at any time with `shale --db /path/to/work.db` (or `shale --db :memory:` for ephemeral testing). On macOS and Linux Shale gives the database files mode `0600`, so other users cannot read them unless, on macOS, the folder passes on access control list (ACL) entries that allow it. Shale does not change the permissions of an existing folder that you choose. Choose a folder that only you can write to: anyone else who can write there could delete or replace the database, and Shale warns you at startup if the folder's mode allows that.

---

## Moving the whole library

**Settings → Data → Whole Library** writes everything into one file and brings it into another profile or computer (`AppCommand::ExportLibrary`, `AppCommand::ImportLibrary`).

**In the file:** all chats with every branch, the names of their folders and embedded attachments, the sources of replies with short excerpts of your files and of web pages, the price at which a reply was billed, Arena runs, presets, prompts, the names and addresses of providers, MCP servers, the names and locations of knowledge folders, and the display, sending, title, budget and knowledge settings. Anyone who has the file can read them. On macOS and Linux only your user can open the file (mode `0600`). On Windows it gets the permissions of the folder you save it in.

**Not in the file:**

- API keys and tokens, and the values of variables, headers and URL queries. A key that somebody typed into a chat, a preset or a prompt is part of that text and stays in it.
- Almost all arguments of MCP servers. Shale keeps only the package that a launcher such as `npx`, `uvx` or `docker run` runs, and a few options without a value such as `-y`. Everything else becomes `[REDACTED]`, because a token looks like any other word. A program path is reduced to its file name, and unknown parts of an address are replaced.
- "Always allow" permissions.
- The instructions and the preset of a folder. A chat that already uses them keeps its own copy, which Shale uses here only after you choose **Use them** in that chat.
- The model, system prompt and other parameters of each chat, its unsent draft, and which knowledge folders it uses. An imported chat starts with your current model and settings, so check them before you send. A chat with the built-in **Local Private** preset keeps it. The file does say which chats must stay on your computer or local network, whether through a preset or their own parameters, and Shale does not send those to a hosted service here either. An Arena run keeps this for each column.
- The system prompts of Arena runs. The other parameters of each column are in the file. A retry of an imported run is sent without a system prompt.
- Which branch you last viewed at places that are not on the visible path of a chat.
- Your ratings of replies and the notes with them (`reply_ratings` for both chats and Arena runs are intentionally omitted from portable library files; use a per-chat Shale JSON export to move chat ratings, or a full database backup to move all ratings).
- The MCP servers that a deleted preset was limited to.
- The setup of [multi-device sync](SYNC.md) and the values it kept from conflicts. Set sync up again in the new profile.
- All parts of a web address of a source but its host.
- The system prompt and the other parameters from the model settings, the selected provider, model and preset, and the response timeout.
- The web search service, the global shortcut, imported themes, the theme that follows the system, the prices that you entered for models, and the settings for the tray, notifications, voice, timestamps, reopening the last chat, local models, the performance display and the side panels.
- The record of past spending. Imported chats and Arena runs keep their token counts and costs, but do not count towards the totals and the budget in the new profile.
- The search index and the files in knowledge folders. Only the location of a knowledge folder is included, so that you can set it up again.

An item whose data is damaged is left out as well. The export names it and goes on.

**Importing** first shows what will be added, what is here already and what differs. Nothing changes until you click **Import**.

- A chat that is here already never loses the choice to stay local. If the file says that it must stay local and adds messages to it, it stays local from then on, and the report names it.
- Chats return to their folders. A folder of the same name is used if there is one. Chats that are here already gain only the messages they lack, and importing the same file again adds nothing. Messages that you deleted here since come back.
- Everything in the file counts as [text from outside](../SECURITY.md#text-from-outside), so tools with **Always allow** ask again in these chats.
- A preset that is limited to MCP servers which are not in the file gets no tools until you choose servers for it.
- A preset, a prompt or a setting that differs here is replaced only if you turn that on. Providers and MCP servers that exist here are never replaced, because their stored keys would then go to an address or program that the file chose. The preview shows both addresses, so that you can enter the other one yourself.
- New MCP servers and providers are added turned off. The preview lists the arguments, addresses, variables and headers that you have to enter for each server. A very long list is shortened and says how many more there are. Shale does not start a server while one of them is still `[REDACTED]` or has no value yet.
- Shale asks you to choose each knowledge folder again. It never uses the path in the file by itself.
- You can go on working during an import. It is saved in short steps, and replies and new chats wait only for a moment between them. A single very large message takes longer. If the import fails or you click **Stop**, what it has added so far stays, and Shale says so. Import the same file again to add the rest. Your settings are replaced last. The windows load them right after that. A setting that you change earlier during the import is replaced too if the file has another value for it.
- A file from a newer version of Shale is refused with a message that asks you to update.

A chat can have up to 200,000 messages and 1 GiB, and a message 256 MiB. An MCP server can have up to 200 arguments and 100 variables or headers. Everything except chats and Arena runs can be up to 64 MiB together. An item above a limit is left out, and the export names it. An import skips a server with too many parts and says so, and refuses a file whose chats or other items are larger than this. Of the MCP servers that a preset turns on, an import keeps the first 100.

**This is not a backup of the database.** A copy of `shale.db` restores exactly one state of one profile and replaces what is there, including permissions, indexes and every setting. A library file is made for moving: it leaves out what belongs to one computer, is added to what is there, and can be read by later versions of Shale. Neither one contains the keys in your OS keychain.

The file (`.shalelibrary`) is text with one JSON object per line. The first line is `{"format":"shale.library","version":1,…}`, each following line is `{"type":…,"data":…}`, and the last one has the type `end` with the number of items.
