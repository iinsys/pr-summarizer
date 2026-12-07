### Tag a Release
- Choose an unused version newer than the latest release and replace the example
  below with that version.
- Set `release-version` to that version and commit it before tagging. The action
  downloads the binary for that version, and the release workflow rejects tags
  that do not match.
- Create and push a tag from the commit to release:
```bash
git tag v1.2.0
git push origin v1.2.0
```
This triggers the Release workflow because the tag matches the `v*` pattern.
Check that the workflow succeeds and the release contains the
`pr-summarizer-<tag>.tar.gz` asset.