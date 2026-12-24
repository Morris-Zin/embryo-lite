---
name: tidy
description: After a few merged pull requests, take out one thing that slows agents down or misleads them, and leave a check so that it cannot come back. Use when asked to tidy up, or on its schedule.
---

# Tidy

One weed, one pull request, one check. Work on what is merged, never on someone's open pull request. Nobody ever waits for a tidy-up.

## 1. Is it due?

```bash
bash .claude/skills/tidy/due.sh [commit where the last one looked]
```

Stop without a word if it says `not due`, or if a pull request of a tidy-up is still open. The files under `taken` belong to someone else today.

## 2. Pick one

Take the first of these that is real and lies in free files:

1. **Something that made people wait.** A check that failed without a fault in the change, or that takes much longer than it did. Compare the last runs on GitHub.
2. **A mistake made twice.** Look through the commits since then for the same kind of fix, and for review findings that repeat.
3. **A guide that is wrong.** Agents believe `AGENTS.md`, `docs/` and comments. Try the commands and follow the links.
4. **Code that is dead, or the same in three places.** An agent copies the nearest example, so a bad one spreads.

Size alone is no reason, and neither is taste. If nothing is worth it, say so and stop.

## 3. Take it out

- What the server does stays the same: answers, error codes, tables, locks and their order, and how money and goods are counted. If you find a fault, report it and leave it.
- No test, proof or limit gets weaker, and `tests/model.rs` is not touched.
- A comment that gives the reason for a lock, or for the order of locks, stays.
- At most about 200 changed lines, without moved ones. If it is bigger, do the first useful part.

## 4. Leave a check

Use the first that works:

1. Build it so that the mistake cannot be written: one owner, one way, a type.
2. A lint in `Cargo.toml`.
3. A test whose message names the fix.
4. A line in `AGENTS.md`, only for what needs judgment. Take a line out when a check replaces it.

Show that the check fails on the real mistake. It must take less than a second, and must not fail for anything that is already in an open branch. If a check would cost people more time than the mistake does, leave it out and say so.

## 5. Hand it in

- Run the checks in `AGENTS.md`. For a change in `src/`, ask a fresh agent to look for a difference in behaviour, without telling it that you expect none.
- End the commit message with `Tidied-Through: <the commit of main that you looked at>`.
- Run `due.sh` again before merging. If a file you changed is now taken, take that change out. If `main` conflicts, close the pull request: the other work goes first.
- Two failed runs that are your fault: close it, and write down what you learned.
