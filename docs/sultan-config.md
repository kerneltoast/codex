# Settings for this build

## Spawned agent context limits

Set these top-level keys in `config.toml` to give each spawned agent a raw context
window of up to 100,000 tokens and an auto-compaction threshold of 30,000 tokens.

```toml
max_subagent_context_window = 100000
subagent_auto_compact_token_limit = 30000
```

Either setting can be used on its own. Omitting the child threshold keeps the
usual inherited or model-specific threshold. It follows
`model_auto_compact_token_limit_scope`: `total` counts the full active context
and caps the threshold at 90% of the resolved raw window. `body_after_prefix`
counts growth after the carried prefix. Both scopes still check the usable
model window, including any space reserved for a fallback prompt.

## API context length

API-key sessions default to `api_long_context = false`. The maximum available
context window is capped at 272,000 tokens, including explicit
`model_context_window` overrides, before normal headroom and compaction limits
are applied. With the standard 95% usable-window setting, the TUI shows a
258,400-token window (formatted as `258K`). Smaller model windows and child
limits remain smaller. Subscription sessions keep their normal context settings.

To allow a larger API context window supported by the selected model, set this
top-level or profile key:

```toml
api_long_context = true
```

This setting controls the local context-window limit. Generation and compaction
do not make an extra input-token-count request for this setting. A token-count
endpoint timeout cannot interrupt the turn. Normal context accounting,
auto-compaction, and provider context-limit handling still apply. Enabling the
setting permits larger windows; it does not override a smaller model or child
limit.

The local limit isn't a billing cap. For example, a large new message can
arrive after the pre-turn compaction check. Local token estimates can also
differ from the service's count. A request with more than 272,000 input tokens,
including cached tokens, can incur long-context rates even with the default
setting.

If a normal request exceeds a known context window, Codex marks that window
full for the next compaction check. It doesn't add a window's worth of tokens
to the cumulative usage. A rejected summary request doesn't tell Codex how
much of the continuing model's window is in use.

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
