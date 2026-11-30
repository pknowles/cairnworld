# GM chat graph: speed while chats are being made

## Goal

Scrolling the GM chat graph stays fast while chats are being made, however long the history
(user_exerpts.md, "Chat graph: speed, width and testing"). Everything else in the graph plan is built.

## What is known

`scripts/check_chat_graph_scale.cjs` makes chats for a minute on each of two worlds while the reader scrolls. The
world measured second reads windows and makes chats more slowly, also when both have 10,000 chats (one run: windows
38.6 to 142.0 ms on average, a chat made 30.0 to 88.1 ms). With 20,000 chats measured first, the 10,000-chat world
measured second was the slower one. The cause is not known, so neither is whether the game has it or only the test.
In samples every 3 s of an identical-worlds run, live inspection listeners stayed at 0 or 1 and the SQLite
write-ahead log stayed at 5.15 MB. After the first minute of load, reads with no chats being made were as fast as
before it. Timings taken while another worktree built or tested, or across a standby, mean nothing.

## Steps

1. With the machine awake and no other build or test running, run two worlds of 10,000 chats
   (`CAIRNWORLD_GRAPH_SCALE_CHATS=10000`) to reproduce the difference.
2. Remove one suspect at a time, as uncommitted experiments (AGENTS.md, "Fixing Issues and Debugging"): the test
   server's SQL log (`presence-sql.log`, about 18 MB by the end of a run); the reused browser tab; the machine
   itself, by waiting between the two minutes of load. Split a slow window's time between server and page.
3. Fix the cause where it is, in the game or in the test.
4. Once two equal worlds measure alike, flag "a window while chats are made" like the other times
   (`REPORTED_ONLY`), and run 10,000 against 300,000 chats.

## Verification

The comparison of two equal worlds flags nothing, and the 300,000-chat run's flags are explained or fixed. Follow
AGENTS.md's post-feature and pre-commit checklist, coding_standards.md and prompt_standards.md.
