### Fixed

- **giong**: with io_uring, stream readers could wait forever for a receive buffer while every
  buffer of the pool was free. Once readers that stopped reading had put more data on the heap
  than the pool holds, stream receives took their buffer from the ring of whole buffers only;
  when every free buffer had been lent to the stream ring before that, no receive could take
  one. Readers that read again then all hung, and so did any new connection's reader while the
  stopped readers held the heap. A stream receive now takes from the stream ring when the ring
  of whole buffers can have none.
