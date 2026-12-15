# The Binding Layer

zingolib supports React Native mobile development. This file is the guide
to building and publishing the Binding Layer. The glossary's
[Consumers section](../crates/zingolib/CONTEXT.md#consumers) defines the Binding
Layer, the Prebuilt Bundle, the Bundle Pin, the Published Commit and the
Publication Record.

## Build

The builder is `build-binding-layer` in `tools/workbench`, run from the
zingolib root. Android builds run in the tool image that
`bindings/android/docker/Dockerfile` describes, so a local build needs a
container engine; CI runs the same image. iOS builds need macOS and Xcode.
Every library builds under the `mobile` cargo profile.

```sh
# Android: builds the tool image, runs the plan in a container, writes every
# ABI's libraries under jniLibs and the Kotlin Binding Sets under kotlin.
cargo run --manifest-path tools/workbench/Cargo.toml --bin build-binding-layer -- \
  android --out bindings/android/build/binding-layer
# Kotlin Binding Sets alone, from host builds, with no container.
cargo run --manifest-path tools/workbench/Cargo.toml --bin build-binding-layer -- \
  kotlin --out <directory>
# iOS: one build per target (aarch64-apple-ios, aarch64-apple-ios-sim,
# x86_64-apple-ios), then one assembly into the directory Package.swift reads.
cargo run --manifest-path tools/workbench/Cargo.toml --bin build-binding-layer -- \
  ios --target aarch64-apple-ios
cargo run --manifest-path tools/workbench/Cargo.toml --bin build-binding-layer -- \
  ios --assemble
```

`ffi/lib/src/exported_surface.snapshot.txt` is a snapshot of the
exported surface. The test `the_library_exports_the_committed_surface` in
`ffi/lib/tests/exported_surface.rs` diffs the sources against it on
every pull request and prints the lines to add or remove. A change to an
exported function, record or error updates the snapshot in the same pull
request.

## Publish and consume

A publication is one dispatch of the workflow "Publish the Binding Layer" by
a developer with write access. It builds both bundles, pushes them to
`ghcr.io` tagged by the Published Commit, appends the entry to the
Publication Record, regenerates the changelog, pushes both files on
`record/<commit>`, and opens the pull request that merges them. Nothing
waits on that merge; the registry holds the bundles once the push ends.

```sh
# The head of dev, or one older commit of dev.
gh workflow run publish-bindings.yaml --ref dev
gh workflow run publish-bindings.yaml --ref dev --field commit=<sha>
```

A provisional publication publishes the head of a branch that is not in
`dev`. The run pushes both bundles, tagged by the commit, and writes no
entry of the Publication Record, since the record names commits of `dev`
alone. The plan refuses it for a commit of `dev`, and for a commit other
than the head the run was dispatched at.

```sh
gh workflow run publish-bindings.yaml --ref <branch> --field provisional=true
```

An older commit is tagged `publish/<commit>` and built by a relayed run. The
plan refuses a commit none of whose ancestors is in the record, and it
refuses a publication while another record's pull request is pending. A
release candidate on a release line is accepted once the line has merged
into `dev`, since the candidate it fixes is among its ancestors, and its
changelog section follows that candidate. The first commit of `dev`
published after the merge follows both the candidate and the last entry of
`dev`, and its section carries the lines neither had. A commit the record
names, or whose own record is pending, ends the run after the plan.
The record's push and pull request use the GitHub App
`zingolib-binding-layer-publisher`, the App that the secrets
`BINDING_PUBLISH_APP_ID` and `BINDING_PUBLISH_APP_PRIVATE_KEY` name. A
consumer pins and fetches with the package in [`pin/README.md`](pin/README.md):

```sh
yarn --silent pin <commit> --platform android --platform ios
yarn --silent fetch:binding-layer --platform <platform>
```
