# Amazon Bedrock API key

OMS uses **Bedrock Runtime Responses**, not Converse, IAM/SigV4, or Mantle. Start
OMS and select **/login → API key → Amazon Bedrock → us-east-1 or us-west-2**.
Enter the Bedrock API key issued for that source region. Then use **/model** to
choose the inference profile. Credentials and selections are separate per region.

The offline picker includes Amazon Ergo's two documented system profiles:
`us.amazon.ergo-1.0` (US processing, the default) and `global.amazon.ergo-1.0`
(global processing; select explicitly). Neither restricts processing to the
source region. There is no fallback between regions, credentials, or models.
The direct Ergo foundation ID cannot be invoked. No effort selector is offered:
Ergo's reasoning effort is fixed.

## Headless and custom models

Set a regional key through your secret manager, or explicitly bind an existing
Bedrock bearer key to **its own** region, for example:

```sh
export OMS_BEDROCK_US_WEST_2_API_KEY="$AWS_BEARER_TOKEN_BEDROCK"
export SAKANA_PROVIDER=bedrock-us-west-2
oms --model bedrock-us-west-2/us.amazon.ergo-1.0 exec "Read README.md and summarize its first section."
oms exec --resume SESSION_ID "What did that section say?"
```

For N. Virginia use `bedrock-us-east-1` and `OMS_BEDROCK_US_EAST_1_API_KEY`.
OMS does not automatically use `AWS_BEARER_TOKEN_BEDROCK`, IAM access keys,
profiles or instance roles. Expired keys must be replaced. Bedrock authorization
must permit streaming inference for the chosen target and default project;
OMS does not change account permissions.

Bedrock Runtime does **not** serve OpenAI's `GET /models`. For another model,
verify its AWS model card supports **Responses on bedrock-runtime**, streaming
and client-side function tools in your region. Add that foundation model or
system inference profile ID to `~/.sakana/providers.json`; it then appears in
`/model`. This declares a capability, not an entitlement. For example:

```json
{"providers": [{"builtin":"bedrock","region":"us-west-2","model_ids":["us.openai.gpt-5.5"]}]}
```

Application inference profiles and arbitrary endpoint overrides are not supported.
A 400/404 can mean this model is not available through this API or doesn't support
the requested tools. A 401/403 calls for checking key expiry, target and project
permissions; a 429 is rate limiting. If Bedrock rejects the request size (413),
shorten the prompt or history, or remove large attachments. Bedrock Runtime
Responses does not document a distinct context-limit HTTP error; OMS does not
automatically compact based on a generic 400/413 or parse its error text.
No catalog discovery or inference attempts against alternate AWS services are made. Requests set `store:false`; OMS uses its
local transcript rather than requesting Bedrock-stored conversations. This does
not change an organization's AWS logging or retention configuration.

Sources: [Runtime Responses](https://docs.aws.amazon.com/bedrock/latest/userguide/inference-responses-api.html),
[Ergo model, tools and regions](https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-amazon-ergo-1-0.html),
[Ergo coding tools](https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-amazon-ergo-1-0-coding-tools.html),
[GPT-5.5 model card](https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-openai-gpt-55.html),
[Bedrock API keys](https://docs.aws.amazon.com/bedrock/latest/userguide/api-keys-use.html).
