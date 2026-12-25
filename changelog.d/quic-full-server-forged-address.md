### Security

- **giong-quic**: at a server whose 1,024 places for new connections are all taken, each
  connection counts for the address it began from, no longer for the one its last packet came
  from. Someone who held all places and could forge source addresses made them look like a
  thousand clients', and everyone else was refused, or like one victim's, whose handshake then
  gave way. It took an application that lets finished connections wait, at a limit of its own
  say.
