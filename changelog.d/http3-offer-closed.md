### Fixed

- **giong-http** (`http3`): a request that goes over HTTP/3 because the server offers it
  (`ClientBuilder::http3`) goes over TCP when its connection closes under it, or the server rejects
  it, and no new one can be opened. It failed with `GIONG-E1102` or `GIONG-E1103`, although the
  server answered over TCP: a server that stopped its HTTP/3 failed the requests that were on the
  way.
