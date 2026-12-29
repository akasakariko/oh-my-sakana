# Google Gemini (AI Studio API key)

In OMS, choose **/login → API key → Google Gemini (AI Studio API key)**. Select the model under **/model**. This uses the native Gemini Developer API, not the Gemini CLI subscription or Vertex AI. The starter catalog contains `gemini-3.8-flash` and `gemini-3.5-flash-lite`. Model access and charges depend on your Google project.

For headless use, set `GOOGLE_API_KEY` or `GEMINI_API_KEY` through your environment or secret manager. If both exist, `GOOGLE_API_KEY` takes precedence. Do not put keys in model IDs, URLs or prompts.

```sh
SAKANA_PROVIDER=gemini oms --model gemini-3.8-flash --effort low exec 'Read README.md and summarize the opening paragraph.'
SAKANA_PROVIDER=gemini oms exec --resume <session-id> 'What was that paragraph about?'
```

Flash accepts low, medium and high. Flash-Lite also accepts minimal; omitting the option leaves the model default. OMS supports native text streaming, local function calls, usage and cancellation. OMS continues a live tool batch with its original native response parts, including the provider's opaque state. Completed conversations resume from their visible history. OMS does not save private parts to disk to resume an interrupted native tool batch.

Tool images travel inside the matching function result, including when a batch returns multiple results. Image bytes are not saved across a restart.

For a rejected request, OMS does not print Google's error body. Only the specific numeric input-token-limit response (HTTP 400, `INVALID_ARGUMENT`) triggers context recovery. A generic 400 or 413 can also mean a malformed request or oversized media and is not a signal to compact the conversation.

[Google API keys](https://ai.google.dev/gemini-api/docs/api-key) · [GenerateContent API](https://ai.google.dev/api/generate-content) · [Function calling](https://ai.google.dev/gemini-api/docs/function-calling) · [Thinking levels](https://ai.google.dev/gemini-api/docs/thinking)
