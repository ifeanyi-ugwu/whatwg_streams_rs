# Releasing

`whatwg_streams` is the one crate in the workspace that is published. A release is a version on crates.io, the tag
`v<version>` on the commit it was published from, and a GitHub release with that version's changelog entry.

## The changelog

[`CHANGELOG.md`](../CHANGELOG.md) is written by hand. A pull request that changes something a user can notice adds a
line under `[Unreleased]`, and marks it **Breaking** if code or behaviour that a user relies on changes. A fix to code
that no release contains gets no line.

The entries are not generated from commit messages. A commit message describes one change to the repository, so a
generated entry lists fixes to unreleased code and misses a breaking change whose commit has no `!`.

A migration guide exists when a line or two per break is not enough to change code by. It is
`docs/migrating-from-<the version being left>.md`. Once the release is out the guide is
not renamed or deleted, because the README published on crates.io links to it.

## When to release, and the number

Release when `[Unreleased]` holds something a user needs. A hang, lost data or a broken build is released as soon as
its fix is merged. Breaking changes are collected into one release, so users migrate once. A change to a lockfile alone
needs no release, because a dependent resolves its own versions.

- The next release is the next alpha. Moving to `0.1.0` is a decision of its own, made by the maintainer. There are
  no beta or release candidate versions.
- A requirement of `"0.1.0-alpha.12"` accepts later alphas and `0.1.0`, so a breaking change in either reaches its
  users through `cargo update`. The changelog and the guide say so.
- From `0.1.0`, a breaking change is the next minor version, and a fix or an addition is a patch version.
- A version is yanked only if it loses data, is unsound or does not build. A breaking change is not a reason.

## Steps

Publishing is run by hand from `main`, not by CI, so that pushing a tag cannot publish anything. The tag comes after
publishing, so a tag always means that the version is on crates.io.

Set `OLD` to the latest release and `V` to the one being made, where `M` is `N + 1`:

```sh
OLD=0.1.0-alpha.N
V=0.1.0-alpha.M
```

1. Update `main`, check that the last `CI` run and the last `Gallery` run on it passed, and create a branch. A merge
   that changes only docs has neither, one that changes only the wasm demos has no `CI` run, and one that leaves the
   demos and the crate alone has no `Gallery` run.
2. Read `git log --first-parent v$OLD..` for changes that have no changelog line. Rename `[Unreleased]` to
   `[<version>] - <date>`, add an empty `[Unreleased]` above it, and update the links at the foot of the file. Write a
   migration guide if one is needed.
3. Set the version in `crates/whatwg_streams/Cargo.toml`, in the two install snippets of its `README.md` and in the
   two of `src/lib.rs`. Update both lockfiles, then look for what was missed:

   ```sh
   cargo check --workspace && (cd demos/wasm && cargo check --workspace)
   git grep -nF "$OLD"
   ```

   The changelog, the guides, the ADRs, the links to a guide and this page can still name the old version.
4. Commit, then run `cargo publish -p whatwg_streams --locked --dry-run`.
5. Open the pull request as `chore: bump version to <version>`, and merge it with a merge commit once CI passes.
6. Publish from the merge commit. The two hashes must match and the status must show no changes to tracked files.
   This step cannot be undone.

   ```sh
   git switch main && git pull --ff-only
   git status --short && git rev-parse HEAD origin/main
   cargo publish -p whatwg_streams --locked
   ```

7. Read the published commit back from the package:

   ```sh
   SHA=$(curl -sL "https://static.crates.io/crates/whatwg_streams/whatwg_streams-$V.crate" \
     | tar xzOf - "whatwg_streams-$V/.cargo_vcs_info.json" | jq -r .git.sha1); echo "$SHA"
   ```

8. Tag that commit:

   ```sh
   git tag -a "v$V" "$SHA" -m "whatwg_streams $V" && git push origin "v$V"
   ```

9. Create the GitHub release. GitHub breaks a line wherever the notes do, so `perl` joins the wrapped lines. Leave
   out `--prerelease` from `0.1.0` on.

   ```sh
   awk -v v="$V" 'index($0,"## [" v "]")==1{on=1;next} /^## /||/^\[[^]]+\]: /{on=0} on' CHANGELOG.md \
     | perl -0pe 's/(?<=\S)\n(?!\n|#|- ) *(?=\S)/ /g' \
     | gh release create "v$V" --verify-tag --prerelease --title "$V" --notes-file -
   ```

10. Check that docs.rs built the version.

## When a step fails

| Failure | What to do |
|---|---|
| Anything in steps 1 to 5 | Nothing is public. Fix it on the branch. |
| `main` moved before step 6 | Check that the new commits belong in this release and passed CI. Otherwise publish from the merge commit in a clean checkout. |
| Publishing fails before the upload | Fix the cause and run it again. A change to files goes through a pull request. |
| Publishing times out waiting for the index | The upload is unaffected. Look on crates.io before trying again. |
| A published version is wrong | It cannot be replaced. Fix it and release the next number. |
| Step 7 prints nothing | Wait and run it again. Do not tag a guessed commit. |
| The tag is on the wrong commit | Delete it and create it again, before the GitHub release exists. |
| The tag was forgotten | Steps 7 and 8 work at any later time. |
| The GitHub release fails or has the wrong text | Run it again, or use `gh release edit`. |
| docs.rs fails | The crate still works. Fix it in the next release. |

## The crates.io token

Cargo writes a token to `~/.cargo/credentials.toml` as plain text by default. On macOS it can keep it in the keychain
instead, with this in `~/.cargo/config.toml`:

```toml
[registry]
global-credential-providers = ["cargo:token", "cargo:macos-keychain"]
```

Then run `cargo login` and delete the token from `credentials.toml`. Cargo asks the providers from the last to the
first. A token limited to publishing updates of `whatwg_streams`, with an expiry date, does the least harm if it
leaks. No token is stored in GitHub.
