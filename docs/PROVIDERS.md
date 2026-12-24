# Model Providers & Credentials

Shale connects directly from your machine to cloud APIs and local inference runtimes, with no Shale-operated relay servers, no telemetry, and no Shale-hosted sync service. All 7 `ProviderKind` backends share a unified streaming engine (`shale-providers`) with byte-safe SSE parsing, 8 ms frame coalescing, tool calling, and per-message latency/cost tracking.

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
| **OpenAI-Compatible** (`open_ai_compatible`) | User-configured (or [Built-In Preset](#built-in-provider-presets)) | `Authorization: Bearer <key>` (if set) | Preset `api_key_env_hint` | `provider:openai_compatible` (or `provider:<preset>`) | `GET {base}/models` |

### Image Input

Shale holds back images only from models that are known to be text-only. It asks, in this order: the provider's model list from this session, what the same provider reported before the last restart, and a built-in list of well-known model names. If none of them knows the model, the images are sent and any error from the provider is shown.

---

## Cloud Providers

### OpenAI

- **Configuration**: Open **Settings → Providers → OpenAI**, paste your API key (saved to the OS keychain), or set `OPENAI_API_KEY` in your shell environment.
- **Endpoints**: Streams `POST {base}/chat/completions` with `stream_options: { "include_usage": true }`. Refreshes models via `GET {base}/models` (filtering out embedding, audio, moderation, and legacy instruct IDs). `gpt-image-*` and `dall-e-*` are listed as [image models](#image-generation). Speech models are listed separately for [dictation and read-aloud](VOICE.md).
- **Reasoning models (`o1`, `o3`, `o4-mini`, `gpt-5*`, `gpt-6*`)**: Shale automatically switches `max_tokens` → `max_completion_tokens`, omits `temperature`/`top_p` when requests go to OpenAI itself (always, except that `gpt-5.1*`, `gpt-5.2*` and `gpt-5.4*` get them while no reasoning effort is set, because these do not reason by default), and maps Inspector **Reasoning effort** (`low` / `medium` / `high`) to `reasoning_effort`. On OpenRouter and on OpenAI-compatible endpoints such as Azure OpenAI or LiteLLM, these model names also get `max_completion_tokens`, but `temperature` and `top_p` are sent as you set them and left out only if the server rejects them (see [Custom OpenAI-Compatible Endpoints](#custom-openai-compatible-endpoints)).
- **Cached token accounting**: `prompt_tokens_details.cached_tokens` is billed at the discounted cached rate in `ModelPricing::estimate_cost_usd`.
- **Reasoning token accounting**: OpenAI and OpenRouter include reasoning tokens in `completion_tokens`, xAI reports them separately. When `total_tokens` shows that they are separate, Shale adds them to the output tokens, so they are billed once on every server.

### Anthropic

- **Configuration**: Open **Settings → Providers → Anthropic** and add your key, or set `ANTHROPIC_API_KEY`.
- **Base URL**: `/v1` is appended when the path does not end in a version segment, so `https://api.anthropic.com` and gateway URLs such as `https://<host>/anthropic` work as is. If the versioned URL answers 404, Shale tries the base URL as typed and remembers it if it works, so gateways that serve `{base}/messages` directly also work.
- **Endpoints & Headers**: Streams `POST {base}/messages` with `x-api-key` and `anthropic-version: 2023-06-01`. System prompts are sent in the top-level `system` field, and consecutive same-role messages are normalized automatically.
- **Extended thinking**: Applies only when the Inspector **Reasoning effort** is set. The wire format depends on the model (`anthropic_capabilities`):

  | Models | Request fields | `temperature` / `top_p` |
  | --- | --- | --- |
  | Claude 4.6+, Claude 5.x, Fable | `thinking: { "type": "adaptive", "display": "summarized" }` plus `output_config: { "effort": "low" \| "medium" \| "high" }` | Omitted while thinking is on. Claude 4.7+, 5.x, and Fable never receive them, even with thinking off. |
  | Claude 3.7 and 4.0–4.5 | `thinking: { "type": "enabled", "budget_tokens": ... }` | Omitted while thinking is on |
  | Older Claude models and unrecognized model IDs | None | Sent when set |

  In budget mode, `low` / `medium` / `high` map to 2,048 / 8,192 / 16,384 tokens, capped at half of `max_tokens` so the visible answer keeps the rest. If half of `max_tokens` is below 1,024, thinking is not requested. In adaptive mode there is no separate budget: thinking and the answer share `max_tokens`.

  If the API rejects one of these fields with HTTP `400`, Shale drops the rejected field and retries. `thinking_delta` blocks stream into collapsible reasoning disclosures, and block `signature` values are retained across tool-call turns.
- **Cache accounting**: Because Anthropic excludes cached reads/creations from `usage.input_tokens`, Shale normalizes `TokenUsage.input_tokens = input_tokens + cache_read_input_tokens + cache_creation_input_tokens` with `cached_tokens = cache_read_input_tokens` so cost estimates match billed usage.
- **Model catalog**: Paginates `GET /v1/models?limit=1000` (`after_id`), falling back gracefully to Shale's built-in Claude catalog when offline or unauthenticated.

### Google Gemini

- **Configuration**: Open **Settings → Providers → Google Gemini** and add your AI Studio API key, or set `GEMINI_API_KEY`.
- **Security**: Authentication is sent strictly via the `x-goog-api-key` HTTP header—**never** as a `?key=` URL query parameter—so credentials cannot appear in proxy logs, error messages, or stack traces.
- **Base URL**: `/v1beta` is appended when the path does not end in a version segment, with the same fallback to the URL as typed after a 404. Vertex AI publisher URLs (`.../v1/publishers/google`, also behind a gateway prefix) are used as is.
- **Endpoints**: Streams `POST {base}/models/{model_id}:streamGenerateContent?alt=sse`.
- **Thinking & Tool Calling**: Enables `thinkingConfig: { "includeThoughts": true, "thinkingBudget": ... }` for Gemini 2.5+ thinking models (falling back to `thinkingLevel` on Gemini 3.x / 4.x), routes `thought: true` parts to reasoning disclosures, sanitizes MCP JSON Schemas to Gemini's OpenAPI subset, and preserves `thoughtSignature` across tool loops.
- **Model catalog**: Paginates `GET /v1beta/models?pageSize=1000`, keeping `gemini-*` models supporting `generateContent` (including [image models](#image-generation)), with a built-in fallback catalog (`gemini-4-carbon`, `gemini-4-neon`, `gemini-4-hydrogen`).

### OpenRouter

- **Configuration**: Open **Settings → Providers → OpenRouter** and add your key, or set `OPENROUTER_API_KEY`.
- **Model & Pricing Sync**: Fetches the full catalog from `GET https://openrouter.ai/api/v1/models` off the UI thread, converting OpenRouter's per-token USD strings into Shale's per-million `ModelPricing`.
- **Cost tracking**: Costs are estimated from the token counts the API reports. Each reply (chat, Quick Ask, Arena, automatic titles, compaction) is priced at the rate that the synced list has for its model when the request is made. That rate is stored with the reply and never changes later. The message, the inspector, **Usage & Cost** and the monthly budget all use it.
  - A model without a price in the synced list, such as `openrouter/auto` or an ID with a routing suffix like `:nitro`, is shown as "cost unknown". So is a model that also bills each request, such as `google/lyria-4`. `:free` models cost `$0`.
  - The list is not kept over a restart. Until you press **Models** on the provider card again, replies are priced from the built-in table (`default_model_pricing`), and the cost of a model missing there is unknown. The same applies to replies from older versions.
  - Only the listed base price per token counts. Fees per image or per web search, prices that depend on the time of day, and a second price step for long prompts are not included. Shale does not request or read OpenRouter's `usage.cost`, so the amount OpenRouter bills can differ from the estimate.
- **Prompt-length tiers**: `pricing.overrides` entries whose only condition is `min_prompt_tokens` become `ModelPricing::long_context`. Every request through OpenRouter uses it once the list is synced. Without a synced list, and for all other providers, the tier comes from the built-in table (GPT-6 and GPT-5.4 to 5.6 above 272K prompt tokens, Claude Haiku 5.5 above 100K, Gemini 3.1 Pro above 200K, Grok 4.x from 200K).
- **Keep-Alives & Attribution**: Gracefully ignores `: OPENROUTER PROCESSING` SSE comments and sends `HTTP-Referer: https://github.com/nkmohit/shale` and `X-Title: Shale`.

---

### Image Generation

Models that produce images carry a separate capability (`ModelInfo::supports_image_output`) and an **Image** tag in the model picker. There are two ways to use one:

- Select an image model. Every message then generates an image, in Chat and in Arena columns.
- Type `/image <description>` in the composer. That one prompt goes to an image model and the selected chat model does not change. Shale uses the active provider's first image model, or the first one of another configured provider. With a local model under a preset made for local models (**Local Private**), it uses local image models only.

Before you send, the composer says which provider and model get the prompt and what the picture costs.

| Provider | Request | How image models are found |
| --- | --- | --- |
| OpenAI, Ollama, LM Studio | `POST {base}/images/generations` | Known model families (`gpt-image-*`, `dall-e-*`, `flux*`, `stable-diffusion*`, ...) |
| OpenAI-compatible (Together, LocalAI, ...) | `POST {base}/images/generations` | `type: "image"` in the listing, or a known family |
| OpenRouter | `POST {base}/images/generations` | `output_modalities` from `GET {base}/models?output_modalities=image` |
| Google Gemini | `streamGenerateContent` with `responseModalities: ["TEXT", "IMAGE"]` | `gemini-*-image*` and `gemini-nano-banana-*` |

- **Input**: An image model receives the latest prompt and the files attached to it, whichever way it was chosen and also with Gemini. Earlier messages, the system prompt, knowledge passages, and MCP tools are not sent, so an image model does not remember the chat. `/images/generations` takes text only and reports an attached image as an error.
- **One charge per request**: A picture request is sent again only after an answer which says that the server did not start: `429`, `529`, or `503` with a stated wait. After `500`, `502`, `504`, or a lost connection the picture may already be billed, so Shale reports the error instead. **Regenerate** does nothing while the chat is still generating an image, in any window.
- **Limits**: An image may be at most 20 MiB and must be PNG, JPEG, WebP, or GIF, judged by its content. Its header may declare at most 67 megapixels (8192 x 8192 in any shape), which includes 8K. A turn keeps at most 4 images. Animations show their first frame.
- **Image URLs**: A reply that links to an image is downloaded without credentials, from public hosts only. Every redirect is checked again. The configured endpoint's own origin is also allowed, so local servers can link to files they host.
- **Storage**: Images are saved with the assistant message in SQLite. **Save image** writes a copy to the export folder.
- **Price before sending**: Shown for Gemini image models, at Google's published price for 1K, the size used when a request names none. It does not include the few tokens of the prompt. OpenAI bills by output tokens, whose number depends on the picture when Shale leaves size and quality to the model, so the price is shown as unknown. The same goes for resellers and compatible servers. The monthly budget question uses the number shown.
- **Cost after sending**: `dall-e-*` and Gemini image models are priced per image at the default size. `gpt-image-*` models are priced by the output tokens they report. Other models count as unpriced.

---

### Images and request size

Every turn sends the images of earlier messages again, so Shale keeps each request within the limits that the provider documents:

| Provider | Images per request | Request size |
| --- | --- | --- |
| Anthropic | 600, or 100 for models with a context window of up to 200k tokens | 128 MB, or 20 MB with another base URL (the limit of Amazon Bedrock, the strictest platform) |
| Google Gemini | 3,600 | 20 MB |
| OpenAI and compatible | 1,500 | 512 MB |
| OpenRouter | 100 | 20 MB (the strictest known upstream) |
| Ollama, LM Studio | No documented limit | No documented limit |

- An attachment that does not fit into one request is refused when you add it. The composer shows how many images are attached and how large they are, and warns when older images will be left out.
- When a conversation has more images than fit, the oldest are left out of the request. The model gets a short note in their place, and you are told once. The stored conversation does not change. Several are left out at a time, so that the start of the conversation stays the same for some turns and the prompt cache of the provider keeps working.
- A picture that is too large for a provider is made smaller, and a notification gives the old and the new size. For Claude with a base URL other than `api.anthropic.com`, the limit for one picture is that of Amazon Bedrock, 5 MB in base64.
- BMP and TIFF files become PNG or JPEG when you attach them. A TIFF keeps its first page and its color profile. TIFF files with a color palette or YCbCr colors cannot be read: export them as PNG or JPEG first. A conversion that takes longer than 30 seconds is stopped.
- HEIC and AVIF files are read by the operating system. macOS can read HEIC, and AVIF from macOS 13. Windows needs "HEIF Image Extensions" with "HEVC Video Extensions" (HEIC) or "AV1 Video Extension" (AVIF) from the Microsoft Store. On Linux, export the picture as JPEG or PNG first. The decoders of macOS and Windows cannot be stopped, so Shale refuses more of these files while two conversions are stuck.

## Built-In Provider Presets

In addition to the native cloud backends, `shale-providers` ships 29 presets (21 cloud + 8 local) in `shale_providers::presets` (`builtin_provider_presets()`). Each one has a known base URL, its own OS keychain account, an official docs URL, and a starter model list with context windows, capability flags, and USD pricing. The starter models live in `ProviderPreset::default_models`; use **Models** on the provider card to replace them with the provider's live list.

A `provider_docs_sync` test compares the preset and discovery tables on this page with the code.

### Cloud Presets

| Preset (`id`) | Base URL | Keychain Account | Env Var Fallback |
| --- | --- | --- | --- |
| **Groq** (`groq`) | `https://api.groq.com/openai/v1` | `provider:groq` | `GROQ_API_KEY` |
| **DeepSeek** (`deepseek`) | `https://api.deepseek.com/v1` | `provider:deepseek` | `DEEPSEEK_API_KEY` |
| **Together AI** (`together`) | `https://api.together.xyz/v1` | `provider:together` | `TOGETHER_API_KEY` |
| **Mistral** (`mistral`) | `https://api.mistral.ai/v1` | `provider:mistral` | `MISTRAL_API_KEY` |
| **Perplexity** (`perplexity`) | `https://api.perplexity.ai` | `provider:perplexity` | `PERPLEXITY_API_KEY` |
| **xAI (Grok)** (`xai`) | `https://api.x.ai/v1` | `provider:xai` | `XAI_API_KEY` |
| **Fireworks AI** (`fireworks`) | `https://api.fireworks.ai/inference/v1` | `provider:fireworks` | `FIREWORKS_API_KEY` |
| **Cerebras** (`cerebras`) | `https://api.cerebras.ai/v1` | `provider:cerebras` | `CEREBRAS_API_KEY` |
| **SambaNova** (`sambanova`) | `https://api.sambanova.ai/v1` | `provider:sambanova` | `SAMBANOVA_API_KEY` |
| **Cohere** (`cohere`) | `https://api.cohere.ai/compatibility/v1` | `provider:cohere` | `COHERE_API_KEY` |
| **GitHub Models** (`github-models`) | `https://models.inference.ai.azure.com` | `provider:github-models` | `GITHUB_TOKEN` |
| **Hugging Face Inference** (`huggingface`) | `https://router.huggingface.co/v1` | `provider:huggingface` | `HF_TOKEN` |
| **NVIDIA NIM** (`nvidia-nim`) | `https://integrate.api.nvidia.com/v1` | `provider:nvidia-nim` | `NVIDIA_API_KEY` |
| **Hyperbolic** (`hyperbolic`) | `https://api.hyperbolic.xyz/v1` | `provider:hyperbolic` | `HYPERBOLIC_API_KEY` |
| **Nebius AI** (`nebius`) | `https://api.studio.nebius.com/v1` | `provider:nebius` | `NEBIUS_API_KEY` |
| **SiliconFlow** (`siliconflow`) | `https://api.siliconflow.cn/v1` | `provider:siliconflow` | `SILICONFLOW_API_KEY` |
| **Novita AI** (`novita`) | `https://api.novita.ai/v3/openai` | `provider:novita` | `NOVITA_API_KEY` |

### Verified Starter Models

| Preset | Starter models (the first one is the default) |
| --- | --- |
| Groq | `openai/gpt-oss-120b`, `openai/gpt-oss-20b` |
| DeepSeek | `deepseek-flash`, `deepseek-v4-pro` |
| Together AI | `moonshotai/Kimi-K3.1-Pro`, `zai-org/GLM-5.3`, `deepseek-ai/DeepSeek-V4.1-Flash-1017`, `Qwen/Qwen3.5-9B` |
| Mistral | `mistral-large-latest`, `mistral-small-latest` |
| Cerebras | `gpt-oss-120b`, `qwen-3.8-27b` |

These models, limits and prices were checked on each provider's official pages on 2026-12-23. DeepSeek charges half price outside its peak hours (01:00 to 04:00 and 06:00 to 10:00 UTC on weekdays); Shale estimates cost at the peak rate. Installing a preset again refreshes its list but never changes a model you already chose.

### Gateway Presets

| Preset (`id`) | Base URL | Keychain Account | Env Var Fallback |
| --- | --- | --- | --- |
| **LiteLLM Proxy** (`litellm`) | `http://127.0.0.1:4000/v1` | `provider:litellm` | `LITELLM_API_KEY` |
| **Azure OpenAI** (`azure-openai`) | `https://your-resource.openai.azure.com/openai/v1` | `provider:azure-openai` | `AZURE_OPENAI_API_KEY` |
| **Vercel AI Gateway** (`vercel-ai-gateway`) | `https://ai-gateway.vercel.sh/v1` | `provider:vercel-ai-gateway` | `AI_GATEWAY_API_KEY` |
| **Cloudflare AI Gateway** (`cloudflare-ai-gateway`) | `https://gateway.ai.cloudflare.com/v1/your-account-id/your-gateway-id/compat` | `provider:cloudflare-ai-gateway` | `CF_AIG_TOKEN` |

Replace the `your-...` placeholders in the Azure OpenAI and Cloudflare AI Gateway URLs with your own resource, account, and gateway names.

### Local Presets

| Preset (`id`) | Base URL | Keychain Account | Env Var Fallback |
| --- | --- | --- | --- |
| **Ollama** (`ollama`) | `http://127.0.0.1:11434` | `provider:ollama` | None |
| **LM Studio** (`lm-studio`) | `http://127.0.0.1:1234/v1` | `provider:lm_studio` | None |
| **llama.cpp server** (`llamacpp`) | `http://127.0.0.1:8080/v1` | `provider:llamacpp` | `LLAMA_API_KEY` |
| **vLLM** (`vllm`) | `http://127.0.0.1:8000/v1` | `provider:vllm` | `VLLM_API_KEY` |
| **Jan** (`jan`) | `http://127.0.0.1:1337/v1` | `provider:jan` | `JAN_API_KEY` |
| **LocalAI** (`localai`) | `http://127.0.0.1:8080/v1` | `provider:localai` | `LOCALAI_API_KEY` |
| **MLX LM Server** (`mlx-lm`) | `http://127.0.0.1:8080/v1` | `provider:mlx-lm` | None |
| **KoboldCpp** (`koboldcpp`) | `http://127.0.0.1:5001/v1` | `provider:koboldcpp` | `KOBOLDCPP_API_KEY` |

### Installing a Preset

- **One-click cards**: **Settings → Providers → One-Click Provider Presets** has cards for Groq, DeepSeek, Together AI, Mistral, Perplexity, xAI, Cerebras, and Fireworks AI. Click a card, then paste your API key on the new provider card.
- **Local runtimes**: Run [local runtime discovery](#local-runtime-discovery-8-runtimes-on-demand) and click **Install** next to a detected runtime.
- **Other cloud and gateway presets**: These do not have a card in Settings yet. Enter the base URL from the tables above in the **OpenAI-Compatible** card (see [Custom OpenAI-Compatible Endpoints](#custom-openai-compatible-endpoints)). There is one such card, so it holds one of these providers at a time. Shale recognizes the host (or port `4000` on loopback for LiteLLM), so the env var fallback in the table still works. A key that you paste is saved under that card's own keychain account, `provider:openai_compatible`.

A key in the OS keychain takes precedence over the environment variable.

### Preset Guarantees & Conversion

- **Clean `ProviderConfig` conversion**: `ProviderPreset::to_provider_config()` produces a `ProviderConfig` with the preset's `kind` (`Ollama` and `LmStudio` for those two runtimes, `OpenAiCompatible` for every other preset), `enabled: true`, its `base_url`, and its dedicated `keychain_account` (zero plaintext credentials).
- **Transport & SSRF validation**: `ProviderPreset::validate()` requires `https://` for `docs_url` and for hosted base URLs, and rejects malformed URLs and blocked metadata targets. Plain `http://` is accepted only on loopback, for the local presets and LiteLLM.
- **Preset lookup**: `find_provider_preset(slug)` is case-insensitive and also accepts common aliases such as `together-ai`, `grok`, `hf`, and `llama.cpp`.
- **Model lookup**: `ProviderPreset::find_model(model_id)` performs case-insensitive lookup across `default_models`, and live discovery still works against `{base_url}/models`.

---

## Local Models (Zero Cloud Billing)

Local providers report `ModelPricing::free()` (`$0.00` cost) and require no API key.

Shale shows `$0.00` only for a server that it recognizes as a local runtime on a loopback or private address (private IP, `.local`, `.lan`, or a hostname without a dot). That means an Ollama or LM Studio provider, or one installed from a [local preset](#local-presets) such as llama.cpp or vLLM. A port alone does not prove what listens there.

- **Cost unknown**: Any other **OpenAI-Compatible** server on such an address, for example LiteLLM, may forward requests to a paid API. Its replies are shown as "cost unknown" and never as `$0.00`. The same goes for LiteLLM at any address, an Ollama or LM Studio provider with a hosted address, port `4000` (the LiteLLM default), and models that exist only as a paid service (such as `gpt-6.2-sol`, `claude-*`, `gemini-*`, the same names with a prefix like `ft:gpt-4o:...` or `us.anthropic.claude-...`, or an Ollama `:cloud` tag).
- **Your own price**: Under **Settings → Providers**, set the input and output price per 1M tokens for the provider, or `0` and `0` if the server costs nothing. The highest price is `100000`. The price applies to every model of that provider, and only while the provider keeps its address.
- **Hosted OpenAI-compatible APIs** are priced by model name, unless you set a price.
- **Monthly budget**: Requests of unknown cost cannot be counted. The spend meter shows "+ unknown", and **Settings → Usage & Cost** and the budget alerts say how many requests are missing. The optional question before sending over budget is skipped only for requests that Shale knows to be free: a local runtime, a price of `0`, or an OpenRouter `:free` model.
- **Earlier replies**: The price is stored with each reply when it is made. Changing the price or the address later does not change it. Replies from before this version have no stored price and are still priced by model name.

### Startup Auto-Detection

At startup, Shale launches two detached, concurrent probes off the UI thread (`tokio::join!` via `shale_providers::detect_local_servers`) with a `300 ms` timeout (`LOCAL_PROBE_TIMEOUT`) and `.no_proxy()` (bypassing system `HTTP_PROXY` / `HTTPS_PROXY` variables so loopback traffic never stalls):

1. **Ollama**: `GET http://127.0.0.1:11434/api/tags`
2. **LM Studio**: `GET http://127.0.0.1:1234/v1/models`

For a runtime that answers, Shale then reads what each model supports (see [Model capabilities](#model-capabilities-of-local-runtimes)), which takes at most 2 more seconds.

Probes use the literal `127.0.0.1` address rather than `localhost` to avoid IPv6 `::1` resolution delays. If a runtime is not running, the probe fails silently and marks the provider offline without delaying startup. No other runtime is probed at startup.

### Local Runtime Discovery (8 Runtimes, On Demand)

To find the other local runtimes, click **Discover local models** in **Settings → Providers**, or **Connect local models** on the empty chat screen (`AppCommand::DiscoverLocalRuntimes`). Shale then probes all 8 supported runtimes concurrently, with a `1.2 s` timeout:

| Runtime (preset `id`) | Probe |
| --- | --- |
| **Ollama** (`ollama`) | `GET http://127.0.0.1:11434/api/tags` |
| **LM Studio** (`lm-studio`) | `GET http://127.0.0.1:1234/v1/models` |
| **llama.cpp server** (`llamacpp`) | `GET http://127.0.0.1:8080/v1/models` |
| **vLLM** (`vllm`) | `GET http://127.0.0.1:8000/v1/models` |
| **Jan** (`jan`) | `GET http://127.0.0.1:1337/v1/models` |
| **LocalAI** (`localai`) | `GET http://127.0.0.1:8080/v1/models` |
| **MLX LM Server** (`mlx-lm`) | `GET http://127.0.0.1:8080/v1/models` |
| **KoboldCpp** (`koboldcpp`) | `GET http://127.0.0.1:5001/v1/models`, then `GET http://127.0.0.1:5001/api/v1/model` |

- Probes go only to loopback addresses, bypass proxies, do not follow redirects, and send no credentials.
- Each detected runtime is listed with its models and an **Install** button that adds its [local preset](#local-presets).
- llama.cpp, LocalAI, and MLX LM share port `8080`. Shale reports one runtime for that port and identifies it from the `Server` response header, or from the models' `owned_by` field when that header is missing. If that does not identify the server, it is listed as llama.cpp.
- Runtimes on other ports are not found. Add them as a [custom endpoint](#custom-openai-compatible-endpoints).

### Model Capabilities of Local Runtimes

Whenever Shale lists the models of Ollama or LM Studio, it also asks which of them support tools, vision and reasoning:

| Runtime | Source | Reports |
| --- | --- | --- |
| **Ollama** | `capabilities` in `POST /api/show`, once per model | Tools, vision, reasoning |
| **LM Studio** | `type` and `capabilities` in `GET /api/v0/models` | Vision, and native tool support |

If the server does not report a capability or does not answer in time, Shale guesses vision and reasoning from the model name and assumes that tools work. LM Studio [offers tools to every model](https://lmstudio.ai/docs/developer/openai-compat/tools), so a model without its `tool_use` mark still gets them.

- **Models without tool support**: MCP tools are left out of the request, and a chip in the composer says so, as does a note under the switch in the Inspector. If the server still refuses tools, Shale repeats the request once without them and stops offering them to that model. Shale forgets this when you refresh the provider's models, change its base URL, click **Discover local models** (for a server found on this machine) or restart. After updating a model that gained tool support, refresh its provider's models. See [Turning tools off](MCP.md#turning-tools-off) for the manual switch.
- **Reasoning models in background requests**: For titles and **Compact Branch**, Shale asks reasoning models not to think, because thinking counts toward the output limit. It sends `reasoning_effort: "none"` to local runtimes and OpenAI-style APIs, and `"low"` to `gpt-oss`, which always reasons. If the server rejects `"none"`, Shale tries `"low"` and then leaves the parameter out. The output limit is raised as well (for titles from 24 to 512 tokens). If **Compact Branch** still gets no summary from the model, it uses a basic outline and a notification gives the reason.

### Ollama (`:11434`)

```bash
# Pull a local coding model and start Ollama
ollama pull qwen2.5-coder:14b
ollama serve
```

- **Base URL**: `http://localhost:11434`. Shale reads `/api/tags` for installed models and chats through Ollama's own `/api/chat`, because the OpenAI-compatible endpoint cannot set the context size. If a server answers that path with 401, 403, 404 or 405, Shale uses `/v1/chat/completions` instead. The context size and residency below then have no effect, and Shale says so once if you set one of them.
- **Default context size**: Shale sends no size, so Ollama chooses one that fits the computer, or uses `OLLAMA_CONTEXT_LENGTH` or a Modelfile's `num_ctx`. After a reply, Shale reads the size really in use from `/api/ps` and shows it in the context gauge. Before the first reply the gauge shows the configured size, if `/api/show` reports it, or the size of a copy that is already loaded, or else assumes 8,192 tokens. These lookups never load a model. Ollama versions before 0.11.0 do not report the size in use.
- **Context size**: To choose another size, use the Ollama card in **Settings → Providers**. The choice applies to every local model of that server, up to the limit of each model, and is sent as `num_ctx`. A larger context needs more memory. If the model then runs partly on the CPU, Shale tells you once. Ollama keeps one copy of a model, so a size that differs from the loaded copy reloads it, also for other programs.
- **Chats that do not fit**: Shale asks Ollama not to shorten a prompt (`"truncate": false`). From version 0.12.6 on, Ollama then refuses a chat that is too long, and Shale shows the size in use and what to change. Older versions ignore this and drop the oldest messages without an error, as does `/v1`. There Shale compares the reported prompt tokens with its own estimate and warns when far fewer were read. Smaller cuts go unnoticed, so update Ollama if you can.
- **Keep model loaded**: On the same card, choose how long a model stays in memory after a reply: the server's default (normally 5 minutes), 10 minutes, 1 hour, forever, or **Unload after reply**. The last one waits for tool calls and the automatic title. It unloads only models that were not in memory before Shale used them. A model that was already loaded stays loaded, also if Shale loaded it before you chose this setting, and Shale says so once. If another program starts to use a model that Shale loaded, it is unloaded all the same. The embeddings model of the knowledge base is not affected.
- **Unload now**: **Unload all models now** on the card frees everything that the server has loaded, including models that other programs use. **Unload Model** in the command palette frees only the active model. Running replies finish first.
- **Cloud models** (`:cloud`, `-cloud`) and a card for the hosted service (`https://ollama.com`) always run at their full context and use none of your memory, so none of these settings apply to them.
- **Built-in preset**: Press `⌘5` / `Ctrl+5` (**Local Private**) to switch directly to a local Ollama model. While the chat shows this preset, Shale refuses to send its messages to a hosted address. If [semantic knowledge search](KNOWLEDGE.md#optional-neural-semantic-embeddings-v1embeddings) uses a hosted address, the chat uses the built-in lexical search instead. Picking another model by hand ends that, and the chat then shows a changed preset. If you edit the preset to use a provider that is always hosted, such as OpenAI, chats that you give the preset after that may be sent there. Web search, `@url`, and MCP servers can still go online.

### Managing Installed Models (Ollama and LM Studio)

Click **Manage models** on the Ollama or LM Studio card in **Settings → Providers** to see the installed models with their size and whether they are in use, and to download another one. Shale uses only the interfaces that both servers document:

| | Ollama | LM Studio (0.4.0 or newer) |
| --- | --- | --- |
| List | `GET /api/tags`, `GET /api/ps` | `GET /api/v1/models` |
| Download | `POST /api/pull` | `POST /api/v1/models/download` and its `status` endpoint |
| Model name | From [ollama.com/library](https://ollama.com/library), such as `qwen3:8b`, or `hf.co/...` | From [lmstudio.ai/models](https://lmstudio.ai/models), such as `ibm/granite-4-micro`, or a Hugging Face link |
| Stop a download | Yes. Downloading the same model again goes on where it stopped, as long as Ollama still has the unfinished part. | Only in LM Studio. **Stop showing** hides the progress, and the download continues. |
| Delete | `DELETE /api/delete`, after a dialog that names the model, its size, the server, and whether it is in use | Only in LM Studio |

- Neither server reports the free disk space, and both report the size only once a download has started.
- A download starts only when you click **Download**, one at a time per server. It goes on by itself after a lost connection, but not after Shale was closed.
- Ollama keeps the unfinished part of a stopped download on the disk for a while. When it starts, it usually removes parts that have not changed for an hour, and the next download begins again.
- If the address of the card changes before a download or a deletion has started, for example in another window, Shale refuses it and asks you to check the address.
- When everything has arrived, the card says **Checking and storing the model...**. Ollama compares the files with their checksums then and reports nothing meanwhile, which can take minutes for a large model on a slow disk. Shale waits as long as the connection stands.
- Requests go only to the server in the card's base URL, and only if it is on your computer or local network. A card with any other address has no **Manage models**.
- Ollama's cloud models (`...:cloud`) run on Ollama's servers, so Shale does not add them.

### LM Studio (`:1234`)

1. Load a model in LM Studio and enable **Local Server** on port `1234` (default).
2. Shale detects `http://127.0.0.1:1234/v1/models` automatically, filtering out embedding models.
3. Reasoning models that emit inline `<think>...</think>` tags (such as DeepSeek-R1 distills) are parsed incrementally across chunk boundaries (`ThinkTagSplitter`) and rendered in collapsible reasoning blocks.
4. The context gauge uses the size that a model is loaded with, from `/api/v0/models`. For a model that is not loaded yet it assumes 8,192 tokens, or less if the model supports less. Set the size in LM Studio, load the model, and press **Models** on the card. Shale also warns when LM Studio reads much less than was sent, but smaller cuts go unnoticed.
5. Some models leave out the opening tag. If a reply starts with reasoning, see [Reasoning shown as part of the answer](#reasoning-shown-as-part-of-the-answer).

### Reasoning shown as part of the answer

Some chat templates inject the opening tag, so a server without a reasoning parser (LM Studio, vLLM, llama.cpp, a gateway) streams only `reasoning...</think>answer`. Shale cannot know that such text is reasoning before `</think>` arrives. The reasoning therefore streams as part of the answer at first and moves into the reasoning block, whatever its length, as soon as the answer starts after the tag. The tag itself is removed. This works for every model on local runtimes and OpenAI-compatible endpoints, and for reasoning models on OpenRouter, and needs no setting.

- `</think>` ends the reasoning only at the very start of a line or directly after plain text, and only if a line break, a tool call, or the start of the answer (a letter, a digit, a `#` heading or a code fence) follows directly. After text that does not end a sentence, only a line break counts.
- In code, block quotes, quotations and other unclear places, the tag stays in the answer as text, together with everything before it.
- If the reply ends, you press **Stop**, or the connection fails before anything follows `</think>`, the text stays in the answer, together with the tag. Otherwise the answer would be empty.

---

## When a Provider Is Missing or Has No Key

- **A chosen provider is never replaced with another one**, with or without a key. The composer says what is missing and offers **Add API key**, **Rescan** or **Switch model**. A provider that was removed counts as no match: nothing is sent, and the text stays in the composer.
- **Only the untouched default model of a new installation gives way** to a provider that can answer. Each chat records the model it uses. Once your default model has a key, or a hosted provider is ready while a local model stands in, the composer offers to switch with one click, or to keep the current model. The offer ends for all chats once you accept it, keep the current model, or pick a model anywhere. Other chats then stay on the model they use, and you can change it with the model button.
- **A key that cannot be read is not a missing key.** If the OS keychain is locked, slow or not available, the default model stays, and the composer says that the key could not be read.
- **A chat that ran on this computer or your local network stays there** until you pick a hosted model for it. Adding a key, restarting or opening another window does not change that. The same holds if a chat ran on a provider whose address was local for a while: once the address is hosted again, Shale asks. Only for a model that you picked by hand in that chat, the new address of its provider counts without a question. In the Arena, a run or retry that continues such a chat sends nothing at first: Shale names the hosted columns and offers **Send anyway**, which counts for that one request. A chat with **Local Private** has no such button and never goes to a hosted column.

## Custom OpenAI-Compatible Endpoints

First check whether a [preset](#installing-a-preset) covers your server: Fireworks AI has a one-click card, and vLLM and llama.cpp (`llama-server`) can be installed through local runtime discovery when they run on their default ports. For any other server that implements the OpenAI Chat Completions SSE API, such as LiteLLM, a runtime on a non-default port, or an internal corporate gateway, fill in the **OpenAI-Compatible** card in **Settings → Providers** (`ProviderKind::OpenAiCompatible`) and click **Save**:

| Field | Example (LiteLLM on this machine) | Example (gateway with a public address) |
| --- | --- | --- |
| Base URL | `http://127.0.0.1:4000/v1` | `https://llm.example.com/v1` |
| API key | *(optional: leave blank to omit the `Authorization` header)* | Your gateway key (stored in the OS keychain) |

**URL & compatibility rules:**
- Shale uses your `base_url` verbatim (trimming only a trailing `/`) and sends requests to `{base_url}/chat/completions` and `{base_url}/models`.
- Non-loopback endpoints require `https://` to prevent plaintext credential transmission.
- A gateway on a private network must use a private IP address, a `.local` or `.lan` name, or a hostname without a dot. Any other name, such as `llm.corp.example.com`, is treated as public, and the request is rejected if it resolves to a private address (`10.x`, `172.16.x` to `172.31.x`, `192.168.x`, or IPv6 `fc00::/7`).
- The server certificate must chain to a CA that the operating system trusts or to a bundled Mozilla root. For an internal CA, add it to the OS certificate store (see [Certificate trust](#certificate-trust)).
- If a server answers HTTP `400` or `422` and the error message names `stream_options`, `reasoning_effort`, `temperature`, or `top_p`, Shale drops the named parameter and retries. This repeats if the next response rejects another one. Each parameter is dropped at most once, so there are at most four such retries. When a message names both `temperature` and `top_p`, `top_p` is dropped first. Shale tells you once per model when Temperature, Top-p or Reasoning effort is not used. The tool list is also dropped, once, when the message is a known refusal, such as `does not support tools`. In a title or **Compact Branch** request, where Shale chooses `reasoning_effort` itself, it also steps that level down when the message names none of these.
- If the message says that `max_tokens` is not supported, Shale sends the limit once more as `max_completion_tokens`, or the other way round. This covers names that Shale cannot recognize, such as an Azure deployment called `my-deployment`. If the new name is rejected too, you see the first error. A message that only says the limit is too large or too small is reported as an error.
- Shale remembers the accepted name of the limit, and a `temperature` or `top_p` that is not supported, for each model and reasoning effort of a provider, until you change provider settings or restart.
- Any other `400` or `422` is reported as an error. The same rule applies to OpenAI, OpenRouter, LM Studio, and an Ollama server that Shale can only reach through `/v1`. On Ollama's own `/api/chat`, only a rejected reasoning level or tool list is dropped.
- Without `stream_options`, a server may not report token usage.
- If the model's reasoning appears as part of the answer, see [Reasoning shown as part of the answer](#reasoning-shown-as-part-of-the-answer).

---

## Automatic Retries & Response Checks

These rules apply to every provider:

- **What is retried**: HTTP `429`, `500`, `502`, `503`, `504`, and `529`, and a connection that times out while connecting or is lost before the response starts. Some providers answer `200` and then report such an error inside the response. That is retried too, but only if Shale has not received anything from the model yet. Each model call is retried at most three times in total. A chat turn with tools makes several model calls.
- **What is never retried**: Once the response has started, a lost connection, 60 seconds without data, or an early end is reported as an error, even if no text has arrived. The model may already have been working, for example on hidden reasoning, and a repeat could be billed again. The same holds for any failure after text, reasoning, a tool call, or billed output tokens have arrived, and for a request that reaches the response-header deadline. Use **Regenerate response** below the message to send it again yourself. A refused connection, a DNS failure, and a rejected certificate are also reported at once.
- **Possible double billing**: If the connection is lost after the request was sent but before the response starts, Shale cannot know whether the provider received it. It retries, although the provider may already have started and billed the first request.
- **Model lists, health checks, and embeddings**: The same rules apply, but a connection that times out while connecting is not retried, so an unreachable server is reported sooner.
- **How long Shale waits**: The provider's own delay, taken from `retry-after-ms`, `Retry-After`, or Google's `RetryInfo.retryDelay`. If that is longer than 10 seconds, Shale does not wait and shows it in the error, for example `rate limited (retry after 37s)`. Without a stated delay, or if it is zero, the waits start at about 250 ms and double each time.
- **Responses that are not a stream**: If the server answers `200` with a web page, plain JSON, or a complete reply that ignores `stream: true`, the error says so and includes the server's own message when it sent one. A web page usually means that the base URL is wrong. For OpenAI-compatible servers, it often lacks `/v1`. A working event stream is accepted whatever its `Content-Type` says.

---

## Proxies & Certificate Trust

### Proxy selection

Requests to public endpoints pick a proxy in this order:

1. **Environment**: `HTTPS_PROXY`, `HTTP_PROXY`, and `ALL_PROXY` (or their lowercase forms). If any of them is set, the OS settings are ignored, even when Shale cannot use the value.
2. **OS network settings**: macOS **System Settings → Network → Proxies** (web proxy, secure web proxy, and the bypass list) and Windows **Internet Options → Connections → LAN settings** (including the per-machine policy). This is what applies when Shale is launched from Finder, the Dock, or the Start menu, which do not pass on shell variables. On Linux only the environment variables are read.
3. **Direct connection**.

- **Changes apply without a restart**: Shale compares the OS settings before each request to a provider. A connected MCP server keeps the proxy it was connected with until it reconnects.
- **`NO_PROXY`** is honored for both sources, and `NO_PROXY=*` forces direct connections.
- **Local traffic is direct**: Startup detection, local runtime discovery, and loopback or private-LAN base URLs (private IP addresses, `.local` and `.lan` names, and hostnames without a dot) always bypass the proxy. The same holds for MCP servers. List any other host that should be reached without the proxy in `NO_PROXY` or in the bypass list of the OS. This changes only the route: a dotted provider hostname that resolves to a private address is still rejected, with or without a proxy (see [URL & compatibility rules](#custom-openai-compatible-endpoints)).
- **Keys stay encrypted**: Requests to providers and MCP servers on public hosts use `https://`, for which the proxy only opens a tunnel (`CONNECT`). It sees the host name, not the API key or the content.
- **`http://` pages are readable**: `@url` and the `web_fetch` tool also accept `http://` addresses. An HTTP proxy can read the full address and the content of such a page. No API key is sent with it.

**Limits:**
- Automatic configuration (PAC/WPAD) scripts and SOCKS proxies are not used. Shale logs a warning when the OS has only a PAC script configured. Set `HTTPS_PROXY` instead.
- Credentials saved for an OS proxy are not read. For a proxy that needs a password, set `HTTPS_PROXY=http://user:password@host:port`.
- **DNS must work locally**: Before sending a request through a proxy, Shale resolves the target hostname itself and rejects blocked addresses. If this machine cannot resolve public hostnames, the request fails even when the proxy could resolve them.
- **The proxy connects on its own**: The proxy resolves the name again, so Shale cannot check the address that the proxy connects to. It can reach an address that Shale would refuse. [Web Search](WEB_SEARCH.md#which-addresses-a-page-may-have) explains what this means for web pages.

### Certificate trust

HTTPS connections, including MCP servers over HTTP, accept certificates that chain to the OS certificate store (macOS Keychain trust settings, the Windows `ROOT` store, or the Linux system bundle) or to the bundled Mozilla roots. A gateway signed by an internal CA, or a TLS-inspecting proxy, works once its CA is trusted by the OS.

`SSL_CERT_FILE` and `SSL_CERT_DIR` replace the OS store when set; the Mozilla roots stay trusted. The store is read once per process, so restart Shale after adding a CA. There is no option to ignore certificate errors.

---

## OS Keychain Storage & Security Guarantees

Shale separates provider metadata from secrets at the type-system level:

1. **Zero plaintext persistence**: `ProviderConfig` contains only `id`, `kind`, `display_name`, `base_url`, `enabled`, and `keychain_account` (e.g., `"provider:anthropic"`, `"provider:groq"`). Raw keys are never written to SQLite, FTS5, settings files, or conversation exports.
2. **Native OS Keychain (`KeyringSecretStore`)**: All secrets are stored via `shale_core::SecretStore` under service name `"shale"`:
   - **macOS**: macOS Keychain (`keyring` v3 `apple-native`)
   - **Windows**: Windows Credential Manager (`keyring` v3 `windows-native`). One credential holds at most 1,280 UTF-16 units, so a longer secret is split: the account entry holds a manifest, and the parts are in `<account>#shale-split-<slot>-<index>` entries. Deleting the secret in Shale removes all of them, also if some parts were already removed by hand.
   - **Linux**: D-Bus Secret Service via `oo7` (GNOME Keyring or KWallet). A Secret Service daemon must be running on the session bus.
   - **Headless / no Secret Service / tests**: `MemorySecretStore` (volatile in-memory). Keys are never written to disk and are discarded when the process exits.
   - **Slow or locked keychain**: Shale waits 3 seconds for the keychain at startup, then uses session-only memory so the app stays usable. If the keychain answers later (for example after you unlock it), Shale switches to it, saves the keys entered in the meantime (they replace what is stored there), applies the removals, and reloads provider and MCP credentials. It lists any change the keychain rejects. To retry a rejected key, press **Save** on that provider or MCP server again; a secret field can stay blank. A secret whose removal was rejected stays in the keychain under service `shale` and the listed account name, where you can delete it with your system's keychain app.
   - **Linux without a default keyring**: Saving a new key asks the Secret Service to create a default keyring. If you cancel that prompt, or the service cannot show it, Shale keeps the key in memory for this session only and says so. Keys that are already stored are not affected. The provider card then shows "Session only". Press **Save** again to get the prompt back. If you save or remove another secret in Shale later and there is an unlocked default keyring by then, Shale also stores the keys you declined before, unless the keyring already has a newer key for the same provider. If you cancel the prompt to unlock an existing keyring, Shale reports an error and changes nothing.
3. **Hardened in-memory representation (`SecretKey`)**:
   - `Debug` and `Display` always output `"[REDACTED]"`.
   - `Serialize` and `Deserialize` are intentionally not implemented.
   - `Drop` overwrites the entire backing buffer (`0..capacity`) with `std::ptr::write_volatile` and a `SeqCst` compiler fence before clearing.
4. **HTTP transport hardening**:
   - Auth headers are flagged with `HeaderValue::set_sensitive(true)`.
   - HTTP redirects are disabled (`reqwest::redirect::Policy::none()`) so credentials are never forwarded cross-origin.
   - `reqwest::Error` instances have URLs stripped before surfacing to `ProviderError` or UI notifications.
5. **Streaming reliability**: Streaming clients use a `10 s` connect timeout (`CONNECT_TIMEOUT`), a response-header deadline (`5 min` by default), a `60 s` per-chunk idle timeout (`DEFAULT_IDLE_TIMEOUT`), and **no** total-request timeout, so long generations are never killed mid-response. The header deadline covers each request attempt until the response headers arrive, and the idle timeout starts after that. The idle timeout is fixed: a server that has started its response is still stopped after 60 seconds without data, whatever the deadline, even if it sends its headers at once and then works on a long prompt. If a local server needs longer to load a model or process a long prompt, raise the deadline in **Settings → General → Wait for a model server to respond**. `StopGeneration` (`⌘.` / `Ctrl+.`) cancels the request immediately in either phase. Model listing and other metadata requests have a `30 s` total timeout (`METADATA_TIMEOUT`).
6. **Opt-in release checks (`UpdateChecker`)**: Release update checks (`shale_providers::updater::UpdateChecker`) are strictly manual/opt-in—Shale never phones home automatically in the background—and report a newer version as an update only when its `SHA256SUMS.txt` carries a valid minisign signature for that release. Shale does not download or install the release, so it does not check the file you download. [Check it yourself](../SECURITY.md#checking-a-download-yourself) before running it. See [Architecture → Opt-In Release Update Checker](ARCHITECTURE.md#opt-in-release-update-checker) for the full security model.
