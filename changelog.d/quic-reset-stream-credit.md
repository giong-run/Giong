### Security

- **giong-quic**, **giong-http**: a peer can no longer have the server hold more unread data than
  the connection's window (`TransportConfig::windows`, 8 MiB by default). A stream it reset, and
  that the application then dropped without reading all that had come, gave the unread bytes back
  to the window twice. With enough of them only the windows of the streams it may have open were
  left as a limit: 200 MiB on a connection with the defaults. On the default engine, since 1.3.0.
  Over HTTP/3 it was enough that a handler streams request bodies (`Handler::stream_body`) and
  answers without reading one to its end; a handler that gets the whole body is not affected.

### Fixed

- **giong-quic**: a peer at its limit of open streams hears at once that it may open another when
  the application drops one that was reset, unread. It heard with the next packet it sent, and
  waited for good if it had none to send.
