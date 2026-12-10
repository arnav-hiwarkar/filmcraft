# FilmCraft fork CI

Open a bundle pull request into `xc/base`, or into its parent bundle branch for a
stack. Read `ci / required` for the aggregate Linux result. Platform and
packaging checks have their own jobs.

The shared gate selects changed crates, declared file readers and reverse
dependencies. Library and build-setup changes run four nextest shards. The
`full-ci` label, integration cars, and pushes to `main` or `xc/base` run the
whole Linux suite. Only normal post-merge pushes are needed to refresh the
fork trunk's workspace cache.

Fix PRs also run `cargo xtask red-check`, which checks that a new or changed
test can fail on the PR base. See the first test leg for its verdict. A
maintainer can apply `red-check-exempt` when a regression needs a different
form of evidence. The `flaky-report` job summarizes tests that pass on a retry.
