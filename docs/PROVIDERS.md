# Model Providers & Credentials

Shale connects directly from your machine to cloud APIs and local inference runtimes—no proxy servers, no telemetry, and no cloud sync. All 7 `ProviderKind` backends share a unified streaming engine (`shale-providers`) with byte-safe SSE parsing, 8 ms frame coalescing, tool calling, and per-message latency/cost tracking.

---

## Provider Overview

| Provider (`ProviderKind`) | Default Base URL | Auth Header | Env Var Fallback | Keychain Account | Model Discovery |
| --- | --- | --- | --- | --- | --- |
| **OpenAI** (`openai`) | `https://api.openai.com/v1` | `Authorization: Bearer <key>` | `OPENAI_API_KEY` | `provider:openai` | `GET /v1/models` |
| **Anthropic** (`anthropic`) | `https://api.anthropic.com/v1` | `x-api-key: <key>` | `ANTHROPIC_API_KEY` | `provider:anthropic` | `GET /v1/models?limit=1000` |
| **Google Gemini** (`google`) | `https://generativelanguage.googleapis.com/v1beta` | `x-goog-api-key: <key>` | `GEMINI_API_KEY` | `provider:google` | `GET /v1beta/models?pageSize=1000` |
| **OpenRouter** (`open_router`) | `https://openrouter.ai/api/v1` | `Authorization: Bearer <key>` | `OPENROUTER_API_KEY` | `provider:openrouter` | `GET /api/v1/models` |
| **Ollama** (`ollama`) | `http://localhost:11434` | None (omitted) | — | `provider:ollama` | `GET /api/tags` (auto-detect `:11434`) |
| **LM Studio** (`lm_studio`) | `http://localhost:1234/v1` | None (optional) | — | `provider:lm_studio` | `GET /v1/models` (auto-detect `:1234`) |
| **OpenAI-Compatible** (`open_ai_compatible`) | User-configured | `Authorization: Bearer <key>` (if set) | — | `provider:openai_compatible` (or custom) | `GET {base}/models` |

---

## Cloud Providers

### OpenAI

- **Configuration**: Open **Settings → Providers → OpenAI**, paste your API key (saved to the OS keychain), or set `OPENAI_API_KEY` in your shell environment.
- **Endpoints**: Streams `POST {base}/chat/completions` with `stream_options: { "include_usage": true }`. Refreshes models via `GET {base}/models` (filtering out embedding, audio, image-generation, moderation, and legacy instruct IDs).
- **Reasoning models (`o1`, `o3`, `o4-mini`, `gpt-5*`)**: Shale automatically switches `max_tokens` → `max_completion_tokens`, omits unsupported `temperature`/`top_p` parameters, and maps Inspector **Reasoning effort** (`low` / `medium` / `high`) to `reasoning_effort`.
- **Cached token accounting**: `prompt_tokens_details.cached_tokens` is billed at the discounted cached rate in `ModelPricing::estimate_cost_usd`.

### Anthropic

- **Configuration**: Open **Settings → Providers → Anthropic** and add your key, or set `ANTHROPIC_API_KEY`.
- **Endpoints & Headers**: Streams `POST {base}/messages` with `x-api-key` and `anthropic-version: 2023-06-01`. System prompts are sent in the top-level `system` field, and consecutive same-role messages are normalized automatically.
- **Extended Thinking**: When `ReasoningEffort` is enabled on Claude 3.7 / 4 models, Shale sets `thinking: { "type": "enabled", "budget_tokens": ... }` (mapped from `low` = 2,048 / `medium` = 8,192 / `high` = 16,384, clamped against `max_tokens`), omits `temperature`/`top_p`, streams `thinking_delta` blocks into collapsible reasoning disclosures, and retains block `signature` values across tool-call turns.
- **Cache accounting**: Because Anthropic excludes cached reads/creations from `usage.input_tokens`, Shale normalizes `TokenUsage.input_tokens = input_tokens + cache_read_input_tokens + cache_creation_input_tokens` with `cached_tokens = cache_read_input_tokens` so cost estimates match billed usage.
- **Model catalog**: Paginates `GET /v1/models?limit=1000` (`after_id`), falling back gracefully to Shale's built-in Claude catalog when offline or unauthenticated.

### Google Gemini

- **Configuration**: Open **Settings → Providers → Google Gemini** and add your AI Studio API key, or set `GEMINI_API_KEY`.
- **Security**: Authentication is sent strictly via the `x-goog-api-key` HTTP header—**never** as a `?key=` URL query parameter—so credentials cannot appear in proxy logs, error messages, or stack traces.
- **Endpoints**: Streams `POST {base}/models/{model_id}:streamGenerateContent?alt=sse`.
- **Thinking & Tool Calling**: Enables `thinkingConfig: { "includeThoughts": true, "thinkingBudget": ... }` for Gemini 2.5+ thinking models (falling back to `thinkingLevel` on Gemini 3.x), routes `thought: true` parts to reasoning disclosures, sanitizes MCP JSON Schemas to Gemini's OpenAPI subset, and preserves `thoughtSignature` across tool loops.
- **Model catalog**: Paginates `GET /v1beta/models?pageSize=1000`, keeping `gemini-*` models supporting `generateContent`, with a built-in fallback catalog (`gemini-2.5-pro`, `gemini-2.5-flash`, `gemini-2.5-flash-lite`, `gemini-2.0-flash`).

### OpenRouter

- **Configuration**: Open **Settings → Providers → OpenRouter** and add your key, or set `OPENROUTER_API_KEY`.
- **Model & Pricing Sync**: Fetches the full catalog from `GET https://openrouter.ai/api/v1/models` off the UI thread, converting OpenRouter's per-token USD strings into Shale's per-million `ModelPricing` (and honoring `usage.cost` when returned in the stream).
- **Keep-Alives & Attribution**: Gracefully ignores `: OPENROUTER PROCESSING` SSE comments and sends `HTTP-Referer: https://github.com/nkmohit/shale` and `X-Title: Shale`.

---

## Local Models (Zero Cloud Billing)

Local providers report `ModelPricing::free()` (`$0.00` cost) and require no API key.

### Startup Auto-Detection

At startup (and whenever you click **Refresh Models**), Shale launches two detached, concurrent probes off the UI thread (`tokio::join!`) with a `300 ms` timeout and `.no_proxy()` (bypassing system `HTTP_PROXY` / `HTTPS_PROXY` variables so loopback traffic never stalls):

1. **Ollama**: `GET http://127.0.0.1:11434/api/tags`
2. **LM Studio**: `GET http://127.0.0.1:1234/v1/models`

Probes use the literal `127.0.0.1` address rather than `localhost` to avoid IPv6 `::1` resolution delays. If a runtime is not running, the probe fails silently and marks the provider offline without delaying startup.

### Ollama (`:11434`)

```bash
# Pull a local coding model and start Ollama
ollama pull qwen2.5-coder:14b
ollama serve
```

- **Base URL**: `http://localhost:11434` (Shale queries `/api/tags` for installed models and automatically targets `/v1/chat/completions` for OpenAI-compatible streaming).
- **Context window note**: Ollama defaults to a smaller context window (often 2k–4k tokens) unless configured via a Modelfile (`PARAMETER num_ctx 32768`) or server setting (`OLLAMA_CONTEXT_LENGTH`). For long multi-turn conversations, raise `OLLAMA_CONTEXT_LENGTH` before launching `ollama serve`.
- **Built-in preset**: Press `⌘5` / `Ctrl+5` (**Local Private**) to switch directly to offline Ollama mode.

### LM Studio (`:1234`)

1. Load a model in LM Studio and enable **Local Server** on port `1234` (default).
2. Shale detects `http://127.0.0.1:1234/v1/models` automatically, filtering out embedding models.
3. Reasoning models that emit inline `<think>...</think>` tags (such as DeepSeek-R1 distills) are parsed incrementally across chunk boundaries and rendered in collapsible reasoning blocks.

---

## Custom OpenAI-Compatible Endpoints

Use **Settings → Providers → Add custom provider** (`ProviderKind::OpenAiCompatible`) for any server implementing the OpenAI Chat Completions SSE API—such as **vLLM**, **llama.cpp (`llama-server`)**, **LiteLLM**, **Groq**, **Together**, or **Fireworks**:

| Field | Example (Local `llama-server`) | Example (Hosted Groq) |
| --- | --- | --- |
| Display Name | `llama.cpp Local` | `Groq` |
| Base URL | `http://127.0.0.1:8080/v1` | `https://api.groq.com/openai/v1` |
| API Key | *(optional — leave blank to omit `Authorization` header)* | `gsk_...` (stored in OS keychain) |

**URL & compatibility rules:**
- Shale uses your `base_url` verbatim (trimming only a trailing `/`) and sends requests to `{base_url}/chat/completions` and `{base_url}/models`.
- Non-loopback endpoints require `https://` to prevent plaintext credential transmission.
- If an older server rejects `stream_options.include_usage` with HTTP `400`, Shale automatically retries once without `stream_options`.

---

## OS Keychain Storage & Security Guarantees

Shale separates provider metadata from secrets at the type-system level:

1. **Zero plaintext persistence**: `ProviderConfig` contains only `id`, `kind`, `display_name`, `base_url`, `enabled`, and `keychain_account` (e.g., `"provider:anthropic"`). Raw keys are never written to SQLite, FTS5, settings files, or conversation exports.
2. **Native OS Keychain (`KeyringSecretStore`)**: All secrets are stored via `shale_core::SecretStore` under service name `"shale"`:
   - **macOS**: macOS Keychain
   - **Windows**: Windows Credential Manager
   - **Linux**: Secret Service API (D-Bus, e.g., GNOME Keyring / KWallet)
   - **Headless / Tests**: `MemorySecretStore` (in-memory, never written to disk)
3. **Hardened in-memory representation (`SecretKey`)**:
   - `Debug` and `Display` always output `"[REDACTED]"`.
   - `Serialize` and `Deserialize` are intentionally not implemented.
   - `Drop` overwrites the entire backing buffer (`0..capacity`) with `std::ptr::write_volatile` and a `SeqCst` compiler fence before clearing.
4. **HTTP transport hardening**:
   - Auth headers are flagged with `HeaderValue::set_sensitive(true)`.
   - HTTP redirects are disabled (`reqwest::redirect::Policy::none()`) so credentials are never forwarded cross-origin.
   - `reqwest::Error` instances have URLs stripped before surfacing to `ProviderError` or UI notifications.
5. **Streaming reliability**: Streaming clients use a `10 s` connect timeout, a `60 s` per-chunk idle timeout, and **no** total-request timeout (so long generations are never killed mid-response), paired with immediate socket cancellation on `StopGeneration` (`⌘.` / `Ctrl+.`).
