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

## Compaction summaries

Compaction installs the first usable summary. Format and advisory length
targets don't trigger a rewrite. Actual request failures can still be retried.
Custom summary prompts replace the default instructions, not the checks on
what can be installed. If the service rejects a local summary request for
length before producing output, Codex can retry without optional quotations
and indexes. It won't drop the oldest conversation entries to keep retrying.

When Codex knows the continuing model's limit and can estimate the request
overhead, it checks that the replacement leaves room in that window. The
estimate includes instructions, tools, the output schema, and input that
arrived while the summary was being written. It's not a guarantee that the
provider will accept the next request.

Codex can drop optional history, including previously sampled text kept by
a custom summary, but won't shorten an unprocessed user message to fit a
summary. Rejecting an empty or oversized checkpoint leaves the current
window in place. It doesn't undo a checkpoint installed earlier.

A checkpoint is not a verbatim archive. Codex can include a limited selection
of earlier user messages alongside it. Don't rely on those quotations or the
summary to preserve every detail of an earlier request.

## Reasoning effort during a turn

Changing the selected reasoning effort applies to the next ordinary model request
or compaction request in the running turn. A request already in progress retains
its captured effort, including transport retries of the same summary. The
new selection is also saved for subsequent turns and resume. Clearing the effort
selection follows the current model's default.

An effort edit does not switch the active model, collaboration mode, permissions,
or other turn settings. If a model and effort are selected together, the running
turn applies the effort within its current model's supported range; the selected
model remains a default for future turns.

With trusted reasoning configuration updates enabled and supported, the request's
top-level effort stays pinned for the context window to preserve prefix caching.
The new effective effort is carried by a harness-authored configuration update
in the next request's input, including a private summary request. Successful
compaction permits a new request-level baseline. Pro mode and models without
configuration-update support send the selected effort directly in the request.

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

## API token cost

Use `/cost` to see where the money went. The report groups priced responses by
model and separates ordinary input, cache reads, cache writes, and output.
It also shows the full cost of requests with more than 272,000 input tokens
(including cached tokens) and of requests tagged as compaction. These figures
can overlap. A long compaction by a subagent counts once in the total.

The default footer shows an API list-price estimate for this thread
(`API thread`) or for it and its known related threads (`API tree`). A
partial estimate excludes requests Codex couldn't price. If there are API
records but no usable prices, the cost is unavailable, not zero. Include
`api-token-cost` in `[tui].status_line` to show this estimate in a custom
layout. `/status` shows the API token components.

For a subscription, `/cost` shows the standard API cost equivalent of the
reported model usage. This isn't a charge against your plan or a measure of
your remaining allowance. The API footer doesn't include this amount.

Codex uses the login and provider settings at dispatch to distinguish Codex
backend requests from API calls. Switching logins doesn't move the earlier
receipts from one group to the other. A Codex login can also be used with a
different server address. In that case the equivalent still uses standard
API rates. It doesn't identify your plan or what the server charged.

Custom status line programs receive this thread's own cumulative snapshot in
`thread.usage.cost.api_tokens`. When available, `thread.usage.cost.api_token_tree`
contains the inclusive total and shares for subagents, approval reviews, and
attached threads. It also includes the `api_temporary` subtotal when present.
Don't add these figures together. Each snapshot keeps subscription
equivalents under `subscription`, separate from API spend.

Codex prices each response using its own model, applied service tier, and
cache usage. A model reported by the service takes precedence over the
request, so even a known alias can result in an unpriced snapshot. The saved
Pro flag records a request, not confirmation that the service applied it.
Changing settings doesn't reprice earlier requests. [Pro mode](https://developers.openai.com/api/docs/guides/reasoning#reasoning-mode)
includes the extra work in the reported token counts, so Codex uses the model's
usual rates without a separate Pro multiplier.

The built-in table uses [OpenAI list prices](https://developers.openai.com/api/docs/pricing)
checked on December 17, 2026, for the GPT-6, GPT-5.6, and GPT-5.5 models listed
in the bundled API model picker. It also recognizes the `gpt-5.6` alias and the
`gpt-5.5-2026-04-23` snapshot. Prices account for the applied service tier,
long context, and [cache-write lifetimes](https://developers.openai.com/api/docs/guides/prompt-caching).

For API requests, Codex uses those rates only when the resolved base is
`https://api.openai.com/v1`, ignoring trailing slashes. For HTTP streams,
Codex also checks the origin of the dispatched POST and the final response.
These checks don't identify a service behind a proxy or trace every hop
of a redirect chain.
Other bases, unknown models, and unsupported combinations of model, tier,
and input length remain unpriced. The applied tier can be unknown even when
you selected the default. Codex doesn't count a known pre-response quota
rejection as a charge. If a request might have reached the service but no
final usage was recorded, the estimate can be incomplete. The footer marks
known gaps rather than presenting a subtotal as a complete total.

These figures cover retained model usage, including background summaries.
They aren't a balance for a key, project, or account. Independent programs
using the same key, tool fees, taxes, negotiated prices, and other products
aren't included. An ordinary fork doesn't inherit the original thread's
charges.

The native TUI includes receipts it sees for title and recap requests from
this view. These helpers use temporary threads. Their costs aren't saved
or shared with other clients. Closing or rebuilding the view can lose that
subtotal. A late receipt after a cancellation, an older server, or a title
generated by a separate cloud service can leave work out of the estimate.

Codex combines live receipts in the same thread manager. An idle parent can
receive updates while subscribed if it has a context measurement to repeat.
Otherwise, you may not see a child's cost until the next count or resume.

On local resume Codex also looks for saved descendants, including archived
threads. It checks their headers and reads bounded tails rather than
starting the agents or replaying their prompts. Missing indexes, old
records, large files, and work in other processes can leave gaps. An older
estimate may survive without enough information to identify the models,
distinguish compaction, or reconstruct a subscription equivalent.

The saved subtotal follows the retained conversation across compaction,
reconnects, and restarts. Editing an earlier prompt can remove later usage
from that subtotal. It doesn't reverse any charges. A saved price can be
available even when there's no measurement for the current context.

Older history without pricing records can leave a gap. Even a saved price
may not appear on resume if the older records don't identify a retained
turn for the update. Stopping before the last usage record was saved can
also leave a gap. A partial estimate doesn't prove that there was another
charge.

On resume, Codex can fill pricing gaps left by the December 2 table, even after
compaction or a switch to newer prices. It reads the thread's saved usage records
without restoring older messages to the model's context. It keeps existing
estimates and fills in missing prices using the saved model, tier, and token
counts. If the records can't be reconciled with the saved totals, Codex keeps
the subtotal rather than risk counting a response twice.

Older records didn't retain cache-write lifetimes, so these estimates assume
Codex's 30-minute default. Prices that depend on a missing request timestamp
remain unknown.

## Account usage tool

The account allowance tool makes usage information visible to the model.
It requires the built-in OpenAI provider and a supported base URL in the
provider configuration. This check doesn't verify the final destination
after workspace routing. The tool reads the allowance from the configured
ChatGPT backend. An API key doesn't provide account allowance data. This is
an account-wide reading, not a measure of this thread's cost.

Set `features.get_account_usage = false` to hide the tool from the model,
including in Code Mode. This doesn't disable the local API cost estimate or
remove results already in the conversation. Temporary title and recap
requests never expose the tool.
