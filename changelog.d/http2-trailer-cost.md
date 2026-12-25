### Security

- **giong-http**: over HTTP/2 and HTTP/3, request trailers that nobody keeps are read through only
  up to `Server::max_head_size`. A 16 KiB header block that names one long field of the dynamic
  table thousands of times took up to 40 ms of a worker (measured over HTTP/2 on a 4 vCPU cloud
  VM; now 0.2 ms), so one client that sent about 400 KB/s could keep a worker busy. The client
  reads responses within the same bound (`ClientBuilder::max_head_size`).
