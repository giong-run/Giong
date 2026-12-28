### Fixed

- **giong-quic**, **giong-http**: a request in early data goes out with the datagram that opens its
  connection also when another task opened that one, as giong-http's client has it done since 1.6.41
  (`http3_prior_knowledge` with `ClientConfig::early_data`). It took a datagram of its own behind it,
  though there is room. The first response over a resumed connection is there up to 7% sooner.
