### Changed

- **giong**: the future of `Resolver::lookup_ip`, `lookup_host` and `TcpStream::connect` by name
  is about 20 times smaller (connect: 5,624 to 288 bytes, lookup: 5,328 to 136): the DNS
  queries' state is boxed, and only when a lookup goes to the network. A task that connects by
  name no longer carries 5 KB it rarely uses, and no longer copies it each time it is made;
  instructions per connect are unchanged (6,872 and 6,868, callgrind).
