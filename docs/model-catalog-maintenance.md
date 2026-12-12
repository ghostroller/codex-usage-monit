# Model catalog maintenance

When a model launches or pricing changes, an agent should retrieve current
sources, compare their rules with the bundled catalog, and update the repository
with reviewable evidence. This workflow changes code and documentation; applying
an update to an installed program remains a separate operation.

A reusable request is: “Update model mappings according to
`docs/model-catalog-maintenance.md` using current official sources; record the
evidence, update code and tests, and do not deploy or update installed binaries.”

## Authoritative sources

Read these current documents before changing a mapping:

| Source | Evidence to extract |
| --- | --- |
| [API pricing Markdown](https://developers.openai.com/api/docs/pricing.md) | USD per million tokens by service tier, short/long context, cached input, cache write, and output. Check effective dates for promotions. |
| [Codex pricing Markdown](https://learn.chatgpt.com/docs/pricing.md) | Subscription credit rates per million tokens and plan-specific qualifications. |
| [Speed](https://learn.chatgpt.com/docs/agent-configuration/speed) | Fast and Ultrafast availability. Confirm included-usage and purchased-credit multipliers with the Codex pricing page. |
| [Codex models](https://learn.chatgpt.com/docs/models) and [API models](https://developers.openai.com/api/docs/models) | Exact model IDs, availability, supported tiers, and model-specific context limits. |

[App-server `model/list`](https://learn.chatgpt.com/docs/app-server#list-models-modellist)
and [`codex debug models`](https://learn.chatgpt.com/docs/developer-commands#codex-debug-models)
can reveal newly available model IDs. As checked on September 30, 2026, their
model JSON did not provide the complete credit and API pricing rules. Recheck
that capability if the protocol changes; a tier's UI description such as
“2x speed” is not a billing multiplier.

## Repeatable agent workflow

1. Retrieve the current documents above, including relevant model-specific pages.
   Record retrieval date, exact URLs, table rows, units, and supporting notes in
   the change description or verification record. Saved source snapshots or
   hashes can make later comparison reproducible. A page fetched through another
   tool is useful evidence; do not claim a direct HTTP fetch succeeded unless it
   did. If a source cannot be obtained or its rules conflict, record the gap.
2. Compare the evidence with `bundled_catalog()` in
   [`src/model_catalog.rs`](../src/model_catalog.rs) and the
   [complete example](model-catalog.example.json). Identify new exact IDs,
   changed rates, tier availability, context thresholds, aliases, and removed
   public rows before editing. Missing rows do not establish zero cost or justify
   deleting legacy rollout compatibility.
3. Update the bundled mappings directly using the confirmed rules below. Preserve
   unsupported or unresolved cases as explicit partial/unpriced results. Do not
   copy another model's prices solely because its name looks similar.
4. Increase the affected domain's revision, synchronize the complete example,
   extend the relevant regressions, and update current-model documentation.
   Review the resulting diff against the retrieved evidence.
5. Run the affected local checks and record their scope and result. Follow
   [`testing.md`](testing.md) for platform coverage and integration/release gates.
   Report what changed, the verified pricing basis, and any remaining unknowns.

### Pricing audit on December 12, 2026

On December 12 the OpenAI Docs connector returned the [API price tables](https://developers.openai.com/api/docs/pricing.md),
[Codex rate card](https://learn.chatgpt.com/docs/pricing.md), [Speed](https://learn.chatgpt.com/docs/agent-configuration/speed),
[Codex models](https://learn.chatgpt.com/docs/models) and [API models](https://developers.openai.com/api/docs/models).
The [December 11 launch](https://learn.chatgpt.com/docs/whats-new/gpt-63-astra)
and [API changelog](https://developers.openai.com/api/docs/changelog) confirm
`gpt-6.3-astra`. The rows below cover the changes since the November audit.

API prices in USD per million tokens use input / cached input / 30-minute
cache write / output. Long rates apply to the whole request above 272,000
input tokens. Each row also qualifies for the optional Longx estimate.

| Exact ID | Standard short | Standard long | Fast short | Fast long |
| --- | --- | --- | --- | --- |
| [`gpt-6.3-astra`](https://developers.openai.com/api/docs/models/gpt-6.3-astra) | 8 / 0.4 / 10 / 40 | 16 / 0.8 / 20 / 60 | 16 / 0.8 / 20 / 80 | 32 / 1.6 / 40 / 120 |
| [`gpt-5.6-sol`](https://developers.openai.com/api/docs/models/gpt-5.6-sol) | 5 / 0.5 / 6.25 / 30 | 10 / 1 / 12.5 / 45 | 10 / 1 / 12.5 / 60 | 20 / 2 / 25 / 90 |
| [`gpt-6-cyber`](https://developers.openai.com/api/docs/models/gpt-6-cyber) | 20 / 2 / 25 / 100 | 40 / 4 / 50 / 150 | unavailable | unavailable |

Codex credits per million tokens use input / cached input / output.

| Model | Standard | Fast (included usage estimate) |
| --- | --- | --- |
| GPT-6.3 Astra | 200 / 10 / 1,000 | 400 / 20 / 2,000 |
| GPT-5.6 Sol and Daybreak Blue | 125 / 12.5 / 750 | 312.5 / 31.25 / 1,875 (legacy multiplier) |
| GPT-6 Cyber (approved Daybreak Red access) | 500 / 50 / 2,500 | unavailable |

- GPT-6.3 Astra has a 2x Fast multiplier for both included and purchased
  usage. None of these three models has an [Ultrafast](https://developers.openai.com/api/docs/guides/ultrafast-mode)
  rate. The four November Ultrafast mappings and their cutoff remain unchanged.
- The GPT-5.6 Sol purchased-credit promotion has ended. The Codex card only
  guarantees the previous rate through at least November 21. The earlier
  [API notice](https://developers.openai.com/api/docs/pricing?context-length=long)
  named November 30 without a time zone. Neither source establishes an exact
  switchover. The catalog uses current Sol prices even when rebuilding older
  rollouts, so estimates can differ from promotional bills. The 2.5x Fast
  credit weight is retained for compatibility. The current Fast table omits it.
- The [Business and Enterprise/Edu rate card](https://help.openai.com/en/articles/11481834-chatgpt-rate-card-business-enterpriseedu-credit-based-pricing)
  distinguishes GPT-6 Cyber from older Daybreak Red models and explicitly
  excludes Fast and Ultrafast. The deprecated [Blue](https://developers.openai.com/api/docs/models/gpt-daybreak-blue-latest)
  and [Red](https://developers.openai.com/api/docs/models/gpt-daybreak-red-latest)
  snapshots still point to GPT-5.6 Sol and GPT-5.6 Cyber. Keep those compatibility
  mappings and the documented `gpt-5.6` alias. [Live routing](https://developers.openai.com/api/docs/guides/daybreak)
  can vary by account. Other specialized configurations without verified
  model-specific context rules remain outside this catalog.
- EST uses the general included-usage weights. It does not apply the Business
  Fast discount (Standard through December 31, 2026). Enterprise Codex usage
  with ChatGPT sign-in has no long-context surcharge. Longx remains off by default.

Bundled estimator and API catalog revisions are `11` and `8`. The complete
example uses `12` and `9`. See the [rate matrices](codex-data-capabilities.md).

### Pricing audit on November 18, 2026

The OpenAI Docs connector retrieved both pricing Markdown sources, Codex Models
and Speed, and the three API model pages on November 18, 2026. OpenAI launched
GPT-6.2 Astra and Sol on November 17 and GPT-6.1 Terra on October 26. Each has
an exact-ID Standard/Fast profile. [API changelog](https://developers.openai.com/api/docs/changelog),
[Codex launch notes](https://learn.chatgpt.com/docs/whats-new/gpt-62-astra-sol).

API tuples are input / cached input / 30-minute cache write / output in USD per
million tokens. Codex tuples are Standard input / cached input / output in
credits per million tokens.

| Exact ID | API Standard short | API Standard long | Codex Standard | Codex Fast included / purchased |
| --- | --- | --- | --- | --- |
| `gpt-6.2-astra` | 8 / 0.4 / 10 / 40 | 16 / 0.8 / 20 / 60 | 200 / 10 / 1,000 | 2x / 2x |
| `gpt-6.2-sol` | 2 / 0.1 / 2.5 / 10 | 4 / 0.2 / 5 / 15 | 50 / 2.5 / 250 | 2x / 2x |
| `gpt-6.1-terra` | 1 / 0.05 / 1.25 / 5 | 2 / 0.1 / 2.5 / 7.5 | 25 / 1.25 / 125 | 2.5x / 2x |

For all three models, API Fast costs twice the corresponding Standard price.
Long rates apply to the whole request when input exceeds 272,000 tokens. This
also qualifies the three models for the optional API-based Longx estimate.
[API pricing](https://developers.openai.com/api/docs/pricing.md),
[Codex pricing](https://learn.chatgpt.com/docs/pricing.md),
[GPT-6.2 Astra](https://developers.openai.com/api/docs/models/gpt-6.2-astra),
[GPT-6.2 Sol](https://developers.openai.com/api/docs/models/gpt-6.2-sol),
[GPT-6.1 Terra](https://developers.openai.com/api/docs/models/gpt-6.1-terra).

Other bundled mappings retain their prices. GPT-5.5 credits and the earlier
GPT-5.6, GPT-5.5, and GPT-5.4 Fast multipliers are compatibility values. The
GPT-5.6 Sol API promotion is listed through November 30, 2026, and its Codex
credit promotion is listed at least through November 21, 2026.

The Ultrafast tier uses the official rows for four exact IDs. Every API
multiplier applies to the corresponding Standard short or long rate, including
cached input and 30-minute cache writes. [API Ultrafast guide](https://developers.openai.com/api/docs/guides/ultrafast-mode) · [API pricing](https://developers.openai.com/api/docs/pricing.md) · [Codex speed multipliers](https://learn.chatgpt.com/docs/pricing#speed-multipliers)

| Exact IDs | API multiplier | Codex included | Eligible purchased credits / PAYG |
| --- | --- | --- | --- |
| `gpt-6.2-astra`, `gpt-6.2-sol` | `3x` during promotion, then `6x` | `6x` | `3x` during promotion, then `6x` |
| `gpt-6-astra`, `gpt-6.1-sol` | `6x` | `8x` | `6x` |

The GPT-6.2 promotion runs through February 28, 2027, Pacific time. The first
list-price instant is midnight March 1 Pacific, `2027-03-01T08:00:00Z`. API
equivalence selects rates from the recorded usage timestamp. A cumulative
sample may include requests with different times, so its timestamp is the
available basis for the estimate. The credit estimate uses the included rates.
When a model has no Ultrafast row, API equivalence marks the sample unpriced
and EST uses its partial rate fallback. The catalog uses 30-minute cache-write
rates because rollout usage records cache-write token count without retention.
Image pricing needs modality evidence. Specialized trusted-access models are
outside this update.

Bundled revisions are estimator `10` and API catalog `7`. The complete
example uses `11` and `8`. The full API and Codex matrices are in the
[data-capabilities reference](codex-data-capabilities.md).

## Rules to preserve

- **Separate API prices from Codex credits.** API prices, included subscription
  usage, and purchased credits or PAYG use different definitions. Establish the
  applicable model, plan, and tier from the official price tables. Keep the
  estimator's included-subscription credit basis explicit.
- **Keep promotional cutoffs explicit.** Confirm the effective time zone and
  first instant of the list price. The API Ultrafast promotion's
  `endsAt` is an exclusive UTC-normalized RFC 3339 timestamp. Use the usage
  sample's timestamp so replaying retained rollout data preserves its rate.
- **Verify IDs, aliases, and legacy support.** Model lookup is trim-normalized,
  case-insensitive exact matching. Add an alias only with evidence; preserve
  historical IDs and existing Daybreak mappings unless evidence warrants a
  change. A new Luna release does not establish a new `codex-auto-review` proxy
  or unknown-model credit fallback.
- **Keep API long-context semantics explicit.** Distinguish published long rates,
  a confirmed flat price, and unavailable long pricing. A `-` or missing long row
  must not be fabricated from another model or a generic multiplier. Check
  model-page notes against the price table and record conflicts. Apply published
  long pricing only at the verified per-request input boundary; ambiguous
  request boundaries retain ranges or partial coverage.
- **Keep Longx an optional assumption.** The credit `longContextPricing` flag
  enables the existing optional API-long-context proxy. It does not declare an
  official Codex subscription surcharge. Verify eligibility before enabling it
  for a new model; retain the default-off projection and independent API costs.
- **Keep exact arithmetic and coverage.** Credit rates use integer eighth-credit
  units; API rates use integer micro-USD per million tokens. Check new decimals
  are exactly representable rather than rounding or introducing floats. Cache
  write and reasoning are token subsets, so preserve the component formulas.
  Unknown models retain explicit credit fallback/partial flags and stay unpriced
  for API coverage.
- **Version derived meanings.** Increase estimator revision when credit mappings
  or rules change and API catalog revision when API mappings or prices change.
  Update the verified date and sources. Do not bump schema/history versions for a
  routine rate change. Remote nodes must agree on both revisions and the
  normalized catalog fingerprint; incompatible derived history stays explicit.

## Files to update

| File | Responsibility |
| --- | --- |
| [`src/model_catalog.rs`](../src/model_catalog.rs) | `bundled_catalog()`, verified IDs/aliases, credit/API rates, tier/context support, bundled revision constants and metadata, and catalog tests. |
| [`docs/model-catalog.example.json`](model-catalog.example.json) | Same mapping, rate, fallback, threshold, and metadata semantics as the bundled catalog; both revisions strictly above the bundled values. |
| [`src/attribution.rs`](../src/attribution.rs) | Credit tier matrix, exact decimals, Longx eligibility and request-boundary regressions. |
| [`src/api_cost.rs`](../src/api_cost.rs) | API tier, context and cache-write matrix, promotional cutoffs, unknown pricing, and boundary regressions. |
| [`tests/model_catalog_config.rs`](../tests/model_catalog_config.rs) | Fresh-process configuration behavior and bundled metadata expectations. |
| Both README files; [`codex-data-capabilities.md`](codex-data-capabilities.md), [`requirements.md`](requirements.md), [`implementation-plan.md`](implementation-plan.md), [`existing-tools.md`](existing-tools.md) | Current model list, prices, sources, dates, revisions, and changed assumptions. |

History and API owners already reference the bundled revision constants. Parser
or TUI production changes are needed only if observed log format or behavior
changes. The test `documented_complete_catalog_matches_bundled_catalog_semantics`
requires the example and bundled data to remain coherent.

## Focused verification and runtime effects

Read `.agent/environment.local.md`, if present, and [`testing.md`](testing.md)
before tests. For a code mapping change, these existing tests cover the affected
areas; run from the repository root on the native host:

```sh
cargo test --locked --lib model_catalog::tests::
cargo test --locked --lib attribution::tests::
cargo test --locked --lib api_cost::tests::
cargo test --locked --test model_catalog_config
```

These are focused checks, not a full platform pass. Add regressions for new
behavior, use the documented runners where platform behavior changes, and follow
the existing checkpoint policy. Documentation-only edits need link and
instruction checks, with no Rust rebuild.

Normal mapping maintenance does not deploy code or update installed binaries.
When a release or installation update is requested, use the existing release
and application-update workflow after the relevant verification gates.

An external `model-catalog.json` is a complete override loaded at startup. After
a reviewed runtime edit, restart recorder/TUI and use matching revisions and
fingerprints on every synchronized host. Both external revisions must exceed
those in the installed binary; a later bundled revision increase can invalidate
an older override, so review its migration during an application upgrade.
When upgrading an override to the Ultrafast-aware runtime, advance both of
its previous revisions so older derived estimates are kept separate.
Existing aggregated history cannot always be repriced without retained rollout
evidence. See [catalog overrides](../README.md#model-catalog-overrides) and
[application updates](remote-updates.md) for deployment and recovery details.
