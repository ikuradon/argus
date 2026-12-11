# Judging guide for relevance labels

Applies to every blind judgement round (keyword, semantic, hybrid). A judge labels a (query, event) pair `relevant` = 1 or 0 against the `intent` field of `eval/queries.yaml`. Never write post text, pubkeys or npubs into judgement files or reports; use event ID prefixes (8 chars).

## Standing boundary rules (from the S0a/S3/S4 rounds)

- Judge the intent, not word presence, except for the `exact` queries (q28-q31) and the half-width query q11, where the literal string must be present.
- Wordplay, a different sense of the same word, ranking/summary bots and profile JSON are 0 unless the rule below says otherwise.
- Reuse an earlier label for the same (query, event) pair, record the count, and review boundary items.

## Owner rules (D17 review of the S4 sample, 2026-12-06)

1. **Commit or notification bots about the product or service are relevant.** A commit, PR or release notification for a repository is a post about that product. Example: for q27 `GitHub`, commit notifications count as posts about GitHub (owner overrode two QA 0 labels). Same reading for posts about the named client itself (q17 `Amethyst`: a post about Amethyst itself is relevant).
2. **A proper noun that collides with a slang query is not relevant.** Example: for q07 `ぽわ`, a post about a character or person named by that proper noun is 0; only the slang use (the greeting/cry) is 1.
3. **Article-style update headlines are not the intended sense of `アップデート`** (q14). A news or blog headline using the word for a product update is 0; a user talking about updating their own app or software is 1.
4. **Reactions in the same register count as the same reaction.** Example: for q06 `それな`, a short agreeing reaction in the same register (such as `そうわね〜`) is relevant.

## Recording owner overrides

Keep the QA label in `qa_relevant`; add `owner_relevant`, `owner_source` (`owner-D17`), `owner_date` and `owner_note`; the effective label in `relevant` is the owner label wherever one exists. Do not touch other labels. Rules 1-4 apply to future rounds; they were applied retroactively only to the six items the owner reviewed.

## Owner rules (D17 review of the S3 keyword sample, 2026-12-06)

5. **Short or ambiguous posts that plausibly refer to the query topic count as relevant.** Example: for q09 `リレー`, a short post about destroying all relays is read as being about (Nostr) relays, so it is 1 even though the context is thin.
6. **Names of products associated with a place count for the place.** Example: for q18 `東京`, a post naming a souvenir product sold in Tokyo is about Tokyo and is 1, not a pun.
7. **Variants or versions of the named thing count.** Example: for q19 `ビットコイン`, a post naming a "version 2" variant of Bitcoin refers to Bitcoin, not a different service, and is 1.

These three rules were applied retroactively only to the three items the owner reviewed in the S3 sample (the S4 sample's six items are covered by rules 1-4 above). Recording follows the format in "Recording owner overrides".
