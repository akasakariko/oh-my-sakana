# Named API providers

Cloud profiles use the provider’s own credentials; the [local Ollama profile](#ollama-local-or-self-hosted-no-api-key) needs no key. No additional proxy, SDK, or API key in a config file is needed.

| Built-in ID | API key variable | Example model (wire ID) |
| --- | --- | --- |
| `vercel-token-pass` | `AI_GATEWAY_API_KEY` | `zai/glm-5.3` |
| `deepseek` | `DEEPSEEK_API_KEY` | `deepseek-flash` |
| `opencode-go` | `OPENCODE_API_KEY` | `kimi-k3` |
| `commandcode-goat` | `CMD_API_KEY` | `deepseek/deepseek-v4-flash` |
| `minimax` | `MINIMAX_API_KEY` | `MiniMax-M4` |
| `minimax-cn` | `MINIMAX_CN_API_KEY` | `MiniMax-M4` |
| `minimax-plan` | `MINIMAX_PLAN_KEY` | `MiniMax-M4` |
| `minimax-cn-plan` | `MINIMAX_CN_PLAN_KEY` | `MiniMax-M4` |
| `ollama` | None | An installed tag, e.g. `qwen3:8b:local` |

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

## MiniMax: choose the region and billing product

Run `/login`, then choose **API key → MiniMax International / China (pay-as-you-go)**
for a standard API key or **Subscription → MiniMax International / China (M Plan)**
for a regional M Plan key. The latter uses a masked key, not browser sign-in.
Then use `/model` to search, or select e.g. `/model minimax-cn-plan/MiniMax-M4`.
Each choice has a separate saved credential, model selection namespace, and
environment variable. MiniMax’s [international](https://platform.minimax.io/docs/m-plan/minimax-cli)
and [China](https://platform.minimax.cn/docs/m-plan/minimax-cli) guides distinguish
standard keys (`sk-api-…`) from subscription keys (`sk-cp-…`). OMS refuses unknown
or mismatched key formats locally; key format does not identify the region. It
never retries with a standard key or switches regions. MiniMax can use purchased
credit packs after the plan allowance is spent. Check your regional console
to confirm your account’s entitlement and billing.

Without a providers file, for example, export `MINIMAX_CN_PLAN_KEY` and run:

```sh
SAKANA_PROVIDER=minimax-cn-plan oms --model minimax-cn-plan/MiniMax-M3.1-Flash -p 'Hello'
```

OMS uses the [international](https://platform.minimax.io/docs/api-reference/responses-create)
or [China](https://platform.minimax.cn/docs/api-reference/responses-create) Responses API.
The picker lists a bundled, tool-capable subset (`MiniMax-M4` and `MiniMax-M3.1-Flash`)
rather than assuming the service implements model discovery. Both support streaming
function calls and low/medium/high/xhigh/max reasoning; neither supports “none”.
The optional US hosting endpoint, other models and hosted tools are not included.
MiniMax documents third-party subscription use for both
[international](https://platform.minimax.io/docs/m-plan/other-tools) and
[China](https://platform.minimax.cn/docs/m-plan/other-tools) accounts.

## Kimi / Moonshot Open Platform (pay-as-you-go)

Open `/login` → **API key** → **Kimi / Moonshot International** or **China**.
Enter the matching region's Open Platform key in the masked prompt, or set its
environment variable. Login registers the account; select a model with
`/model moonshot/kimi-k3.1-pro` (China: `/model moonshot-cn/kimi-k3.1-pro`).
The choice persists across restarts. For a fresh headless run:

```sh
# With MOONSHOT_API_KEY already set in your environment:
SAKANA_PROVIDER=moonshot oms --model moonshot/kimi-k3.1-pro -p 'Review my changes'
# Mainland China: use MOONSHOT_CN_API_KEY and moonshot-cn instead.
```

| Account | Environment key | Responses endpoint |
| --- | --- | --- |
| International Open Platform | `MOONSHOT_API_KEY` | `https://api.moonshot.ai/v1/responses` |
| Mainland China Open Platform | `MOONSHOT_CN_API_KEY` | `https://api.moonshot.cn/v1/responses` |

The offline catalog lists the three tool-capable models documented for native
Responses: `kimi-k3.1-pro`, `kimi-k3.1-pro-highspeed`, and `kimi-k3`.
These support low/high/max effort. No catalog request or inference is needed
to register a key. Neither region falls back to the other.

**Kimi Code membership is a separate product, not a payment option for these
endpoints.** OMS does not offer it here, read membership credentials, or
redirect membership quota to the metered platform. Do not paste a membership
key into an Open Platform profile. Kimi Code's personal-interactive-only rule
does not apply to these ordinary Open Platform API keys.

Sources: [international API](https://platform.kimi.ai/docs/api/responses),
[Chinese direct setup](https://platform.kimi.com/docs/guide/codex-kimi.md),
[Kimi Code models and endpoints](https://www.kimi.com/code/docs/en/kimi-code/models.html),
[membership use guidelines](https://www.kimi.com/code/docs/en/kimi-code/community-guidelines.html).

## GLM-5.4 (standard metered API)

Choose **API key** in `/login`, then the region that issued your **Standard
API** key. These profiles never select a region by model name, inspect generic
OpenAI credentials, or attempt another endpoint after a billing/auth error.

| Provider | Environment key | Pinned Chat Completions endpoint |
| --- | --- | --- |
| `glm` (Z.AI International) | `ZAI_API_KEY` | `https://api.z.ai/api/paas/v4/chat/completions` |
| `glm-cn` (Zhipu China) | `ZHIPU_API_KEY` | `https://open.bigmodel.cn/api/paas/v4/chat/completions` |

Select `/model glm/glm-5.4` or `/model glm-cn/glm-5.4`. The profile
selection persists just like the other API profiles. For headless use, with
the corresponding region's key already exported:

```sh
SAKANA_PROVIDER=glm oms --model glm/glm-5.4 --effort high -p 'Review my changes'
# Mainland: SAKANA_PROVIDER=glm-cn and --model glm-cn/glm-5.4
```

The initial offline catalog intentionally contains only GLM-5.4. It supports
streaming, retained same-account/model thinking for tool turns, function
calls, and low/high/max effort. An incomplete output-limit attempt can retry
once with a shorter request; any reported tokens from both attempts are counted.
An unreported counter is not estimated; the existing headless totals may show
zero for missing or incomplete usage. This integration **does not use a GLM Coding
Plan**. OMS doesn't try a subscription endpoint or fall back between products.
Standard API billing applies (including any provider-managed API bundles).

Sources: [Z.AI standard API](https://docs.z.ai/api-reference/introduction),
[Zhipu standard API and key types](https://docs.bigmodel.cn/cn/api/introduction),
[Chat Completions](https://docs.z.ai/api-reference/llm/chat-completion),
[streamed function calls](https://docs.z.ai/guides/tools/stream-tool),
[preserved thinking](https://docs.z.ai/guides/capabilities/thinking-mode),
[Z.AI Coding Plan supported tools](https://docs.z.ai/devpack/tool/others).

### OpenRouter

Choose **/login → API key → OpenRouter API**. Paste your OpenRouter key or
confirm `OPENROUTER_API_KEY`. Logging in does not switch an existing session.
Use `/model` to search by name or ID, or select
`/model openrouter/openai/gpt-4o-mini`. Only the first `openrouter/` identifies
the OMS provider. A custom gateway already configured with the exact ID
`openrouter` keeps that name and its own endpoint, credentials, and model
rules. If no provider has that ID, OMS rejects the prefix rather than sending
the request to an unrelated account. Use `my-gateway/openrouter/author/model`
for a literal model ID on a separately named custom gateway. With the built-in
profile, the complete `openai/gpt-4o-mini` slug goes on the wire.
The selected provider and slug are remembered across restarts.

For a fresh headless run, with `OPENROUTER_API_KEY` set:

```sh
SAKANA_PROVIDER=openrouter oms --model openrouter/openai/gpt-4o-mini -p 'Summarize this project'
```

OMS uses OpenRouter's [account-filtered catalog](https://openrouter.ai/docs/api/api-reference/models/list-models-filtered-by-user-provider-preferences-privacy-settings-and-guardrails).
Only text-in/text-out models advertising both function tools and the
[Responses endpoint](https://openrouter.ai/docs/api_reference/responses/overview)
are eligible. OMS uses per-model effort levels and defaults only when the account
catalog explicitly publishes them; a generic “reasoning” flag is insufficient.
If a saved model disappears, OMS keeps its identity and prompts you to use
`/model`. An explicit `--effort` that is not offered fails before inference. Each new process verifies the chosen model for the current key before
sending a prompt. An unavailable catalog or unsupported model is an error, not
a reason to drop tools, switch models, or use another provider's credentials.

### Ollama (local or self-hosted, no API key)

With your Ollama server already running and a tool-capable model installed,
open **/login → Local Ollama (no API key)**. Leave the host blank for
`http://127.0.0.1:11434` on first setup, or enter the origin of your own
server. Confirm the displayed host, then use **/model** to search your installed
models. For example, if `qwen3:8b` is installed and advertises tools:

```sh
# First headless run against the loopback default, or your saved host:
SAKANA_PROVIDER=ollama oms --model ollama/qwen3:8b -p 'Explain this project'
# After choosing /model in the TUI, future runs use that saved host and model:
oms -p 'Summarize these files'
```

Loopback HTTP and explicitly configured HTTPS origins are supported; use a
trusted server because it receives the prompt and tool results. Changing the
host of an already registered provider takes effect on the next launch and
does not move existing conversations. No bearer key, browser sign-in, proxy,
automatic server startup, model pull or cloud fallback is used. Model names
may include a namespace and tag; only the first `ollama/` is the provider ID.

OMS reads [installed tags](https://docs.ollama.com/api/tags) and
[model capabilities](https://docs.ollama.com/api-reference/show-model-details).
It requires local completion and function tools; only explicitly reported
named effort levels appear. Cloud aliases and embedding-only models are not
eligible. Use Ollama **v0.18.0 or later**: the [v0.18.0 server](https://github.com/ollama/ollama/blob/v0.18.0/server/routes.go) supports explicit `:local` routing for metadata and [stateless Responses](https://docs.ollama.com/api/openai-responses). Older servers with Responses but without local-source selection are not supported.
OMS pins discovery and inference to local source, sends full history with
matching function-call IDs, and never retries without this restriction. To
disable cloud features for all clients, see [Ollama’s local-only setting](https://docs.ollama.com/faq#how-do-i-disable-ollamas-cloud-features).
