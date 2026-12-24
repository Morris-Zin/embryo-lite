# Rules for coding agents

A back office server for shops, in Rust with PostgreSQL. Start with [README.md](README.md) and [the API guide](docs/api.md).

## Never

- Write anything here that could identify a real business. This repository is public. That covers names of companies, shops, people and the software they use, and real figures, in code, commits, branch names and pull requests. Use made-up data, such as "Shop A".
- Copy code from ERPNext or any other GPL project.
- Change `tests/model.rs`, or weaken, skip or delete a test, to make a run pass. If the server and the model disagree, report the seed.
- Use secrets, or connect to any database except the one on this machine.
- Push or merge to `main`, or push to a `claude/` branch.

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

The tests need PostgreSQL 18 at the address in `EMBRYO_TEST_DB`, as a user who may create databases. On Cursor's cloud machines it is already running. If it is not, run `bash .cursor/start.sh`.
