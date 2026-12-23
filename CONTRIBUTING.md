# Contributing

Contributions are welcome — bug reports, fixes, features, docs.

## Licence

Velstra Cloud is **AGPL-3.0-or-later** ([`LICENSE`](LICENSE)). One file is not:
`velstra-cloud-fabric/proto/vendor/velstra.proto` is vendored from the fabric
repository under MIT OR Apache-2.0, and vendoring does not relicense it.

Your contribution is licensed under the license of the file it modifies:
AGPL-3.0-or-later, or MIT OR Apache-2.0 for the vendored protocol file. These
are the same terms you received the code under. You keep the copyright in your
contribution.

## Developer Certificate of Origin

Contributions use the [Developer Certificate of Origin](DCO) (DCO 1.1)
instead of a CLA. By signing off a commit you certify that you wrote it, or
otherwise have the right to submit it under the project's license. There is
nothing else to sign.

Sign off every commit with `git commit -s`. Git adds a trailer with the name
and email of the commit author:

    Signed-off-by: Your Name <you@example.org>

The `DCO` check on your pull request fails if a commit lacks it. To fix the
last commit, run `git commit --amend -s --no-edit`; to fix every commit on
your branch, run `git rebase --signoff origin/main`. Then push with
`git push --force-with-lease`.

## Working on it

```sh
cargo test --workspace              # 1180 tests, no root, no network
cargo clippy --workspace --all-targets
cargo +nightly fmt --all            # nightly: rustfmt.toml uses unstable options
velstra-cloud-console/tests/console/run.sh    # the browser suite, in real Chrome
```

**Run `cargo +nightly fmt` before you push.** CI checks it with a nightly
toolchain because `rustfmt.toml` sets `group_imports` and `imports_granularity`,
which stable rustfmt silently ignores — so a stable `cargo fmt --check` is a gate
that passes whatever the imports look like.

### The Nix checks

```sh
nix build .#checks.x86_64-linux.single-node -L    # one box that is a whole cell
nix flake show                                    # all twelve
```

Four need only a CPU (`deb`, `setup`, `console`, `dev-smoke`) and run on every
pull request. Eight boot a real machine and run nightly. Every one of them must
be named by a lane in `.github/workflows/ci.yml` — a guard enforces that,
because a lane that lists eight names and runs eight names is green.

Working on cloud and sentinel at once:

```sh
nix build .#checks.x86_64-linux.guest --override-input sentinel path:../sentinel
```

### The SRv6 end-to-end case

`velstra-cloud-nodeagent/tests/fabric_datapath.rs` fails — deliberately — when
the fabric controller is not built, because that case would otherwise skip and a
skipped run looks exactly like one that proved SRv6 works. Either build it:

```sh
ci/checkout-fabric.sh    # the revision pinned in ci/fabric.rev, as ../fabric
cargo build -p velstra-controller --manifest-path ../fabric/Cargo.toml
```

or set `VELSTRA_FABRIC_OPTIONAL=1` to accept the gap on purpose.

## Branches and releases

There are no release branches: open pull requests against `main`; releases
(`vA.B.C`) are tagged on `main`. See Sentinel's [branch policy](https://github.com/Velstra/sentinel/blob/main/docs/branches.md).
Release pull requests may come from velstra[bot] ([what it does](https://github.com/Velstra/sentinel/blob/main/docs/bot.md)).
Branches under `release/` are protected and reserved for the maintainer;
name pull request branches `fix/...`, `feat/...`, `chore/...` or `prep/...`.

## What the code is like

Three things are worth knowing before reading a diff:

**Comments say why, not what.** A comment that restates the line above it is
noise; one that records the failure a line exists to prevent is the most
valuable thing in the file. Several of this codebase's rules are written down
exactly once, in a comment, next to the code that keeps them.

**No answer is not an answer.** A list that failed is not an empty list, an
object that cannot be read is not one that is gone, and a hypervisor that does
not reply has not stopped. Taking something away needs a positive statement that
it is not needed. The rule for unreadable objects is written down in
`velstra-cloud-model/src/unread.rs`: one counts as present for whatever would
take away or give out what it may hold, and it blocks only what depends on it.
A reconciler that decides from a whole collection therefore reads it with
`list_accounted`, not with `list`.

**Every claim is executed.** The recurring bug in this project is a feature that
is modelled, unit-tested, and run by nobody — backups that were never written,
a data plane whose agent nothing started, a pool whose unreachable backend was
reported nowhere. A test that proves the shape of a command is worth less than
one that runs it, and a green check that could not have failed is worth nothing.
