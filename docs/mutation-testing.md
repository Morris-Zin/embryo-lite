# A small local mutation test

A green unit test should fail if the implementation deliberately makes a relevant arithmetic error. [cargo-mutants](https://mutants.rs/) can try such changes to show where a test is effective or where it misses a defect.

The optional smoke check selects exactly one deliberate change in `src/money.rs`: replace division with remainder in `share`. It runs only the existing `money_is_handed_out_in_kyat_and_the_last_piece_gets_the_rest` library test, first unmodified, then mutated. There is no database, network or change to the normal CI/release profile. This is not a measure of overall accounting or test coverage.

## Run on a disposable worktree

Install the project's pinned Rust toolchain and the checksum-verified [cargo-mutants 27.1.0 release](https://github.com/sourcefrog/cargo-mutants/releases/tag/v27.1.0) from the official project. From the checkout containing this check:

```bash
git worktree add --detach ../embryo-mutation-check HEAD
cd ../embryo-mutation-check
cargo fetch --locked
bash tools/check-money-mutation.sh --disposable-checkout
```

The script keeps the target directory per worktree, refuses to run if Git cannot confirm a clean detached checkout, rejects a temporary evidence root inside it (including symlinks), removes database URLs from its subprocess environment, performs an offline locked library-only build, and stores the reports in a temporary directory printed at startup. It uses the tool's in-place mode to reuse an existing build. **Do not run it in a working checkout.** An interrupted run may leave the deliberate mutation applied; never commit or push the disposable worktree. Inspect the printed evidence and `git status` after any interruption.

On Linux, at base `864b9b8d6b53a41d8a1636363c67deab94aae17c`, Rust 1.97.0 and cargo-mutants 27.1.0, the first uncached library-test build took 3m51s. A warm pilot passed the original test, then caught the single selected mutation in 18s. A fresh worktree may take minutes for the initial compile. The single-file preview identified 89 possible mutations, which are **not** run by this smoke check. Running the entire set is a separate, deliberately chosen verification task.

Keep `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked` and the existing PostgreSQL/CI checks unchanged. This smoke check is an extra local diagnostic, not an authoritative test gate.

The guard logic can be checked without Cargo by running `python3 tools/test-money-mutation-guards.py`. These tests use fictional Git/Cargo command doubles, not Rust builds or real mutation results.
