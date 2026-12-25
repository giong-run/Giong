### Security

- **giong-http**: over HTTP/2 and HTTP/3, request trailers that nobody keeps are read through only
  up to `Server::max_head_size`. A 16 KiB header block that named one long field of the dynamic
  table thousands of times took about 80 ms of a worker, so one client sending 200 KB/s could keep
  a worker busy. The client reads responses within the same bound
  (`ClientBuilder::max_head_size`).
