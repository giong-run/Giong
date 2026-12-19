### Added

- **giong-gateway**: `giong-gateway epp --pool-name <name>`, an endpoint picker of the
  Gateway API Inference Extension for Kubernetes (Endpoint Picker Protocol 1.0.0,
  `InferencePool` of `inference.networking.k8s.io/v1`). A gateway built on Envoy (Envoy
  Gateway, Istio, kgateway, GKE) asks it over Envoy's external processing protocol which
  pod of the pool serves a request; it answers with the gateway's own routing over the
  pool's ready pods: the pod that holds the conversation's prompt cache, else the pod the
  prompt's start hashes to, never one with more than 1.25 times its share, and up to
  three endpoints for the proxy's retries. It follows the pool and its pods through the
  Kubernetes API (`get` and `watch` on `inferencepools`, `list` and `watch` on `pods`),
  keeps the pods it read last while the API cannot be used, serves the proxies over TLS
  with a certificate it signs itself (or `--cert-path`), answers gRPC health checks
  (`liveness`, `readiness`), and takes the flags of the extension's own picker. Several
  pickers of one pool put a prompt on the same pod. New codes: `GIONG-E4420` (the pool
  cannot be read), `GIONG-E4421` (the Kubernetes API cannot be used), `GIONG-E4422` (the
  proxy sent what the protocol does not allow). Checked behind Envoy 1.36.2
  (`scripts/epp-envoy.sh`) and against the API server of Kubernetes 1.38
  (`scripts/epp-kube.sh`); not yet in a cluster behind one of those gateways.
- **giong-http**: `Server::max_stream_resets(per_second)` sets how many streams a second
  one HTTP/2 connection may cancel before their answer is complete (and twice that at
  once) before the connection is closed as a rapid reset attack (`GIONG-E1116`). The
  default is unchanged: `max_concurrent_streams` a second, at least 50. It is for a
  listener whose clients are proxies of your own that end streams by cancelling them:
  Envoy ends every stream to an external processor (`ext_proc`) with `RST_STREAM`,
  however the request went, so at the default a gRPC service called that way lost its
  connection every 200 requests, and the requests in flight on it. `giong-gateway epp`
  sets it for its own port.

### Fixed

- **giong-gateway**: a `Gateway` with an exclusive group (`Launch::exclusive_group`) is
  freed when it is dropped. The launchers of a group held each other, so the gateway's
  launchers, with their commands and logs, stayed allocated for the life of the process:
  a few kilobytes for each gateway built, which a process that builds one and serves
  until it exits never noticed, and which kept the nightly AddressSanitizer run red
  ([#1038](https://github.com/giong-run/Giong/issues/1038)).
