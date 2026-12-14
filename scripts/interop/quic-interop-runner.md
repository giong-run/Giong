# The QUIC interop runner, kept here

`scripts/interop/quic-interop-runner/` is a copy of the QUIC interop runner
(github.com/quic-interop/quic-interop-runner, Apache License 2.0, see its `LICENSE.md`),
which `giong-quic/interop/run.sh` and the `QUIC interop` workflow run. Its checks decide
what passes, so it stays at one commit until someone moves it on purpose.

- Upstream commit: `6eefc1cd8ee7bf00a31ea902ffbfd420a6b83c2a` (2026-11-27, "install
  tshark from Ubuntu instead of the Wireshark nightly PPA (#534)"), tree
  `717b2cb59c75ea353a35a7dc13da42b090f5bea6`. The workflow had pinned the same commit
  since PR #756, so the results in `giong-quic/interop/RESULTS.md` were measured with
  these files.
- Left out: `.github/`, `.travis.yml`, `web/` (the upstream project's own CI and its
  results website) and `webtransport.md`. Every other file is byte for byte the upstream
  one; nothing is changed.
- The runner's Python packages, which its `requirements.txt` leaves unpinned, are pinned by
  hash in `scripts/interop/runner-requirements.txt`, at the versions the last runs against
  the upstream checkout installed.

Why a copy: on 2026-12-14 the upstream repository answered 404 to `git fetch`, to the
REST API (by name and by id) and on its web page, although `orgs/quic-interop/repos` still
listed it as public and not archived (#931). The workflow could not start. Its peers' images
(`martenseemann/quic-network-simulator` and the implementations' own) still come from
Docker Hub, as before.

## Moving to another upstream commit

Fetch the commit from the upstream repository, or from any fork that has it (a commit is
named by its hash, so any copy of it is the same files), check its tree, and replace the
directory without the paths left out above:

```sh
c=<commit>
git init -q /tmp/qir && cd /tmp/qir
git fetch -q --depth 1 https://github.com/quic-interop/quic-interop-runner "$c"
git rev-parse "FETCH_HEAD^{tree}"        # note it here
git checkout -q FETCH_HEAD
cd - && rm -rf scripts/interop/quic-interop-runner && mkdir scripts/interop/quic-interop-runner
git -C /tmp/qir archive HEAD -- . ':!.github' ':!.travis.yml' ':!web' ':!webtransport.md' \
    | tar -x -C scripts/interop/quic-interop-runner
```

Then update the commit, tree and date above and in `giong-quic/interop/RESULTS.md`, check
`requirements.txt` against `runner-requirements.txt`, and run the `QUIC interop` workflow
on the branch: a new runner can change what passes.
