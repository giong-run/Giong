### Security

- **giong-quic** (`unstable-grants` of giong): the bytes given to `SendStream::write_chunk`, which
  the endpoint keeps until the peer has them, are dropped under the grant of the work that wrote
  them. The owner of such a `Bytes` ran its destructor in the endpoint's driver, with the rights
  of whoever made the endpoint; one that panicked there also ended the endpoint for everybody.
  And the code in a `ClientConfig` or a `ServerConfig` (with `unstable-rustls`: a certificate
  verifier or resolver, a session store, a crypto provider), which the driver calls for the
  handshake and for every packet, runs under the grants that the configuration was made under.
- **giong-quic** (`unstable-grants` of giong): `Endpoint::connect` and `connect_early` need the
  grant of the work that calls them for the address. With an endpoint made outside its grant, work
  could connect to any. Where the grants that the endpoint itself was made under have no rule for
  the address, they fail at once with that refusal; they waited for the idle timeout, 30 seconds.
- **giong-tls** (`unstable-grants`): the launch helper of a sealed giong-gateway refuses, as
  `giong::process::Command` does, an engine whose environment sets a variable to a new value, which
  can make a granted program run another. It needs the grant to listen on an engine's address too,
  which it takes for a moment to see that nobody else has it.

- **giong-mcp** (`unstable-grants`): a server started by work under a grant answers under that grant.
  It showed the grants, the rules and the refusals of all other work, and could turn on profiling for
  the whole service. Its tools `profile` and `slow_requests` answer with an error that says so.

### Fixed

- **giong-gateway** (`unstable-grants` of giong): a request that a capability grant keeps from an
  engine no longer counts as a failure of the engine: every caller of the model got `GIONG-E4402` for a
  second, and up to 30 as it went on. A request goes to the engines that it may ask, waits for them
  as if there were no others, and is refused where it may ask none. An engine that the gateway starts
  itself is started, watched and asked for its health under the grants that the gateway was made
  under, and is not started for a request that may not ask it. `giong::grant::is_refusal` finds the
  refusal in an `Error`, and a run of `Jobs` stops at one instead of giving jobs up; it puts none in
  a batch of a provider that it may not ask. The gateway's own clients are told that there was a
  refusal, and not what the grant allows.
- **giong-gateway**: a request whose engine failed goes to another one that is open again also where
  others wait in the queue, once these have theirs. It got the failure.
- **giong-http** (`client`, `unstable-grants` of giong): where a grant leaves a request only some of the
  addresses of a server that speaks HTTP/2, a connection being opened to those no longer holds up
  requests that may go to the others too, and ends with the last request that waits for it.
- **giong-web** (`unstable-grants` of giong): the exporter of `middleware::Otlp` sends under the grants
  that the middleware was made under. It sent under those of the first request on each worker, and
  every span of that worker was lost where these had no rule for the collector.
- **giong-quic** (`unstable-grants` of giong): `Endpoint::server` on port 0 needs the rule to listen,
  as a `TcpListener` does and as it did on every other port. Without one the server was made and
  answered nobody, and a grant in audit mode did not say that the rule was missing.
- **giong-postgres** (`unstable-grants`): with fallback hosts or a `target_session_attrs`, an error
  where a grant refused every host is a refusal: `is_refusal` finds it, `is_transient()` is `false`
  and a pool does not keep it for others.
- **giong-redis** (`sentinel`, `unstable-grants`): a primary that the grant refuses is that error, at
  once, where the sentinels name no other and all of them were heard. It was asked for again until the
  connect timeout, and the error then was that time was up. And one that is not to have the
  `password_secret` no longer ends the search while another sentinel names the right one.
- **giong-redis** (`sentinel`): the error of a search that ran out of time names a server that took
  the connection and did not answer. It said of the sentinel that named it "not asked yet".
- **giong-postgres**, **giong-mysql**, **giong-redis** (`unstable-grants`): the error of a refused
  connect has the code and the page once, and does not ask whether the server is running.
