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

## Check before you finish

```bash
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

That takes several minutes. While you work, run one file or one test: `cargo test --locked --test work`, `cargo test --locked --test api -- part_of_its_name`.

The tests need PostgreSQL 18 at the address in `EMBRYO_TEST_DB`, as a user who may create databases. On Cursor's cloud machines it is already running. Where PostgreSQL 18 is installed, `bash .cursor/start.sh` starts one. Otherwise use Docker:

```bash
docker run -d --network host --tmpfs /var/lib/postgresql -e POSTGRES_USER=embryo -e POSTGRES_HOST_AUTH_METHOD=trust postgres:18 -c listen_addresses=localhost -c fsync=off -c max_connections=300
export EMBRYO_TEST_DB=postgresql://embryo@localhost/postgres
```

With `-p 127.0.0.1:5432:5432` instead of `--network host`, every question to the database passes a relay, and the tests take about half as long again. Use it only where Docker is not on Linux itself, and leave out `listen_addresses` there.

## What else goes with a change

| Change | Also | Noticed by |
|---|---|---|
| A route | A line in `tests/rights.rs`, and one in [the API guide](docs/api.md) | That test |
| An error code, or a field of a route | [The API guide](docs/api.md) | Nobody yet |
| A new kind of voucher or edit | An entry in `changes()` in `tests/common/lab.rs`, so that it is cut off and overlapped | `tests/rights.rs`, if the route is new |
| A rule for money or goods | `tests/model.rs`, written from the rule by an agent that does not read `src/` | That test, if the rule already exists there |

After a few merged pull requests, [tidy](.claude/skills/tidy/SKILL.md) takes out one thing that gets in the way. It never holds up other work.
