### Fixed

- **giong**: when the query for one address family fails (`SERVFAIL`, a timeout) and the
  other one has addresses, they are cached for 30 seconds at most, as when a query goes
  unanswered. They were kept for their full TTL, up to 5 minutes, hiding the other family.
