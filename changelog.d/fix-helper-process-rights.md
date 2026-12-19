### Security

- **giong-tls**: a program that gets rights from its file (a set-user-ID or set-group-ID
  bit, file capabilities) and links giong-tls no longer serves as a key process for
  whoever starts it. The function that makes a program a key process
  (`Certificates::from_pem_isolated`) runs before `main` in every such program; a local
  user could start one with `GIONG_TLS_KEY_PROCESS` set and a socket as its standard
  input, and have it read, and sign with, a key file that only the program's added
  rights can read. It now exits when the kernel says the program was started with
  rights of its own (`AT_SECURE`), and when the socket was made by a process of another
  user or group. Programs without such a bit or capabilities were not affected. A server
  that got its rights by `setcap` and used a key process now fails with `GIONG-E2030`:
  give it its rights from the service manager instead (systemd's
  `AmbientCapabilities=`, a socket passed in). Found in review.
