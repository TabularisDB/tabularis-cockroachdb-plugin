# Contributing to the CockroachDB plugin

## Pick an issue

Start with the [featured starter issues](./README.md#start-here-contributing).
If you plan to work on one, comment on the issue so others know. If you get
stuck, ask there and include the command you ran and what happened. Draft PRs
are welcome, even if you haven't finished the fix.

## Build and test

Fork the repository on GitHub, clone your fork, and create a branch for your
change. Documentation-only changes don't require Rust, Docker, or Tabularis.

For Rust changes, install [Rust with rustup](https://rustup.rs/), then run these
commands from the repository root. The first build may take a while.

```bash
cargo build
cargo test --bin cockroachdb-plugin create_index
```

The second command runs plugin unit tests matching `create_index`. Replace
that filter with the name of the test you're working on. Before opening a PR,
run:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

### Live database tests

Without `COCKROACH_HOST`, tests that need CockroachDB skip themselves, but
Cargo reports them as passed. If your change depends on database behavior,
start a [local CockroachDB node](./README.md#local-cockroachdb-node). **Only use
a disposable node:** live tests drop fixed-name objects. Against the local node,
run:

```bash
COCKROACH_HOST=127.0.0.1 REQUIRE_LIVE_DB=1 cargo test
```

`REQUIRE_LIVE_DB=1` makes a missing host setting fail instead of skipping.
See the [testing guide](./docs/architecture/09-testing.md) for more options.

## Open a pull request

Keep the PR focused on one issue. Use a
[Conventional Commits title](./README.md#contributing-pr-titles--versioning),
link the issue, and describe what changed and how you verified it. Say whether
the live database tests ran or were skipped. If you're opening a draft, tell us
what you'd like help with.
