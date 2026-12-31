### Changed

- **giong** (`unstable-grants`): work comes under a capability grant with `Grant::scope`, which takes a
  function: `grant.scope(|| work()).await`. It calls the function at once and polls its future under
  the grant. `Scope::grant` is gone: it took a future, so that a task started where the future is
  made (`giong::spawn(..)` in the place of `work`) ran outside the grant, and nothing said so. For
  tasks that are to end with the work, run a `task::Scope` inside: `grant.scope(|| scope.run(..))`.
  A future that is awaited under other grants than those it was made under has to be allowed an
  effect by all of them.
- **giong** (`unstable-grants`): `grant::current` is gone. It gave one grant where several can be in
  force, and work that was run under that one was without the others. Keep the `Grant` you built for
  its counts and rules.
