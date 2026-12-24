# Web Search

Shale can offer web tools to any model that supports tool calls, without an MCP server. Web search is **off by default**. Turn it on with the globe button in the composer or in **Settings → MCP Servers → Web Search**. The toggle applies to chat; Arena and Quick Ask do not run tools.

## Tools

| Tool | What it does |
| --- | --- |
| `web_search` | Queries the selected search backend and returns up to 10 numbered results (title, URL, snippet). |
| `web_fetch` | Downloads one public page and returns its readable text, using the same SSRF-hardened fetcher as `@url` (private, loopback, link-local, and metadata addresses are refused on every redirect; 512 KiB cap). |

Both tools go through the same [approval gate](MCP.md#explicit-approve--deny-gate) as MCP tools: every call waits for your approval unless you grant `Always allow` for that tool. To withdraw that grant, use **Ask every time** in the Web Search settings card. Outputs count against the same model-facing tool-output budget. Pages the model read or found appear as `[1]` citation pills and in the `Sources` drawer. Numbers continue after the web sources of earlier messages in the chat. These sources are [saved with the reply](KNOWLEDGE.md#sources-saved-with-a-reply).

> **Warning:** Think twice before you grant `Always allow` to `web_fetch`. Text on a hostile page can lead the model to request an address that contains parts of your chat. Without the approval step, that request is sent and you see it only afterwards.

The server id `shale_web` is reserved for these tools. An MCP server configured with that id cannot connect.

## What Leaves Your Computer

These tools go online even when the model itself runs locally, including with the **Local Private** preset.

- `web_search` sends the query, which the model writes from the chat, to the selected search service. The approval card names that service.
- `web_fetch` connects from your computer, or through your [proxy](PROVIDERS.md#proxies--certificate-trust) if one is set, to the address on the approval card and to any public address it redirects to.
- Provider search (below) runs on Anthropic's servers.

To keep a chat with a local model offline, turn web search off, do not use `@url`, and disconnect MCP servers that use the network. [`SECURITY.md`](../SECURITY.md) lists every way data can leave your computer.

## Search Backends

| Backend | Needs |
| --- | --- |
| SearXNG (default) | The URL of your instance. `http://` is accepted only for loopback and private addresses. Add `json` to `search.formats` in the instance's `settings.yml`. |
| Brave | API key |
| Tavily | API key |
| Kagi | API key |

API keys are stored in the OS keychain (accounts `web-search:brave`, `web-search:tavily`, and `web-search:kagi`) and sent only in request headers. If the keychain is unavailable, for example on Linux without a Secret Service, or if you cancel the prompt to create a default keyring on Linux, a key is kept only in memory for this session and is lost when Shale quits. The settings card says so. They are never written to SQLite or included in events.

If web search is on but the selected backend is not configured, Shale shows a warning and offers only `web_fetch`. If the selected model does not support tools, Shale shows a warning and sends the message without web tools.

If the connection to a search service is lost before it answers, Shale sends the search again. A paid service can then charge for the same search more than once.

## Provider-Native Search

**Provider search** is **off by default**. Turn it on in **Settings → MCP Servers → Web Search**, and Claude 4.5 and later on the official Anthropic API use Anthropic's server-side web search instead of the backend above.

- **Each search is billed by Anthropic**, on top of tokens. Shale's cost figures and budget alerts cover tokens only.
- **Searches run without asking you.** They happen on Anthropic's servers, so the approval gate does not apply.
- Claude may run at most 5 searches for one message, however many tool calls it makes in between. Results stay available to Claude until the message is finished. Later messages see only the answer text.

If your organization has disabled web search in the Claude Console, Anthropic rejects the request and Shale's error names the **Provider search** switch.

OpenAI and Gemini models currently use the built-in tools.
