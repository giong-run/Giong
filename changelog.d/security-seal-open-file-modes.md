### Security

- **giong**: after `giong::sandbox::seal` with less than `FileAccess::ReadWrite`, a process
  can no longer set the mode, owner and extended attributes of a file it has open
  (`fchmod`, `fchown`, `fsetxattr`, `fremovexattr`), as it could not by path. A sealed
  service that ran as root, or as the owner of a file it only reads, could still open that
  file to others. The self-proof tries a change of mode. A service that calls
  `File::set_permissions` or `fchown` after the seal now gets `EPERM`: call them before it,
  or give the sandbox `FileAccess::ReadWrite`. With `Sandbox::audit` the kernel's audit log
  shows such calls. An effect manifest with a directory to write in still allows them.
- **giong**: `file_setattr` (Linux 6.17), which sets a file's `chattr` flags by path, is
  refused with the other changes by path.
