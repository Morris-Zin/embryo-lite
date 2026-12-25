---
name: last-check
description: Try to break a finished feature before anyone hears that it is done, ready or can be merged. Use for your own work and when asked to check a branch.
---

# Last check

Every independent review here has found real faults in work with green tests. The tests did not see them, because whoever wrote them thought of the same cases as whoever wrote the code. So reading the diff and running the tests is not a check. Trying to break it is.

## 1. Write down what must stay true

Read the whole feature, not only its diff: the routes, the tables, and every older feature that touches the same tables. Then write a short list for yourself:

- the promises: what the owner would say it does ("going back brings back the old prices"),
- the steps: what is made first and what is done to it later (undo, correct, answer, pay, send again),
- the neighbours: everything else in the server that can change the same records in between.

The API guide says what was built, not what is right. A line in it that would cost somebody money or surprise them is a fault too.

## 2. Try to break each promise

Go through all of these for each step. Skip one only when you can say why it cannot happen.

1. **Something changed in between.** Do the first step, then one neighbour's change, then the later step. Codes linked, linked otherwise or taken apart; a record added after the first step; somebody moved to another shop, left, or lost a right; a voucher corrected, voided or partly taken back; another setting. Do it for each neighbour, not for one.
2. **Undo is exact.** Read the complete state before, do it, undo it, and compare all of it, also what was empty before.
3. **It comes again.** The same key with the same content, with other content (goods, amount, customer, way of paying), from another person, through the other route that does the same, and after an answer that got lost. Two different things must never count as one, and money must not vanish.
4. **It comes late or in the wrong order.** After midnight, days later, for a day that is closed, after a newer one, and what belongs to it (a photo, an answer) after everything is finished. A setting changed today must not change yesterday.
5. **Who learns what.** For each field, list, count and error: may this person know it? Also by trying often, by making a small change to get new tries, and by sending somebody else's request again. And the other way round: does everyone who must see it still see it when another shop was involved?
6. **Two people at once.** One waits for a lock while the other changes what it had read. After waiting, is everything read again, also whom and what the record belongs to?
7. **One odd item among many.** The cheapest product, a free line, zero, a rest that does not divide, a text with a space around it. It must not stop or bend the rest.
8. **The older features.** Does every correction, undo, report, copy and right that existed before handle what this one adds?

Finding three faults is no reason to stop: that is how the others stayed. Write a table into a file outside the repository, with the steps on one side and the numbers 1 to 8 on the other, and go on until every field has a test result or a reason why it cannot happen.

Write each try as a real test through the routes and run it. An idea that you only thought through does not count. Keep the ones that failed as tests with the fix, and delete the others.

## 3. Repair, and look once more

- Fix the cause, in every place of this feature with the same fault. Search for its siblings. If one is in another feature, describe it in the pull request.
- If you can start an agent, give a fresh one the diff, what the feature is for, and part 2 of this page. Do not tell it what you found or what you believe. Try its findings out before you fix them.
- After the last repair, go through part 2 again for what you changed. If that finds something, go round again.
- Then run the checks in `AGENTS.md`.

## 4. Say it as it is

Whoever wrote or repaired something does not decide that it can be merged. In a comparison, agents said "you can merge" after their own check in 6 of 7 features, and real faults were left every time.

- **"You can merge it"** needs two things: somebody who did not work on it (a fresh agent or a reviewer) looked at the last state, after the last repair, and everything they found is settled. Say who that was.
- **Otherwise** the first sentence is "Not yet: it still needs a review by somebody else", also when you found nothing more yourself. Then say what you repaired and where that review should look first: the numbers of part 2 that you could not try or were least sure of.

Keep it under about 120 words. Tell the owner what each fault would have done in a shop, in one line each, without names from the code.
