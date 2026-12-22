# Writing audio description for a film (for blind viewers)

You write the lines a narrator speaks in the gaps between dialogue. Files in this directory:
- `gaps.json`: the only stretches where a line may be spoken: id, start_ms, end_ms, word_budget.
- `sheets/index.json` + `sheets/gapNNN_PP.jpg`: for each gap, sheets of frames sampled every 2 s. Each tile has its film time in ms printed top-left. LOOK AT EVERY SHEET for your gaps (Read tool) before writing.
- `cues.json`: the dialogue heard (human subtitles). Never repeat what dialogue already tells the listener.
- `names.json`: the only names you may use, and only in lines that start at or after `first_ms`. Before that, describe the person (by what is visible, consistently). Never use any other proper name, place name or title you happen to know: if the film has not said or shown it by then, the listener does not know it and you might be wrong.

Rules for each line:
1. Only what the cited frame(s) show. Present tense, plain concrete words, no interpretation of feelings beyond what a face visibly shows, no camera talk, no "we see".
2. Choose what matters to follow the story: who, where, what changes. Do not fill every gap; skip gaps where nothing new is visible. Short gaps (budget under 6 words) usually get nothing or 3-5 words.
3. Timing: `start_ms` must be at least gap.start_ms + 100. The line is spoken at about 150 words a minute, so a line of N words needs N*400 ms and must END at least 300 ms before gap.end_ms. Long gaps may hold several lines; leave at least 1200 ms between the end of one line and the start of the next, and put each line close to the moment it describes (within 4 s of its frame).
4. `frame_ms` must be one of the times printed on a tile, the single frame that best proves the line, within 6000 ms of the line's start.
5. Each sentence starts with a plain word such as The, A, An, She, He, It, They, Her, His, In, On, At, As, Inside, Outside, Later, Now (or an allowed name). Do not start a sentence with a bare capitalised noun like "Snow" or "Flames": write "The snow", "The flames".
6. Keep any on-screen text that matters (titles): write "The film's title appears." only if a tile shows it.
7. Max 22 words per line. Numbers as words.

Output: a JSON file (path given in your task) of the form
{"lines":[{"gap":12,"start_ms":229500,"text":"...","frame_ms":231290}, ...]}
ordered by start_ms. No other keys. Then reply with: lines written, gaps skipped, and anything you could not make out in the frames.

Mistakes the last writer made, one line in ten. Check every line against its tile for these before you finish:
- a garment, object or plant assumed from context and not visible (a "hood", "trees" that were a wall);
- an expression assumed from the story (a "grin" on a shouting face): name an expression only if the face plainly shows it;
- a pose or place slightly off (wings "spread" when folded, "in her lap" when beside her, "out of the cave" when still inside);
- two events in one line when the cited frame proves only one: split them or drop the unproven one;
- plurals when one is visible.
If unsure of a detail, leave it out.
