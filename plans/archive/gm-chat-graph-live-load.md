# GM chat graph: speed while chats are being made

Completed and verified: 2026-12-01.

## Goal

Scrolling the GM chat graph stays fast while chats are being made, however long the history
(user_exerpts.md, "Chat graph: speed, width and testing"). Everything else in the graph plan is built.

## Cause

The benchmark created a character for every live chat. On Linux the time from reading occupied character IDs
to inserting the character rose from a median of 6.8 ms in the first world to 43.6 ms in the second, even when
the 300,000-chat world ran first. The test held the database connection while it searched for an unused ID.

With a fixed cast, the two equal histories measured alike. The larger history exposed another delay in the
actual move transaction: checking for empty active groups took 65 ms because SQLite visited the retired groups.
On the saved database an index over active groups reduced the same query from 56 ms to under 0.01 ms.

## Steps

1. Use the existing membership-change code to move an existing character between two active interaction groups.
   Keep the generated histories for the graph to browse, and mark their empty interaction groups retired before timing.
2. Index active groups by world so retiring empty groups costs work only for active groups. Close the test proxy's
   upstream connection after it opens if the browser leaves during its handshake.
3. Flag live window times like other benchmark timings. Run two worlds of 10,000 chats and then compare 10,000 against
   300,000 chats with no other build or test running. Check the SQL log for character inserts during measurement.

## Verification

On Linux, the two 10,000-chat worlds produced no timing flags with the fixed cast. After adding the index,
10,000 against 300,000 chats also produced no flags. Live windows averaged 23.9 and 23.6 ms, and moves
averaged 5.8 and 5.7 ms. The SQL log records 662 benchmark moves and zero character inserts. Checking for
empty active groups took a median of 0.007 ms at both sizes. The graph, wide layout, paging, live updates,
late inspector replies and history scrolling browser checks passed.
