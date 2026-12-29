# Direct API providers

In OMS, open `/login`, choose **API key**, and select your service. Confirm an
environment key or enter a key in the masked prompt. Then select a model with
`/model`. These are direct metered APIs. No subscription, browser sign-in,
Grok CLI credentials, or ChatGPT token is used.

| Service / `SAKANA_PROVIDER` | API key variable | Example function-tool model |
| --- | --- | --- |
| xAI / `xai` | `XAI_API_KEY` | `grok-4.7` |
| Mistral / `mistral` | `MISTRAL_API_KEY` | `mistral-small-latest` |
| Groq / `groq` | `GROQ_API_KEY` | `openai/gpt-oss-120b` |
| NVIDIA NIM / `nvidia-nim` | `NVIDIA_API_KEY` | Hosted: `mistralai/mistral-large-4-1t-a52b` |
| Azure OpenAI / `azure-openai` | `AZURE_OPENAI_API_KEY` | Your deployment name, not the model's marketing name |

Use your normal secret manager to populate the listed key variable. Do not put
keys in a prompt, command arguments, or a workspace file. To smoke-test any row,
run this from a workspace with a non-sensitive README (substitute that row's ID
and model):

```sh
SAKANA_PROVIDER=groq oms --model groq/openai/gpt-oss-120b exec 'Read README.md and summarize its first paragraph.'
```

Check that a read tool ran; reopen the same conversation with
`oms exec --resume SESSION_ID 'What was that paragraph about?'`. Leave the
resource and its credential configured. Run the same prompts after `/login` and
`/model` to test the interactive route. A real inference request may cost money.

**xAI.** The [inference API reference](https://docs.grok.com/developers/rest-api-reference/inference) specifies `https://api.grok.com` and Bearer API-key authentication. This preset pins `https://api.grok.com/v1` only, without trying an alternate host.

**Azure.** OMS accepts the [documented content-filter annotation chunks](https://learn.microsoft.com/en-us/azure/foundry/openai/concepts/content-streaming) in streamed replies. The picker can save a resource endpoint and one or more comma-separated
tool-capable deployment names. Headless example:

```sh
export AZURE_OPENAI_ENDPOINT='https://your-resource.openai.azure.com'
export OMS_AZURE_KEY_ENDPOINT='https://your-resource.openai.azure.com'
export AZURE_OPENAI_DEPLOYMENT='my-coding-deployment'
SAKANA_PROVIDER=azure-openai oms exec 'Read README.md and summarize it.'
```

OMS sends this deployment name as `model` to the resource's
`/openai/v1/chat/completions`. It does not need management-plane permissions,
list deployments remotely, or use a dated API version. Public Azure OpenAI and
`*.services.ai.azure.com` resource endpoints are supported. This integration
uses a resource API key, not Entra token discovery. The endpoint pairing
variable scopes an environment key; a masked key is saved to the selected
provider/endpoint instead.

**NVIDIA.** Accept the default hosted route or select a custom HTTPS API base
and its tool-capable non-thinking model IDs in the login screen. For headless
custom NIM, set these in addition to `NVIDIA_API_KEY`:

```sh
export NVIDIA_NIM_BASE_URL='https://nim.example.org/inference/v1'
export OMS_NVIDIA_KEY_ENDPOINT='https://nim.example.org/inference/v1'
export NVIDIA_NIM_MODELS='team/my-coding-model'
SAKANA_PROVIDER=nvidia-nim oms --model nvidia-nim/team/my-coding-model exec 'Read README.md and summarize it.'
```

Cancelling the masked key prompt does not save a new route. If key storage
fails, no route is saved. If OMS reports that it could not save the route
after accepting a key, your previous selection remains in effect; the key may
remain in the credential store, scoped to the exact provider and endpoint you
entered. Correct the configuration-directory permissions and retry the login.

No key automatically follows a changed endpoint or HTTP redirect. OMS does not
discover model capabilities on a private NIM server: supply only deployments
you know support streamed OpenAI-format local function calls. A NIM that emits
private thinking requiring replay is refused; OMS does not store that thinking
in the transcript. No thinking level or GLM-specific options are requested.

Hosted menus list a curated set of function-tool models, not a live account
inventory. An unavailable deployment or invalid key is an error; OMS does not
fall back to another provider or billing path.

Token counts are available only when the provider includes usage in its stream.
OMS does not request a usage trailer or estimate missing counts for these
profiles. A generic HTTP error (such as 400) does not prove the context limit
was reached and may not trigger automatic compaction. If a request is rejected
for size, shorten the prompt or start a shorter conversation and retry.

### Stream size limits

For the five presets above and the native Anthropic Messages transport
(including Anthropic-compatible gateways), OMS accepts up to 1 MiB per SSE line
and 16 MiB of decoded HTTP body per streamed response. Framing and comments
count toward the total; these are byte limits, not token limits. Anthropic also
limits the buffered data in a single SSE event to 512 KiB. If OMS reports a
stream size limit, ask for a shorter reply or split the requested output.

**Wire references:** [xAI Chat Completions](https://docs.grok.com/developers/rest-api-reference/inference/chat-completions),
[Mistral OpenAI compatibility](https://docs.mistral.ai/inference/conversations/chat-completion),
[Groq production models](https://console.groq.com/docs/models), [Groq retirements](https://console.groq.com/docs/deprecations), [Groq local tool calling](https://console.groq.com/docs/tool-use/local-tool-calling),
[NVIDIA model and stream contract](https://docs.api.nvidia.com/nim/reference/mistralai-mistral-large-4-1t-a52b-infer),
[Azure resource endpoints and deployments](https://learn.microsoft.com/en-us/azure/ai-foundry/model-inference/concepts/endpoints).
