# Named API providers

Use a provider's own API key. These are opt-in Responses integrations, not
browser sign-ins. No additional proxy, SDK, or API key in a config file is needed.

| Built-in ID | API key variable | Example model (wire ID) |
| --- | --- | --- |
| `vercel-token-pass` | `AI_GATEWAY_API_KEY` | `zai/glm-5.3` |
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

Open `/model` and type any part of the display name or `provider/model` ID.
Use Backspace to edit, Ctrl+U to clear the filter, and ↑/↓ and Enter to choose. Switch in place
with e.g. `/model opencode-go/kimi-k3`, or use a qualified ID in a fresh
headless run: `oms --model commandcode-goat/deepseek/deepseek-v4-flash -p 'Hello'`.
The first slash selects the provider; the rest is the wire ID.

- **[Vercel Token Pass](https://vercel.com/docs/ai-gateway/token-pass)**:
  In Vercel, create an AI Gateway API key with **Restrict to Token Pass only**.
  A standard key can fall back to paid AI Gateway credits, even for a featured
  model. OMS cannot determine the key's scope. Select **API key → Vercel Token
  Pass** under `/login`, then use `/model` (e.g. `/model vercel-token-pass/zai/glm-5.3`).
  OMS filters the public Gateway catalog by the documented featured IDs for this
  version. The key scope, not the picker, prevents paid fallback. The Responses
  endpoint supports streaming and local function tools. If Vercel reports its
  five-hour limit, wait until the indicated reset; if the monthly allowance is
  exhausted, wait until the next billing cycle. OMS does not change credentials.
  See [routing and errors](https://vercel.com/docs/ai-gateway/token-pass/models-and-routing).
- **[DeepSeek](https://api-docs.deepseek.com/guides/responses_api/)**:
  official Responses endpoint, not an OpenAI proxy. Function tools are available;
  hosted web search is sent only for `deepseek-v4-pro` and only if enabled.
- **[OpenCode Go](https://opencode.ai/docs/console/go/)**:
  the Go catalog and the OpenAI inference endpoint have different URLs. Discovery
  selects chat entries advertising function tools. Effort choices come from that exact
  model’s [Go catalog](https://opencode.ai/inference/go/v1/models)
  (`capabilities.reasoning.effort`); reasoning support alone does not imply an
  adjustable level. Without an explicit choice, multiple levels do not imply a
  default: OMS leaves it to Go. No advertised levels also omits effort. When
  the live catalog advertises only one, OMS applies it without a second picker.
  Reselecting the model alone does not replace an unverified preference with a
  stale cached singleton; explicitly choosing a listed level still works. A saved level
  missing from an old catalog is checked against a fresh one. If discovery is
  unavailable, OMS keeps the preference but omits the unverified level on requests.
  [Console translates Responses requests](https://opencode.ai/docs/console/harnesses/codex/). OMS identifies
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
