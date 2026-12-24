# Web Search

Shale can offer web tools to any model that supports tool calls, without an MCP server. Web search is **off by default**. Turn it on with the globe button in the composer or in **Settings → MCP Servers → Web Search**. The toggle applies to chat; Arena and Quick Ask do not run tools.

## Tools

| Tool | What it does |
| --- | --- |
| `web_search` | Queries the selected search backend and returns up to 10 numbered results (title, URL, snippet). |
| `web_fetch` | Downloads one public page and returns its readable text, using the same SSRF-hardened fetcher as `@url` ([addresses on your computer or network are refused](#which-addresses-a-page-may-have); 512 KiB cap). |

Both tools go through the same [approval gate](MCP.md#explicit-approve--deny-gate) as MCP tools: every call waits for your approval unless you grant `Always allow` for that tool. To withdraw that grant, use **Ask every time** in the Web Search settings card. Outputs count against the same model-facing tool-output budget. Pages the model read or found appear as `[1]` citation pills and in the `Sources` drawer. Numbers continue after the web sources of earlier messages in the chat. These sources are [saved with the reply](KNOWLEDGE.md#sources-saved-with-a-reply).

> **Warning:** Think twice before you grant `Always allow` to `web_fetch`. Text on a hostile page can lead the model to request an address that contains parts of your chat. Without the approval step, that request is sent and you see it only afterwards. Shale therefore asks again once the chat holds text from the web or another outside source, even with that grant (see [MCP.md](MCP.md#gate-guarantees)).

The server id `shale_web` is reserved for these tools. An MCP server configured with that id cannot connect.

## Which Addresses a Page May Have

`web_fetch` and `@url` refuse a page, or a redirect, that leads to your computer or your local network. The same rules apply to every step:

- **Names** that are clearly local are refused at once: `localhost`, names without a dot, and names ending in `.local`, `.lan`, `.internal`, `.home.arpa`, `.localdomain`, `.home`, `.corp`, `.intranet`, or `.private`.
- **Addresses** are refused if they are loopback, private, link-local, shared (`100.64.0.0/10`), reserved, or cloud metadata addresses, including when an IPv6 address contains such an IPv4 address.
- **Public addresses of your own computer** are refused too, and so are IPv6 addresses in the same `/64` network as your computer.
- **Names are resolved by Shale**, and it connects only to the addresses it has just checked. A name cannot pass the check and then lead somewhere else.

Some cases cannot be checked:

- **`198.18.0.0/15` and `192.0.0.0/24`** are special ranges that Shale does not refuse. Some VPN and proxy apps give every website an address in the first one, and all pages would stop working.
- **With a [proxy](PROVIDERS.md#proxies--certificate-trust)**, Shale resolves and checks the name first, but the proxy resolves it again and makes the connection. A name that changes its address in between, or that the proxy resolves differently, can lead to a computer that the proxy can reach. If the proxy runs on your computer, that includes local services. Set rules in the proxy itself if this matters to you.
- **Your router's public IPv4 address** is not known to your computer. A page could redirect to it and reach a port that the router forwards or its own web page, if the router allows that from inside.
- **Networks that give each device a public IPv4 address**: other devices there look like any public site. The same goes for IPv6 addresses in another `/64` of your network, and for IPv4 addresses inside IPv6 when your network uses its own translation prefix.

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

A search is sent once, because most services charge for each one. Shale repeats it only if the service says that it did not run: after the answer `429`, or `503` with a time to come back. It repeats a search at most three times, and not at all if the service asks for a wait of more than 10 seconds.

API keys are stored in the OS keychain (accounts `web-search:brave`, `web-search:tavily`, and `web-search:kagi`) and sent only in request headers. If the keychain is unavailable, for example on Linux without a Secret Service, or if you cancel the prompt to create a default keyring on Linux, a key is kept only in memory for this session and is lost when Shale quits. The settings card says so. They are never written to SQLite or included in events.

If web search is on but the selected backend is not configured, Shale shows a warning and offers only `web_fetch`. If the selected model does not support tools, Shale shows a warning and sends the message without web tools.

If the connection to a search service is lost before it answers, Shale sends the search again. A paid service can then charge for the same search more than once.

## Provider-Native Search

**Provider search** is **off by default**. Turn it on in **Settings → MCP Servers → Web Search**, and Claude 4.5 and later on the official Anthropic API use Anthropic's server-side web search instead of the backend above.

- **Each search is billed by Anthropic**, on top of tokens. Shale's cost figures and budget alerts cover tokens only.
- **Searches run without asking you.** They happen on Anthropic's servers, so the approval gate does not apply.
- Claude may run at most 5 searches for one message, however many tool calls it makes in between. Results stay available to Claude until the message is finished. Later messages see only the answer text.
- **The answer counts as text from the web**, also without a citation. Tools with `Always allow` therefore ask again in the rest of the chat (see [MCP.md](MCP.md#gate-guarantees)).

If your organization has disabled web search in the Claude Console, Anthropic rejects the request and Shale's error names the **Provider search** switch.

OpenAI and Gemini models currently use the built-in tools.
