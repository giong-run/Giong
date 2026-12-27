### Fixed

- **giong**: `Scope::run` no longer borrows the body that it polls as a whole to see whether it has
  finished. A body that holds a borrow of its own variables across an `.await` was borrowed
  twice, which Miri reported as undefined behaviour in the tests of a program that uses a scope.
