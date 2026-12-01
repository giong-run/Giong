### Security

- **giong** (`unstable-grants`): a `spawn_blocking` or `spawn_compute` closure started inside
  a granted scope now runs under that grant, so a task it starts through a `Handle`
  (`spawn_on`, `spawn_balanced`) inherits the grant. Before, such a task ran with no grant at
  all: `spawn_blocking(move || handle.spawn_on(0, || connect(anywhere)))` escaped a grant
  that refused the same connect made directly or through `giong::spawn`
  ([#654](https://github.com/giong-run/Giong/issues/654)).
