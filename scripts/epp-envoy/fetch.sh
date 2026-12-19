#!/usr/bin/env bash
# What scripts/epp-envoy.sh and scripts/epp-kube.sh run `giong-gateway epp`
# against, each checked against the hash its project publishes for it:
#
#   scripts/epp-envoy/fetch.sh DIR
#
# puts into DIR, for Linux on x86-64:
#
#   envoy               Envoy 1.36.2 (github.com/envoyproxy/envoy)
#   kube-apiserver      Kubernetes 1.38.0 (dl.k8s.io)
#   kubectl             the same
#   etcd, etcdctl       etcd 3.6.12 (storage.googleapis.com/etcd)
#   inferencepools.yaml the InferencePool CRD of the Gateway API Inference
#                       Extension 1.0.0 (kubernetes-sigs)
#   inferenceobjectives.yaml
#                       its InferenceObjective CRD, which the extension's own
#                       picker will not start without (bench/gateway-epp.sh)
#
# A file already there with the right hash is kept.
set -euo pipefail
cd "$(dirname "$0")/../.."

dir="${1:?usage: scripts/epp-envoy/fetch.sh DIR}"
mkdir -p "$dir"
fetch() {
    scripts/ci-net.sh fetch "$1" "$2" "$dir/$3"
}

fetch https://github.com/envoyproxy/envoy/releases/download/v1.36.2/envoy-1.36.2-linux-x86_64 \
    afd67bcfea548525ee76a9350a0a4cfeb2ac24c7b532794ce332d840ad8cdae7 envoy
fetch https://dl.k8s.io/release/v1.38.0/bin/linux/amd64/kube-apiserver \
    de50ec2634148f2682dd83842f5c601a37cca5a4ba76553b830019d6a9a8ef68 kube-apiserver
fetch https://dl.k8s.io/release/v1.38.0/bin/linux/amd64/kubectl \
    1926169e7cc6b4db41157ea544fb523ef2bf610602d2685839e5628fea9c6cdd kubectl
fetch https://storage.googleapis.com/etcd/v3.6.12/etcd-v3.6.12-linux-amd64.tar.gz \
    d2564bb50b58e52fbaf3bde4a9561a1d04e20cdc761f795580e4d615d5d41355 etcd.tar.gz
fetch https://raw.githubusercontent.com/kubernetes-sigs/gateway-api-inference-extension/v1.0.0/config/crd/bases/inference.networking.k8s.io_inferencepools.yaml \
    b37cbcbc1cadb0211fec066051ee6f14296ad4712041c5fe9530f2a1a2b97084 inferencepools.yaml
fetch https://raw.githubusercontent.com/kubernetes-sigs/gateway-api-inference-extension/v1.0.0/config/crd/bases/inference.networking.x-k8s.io_inferenceobjectives.yaml \
    f2b5f50c7c86f48efe046ecc553e89b467d655405e3620757a238be1c8687d3d inferenceobjectives.yaml
tar -xzf "$dir/etcd.tar.gz" -C "$dir" --strip-components=1 \
    etcd-v3.6.12-linux-amd64/etcd etcd-v3.6.12-linux-amd64/etcdctl
chmod +x "$dir/envoy" "$dir/kube-apiserver" "$dir/kubectl" "$dir/etcd" "$dir/etcdctl"
