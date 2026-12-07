### Fixed

- **giong**: readers that stop reading make an io_uring worker copy at most about one buffer
  pool's size to the heap again, instead of up to three or more. Since the fix for receives
  under heap pressure, a stream receive armed while the ring of whole buffers had none took
  buffers from the packed ring, which was still refilled, so each such receive could drain a
  whole pool's worth from the socket onto the heap. Past half the pool's size on the heap, the
  packed ring now gets no more buffers and the ones that come back go to the spare buffers:
  receives of readers that stopped run dry and stay unarmed until their readers read. With 128
  such readers and an 8 MiB pool, 7.6 MiB is copied instead of 23-29 MiB.
