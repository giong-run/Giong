### Added

- **giong** (`unstable-grants`): rules of a capability grant as text.
  `Grant::builder("plugin:weather").rules(&text)` reads a manifest with one rule a line
  (`connect api.weather.example:443`, `files "/srv/my docs" read-write`), several texts and rules in
  code add up, and `Grant::rules` writes the same text. A path with a space, a `#` or anything but
  visible ASCII in it is in quotes. What giong does not understand is an error with its line and
  never skipped, and so is a word more than 16 columns to the right of the one before it, which
  whoever reads the file may not see. A grant has at most 1024 rules.
- **giong** (`unstable-grants`): `GrantBuilder::connect_private`, for a name that may lead into a
  private network (`"db.internal:5432"`, `"*.svc.cluster.local:8080"`).
- **giong** (`unstable-grants`): the error `GIONG-E0059` (`Code::GrantInvalid`) for a rule that a
  grant does not take. It names the label, the line, the rule and one reason, and says what to
  write. A directory that is not there is one too. Both were `GIONG-E0004`.
- **giong** (`unstable-grants`): `Grant::secrets`, the names of a grant's secrets and where they may
  go. giong-mcp's `grants` tool has them in a field of their own.

### Changed

- **giong** (`unstable-grants`): a name granted with `connect` does not lead into a private network
  (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10`, `fc00::/7`), in no form of such
  an address (NAT64, 6to4) and not through a redirect or as a proxy of giong-http's client: whoever
  answers for the name chooses the address. Write `connect_private` for a name of your own, which the
  refusal says.
- **giong** (`unstable-grants`): a range is given to `connect` (`"10.0.0.0/8:5432"`,
  `"[fd00::/8]:443"`), and `connect_net` is gone. A range that touches loopback, link-local, multicast
  or reserved addresses does not build, so there is no `0.0.0.0/0`, and one around a cloud's metadata
  service does not give that, in the kernel's filter of a sealed process either. These are reached by a
  rule for the one address.
- **giong** (`unstable-grants`): `GrantBuilder::unix` is `connect_unix`. `listen` takes port 0 for any
  free port, and no `*`. `Grant::rules` gives one text and no list, and `Grant::parse` is gone:
  `GrantBuilder::rules` reads it. The path of `files` and `connect_unix` is absolute, without `.`,
  `..`, an empty name or a slash at its end, so that `base.join("")` does not grant all of `base`.
  A label is not empty.
- **giong** (`unstable-grants`): the refusal of an effect says the missing rule as a line of the text.
  For link-local addresses and metadata services it says none.
- **giong** (`unstable-grants`): a learning run (`GIONG_EFFECTS_LEARN`) writes that text, with
  `connect_private` for a name that led into a private network. Paths that no line could say before are
  in it, in quotes.
- **giong-cli**: `giong sandbox check` reads the new text. Files with `unix` or `connect_net` lines are
  refused with the line and what it is now: make the learned file again.
