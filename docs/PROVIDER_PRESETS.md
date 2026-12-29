# Named API providers

Use a provider's own API key. These are opt-in API integrations, not
browser sign-ins. No additional proxy, SDK, or API key in a config file is needed.

| Built-in ID | API key variable | Example model (wire ID) |
| --- | --- | --- |
| [`gemini` (Google AI Studio)](providers/gemini.md) | `GOOGLE_API_KEY` or `GEMINI_API_KEY` | `gemini-3.8-flash` |
| `anthropic` | `ANTHROPIC_API_KEY` | `claude-sonnet-5-5` |
| `vercel-token-pass` | `AI_GATEWAY_API_KEY` | `zai/glm-5.3` |
| `deepseek` | `DEEPSEEK_API_KEY` | `deepseek-flash` |
| `opencode-go` | `OPENCODE_API_KEY` | `kimi-k3` |
| `commandcode-goat` | `CMD_API_KEY` | `deepseek/deepseek-v4-flash` |
| `minimax` | `MINIMAX_API_KEY` | `MiniMax-M4` |
| `minimax-cn` | `MINIMAX_CN_API_KEY` | `MiniMax-M4` |
| `minimax-plan` | `MINIMAX_PLAN_KEY` | `MiniMax-M4` |
| `minimax-cn-plan` | `MINIMAX_CN_PLAN_KEY` | `MiniMax-M4` |
| `vertex-express` | `VERTEX_EXPRESS_API_KEY` | `gemini-3.8-flash` |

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

## Anthropic Messages

For response and event byte limits, see [Stream size limits](DIRECT_API_PROVIDERS.md#stream-size-limits).

Select **/login → API key → Anthropic API**. Confirm `ANTHROPIC_API_KEY`
or type a key at the masked prompt; then use **/model** to select a Claude
model from your account. This uses metered API access, not a Claude subscription.
If native Anthropic and OpenRouter are both registered, use
`anthropic/<model>` for native Messages and `openrouter/anthropic/<model>`
for OpenRouter's full wire ID. A saved session keeps its own provider.
Use `/model` to continue an idle conversation on another available model with
the same native API configuration. Completed public text turns and paired
`read_file`, `write_file`, and `apply_patch` exchanges are carried forward as
history, not re-executed. Resuming the same session uses its selected model.
After a foreground shell returns, a live session can also carry its recorded
diagnostic and observed process exit status to the other model. A zero status
does not certify that a build or test succeeded. Resuming after restart keeps
the chosen model and recorded output; switching models again after restart is
not supported for shell history because the live observation is no longer
available. Older unmarked histories, interrupted or private rounds,
attachments, and unsupported tools stay on their original model.
An existing native API conversation is not transferable to another endpoint,
API configuration or provider. Resume it on the recorded model first; use
`/model` in that live conversation for supported same-configuration changes.
For a headless smoke test, select the same exact model shown by your catalog:

```sh
export SAKANA_PROVIDER=anthropic
# Set ANTHROPIC_API_KEY through your usual secret manager.
oms --model claude-sonnet-5-5 exec 'Read README.md and summarize it in one sentence.'
oms exec --resume SESSION_ID 'Which file did you read?'
```

The [native catalog](https://platform.claude.com/docs/en/api/models/list)
must report a non-retired Claude model, its input and output limits, and thinking
capabilities. Unknown model lines and incomplete records are excluded rather than
guessed. OMS caps output at the smaller of the reported limit and 8,192 tokens.
It omits `thinking` by default. When offered for the selected model, use
`/effort adaptive`, `enabled` (a manual budget of up to 2,048 tokens), or
`disabled`. These are [thinking modes](https://platform.claude.com/docs/en/build-with-claude/thinking),
not qualitative effort levels. Private blocks and signatures are kept in memory
for the tool round, not saved as reasoning text. A fresh process can replay the
visible history and tool results of a **completed** round. If it would need
lost private state from an unfinished round, OMS refuses the continuation;
start a fresh session. This profile supports text and local function tools, not
image inputs or hosted web search.

### Anthropic-compatible HTTPS gateway

Add a **separate** entry to the `providers` array in `~/.sakana/providers.json`.
Replace the sample URL with the exact API base, including the complete path
up to (but excluding) `/messages`, with no trailing slash:

```json
{"builtin":"anthropic-gateway","base_url":"https://gateway.example/tenant-a/v1"}
```

Choose **/login → API key → Anthropic-compatible gateway** and enter the
gateway's key. Alternatively set `SAKANA_PROVIDER=anthropic-gateway`,
`OMS_ANTHROPIC_GATEWAY_KEY_ENDPOINT=https://gateway.example/tenant-a/v1`
and `OMS_ANTHROPIC_GATEWAY_API_KEY` through your secret manager. Changing the
host, port or path requires reauthorizing the destination. Gateway inference
and its `/models` discovery both require Anthropic's native protocol. Gateway
catalog entries must additionally declare `capabilities.tools.supported: true`
for **client-defined function tools**. This is an OMS gateway requirement,
not a field required of the official Models API. A server-tool flag or a missing
or malformed declaration does not authorize inference. The official API key, generic `SAKANA_BASE_URL`, unrelated provider keys and HTTP
redirects are never used as a fallback.

## Google Cloud Vertex AI (Express mode)

Choose **/login → API key → Google Vertex AI (Express mode)**, or explicitly
configure `{"builtin":"vertex-express"}` and set `VERTEX_EXPRESS_API_KEY`.
Then select `vertex-express/gemini-3.8-flash` in `/model`. OMS uses the global
Google Cloud publisher-model endpoint, not the Google AI Studio endpoint.
The model picker is local; the provider determines whether your key can run a
request. This profile uses a Google Cloud Express mode key only. It doesn't
load ADC, invoke gcloud, use a project or regional endpoint, or fall back to a
Gemini API key. Restrict your key to its intended API and don't paste it into
a prompt or store it in providers.json.

Google's [Express mode API tutorial](https://docs.cloud.google.com/gemini/platform/models/start/express-mode/express-mode-api-quickstart)
documents streaming and function calls with this model. See the
[model card](https://docs.cloud.google.com/gemini/platform/models/gemini/3-8-flash)
for the supported low, medium, and high thinking levels.

### Vertex Express smoke test

Use a new disposable project directory containing only a non-sensitive
`cloud-note.txt` fixture (for example, the text `Vertex Express smoke fixture`).
Use the Vertex Express configuration described above. These commands are a
manual live-inference smoke test, not an offline test; they may incur charges.

```sh
oms --json --effort high --model vertex-express/gemini-3.8-flash exec 'Read cloud-note.txt and summarize it.'
oms --json --effort medium exec --resume SESSION_ID 'What did cloud-note.txt contain?'
```

Check that the first run completes a read tool call and returns a reply about
the fixture. Replace `SESSION_ID` in the second command with the `thread_id`
from the first run's `thread.started` JSON event. Run the follow-up from the
same directory with the same provider configuration and check that it
continues the recorded conversation under the same session ID.

Amazon Bedrock API-key profiles: [regional setup, model selection, and smoke test](BEDROCK.md).

For xAI, Mistral, Groq, NVIDIA NIM and Azure OpenAI, see [Direct API providers](DIRECT_API_PROVIDERS.md).

### Migrating an existing custom gateway

If a custom entry in `providers.json` uses a key variable now reserved for
one of these built-ins (for example `XAI_API_KEY`), OMS disables that entry
without changing the file or contacting its endpoint. Other explicitly
configured profiles remain available. A disabled first entry stays disabled:
OMS doesn't choose the next row as your default. To use the gateway again,
give its `env_keys.api_key` a distinct name such as `WORK_GATEWAY_API_KEY`,
set it to a credential issued for that gateway, and restart. To use the
official service, explicitly configure or select the matching built-in.
Don't copy a vendor's key into the custom variable.
