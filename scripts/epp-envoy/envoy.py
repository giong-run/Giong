#!/usr/bin/env python3
"""Envoy's configuration for epp-envoy.sh, as JSON on standard output.

    envoy.py PORT POD_PORT TLS PICKER_PORT[,PICKER_PORT] POD_IP[,POD_IP...]

What a gateway of the Gateway API Inference Extension sets up for an
InferencePool, by hand: an `ext_proc` filter that asks the endpoint picker
(headers, then bodies and trailers in `FULL_DUPLEX_STREAMED` mode, as the
protocol requires) and a cluster of the pool's pods whose load balancing
policy (`override_host`) sends a request to the endpoint the picker named
in `x-gateway-destination-endpoint`, in the header or in the `envoy.lb`
metadata. With TLS 1 the proxy reaches the picker over TLS and does not
check its certificate, as those gateways do.

Listeners, from PORT up: PORT for the whole pool; PORT+1 to PORT+3 first
set the `envoy.lb.subset_hint` metadata a gateway sets when a route allows
only some endpoints: the third pod as a list, the third and first pod as
one comma-separated string, and an endpoint that is no pod of the pool.
PORT+4 asks no picker: the pool's pods in turn, what bench/gateway-epp.sh
measures a picker against. The admin interface is on PORT+9.
"""

import json
import sys

PORT, POD_PORT = int(sys.argv[1]), int(sys.argv[2])
TLS = sys.argv[3] == "1"
PICKERS = [int(port) for port in sys.argv[4].split(",")]
PODS = sys.argv[5].split(",")
TYPE = "type.googleapis.com/envoy."


def address(ip, port):
    return {"socket_address": {"address": ip, "port_value": port}}


def endpoints(name, hosts):
    hosts = [{"endpoint": {"address": address(ip, port)}} for ip, port in hosts]
    return {"cluster_name": name, "endpoints": [{"lb_endpoints": hosts}]}


def listener(port, subset=None, asks=True):
    filters = []
    if subset is not None:
        filters.append({
            "name": "envoy.filters.http.set_metadata",
            "typed_config": {
                "@type": TYPE + "extensions.filters.http.set_metadata.v3.Config",
                "metadata": [{
                    "metadata_namespace": "envoy.lb.subset_hint",
                    "value": {"x-gateway-destination-endpoint-subset": subset},
                }],
            },
        })
    ext_proc = {
        "name": "envoy.filters.http.ext_proc",
        "typed_config": {
            "@type": TYPE + "extensions.filters.http.ext_proc.v3.ExternalProcessor",
            "grpc_service": {"envoy_grpc": {"cluster_name": "picker"}, "timeout": "10s"},
            "failure_mode_allow": False,
            "message_timeout": "10s",
            "processing_mode": {
                "request_header_mode": "SEND",
                "response_header_mode": "SEND",
                "request_body_mode": "FULL_DUPLEX_STREAMED",
                "response_body_mode": "FULL_DUPLEX_STREAMED",
                "request_trailer_mode": "SEND",
                "response_trailer_mode": "SEND",
            },
            "metadata_options": {
                "forwarding_namespaces": {"untyped": ["envoy.lb.subset_hint", "envoy.lb"]},
                "receiving_namespaces": {"untyped": ["envoy.lb"]},
            },
        },
    }
    if asks:
        filters.append(ext_proc)
    filters.append({
        "name": "envoy.filters.http.router",
        "typed_config": {"@type": TYPE + "extensions.filters.http.router.v3.Router"},
    })
    manager = {
        "@type": TYPE + "extensions.filters.network.http_connection_manager.v3.HttpConnectionManager",
        "stat_prefix": "front",
        "route_config": {"virtual_hosts": [{
            "name": "all",
            "domains": ["*"],
            "routes": [{"match": {"prefix": "/"}, "route": {"cluster": "pool", "timeout": "60s"}}],
        }]},
        "http_filters": filters,
    }
    return {
        "name": f"front-{port}",
        "address": address("127.0.0.1", port),
        "filter_chains": [{"filters": [{
            "name": "envoy.filters.network.http_connection_manager",
            "typed_config": manager,
        }]}],
    }


picker = {
    "name": "picker",
    "type": "STATIC",
    "connect_timeout": "2s",
    "typed_extension_protocol_options": {"envoy.extensions.upstreams.http.v3.HttpProtocolOptions": {
        "@type": TYPE + "extensions.upstreams.http.v3.HttpProtocolOptions",
        "explicit_http_config": {"http2_protocol_options": {}},
    }},
    "load_assignment": endpoints("picker", [("127.0.0.1", port) for port in PICKERS]),
}
if TLS:
    # No validation context: the proxy does not check who the picker is.
    picker["transport_socket"] = {
        "name": "envoy.transport_sockets.tls",
        "typed_config": {
            "@type": TYPE + "extensions.transport_sockets.tls.v3.UpstreamTlsContext",
            "common_tls_context": {"alpn_protocols": ["h2"]},
        },
    }
round_robin = {"typed_extension_config": {
    "name": "envoy.load_balancing_policies.round_robin",
    "typed_config": {"@type": TYPE + "extensions.load_balancing_policies.round_robin.v3.RoundRobin"},
}}
pool = {
    "name": "pool",
    "type": "STATIC",
    "connect_timeout": "2s",
    "load_balancing_policy": {"policies": [{"typed_extension_config": {
        "name": "envoy.load_balancing_policies.override_host",
        "typed_config": {
            "@type": TYPE + "extensions.load_balancing_policies.override_host.v3.OverrideHost",
            "override_host_sources": [
                {"header": "x-gateway-destination-endpoint"},
                {"metadata": {"key": "envoy.lb", "path": [{"key": "x-gateway-destination-endpoint"}]}},
            ],
            "fallback_policy": {"policies": [round_robin]},
        },
    }}]},
    "load_assignment": endpoints("pool", [(ip, POD_PORT) for ip in PODS]),
}
third, first = f"{PODS[2]}:{POD_PORT}", f"{PODS[0]}:{POD_PORT}"
print(json.dumps({
    "admin": {"address": address("127.0.0.1", PORT + 9)},
    "static_resources": {
        "listeners": [
            listener(PORT),
            listener(PORT + 1, [third]),
            listener(PORT + 2, f"{third},{first}"),
            listener(PORT + 3, ["10.9.9.9:1"]),
            listener(PORT + 4, asks=False),
        ],
        "clusters": [picker, pool],
    },
}, indent=1))
