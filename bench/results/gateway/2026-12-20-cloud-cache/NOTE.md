# Read this before the table

This folder is the first run, from commit 4fee397f, whose prompts were random words.

- **The Anthropic rows are not a measurement.** Claude refused 112 of these 120
  prompts, among them every one of `shared` and `conversation`: status `200`,
  `stop_reason` `refusal`, no output (`output=0` on the raw line; the 8 answered are in
  `once`). A refused request reports a cache write that no later request reads, which is
  where the 1.23x of the `hints` arm comes from. The script of that commit did not
  record the stop reason and counted the refusals as answers. The run was repeated with
  prose prompts from commit 961f061b: `../2026-12-20-cloud-cache-anthropic/`.
- **The `gpt-5.5` rows stand**, and show no gain from the hints. The two `0.97x` rows
  are not a saving: each has one answer fewer than its plain arm (19 of 20, 29 of 30).
  The two missing requests got `400` "Could not finish the message because max_tokens
  or model output limit was reached", both in the `hints` arm (`shared` n=7,
  `shared_fast` n=26); two of 160 is too few to tie to the arm.
- A model from GPT-5.6 on is in `../2026-12-20-cloud-cache-new-model/`.
