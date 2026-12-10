# FilmCraft fork CI

Use a pull request targeting `xc/base` or the `xc/` branch it stacks on. Read
`ci / required` for the aggregate Linux result. Platform and packaging checks
have their own jobs.

The shared gate selects changed workspace members, declared readers and reverse
dependencies. A library or build-setup change runs four nextest shards. The
`full-ci` label, integration cars and pushes to `xc/base` run the whole Linux
suite. Pushes to other `xc/` branches run the full suite until a fork PR
covers the branch. Once a PR is open, its affected gate checks the merge
commit. Nextest logs retry-only passes as `FLAKY`. A labelled `sonar` pull
request runs separate coverage when the fork has SonarCloud credentials.

After the CI port lands on `xc/base`, seed or refresh its workspace cache:

```bash
gh workflow run ci.yml --repo arnav-hiwarkar/filmcraft --ref xc/base
```

Add `-f cold=true` to verify a clean build. Only a dispatch on `xc/base` saves
its workspace cache, since the fork keeps `main` as the default branch. A PR
targeting `xc/base` can restore that cache.
