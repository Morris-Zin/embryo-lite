# Adding something that changes the books

Two tills press Save at the same moment, a reply gets lost, or someone acts on a screen that is ten minutes old. All of it happens every day. A new route is safe when it answers these questions. `tests/rights.rs` reads the list of routes and fails until it does.

## 1. What if it is sent twice?

Use `post_once`. It asks for a key, saves the voucher once, and gives the same answer every time. A route without a key goes into `WITHOUT_KEY`, with what keeps it safe instead.

Whatever is sent twice also counts once in [the activity](../src/activity.rs), where the owner sees who did what. Every change saves one `Did`, and one that changed nothing calls `nothing_new`. The tests answer 500 if a change does neither.

## 2. What if two people do it at the same moment?

Take the locks in the order that `src/db.rs` gives, before reading what the change depends on. One request is one transaction, so it is saved completely or not at all. Then add the change to `World::changes` in `tests/common/lab.rs`. From then on

- `tests/overlap.rs` runs it together with every other change, stopped at every step, and expects the same as one after the other,
- `tests/faults.rs` cuts the connection at every step, and expects it once and complete.

## 3. What if the person has not seen the newest state?

Locks do not help here: both requests are right, one after the other, and together they are wrong. So whoever acts on something they read sends what they read. If it is no longer so, the answer is 409 with what it is now, and nothing is saved.

| When it | It sends |
|---|---|
| changes a record | its `version` |
| pays, collects or takes back part of something | how much was left, or already taken back |
| counts goods | the newest movement when counting began |
| finishes something that waits, such as a delivery or an order | which one, so that it is finished once |

Make the field required. An optional one is forgotten by the next screen. The one exception is `seen_refund_cents` on a return, because its answer says how much to hand back before anybody does. Add the case to `tests/people.rs`.

The program on the counter shows the new value and lets the person decide. It never sends again by itself.

## 4. What if the same thing is typed in twice?

Two people who each type in the same expense look like two expenses to the program. Nothing here can tell. Where paper comes with it, let the voucher name what it is for.
