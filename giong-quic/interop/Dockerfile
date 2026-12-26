# The QUIC interop runner's endpoint image for giong
# (github.com/quic-interop/quic-interop-runner). The binary is built
# outside, for the image's glibc (Ubuntu 24.04), by `run.sh`:
#
#   RUSTFLAGS="--cfg giong_quic_interop" \
#       cargo build --release -p giong-http --example qns \
#       --features http3,client,giong-quic/unstable-native-quic
#
# ENGINE picks the QUIC engine: `native` (giong's own) or `quinn`
# (quinn-proto).
FROM martenseemann/quic-network-simulator-endpoint:latest
ARG ENGINE=native
ENV GIONG_QUIC_ENGINE=${ENGINE}
# Docker's seccomp profile blocks io_uring: epoll, without the warning.
ENV GIONG_DRIVER=epoll
COPY qns /usr/local/bin/qns
COPY run_endpoint.sh /run_endpoint.sh
RUN chmod +x /run_endpoint.sh /usr/local/bin/qns
ENTRYPOINT ["/run_endpoint.sh"]
