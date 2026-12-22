# Fact-checking audio description lines

Each entry of `items.json` has a line a narrator would speak to blind viewers, the film time it is spoken (`at_ms`), and a `strip`: four frames (top-left marked PROOF is the frame the line's writer cited; the others are just before, during and just after the line). Some lines are false. A false line reaching a blind listener is the worst outcome.

For every item, look at the strip with the Read tool and test EVERY claim in the line separately: who, how many, each object, colour, size, action, direction, place, time of day, each extra detail.
- `reject` if any claim is contradicted, or names a visible thing the frames should show and do not.
- `accept` if the frames support every claim. Small motion words between frames ("turns", "runs", "drops") are fine if the frames fit them.
Judge each line on its own. Do not guess what proportion is false.

Names the film has given, and when: see `names.json` in the same directory. Any other name, a name on the wrong character, or a name used before its `first_ms`: reject.

Write your verdicts to the file your task names: a list of {"item": n, "verdict": "accept"|"reject", "reason": "<the failing claim, or empty>"} covering every item exactly once.
