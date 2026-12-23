# Web Search

Shale can offer web tools to any model that supports tool calls, without an MCP server. Web search is **off by default**. Turn it on with the globe button in the composer or in **Settings → MCP Servers → Web Search**. The toggle applies to chat; Arena and Quick Ask do not run tools.

## Tools

| Tool | What it does |
| --- | --- |
| `web_search` | Queries the selected search backend and returns up to 10 numbered results (title, URL, snippet). |
| `web_fetch` | Downloads one public page and returns its readable text, using the same SSRF-hardened fetcher as `@url` (private, loopback, link-local, and metadata addresses are refused on every redirect; 512 KiB cap). |

Both tools go through the same [approval gate](MCP.md#explicit-approve--deny-gate) as MCP tools: every call waits for your approval unless you grant `Always allow` for that tool. Outputs count against the same model-facing tool-output budget. Pages the model read or found appear as `[1]` citation pills and in the `Sources` drawer.

The server id `shale_web` is reserved for these tools. An MCP server configured with that id cannot connect.

## Search Backends

| Backend | Needs |
| --- | --- |
| SearXNG (default) | The URL of your instance. `http://` is accepted only for loopback and private addresses. Add `json` to `search.formats` in the instance's `settings.yml`. |
| Brave | API key |
| Tavily | API key |
| Kagi | API key |

API keys are stored only in the OS keychain (accounts `web-search:brave`, `web-search:tavily`, and `web-search:kagi`) and sent only in request headers. They are never written to SQLite or included in events.

If web search is on but the selected backend is not configured, Shale shows a warning and offers only `web_fetch`.

## Provider-Native Search

With **Provider search** on (the default), Claude 4.5 and later on the official Anthropic API use Anthropic's server-side web search instead of the backend above. These searches run on Anthropic's servers, so they are **not** subject to per-call approval, and Anthropic bills each one (at most 5 per request). Shale's cost figures cover tokens only. Turn **Provider search** off to use your own backend with approval.

OpenAI and Gemini models currently use the built-in tools.
