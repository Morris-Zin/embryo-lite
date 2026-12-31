#!/usr/bin/env bash
# Opt-in mutation smoke test, never a replacement for the project's gates.
set -euo pipefail

if [[ $# -ne 1 || $1 != --disposable-checkout ]]; then
    echo 'Run only in a clean disposable detached worktree: bash tools/check-money-mutation.sh --disposable-checkout' >&2
    exit 2
fi
cd "$(git rev-parse --show-toplevel)"
git rev-parse --verify HEAD >/dev/null
if git symbolic-ref --quiet HEAD >/dev/null; then
    echo 'Refusing to mutate a checked-out branch. Use git worktree add --detach.' >&2
    exit 2
fi
if [[ -n $(git status --porcelain --untracked-files=all) || -L target ]]; then
    echo 'Refusing a dirty checkout or a symlinked target directory.' >&2
    exit 2
fi
if [[ $(cargo mutants --version) != 'cargo-mutants 27.1.0' ]]; then
    echo 'Use the verified cargo-mutants 27.1.0 release.' >&2
    exit 2
fi
# Never share build output with another agent's worktree or pass database URLs.
export CARGO_TARGET_DIR="$PWD/target"
export CARGO_NET_OFFLINE=true
unset EMBRYO_DB EMBRYO_TEST_DB

selection=(--file src/money.rs --re 'replace / with % in share$')
pattern='^src/money\.rs:[0-9]+:[0-9]+: replace / with % in share$'
candidate=$(cargo mutants "${selection[@]}" --list)
if [[ ! $candidate =~ $pattern ]]; then
    echo 'The expected share mutation was not found uniquely; inspect the changed source and tool first.' >&2
    exit 2
fi
out=$(mktemp -d "${TMPDIR:-/tmp}/embryo-money-mutant.XXXXXX")
echo "Mutation evidence: $out/mutants.out"
echo 'This disposable worktree may be left mutated if interrupted. Do not commit or push it.'
status=0
cargo mutants "${selection[@]}" --in-place --cap-lints=false \
    --build-timeout 900 --timeout 60 --output "$out" \
    --cargo-arg=--locked --cargo-arg=--offline --cargo-arg=--lib \
    -- -- --exact money::tests::money_is_handed_out_in_kyat_and_the_last_piece_gets_the_rest || status=$?
if [[ -n $(git status --porcelain --untracked-files=all) ]]; then
    echo 'The source tree is not clean; do not commit or push it.' >&2
    exit 1
fi
if [[ $status -ne 0 ]]; then
    exit "$status"
fi
if [[ ! -f "$out/mutants.out/caught.txt" ]] || [[ $(grep -Ec "$pattern" "$out/mutants.out/caught.txt" || true) != 1 ]]; then
    echo 'The expected mutation was not proven caught.' >&2
    exit 1
fi
printf 'Caught the single expected mutation; source clean.\n'
