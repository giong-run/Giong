### Added

- **giong**: `Builder::recv_bundles(true)` lets a stream receive take several pool buffers in
  one completion (`IoUringFeature::RecvBundles`, io_uring on Linux 6.18 and newer with packed
  buffers). A stream that brings more than one buffer's worth at a time then costs one pass
  through the socket and one completion instead of one per buffer; `recv` still hands out one
  buffer at a time, and `recv_into` stops the bundle so that a large body still goes straight
  into its own buffer. One worker receiving 8 bulk streams moved 2.9 times as many bytes per
  second with 61% less CPU per GiB, 64 streams 2.4 times with 51% less; one stream stayed
  level, and HTTP uploads of 16 and 64 KiB came within 2% (inside the spread of the runs). The
  cost is on small messages: a TCP echo runs about 6% more instructions per round trip and an
  HTTP/1 request 3% more, so it is off by default and meant for services that receive in bulk.
  Other kernels, drivers and systems ignore it, and `GIONG_IO_URING_OFF=recv-bundles` turns it
  off again. Method and raw data: `bench/pipelines`, `bench/results/pipelines-bundles/`.
