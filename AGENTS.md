# Rules for coding agents

A back office server for shops, in Rust with PostgreSQL. Start with [README.md](README.md) and [the API guide](docs/api.md).

## Never

- Write anything here that could identify a real business. This repository is public. That covers names of companies, shops, people and the software they use, and real figures, in code, commits, branch names and pull requests. Use made-up data, such as "Shop A".
- Copy code from ERPNext or any other GPL project.
- Change `tests/model.rs`, or weaken, skip or delete a test, to make a run pass. If the server and the model disagree, report the seed.
- Use secrets, or connect to any database except the one on this machine.
- Push to `main`, or to a branch that another agent made. Agents from outside the project also do not merge.

## Work

- Branch from the latest `main`. One topic per pull request, and only the files the task names.
- If you find a bug outside the task, describe it in the pull request instead of fixing it. A bug report needs a test that fails because of it. Say plainly in the pull request which test fails and why.
- Say what you ran and what it printed. If you did not run something, say so.
- If a rule comes from the program the shops use now, look for it in `docs/` and the project's notes before you write it. What somebody remembers is a hint, not the rule. If the two differ, build what the source says and tell them.
- The same fault in other places of the same feature belongs to the task: fix it there too. Describe any other fault in the pull request, as above.

## From finished to merged

Whoever builds a change also brings it into `main`. Most of a change's life here was once spent waiting to be handed on, so nothing is handed on.

| The change touches | Before the merge |
|---|---|
| Money, goods, costs, rights, sign-in, locks, tables or upgrade steps | The [last check](.claude/skills/last-check/SKILL.md), and one fresh agent that tries to break it |
| Anything else | Try the changed thing once, for real |

- Both need the checks on GitHub green on the last commit. Start the fresh agent at the same time as they start, not after them. Read what the review bots wrote by then. Do not wait for a bot that has said nothing when the checks are done.
- After a repair, the same agent looks at the repair only. Merge when nothing is left that would cost somebody money, goods or access, show them what they may not know, or stop their work. Put the rest in the pull request.
- Nobody waits for the checks on `main` after a merge. Whoever sees them red repairs them first.
- Two open changes in the same files: whoever merges second joins `main`, runs the tests of both, and has the fresh agent look at the joined place.
- Write down only what the code, the pull request and the history do not say.

Agents from outside the project stop at the green pull request. A release, a server and its data always need the owner's yes.

## Check before you finish

```bash
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

That takes several minutes, and GitHub runs all of it again. So run it here once at the end, or leave the whole to GitHub and run here the files that your change reaches. While you work, run one file or one test: `cargo test --locked --test work`, `cargo test --locked --test api -- part_of_its_name`.

The tests need PostgreSQL 18 at the address in `EMBRYO_TEST_DB`, as a user who may create databases. On Cursor's cloud machines it is already running. Where PostgreSQL 18 is installed, `bash .cursor/start.sh` starts one. Otherwise use Docker:

```bash
docker run -d --network host --tmpfs /var/lib/postgresql -e POSTGRES_USER=embryo -e POSTGRES_HOST_AUTH_METHOD=trust postgres:18 -c listen_addresses=localhost -c fsync=off -c max_connections=300
export EMBRYO_TEST_DB=postgresql://embryo@localhost/postgres
```

With `-p 127.0.0.1:5432:5432` instead of `--network host`, every question to the database passes a relay, and the tests take about half as long again. Use it only where Docker is not on Linux itself, and leave out `listen_addresses` there.

Join the checks, the commit and the push with `&&`. In Claude Code's Bash tool `set -e` stops nothing, and `cargo test | tail` hides a failure, so a push after either goes out with failing tests. Write `Verified-by:` only from a run that you saw pass on exactly this commit.

If many tests fail at once with `Connection refused`, the database stopped or `EMBRYO_TEST_DB` is not set in this command (it does not carry over to the next one). Start it again and repeat. Nothing was tested until then.

## What else goes with a change

| Change | Also | Noticed by |
|---|---|---|
| A route | A line in `tests/rights.rs`, and one in [the API guide](docs/api.md) | That test |
| An error code that staff can meet, or a field of a route | [The API guide](docs/api.md) | `tests/rights.rs`, if the code is a 409 |
| A table, column, index, function or view | A step in `src/upgrades.rs`, for shops that already sell. See [Shops that already sell](docs/safe-changes.md#5-what-about-shops-that-already-sell) | The compiler and `tests/upgrades.rs` |
| A new kind of voucher or edit | An entry in `changes()` in `tests/common/lab.rs`, so that it is cut off and overlapped | `tests/rights.rs`, if the route is new |
| A rule for money or goods | `tests/model.rs`, written from the rule by an agent that does not read `src/` | That test, if the rule already exists there |

After a few merged pull requests, [tidy](.claude/skills/tidy/SKILL.md) takes out one thing that gets in the way. It never holds up other work.
