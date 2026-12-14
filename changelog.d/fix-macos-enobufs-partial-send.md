### Fixed

- **giong**: on macOS, a stream write that ran out of network buffers part-way no longer
  sends part of its data twice. macOS copies a send into 64 KiB chains of buffers and can
  fail the call with `ENOBUFS` after queuing the first chains; giong took `ENOBUFS` for
  "nothing sent" and tried the whole send again, so a peer got the first chains twice
  (seen as 335,404 bytes repeated in an 8 MiB transfer on a CI runner). `TcpStream` and
  `UnixStream` writes now hand macOS 64 KiB per call, which it queues whole or not at all,
  and only such a send is tried again after `ENOBUFS`
  ([#945](https://github.com/giong-run/Giong/issues/945)).
- **giong-tls**: the records it sends without waiting (key updates, session tickets,
  `close_notify`) go to macOS 64 KiB at a time too, for the same reason
  ([#945](https://github.com/giong-run/Giong/issues/945)).
