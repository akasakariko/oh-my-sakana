# Named API providers

Use a provider's own API key. These are opt-in Responses integrations, not
browser sign-ins. No additional proxy, SDK, or API key in a config file is needed.

| Built-in ID | API key variable | Example model (wire ID) |
| --- | --- | --- |
| `deepseek` | `DEEPSEEK_API_KEY` | `deepseek-flash` |
| `opencode-go` | `OPENCODE_API_KEY` | `kimi-k3` |
| `commandcode-goat` | `CMD_API_KEY` | `deepseek/deepseek-v4-flash` |

With no providers file, set the API key in your environment, then run e.g.
`SAKANA_PROVIDER=deepseek oms --model deepseek-flash`. To use more than one,
enable them in `~/.sakana/providers.json` (or `$SAKANA_HOME/providers.json`):

```json
{
  "providers": [
    {"builtin": "deepseek"},
    {"builtin": "opencode-go"},
    {"builtin": "commandcode-goat"}
  ]
}
```

Open `/model` to see model IDs discovered from each service. Switch in place
with e.g. `/model opencode-go/kimi-k3`, or use a qualified ID in a fresh
headless run: `oms --model commandcode-goat/deepseek/deepseek-v4-flash -p 'Hello'`.
The first slash selects the provider; the rest is the wire ID.

- **[DeepSeek](https://api-docs.deepseek.com/guides/responses_api/)**:
  official Responses endpoint, not an OpenAI proxy. Function tools are available;
  hosted web search is sent only for `deepseek-v4-pro` and only if enabled.
- **[OpenCode Go](https://opencode.ai/docs/console/go/)**:
  the Go catalog and the OpenAI inference endpoint have different URLs. Discovery
  selects chat entries advertising function tools; Console translates the Responses protocol. OMS identifies
  itself and sends the stable conversation ID in `x-opencode-session` on inference.
  Configuration, workspace permissions, region and plan affect availability.
- **[Command Code GOAT](https://commandcode.ai/docs/provider)**:
  discovery selects only entries advertising Responses. Slashes in upstream IDs
  are preserved. Messages-only Claude, Chat Completions-only models, and decision
  models are intentionally not offered. A listed route is not proof of access on
  your plan; Command Code Go is CLI-only, unlike GOAT. Built-in web search is not
  advertised for either gateway because support varies by upstream.

Builtin destinations and credential sources are pinned. To target a self-hosted
gateway, define a separate custom provider with its own URL and key variable.
