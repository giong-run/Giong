### Fixed

- **giong-gateway**: with `cache_hints`, a Messages request for an `Engine::Anthropic`
  backend that has an `instructions` field and no `system` goes on with that field as
  sent. Since 1.6.30, which made `instructions` the start of the prompt for routing
  (the Responses API's name for it), the gateway took it for the system prompt and from
  the second such request turned it into a text block with a `cache_control`. Found by
  the `cache_hints` fuzz target.
