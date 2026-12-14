Fixes: 

Part of: 

## The one semantic change

<!-- One sentence. If it needs "and" to join two behaviours, split the pull request. -->

## Follow-ups

<!-- The issues filed for work this pull request found and left out, one per line. -->

## Renames

<!-- One `old -> new` line for each mechanical rename. -->

## Merge method

<!-- A note for the person who merges. Leave it as it is. -->

Merge this pull request with a merge commit. A ruleset on `dev` disables
squash and rebase. Each of those gives the commits new hashes, and then `dev`
does not contain the commit that a release tag names
(`docs/sop/SOP001-release.md`, step 6).
