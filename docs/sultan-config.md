# Settings for this build

## Pro reasoning

Use `model_pro_reasoning = true` or `codex -c model_pro_reasoning=true` with
the built-in OpenAI provider. Codex sends `reasoning.mode = "pro"` on
Responses requests for GPT-6 and later (except `gpt-6.3-astra`), plus
`gpt-5.6` and `gpt-5.6-sol`. Keep `model_provider = "openai"`. The client
can request Pro with either ChatGPT sign-in or an API key, without switching
the account, model, or effort. The TUI's `Pro` label indicates a client
request, not confirmation that the service accepts that combination.

[GPT-6.3 Astra doesn't support Pro mode in the Responses API](https://developers.openai.com/api/docs/guides/latest-model?model=gpt-6.3-astra).
Codex omits `reasoning.mode` and the `Pro` label for this model and its
snapshots. It keeps the selected reasoning effort and requests Pro again
when you switch to a compatible model.

The setting defaults to `false` and is supported in profiles and agent role
configuration. Spawned agents inherit the selected mode unless their role
overrides it. When Codex reloads a saved thread, it restores the selection
unless you supply a launch override such as `-c model_pro_reasoning=false`.
Rejoining an active thread can keep its current settings instead. For a
direct `thread/resume` request, put `model_pro_reasoning` in `config` to
override a saved selection when reloading.

The older `model_provider = "openai-pro"` spelling remains a compatibility alias.
An explicit `model_pro_reasoning = false` overrides that alias. Enabling the
setting selects HTTP streaming with a 30-minute idle timeout for the OpenAI
client, even if the current model isn't eligible for the Pro request field.
