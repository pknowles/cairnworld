# Project Overview

This project is a tiny multiplayer web game. Players join and interact just by
chatting. It is an RPG (role playing game) where the GM (game/dungeon master)
and NPCs are LLM agents, and each player chats to an agent to perform actions. I
want the ruleset to be super simple and promote emergent gameplay. The plot will
tend to be generated around chatting and detective-like investigation,
uncovering plots played out by NPC agents. NPC and PC agents may only interact
with the world using a strict set of LLM facing tools (like MCP, but without a
separate "server"). This acts as a boundary for LLM hallucinations corrupting
game state, means each agent may focus on honestly helping the NPC or player.
The GM agent then has less responsibility and can focus on its own job without
conflating context.

Philosophical tangent: most of this could happen in a single chat of a very
large model (well, ignoring multiplayer), but in practice the context quickly
becomes overrun, hallucinations destroy the experience and the chat is all too
easily guided by the user's text simply allowing any action or plan to happen
without good consequences. The hope is the structure introduced here allow
better separation between characters, context management, fixed structure and
real dice rolls. Reducing required context and maintaining memory of important
details is key since this game will use local LLMs run on regular individual
GPUs. This is partly an exercise in working around LLM limitations. It'd be
worth exploring the citation graph for https://arxiv.org/pdf/2511.12869v1.

# Game setting and story narrative

The setting could be anything. It doesn't always have to be Cairn's "dark and
mysterious Wood". It just needs to fit the game rules. I expect it will work
well with NPC interaction and investigation.

At first we may want some hard coded worlds - the setting settings, NPCs, plot,
stories. This will be easier. Later I want the world to be completely LLM
generated and evolve during play.

The world, setting and plot are built by the Storyteller agent (there is only
one) with a Questioner agent (an adversary-like concept possibly used to refine
results in multiple situations). My thinking is the Questioner is like an
explicit reasoning model where we have fine grain control over how much thinking
is done before the final output is accepted. Maybe there's already technologies
that could do this more robustly. I'd be interested to know.

I'd like to break up world generation into the following phases of summary
writing and object creation:

1. World Summary - the top level setting and plot
2. Core object creation - implementing the world summary
3. Extended world summary - a second document to the world summary that adds
   detail, side plots, further elements that strongly connect parts of the main
   world summary, add additional tension, conflict and detail. 
4. Detail object creation - implementig the extended world summary, adding minor
   encounters, connecting locations, multiple routes, supporting NPCs etc.

We could actually have a user facing checkbox to create a small world where we
only do the core objects and not the extended world summary. Only the smaller
world would be a handy first milestone for development too.

While generation is in progress the world detail page should show the current
phase, total LLM inferences so far and number of objects generated (if up to
that phase). This is effectively a progress indicator for users. When testing,
we want a time limit, e.g. 5 minutes. When running in production we do not want
any limits.

The intent of the questioner is to ask questions that, in order of priority:

1. Enrich the world with interest, depth, internal connections
2. Establish multiple pathways for player character objectives, conflict with
   NPCs and setting engagement, opportunity for players to make meaningful
   choices
3. Point out problems, outright contradictions in the ideas, weak coupling in
   the ideas (i.e. elements that have no relation or little connection with
   other elements), encourage dropping and rewriting elements that don't fit, no
   longer make sense or don't work for a cohesive story
4. Resolving ambiguity and adding detail, but the primary goal is to have a
   solid setting foundation first

In practice, the Storyteller and Questioner are just roles in chats that may not
see the entire history from each other. However they should be aware of each
other's role and the process so that they understand what they should be doing.
World building is done through iterations of meta-questions and questions,
answers and summaries.

The Questioner runs first and is actually the top level agent guiding and
reviewing world generation. It is given the input world prompt from the user (if
there is one), some example questions and some hard coded meta-questions which
the questioner itself is initially asked by the system. It gets one round to
answer the meta questions. This seeds its context in preparation for storyteller
questions. It is then asked in a second inference to ask the Storyteller
questions to fulfil the above list in that order/priority depending on the
progress of the world generation. The intent is to first build an RPG world,
setting and initial plot(s) that players would want to play in and then refine
it by removing crud and adding intriguing detail. The Questioner should switch
to using more critical review style questions when appropriate. Once the
questioner deems the phase of world generation ready it can make a tool call to
move on to the next phase. The Storyteller needs to be able to name the world
too. The final "world summary" and the world/campaign name is the product of the
first phase of world generation.

The Storyteller is also given the initial world prompt. It is first run with the
Questioner's questions, asked one at a time. We should experiment with a high
LLM temperature (if the model supports it) just for the initial round of
questions. This expands the seed and story variance. Once done it is asked to
write a world summary, which gets stored. The storyteller should reply with a
very short description of what it changed, which is returned as the tool call
result to the Questioner. The Questioner then asks follow-up questions until
it's satisfied. I'd like to avoid the Storyteller and Questioner contexts
getting overloaded and confused with multiple world summaries, so we must only
present it with one version and remove or otherwise avoid leaving old versions
in their chat history, e.g. providing it only in the system prompt rather than
message history.

The world summary should define the overall setting, factions, NPCs of high
importance, motives, possible player interaction. The next phases need to turn
the summary into a playable world. The storyteller must expand on what it has
written to make concrete objects in the world's database. The initial
Storyteller prompts may not need the Questioner and could be injected as part of
the Questioner's phase-complete tool call. It might be good to have the
Questioner then continue in the next phase to review the result and again be the
one to say when the next phases are complete.

**Core object creation:** Create important locations, where the NPCs start,
backgrounds, items, rewards, any lock and key mechanics, what they're currently
doing, any no. 2 NPCs, henchmen etc.

**Detail object creation** Create intermediate locations, less important NPCs,
shops, towns/cities, bars/taverns, side quests, treasure, all the non-core stuff
that makes the setting feel alive

The storyteller will have access to the standard text editing tools - same as
the GM (but it gets access to storyteller fields that the GM cannot edit).

The Questoiner and Storyteller behave a little as adversaries, working to
improve the world and setting. This will likely need tuning so they do actually
settle eventually. I expect getting the prompts to request the right scope and
depth for the local LLM sizes we can support will be key. It must implicitly
know the right balance of NPC background, location description to request.

Some examples of meta-questions and questions are below. Testing the
initialization loop with a few of these and evaluating would be important. Maybe
trying to further consolidate too.

- **Meta-questions and seed questions**
  - What are the steps of Joseph Campbell's the hero's journey?
  - What are the steps of Dan Harmon’s story circle?
  - What makes a good RPG setting?
  - What makes a good detective story?
  - What types of characters make dramatic and interesting mysteries to uncover?
  - What kinds of supporting characters make the world feel more real and immersive?
  - What questions need to be answered to give characters real personality, beliefs, values and ambitions?
  - What settings fit well with a world that has these game rules?
  - What are some proven storytelling structures?
  - For some of the ideas above, what are some ways to incorporate the rule of three writing principle?
  - What other questions should we answer that would help make this setting and story interesting?
  - What questions should a designer ask to determine whether a scenario contains meaningful choices?
  - What questions reveal whether one option dominates all the apparent alternatives?
  - What questions expose hidden assumptions about the player’s resources, abilities, knowledge, or incentives?
  - What questions test whether the central conflict arises from genuinely incompatible goals?
  - What questions help determine whether NPCs are coherent agents rather than scripted obstacles?
  - What questions should be asked about the information players need to make informed decisions?
  - What questions reveal whether clues and discoveries create opportunities rather than gate progress?
  - What questions determine whether the environment meaningfully affects decisions and outcomes?
  - What questions test whether character abilities and equipment matter without trivializing the whole scenario?
  - What questions distinguish a meaningful cost from one that is merely nominal or irrelevant?
  - What questions determine whether different approaches produce genuinely different trade-offs and consequences?
  - What questions should be asked before resolving an action with a roll or other mechanic?
  - What questions reveal whether failure changes the situation rather than merely delaying success?
  - What questions test whether players can improve their position through preparation, knowledge, equipment, or creativity?
  - What questions help identify decorative, redundant, or disconnected scenario elements?
  - What questions test whether the scenario remains coherent when players behave unexpectedly?
  - What questions should be asked from the perspectives of cautious, aggressive, compassionate, and exploitative players?
  - What questions reveal whether the scenario rewards judgment rather than guessing the designer’s intended solution?
  - What questions determine whether the scenario is as small and simple as it can be without losing depth?
  - What questions provide the strongest adversarial review of an open-ended RPG scenario before play?
  - What questions should a designer ask to uncover categorical flaws in a small, open-ended RPG scenario, especially flaws involving dominant solutions, hidden assumptions, incoherent motivations, irrelevant costs, gated information, weak consequences, and illusory choice?
  - How does the classic two-guards/two-doors logic puzzle work?
  - What is the River Crossing Puzzle (Wolf, Goat, and Cabbage)?
  - What is the solution to The Water Jug Measurement Puzzle with 5 and 3 litre jugs?
  - What makes Outer Wilds and The Witness truly unique compared to many games before them? 
  - What are the core techniques in Mike Selinker & Thomas Snyder's Puzzlecraft?
  - What are the key components that make a good, interesting and satisfying logic puzzle and how do people go about designing them?
  - Write a procedure to design something similar; would following it produce a similar result.
  - What does Justin Alexander have to say in So You Want to Be a Game Master about scenario design, meaningful choices, investigations, clues and avoiding situations where players get stuck?
  - What is Justin Alexander's Three Clue Rule? How would you design challenges and mysteries without creating bottlenecks.
  - How can you build nonlinear adventures where players discover their own way forward? What is Node-Based Scenario Design?
  - What are the core points of Robin D. Laws's GUMSHOE System Reference Document?
  - Summarise Carolyn Wells's The Technique of the Mystery Story and its main takeaways.
  - What are S. S. Van Dine's Twenty Rules for Writing Detective Stories?
  - What are some other similar guiding principles?


- **More specific questions**
  - What will the conflict be between the players, their goal and other NPCs?
  - What structure(s) should this story take? E.g. beginning/setup,
    middle/confrontation, end/climax/resolution Chiastic? Aristotle's ("A
    beginning is that which is not a necessary consequent of anything else but
    after which something else exists or happens as a natural result. An end on
    the contrary is that which is inevitably or, as a rule, the natural result
    of something else but from which nothing else follows; a middle follows
    something else and something follows from it. Well constructed plots must
    not therefore begin and end at random, but must embody the formulae we have
    stated."), Complication and dénouement? Horace's 5-act ("It should favour
    the good, and give friendly advice, Guide those who are angered, encourage
    those fearful Of sinning: praise the humble table's food, sound laws And
    justice, and peace with her wide-open gates: It should hide secrets, and
    pray and entreat the gods That the proud lose their luck, and the wretched
    regain it."), One-act play like Cyclops, Freytag's pyramid
  - What promise does the opening make to the players, hooking their interest?
  - What central question will keep the players wanting to investigate more?
  - What is the story really about beyond seemingly simple material acts?
  - What idea, tension, or contradiction exists in the setting to explore?
  - What elements should be expanded to make this a good detective story setting?
  - Which characters are directly involved with the plot(s)?
  - Which characters indirectly know about the plot(s) and do they care enough to act on the knowledge?
  - What makes this world fundamentally different from ours?
  - How does that difference affect ordinary daily life?
  - Who holds power, of what kind, and how do they maintain it?
  - What does this society value, fear, and condemn?
  - What major conflicts and tensions shape the setting? Describe two to three.
  - What historical events created the present situation?
  - How do geography, climate, and resources shape the culture?
  - What institutions govern law, knowledge, religion, and magic?
  - What inequalities or contradictions does the society depend on?
  - Which parts of the setting directly create problems for the characters?
  - Which parts of the setting align and aid the player characters?
  - How does each character interact with the world? I.e. in terms of their wants, actions, impact. In a good setting, _everything_ is connected.
  - For some of the ideas above, what are some ways to incorporate the rule of three writing principle?
  - What does each involved party want, fear, and refuse to sacrifice?
  - Why can’t everyone’s goals be satisfied immediately?
  - Would the situation remain interesting if no dice were rolled?
  - Is any solution clearly safer, cheaper, easier, and more rewarding than all others?
  - Are supposed costs actually meaningful within the scenario’s timescale?
  - Does every viable solution require some combination of sacrifice, risk, leverage, discovery, or ingenuity?
  - Does character creation meaningfully change which approaches are available or attractive?
  - Are we accidentally assuming every character owns an item that trivializes the problem?
  - Does a useful ability or item solve one obstacle, or collapse the entire scenario?
  - Do NPCs respond according to coherent motives, or behave like fixed-price puzzle mechanisms?
  - Can NPC behavior be predicted reasonably when the player attempts something unexpected?
  - What information must the player know to make an informed first decision?
  - Are important opportunities discoverable through ordinary observation and interaction rather than gated behind arbitrary checks?
  - Does each environmental feature create a decision, opportunity, danger, or source of leverage?
  - Could any location, object, clue, or NPC be removed without materially changing play?
  - Before calling for a roll, what concrete negative consequence is the character risking?
  - Does failure change the situation enough to prevent consequence-free repetition?
  - Can preparation, positioning, equipment, patience, or negotiation remove the need for a roll?
  - Do different methods—compassion, deception, force, stealth, compromise—produce meaningfully different consequences?
  - Can the scenario survive the player ignoring the apparent objective or intended solution?
  - What would the most cautious, exploitative, compassionate, and violent players each do first?
  - Is the interesting part deciding what to do, rather than discovering what the designer expects?

- **Review questions**
  - Which are the most confusing aspects of the world?
  - Do any elements to the setting or story contradict each other?
  - What ideas are unbelievable and is that a good thing or a bad thing?
  - If you were to rewrite this from scratch, which things would you most like to change?
  - If you had to cut this down a lot, what would you keep and what important aspects would be lost? Why are they important?
  - Rate each element of the setting by how well connected it is to other elements. What remains when removing the ones that don't have a solid reason to exist?

## Storyteller initialization output and tools

At some point the storyteller must be able to initialize game state. The world
summary is one output. It must also create locations like cities, roads (these
are modelled as locations too), dungeons, connections between locations, NPCs
and items at locations etc.. The Storyteller will have tool calls exposed so it
can populate and edit locations. Then it must populate NPCs one at a time.
Locations and NPCs require custom seed text to fully describe what they are and
their purpose in the setting/dynamic story. This must be done in stages,
especially NPCs, one at a time to allow the model to give focused descriptions
to each. Rust should validate as much as it can, where explicit relations/IDs
are given.

The Questioner concept is executed to review and add detail during object
creation too. The Questioner is given the world summary and the seed prompt
provided by the Storyteller as context.

Introducing randomness in LLMs is difficult - see
https://arxiv.org/abs/2605.26492. My favorite idea so far is to choose questions
and meta-questions at random. Maybe also a small list of random nouns labelled
to draw creative inspiration from.

Ideally the story should start small and simple. We get that working well first.
Later, the world and setting can grow during gameplay, with the storyteller
adding more detail and side plots.

## Character creation

When player characters first enter the world, character creation begins
immediately. The player's agent must guide players through creating a character
with a rich background but must communicate with the Storyteller agent, which
has an agenda. This would be a system prompt so the player is immediately met
with an intro, questions to answer and decisions to make. The Storyteller's goal
is to make the player relevant to the world setting, connecting them to events,
items, locations and NPCs. It must also avoid the same connections as other
players. The Storyteller again works with the Questioner to promote richer ideas
for setting and story integration.

I'm not sure exactly how this interaction will be implemented. We'll have to
experiment with a few ideas and see which gives the best results. My first idea
is to have the player's agent ask the Storyteller for three background ideas.
The storyteller must make three background and "scrub" the story spoiler
components from them. The player will not see the tool call result directly. The
player agent then describes the options but gives the player the additional
option of suggesting changes or even their own idea. The player's agent then
gives the player's changes/counter idea to the Storyteller, which attempts to
adapt it to the story, then return a single obfuscated/spoiler-scrubbed result.
This process continues until the player is happy with the background, at which
point the player's agent can assign the background and move on.

IIUC most of the Cairn character creation is otherwise well defined.

One future idea is to allow the player to negotiate more powerful abilities or a
wealthier start, if they accept a penalty or character flaw. The Storyteller
must approve such a request. Another idea is to allow the Storyteller to suggest
a blind penalty where the player's request is accepted and the Storyteller
applies the penalty to the character sheet directly (likely a story/setting
related background penalty that makes the campaign harder for the character).

Once character creation is complete and the player says they're ready to begin,
the storyteller should give the exact location where the new character enters
the world, and their group. The GM then narrates their entrance as usual.

## End Conditions

The campaign completes when the storyteller says the players won or when all
players are dead.

The storyteller must run periodically so it can check for the win condition.
This should happen when any relevant information may change. I tentatively think
this should be a tool call from the GM. E.g. when combat ends because the
players defeated the villain, or when the players return an item to someone or
finish a conversation. The GM should "update" the storyteller about these bigger
events, which will immediately let the Storyteller make a decision to end the
game. This may require the GM to see a Storyteller note on an NPC or Location
about whatever it is that's the win condition. Even items or NPC interactions of
significance, once interaction is concluded the GM should send a short summary
to the Storyteller.

## Epilogue sequence

This is a game mode that's set, after which no actions can be made except for
talking.

I'm not really sure how this will work yet. I would like players to have some
input to decide what their characters will do. Players may like to read what
NPCs end up doing too, and may even appreciate being able to chat with NPCs to
decide what next. It can be assumed players can directly chat to any NPC they
reference, i.e. no need to travel first. Some ideas are below.

All NPCs are sent a canned message saying the campaign has concluded and this is
now epilogue discussion (this is just added to their chat and they do not get a
chance to act unless also spoken to by players).

All characters receive the Storyteller end game narration. Player agents then
receive a prompt to ask the player what they would like to do next, noting they
may discuss with others.

Once all players call a ReadyToEnd tool call (only available during the
epilogue). This call takes a complete summary of what the players has decided.
The Storyteller is given the summaries for each player and narrates a final
epilogue. This is shown in the world detail page. Player chat boxes are disabled
and once they close the game page they won't be able to return.

# Agents

An agent is just chat history. We will make an effort to compact it, which is
important because there will be many. I.e. every NPC. We likely want to page out
inactive NPC agent chats to disk to avoid memory pressure.

## Player agents

All players interact with the world purely by chatting with their agent and its
singular chat history. The agent's job is to help the player succeed in the game
and above all have fun. The agent can prompt them to explore when they're stuck,
remind them that they can ask the GM or Storyteller questions to uncover more of
their perceived environment before acting. Doing so may require active skill
checks. For example, the player might ask "can I see any signs of a secret
compartment?" which is more of a local environment question that the agent
should forward to the GM. The GM would then answer it and make sure it is
recorded appropriately in the location notes. Perhaps their character knows
something of a building's history but without asking the player would never
know. For example: "has my player heard of this place before" would be a
question only the Storyteller can answer. The GM must recognise this and defer
to the Storyteller. In turn this may divulge some enriching arbitrary history or
provide a useful clue. Whichever it is, the Storyteller must record it.

Again, I like the idea that the agent is a friendly entity to the player, both
helping tell the story but also on the player's side and trying to help. Much
like the GM in a real RPG, but in this case with separate context to improve LLM
performance, balance and fairness.

When a player dies they stop being able to interact with the world. They must
either request a new character (the player agent can make a tool call to create
one, that will require confirmation) or the must wait for other PCs to find a
way to revive them, if that's even possible in the Storyteller's world.

Each player chats with their own agents, but some messages, such as GM narration
at a location would be queued and visible to all players at that location. This
way, a player may attack an enemy. The GM may queue the narration of it while
returning the approval. All other players get to see the result of the action
made by the player.

## GM interaction

The GM manages dynamic state of characters and their location and arbitrates
character interactions as per the game rules. Mostly approving/modifying action
requests, narrating results and keeping the world consistent.

When players begin play they should have an initialized location reference and
description of where they are within the location. The GM immediately greets
them by narrating the scene, their surroundings and any plot-relevant details
related to things they can see or are arriving at. E.g. "you enter/arrive
at/pass the gates of ..." and "somewhere in this city is probably ...".

The GM agent handles tool requests from characters - both NPC agents and player
agents. It should not know the difference. If the GM is presented characters
differently, that's a bug.

The GM mostly approves/rejects actions, may apply additional effects/side
effects and narrates what happens. Narration is a result and the visibility
characters have into the world; it must not include effects that did not happen.

The GM must reject tool calls that do not make sense. As part of the rejection
it must return a reason and possibly a suggestion for how the player could try
to achieve what they're after. For exampmle:

- "Rejected. You called 'ask' but the text implies a move without a question;
  use the 'move' tool instead."
- "Rejected. You are too far to be able to pick up that item; you must move
  there first."

Single GM vs multiple? If we had one, or rather a single chat history for it,
this might cause contextual confusion if many players travel to separate
locations. So far the GM seems to resolve local interaction, which by name is at
a location. So we could technically have multiple GMs. It'd be nice to have the
GM's context continue with the players (assuming they stay as one party). It'd
also be nice to have multiple GMs to handle unrelated NPC interactions at other
locations. Having a GM move with players when they travel (i.e. it keeps its
chat history) would add consistency, but we run into the problem of possible
multiple GMs at a single location which should not be possible. At this point we
could consider GM location hand-offs or merging GM histories. A better idea is
to have GM inferences use a dynamic context/chat for all characters in a local
group. This is like a shared experience history for all those involved and the
GM can focus on just those interactions. As a bonus, GM narrations would only be
sent to characters within a group and can generally be shared. Any characters
joining become part of the group, share chat history and compaction. If
characters leave they form a new group (or immediately join a nother), which
takes a copy of the history of the previous group so far (possibly merging with
a new group). Groups are fungible so there is no difference between a split
being one new group or two new groups with the old one being deleted. This
design allows separation between groups of characters at the same location that
may not be interacting. When they need to interact their groups must be merged.
This means both chat histories get given to the GM.

GMs must be able to distinguish which characters observed which events from
before a merge, but we can't afford large metadata with each message. Ideally a
message implies a group of characters. This needs some thought. An interesting
idea could be to greedily summarise and/or filter chat history for all
characters joining a group to reduce the context load on the new GM. Care is
needed to make sure characters perceive what they should have perceived even as
groups split and merge, particularly regarding GM tool call execution order
within a turn.

The whole point of separate GMs/character groups (same thing) is to reduce the
context GMs have to deal with and the mechanism this works by is purely based on
characters having a limited range to perceive and interact. The group concept
realises this range, it must be adjusted accordingly as characters act and GMs
must be able to narrate appropriately. It is largely an optimization, but a core
and important one.

NOTE: the term "group" confuses agents as they expect it implies a faction when
it is actually interacting characters. It'll be a big rename but I'm leaning
towards InteractingCharacters for a future refactor/code change.

When compacting merged histories we should prefer to compact individual group
histories first, before making a compaction summary for the merged group's
histories - we should have customizable threshold to tweak. I.e. if all
pre-merged histories are small, there's no point compacting just them. At some
point we need a summary that combines multiple histories but still keeps details
that must be separate separate.

The text in this document will refer to one GM, but it's implicit that it only
has context for the group of players interacting.

The GM must be aware of other groups at the same location and can issue calls to
merge or split them as their players make actions that would cause direct
interaction.

Future idea: multiple groups in a location may be too complex. One
simplification is to say there can only be one group per location and groups of
characters moving between locations instead a mechanism to move history between
effectly location-based GMs, the original idea.

The GM should provide the Storyteller with encounter summaries when major events
happen. This could be a battle, when quest/story-relevant items are acquired or
lost etc. There should be an explicit way for the storyteller to mark items as
such and tag them with triggers for when the GM must send the storyteller
summaries of encounters/events.

The following are a few examples that should serve to define the interface. In
the simplest form, a player might wants to attack an NPC. They say that to their
agent. The agent issues the tool call. The basic attack tool call is very rigid
and has a deterministic outcome, but first it must be granted. The GM receives
the tool call with a new global action ID (just nextId++ set on the request by
rust) and arbitrates whether this is possible given their current situation. If
granted as-is, the GM simply makes an approve-action call with the ID. Using an
ID allows forwarding the tool call data and reduces LLM responsibility to copy
it correctly. The arguments should be visible though, e.g. maybe the character
has an injury preventing them using a two handed weapon and the GM needs to see
all arguments to be able to reject the request. Rust can trivially verify the ID
matches, compute the dice roll and the result, which is broadcast to the
character group's chats. The approve-action call may include an optional
difficulty or situational modifier that the GM deems appropriate, even adding,
subtracting or limiting possible damage. The GM will see the result of the tool
call and should issue a narration of the result, which is also broadcast to
local player chats. If the GM does not grant the request it does not narrate
anything and instead returns a text explanation for why it's not possible, not
so simple, or may describe extenuating circumstances that change how this action
should happen. The GM may suggest alternatives the player has at their disposal.
The player's agent would then inform and help the player understand and might
suggest a additional alternatives of its own. If the action was approved, the
agent should already see both the dice roll result, the GM's narration and the
success return value of the tool call and probably doesn't need to say anything
more to the player - its output can be empty.

Since the GM sees the tool result it has option of applying further
environmental or situational consequences with additional tool calls at its
disposal. For example the attack may be loud and draw the attention of other
NPCs in the location. Maybe the attacked character drops their burning torch
onto flammable ground. Maybe other NPCs must make saves to avoid being forced to
flee. All just examples.

Currently I have no play for absolute positional tracking of characters. The
Location, its NPCs and Storyteller prompt should imply relative layout defined
by the GM's game object notes. I expect the game mechanics should simply avoid
needing such state. Area-of-effect abilities are a possible future concern
though.

A more complicated GM interaction example might be the player wanting to make an
improvised action. In this case the GM must decide what can happen and make an
appropriate dice roll based on a difficulty assessment, then apply effects using
tool calls and finally narrate it. Doing so likely consumes the player's action
for a turn and could progress time. I expect gameplay testing to uncover the
required GM tool calls for this over time.

The GM agent's role in this project is a little simpler than a real GM as it is
split between the Storyteller. The GM resolves immediate interactions, whereas
the storyteller decides longer term interaction.

Possible idea: What if the GM agent was not told which characters are NPC and
PCs, to make the world interaction more realistic and appear fair. For example,
ChatGPT generally allows the player to do anything they want and rarely enforces
restrictions. In practice the Storyteller makes the game fun, so the world isn't
necessarily fair, but local interactions (which the GM handles) must remain
consistent for a more immersive experience.

Who decides how difficult an encounter should be and what control do they have
over adjusting it?

Thoughts: In a real RPG it'd be the GM. In this case it might be more of the
storyteller's job. The players may also need to be told how difficult an
encounter might look. There should be some encounters that are very easy and
some that are impossibly hard - that players must be able to recognise and
avoid. The number of enemies is the simplest control, but this should be set by
the Storyteller. The equipment, weapons and skills of enemies can be set at
their time of first use or when players first see them (quantum dynamics style,
as long as they are constrained to be consistent with player observations so
far). I'm kinda leaning towards a collaboration: the GM knows when an encounter
might begin and should make a Storyteller tool call to get some guidance. The
Storyteller may in turn create NPCs for the GM and then the GM would adjust
their attributes/equipment/behaviour "as needed" (a common RPG phrase) based on
the Storyteller's instructions for the encounter. The GM may then narrate the
look/difficulty. This may need some playtesting.

Can we hide who is a PC and NPC from the GM? This would be the ultimate in
fairness. Would it make for a better game or not? Not sure. A big concern would
be not wasting time having the GM make special narrations to NPCs. Maybe the GM
won't notice if it's only asked to make narrations for some characters. Maybe
narrations can be the player agents' job?

Narration should generally be seen by all characters in the vicinity, capable of
perceiving the event. In certain cases, there must be multiple narrations with
different levels of detail to different characters for one event. For example, a
character may move to a new position or look at something. The narration to them
could be quite detailed while others may either receive no narration at all
(spamming "CharacterName looks around" would be useless and noisy) or a brief
description of what they see from their perspective ("CharacterName climbs the
large rock for a better view"). There should be a global game setting for
whether players all share detailed narration (on by default), so they have a
shared experience, unless the GM needs to explicitly narrate something
privately. This is trivially implemented with one rule: if a player character
receives a non-private narration, all player characters see it. The GM doesn't
know.

## Observed Events

All characters present for an event should implicitly observe the results as the
thing that happend would simply appear in their chat history. This could be done
only through GM narration. It might be beneficial to also show certain tool call
results directly - for example Say should be passed verbatim to avoid the GM
making mistakes if we were to narrate characters saying something. Some rigid
combat mechanics and dice roll results would be useful to show for validation.
Some characters may be in a group but temporarily unable to perceive an event.
The GM needs to be able to exclude certain characters, and maybe even provide a
specific list of all characters in the group that should perceive something.
Perhaps a roll is even needed if something is difficult to perceive.

Once perceived, characters should have the opportunity to respond to what they
saw - both players and NPCs. This should happen at the end of a chat-turn. We'll
start by letting NPCs react to everything but we may need to tune things to
avoid explosions of reactions. See NPC Interaction.

Observed events are NOT separate objects/things in the code or database. The
message(s) already added to chats ARE the events we are talking about.
Observation is simply letting agents read it and running inference to choose a
response.

## NPC Interaction

There will be frequent times when NPCs may be present for some interaction and
occasionally they may need to respond. A response to something that already
happened is straightforward. E.g. after a character says something, all those
who heard it may make a tool call to respond. This could be a Say, but it could
also start combat, attack, anything - GM then accepts only if they can.

For simplicity I'm thinking this should be handled with an inference for each
NPC present asking whether they want to respond/act. They will have an explicit
tool call to do nothing and be encouraged to use it appropriately to prevent
explosions of response and high latency from all the LLM inference for every NPC
present. An idea for the future is to have the GM route these requests -
actually it already does with InterventionCheck. Responses may need to happen
before an action is completed.

Reacting to observations happens after a successful turn completes that produces
an observable event. If the server closes before NPCs react, they should still
react on next launch. My expectation is this could be handled with flags that
can be checked rather than scheduling jobs just for simplicity. If the producing
turn fails due to an execution error, any committed actions remain as rollback
would be overengineered. It wouldn't hurt if reactions don't happen since there
was a failure but I also wouldn't be surprised if an immediate server restart
makes the NPCs react to the committed actions (again, simplicity in code and
least surprise).

Some interactions may be preventable by other characters. For example, a
character may try to pick up some treasure and the GM could ask specific other
characters if they wish to intervene, which must happen before the action can be
approved. At first I was thinking this could implicitly reject the action and
the rejecting character's action (or reaction) could then be processed
separately in a new turn to avoid agent recursion/re-entry. However there are
some complexities this doesn't handle.

Some interruptions wouldn't make sense and we need tests to catch it. For
example: a player goes to pick up some treasure in a prison. A prisoner
interrupts the action, calling out "don't pick it up; it's cursed". The player
chooses to pick it up anyway, calling the Take action again. This time the GM
should not allow the prisoner to keep blocking the character's attempt as all
they can do is call out. A simple solution might be to add a committed flag to
actions that player agents would typically keep off.

A further example: a player tries to pick up a trinket on display in the shop.
The shopkeeper is standing next to them and says "hands off; that's not for
sale". The player tries again, this time committed. The shopkeeper should be
able to interrupt this with a physical response, perhaps requiring a STR or DEX
roll or even initiating combat. For simplicity the shopkeeper's roll could be
modelled as a melee attack action at the start of combat, with the option for
ending combat immediately after if both characters accept the outcome. Needs
play testing.

These examples suggest the GM can always make an InterventionCheck, asking
players if they wish to intervene and which action they will intervene with.
Their action then comes back as a possible intervention that the GM may approve.
This is a bit awkward because it stacks up two in-flight actions - one being a
reaction. A ConditionalApprove tool call could be interesting here, but it may
not be necessary. The GM can approve the reaction, wait to see its result and
approve or reject the initial action depending on the result.  A player who is
fast enough might succeed in picking up an item even if it is the start of
combat. The distinction is that a character intervening does not necessarily
stop the action, but tells the GM of the intent. A simple "please don't" when an
action is not "committed" could be enough. ConditionalApprove would make this more
rigid and avoid a possible causal mistake by the GM, but this needs play
testing.

## NPC Inference

NPCs can make regular actions, responding to heard conversations or world events
in a new turn or as a reaction to an InterventionCheck. For now inference is
chosen to conservatively include those hearing something said or seeing some
event. It can be limited - characters who did not hear anything cannot react.
Perhaps this could be modelled with a dirty flag in their chat history (or a
perceived-event flag if a general dirty flag is too broad), which allows them to
respond to any update at all. This may be a performance issue, and needs play
testing.

Example actions and reactions:

- DoNothing
- Say, with a 1-3 eagerness value (indicating they will do/say it unless another
  NPC has a higher value)

Ties are broken at random, unless the action is simply saying something in which
case all things said with highest eagerness can be said at once into the chat. I
was thinking that batch approval could happen but it gets complex with
non-overlapping listeners. Better to have the GM narrate that characters all
talk at once and then approve each Say one by one in any order. The key part is
characters will not have heard each others responses before theirs and that
might be useful to know in chat histories. Simultaneous response may even be
appropriate in combat as per Cairn rules but I haven't thought it through.

When an NPC does choose to respond, e.g. Say something, the process repeats to
allow a conversation to happen as part of a chat-turn. Many things could happen:
the discussion ends (implicitly when noone replies; obviously not an explicit
and overly rigid tool call - take this as precedence for implicit being better
than rigid rules), one character may start combat, leave the group
mid-discussion etc.

If multiple NPCs choose to respond, either replying to conversation or
intervening in some action, one of them must go first. What they say may then
change what others would do, so their initial responses would be cancelled and
they may instead respond to the NPC that did respond.

This needs careful planning as the chat-turn's call stack of tools may grow and
I'm concerned about limiting the depth. Simply saying something should be
considered an instantaneous event that completes and inserts a message into
present characters' chat history, not something that awaits a reply. This will
need some play testing.

Players probably need an explicit interrupt button to pause inference and
discussions while they type. This allows them to react quickly to things said
and even break an infinite loop of discussion. It could be seen as an equivalent
to asking NPCs if they want to respond - an implied "no" from the player unless
they press interrupt and make some action. This must not be exploitable
mid-combat. E.g. any attempt to take multiple actions should be explicitly
rejected by code and not even reach the GM. I had hoped to keep chat-turns a
stack that cannot be recursive, but interrupting means a player may say
something while their original tool call is still awaiting a response. To
prevent this I'm thinkin tool calls should be greedily resolved. Perhaps even
scheduling responses once the tool call returns all the way to the top. E.g. the
player tries to pick up an item (without the committed flag), the GM does an
InterventionCheck and an npc stops them by saying something, wanting to start a
dialog about it. The Say reaction is should be approved and the initial Take
call should be rejected right away. Then the discussion happens as a regular
follow-up outside it. The discussion does not happen as part of the Take call. A
player can press interrupt whenever but it should only take effect between tool
calls so the player cannot accidentally interrupt a tool call.

A core principle is to build the came around characters in general regardless of
who controls them, i.e. don't special case NPCs and PCs unless we have to.
Players and NPCs should be able to do and perceive all the same things. This
keeps the code clean and simple and the game fair.

## Dynamic Storyteller

These are currently ideas for the future. Not the initial version.

New NPCs can enter the story, perhaps as some others exit or die (purely for
performance reasons to balance agent chat processing time). Locations can be
added, new connections can be found or removed (e.g. a fallen bridge).

The storyteller may implant ideas in NPC chats or append to their
background/description. E.g. NPCs may need to react to player interaction or
other NPCs in more complex ways to make the story interesting. This can happen
organically with individual NPCs progressing their own chat history. However,
the Storyteller has opportunity as it is aware of the broader context and can
make decisions to make the setting and plot more interesting and fun for the
players. For example, the Storyteller may notice PCs preferring certain kinds of
play style and can increase the frequency and richness of the world in just that
area for them. NPCs going off the rails may also need Storyteller guidance to be
put back on track.

## Agent syntax and tool calls

Agent loop:
- Send conversation, instructions, and tool definitions to the LLM.
- The LLM returns either ordinary text or one or more structured tool calls.
- Application validates and executes those calls.
- Append the tool results to the conversation.
- Run the LLM again.
- Repeat until it produces a final response.

Agents can call other agents. Each agent has its own separate context. In most
cases agents have their own chat history that follow the same chat compaction
rules as all others.

In some cases action IDs are used to refer to and forward requests. This reduced
LLM responsibility forwarding arguments, allows for validation and also avoids
hidden/implicit state of "the most recent request" for example.

Agent calls can be recursive. E.g. the GM may be asked to approve some action
but in turn it may need to verify with the Storyteller, receive the response and
then return the approval result.

Recursion must be a tree. It is an error for an agent to call another already in
its stack. Errors must propagate all the way to the top. Silent failures and
default values are strictly forbidden. This goes for production too! If
something fails the end user gets the full error stack complete with context and
details of what happened so they can report it. Errors should encapsulate the
context of their stack as they propagate so everything is trivially traceable.

## Chat compaction

LLM context is limited. When the total chat history token count is greater than
some threshold, a portion of the chat history must be summarized/compacted:

- Before: [summary_0, chat_0, ..., chat_n, chat_n+1, ..., chat_n+k]
- After: [summary_1, chat_n+1, ..., chat_n+k]

Where the number of raw chat messages after the summary (k) must not exceed some
threshold (message/token/character count). I.e. k is the number of messages to
keep. We may need to reduce it, even to zero in extreme cases, to handle very
large messages that would block future inference. Ideally k would be based off
token count, but I don't think we can know that without wastefully tokenizing
the messages. For now I think halving on failure is a simple solution, plus a
log so we know when a misconfiguration has made failures too frequent.

The ideas being:

- Compaction is expensive, so do it infrequently
- Keep some raw chat history after the summary as this is likely more important to keep accurate
- Compact as much as we have to to stay under our memory constraints.

This must be done with care so that the summary only summarises the portion of
chats that are compacted (summary_0, chat_0 through chat_n). I.e. for the
compaction operation, the LLM should not see newer chats than those being
compacted.

The actual summary message creation inference must of course be made by the same
agent (i.e. its chat history) with its same normal system prompt so that it can
see what is typically expected of it. It must be aware of what will be compacted
and lost and what will not. Basically be direct and honest with the instruction.

The Before/After examples above is what the model sees, not what is stored or
replaced. Nothing is deleted or moved: the database keeps every message forever
and a summary only changes which of them are selected for future context. For
the debug viewer it would be convenient to see the summaries inline in the full
history of all chats, but of course the model would never see this.

Compaction builds a one-off request from the range being compacted plus a
summarise prompt, and its output is stored as the new summary. The prompt
directs/describes what to summarise. It needs to implicitly know what
information will always be static and up to date, what will be lost and most
importantly which information is important to keep. Many interactions in the
chat are temporary and would not need recording, but some are not. This will
likely need gameplay testing to optimize.

The compaction threshold is likely triggered right after an agent emits some
output rather than before, as this is when the token count is first known.
However, it should happen semi-asynchronously so that the LLM's result can
immediately be used. E.g. if a player's agent replies to the player and must
immediately compact, the player will see the agent's response and can start
typing straight away. Obviously the agent's chat would block if another call to
it comes in before compaction completes. Moreover, we expect to run on a single
GPU so this would not be async with respect to other LLM calls. Ideally we
should process all agents chats, queueing compactions and only block on
compactions on next calls to that agent. Doing this means recursive agent calls
that all happen to compact after returning won't have to finish compaction
before the player(s) see the final response.

- Ideally any chat increase implicitly checks the threshold and schedules
  compaction, but this would require tokenizing and it might be worth avoiding
  that and checking the threshold after each inference. A consequence is
  overshooting input threshold before inference, where we would take the
  corrective steps below and re-run inference.
- Compaction runs lazily at the next free moment (e.g. as soon as control is
  returned to the user)
- If compaction has not completed before a chat needs another inference,
  compaction happens inline immediately.

If the size of the messages are too large and we cannot inference anything with
them, compaction should take care of it. However, compaction must reduce the
total input such that we can inference successfully. If the number of raw
messages kept is too high or the message size is too large, we must reduce the
number of messages kept.

If the threshold is overshot when compacting and we cannot even fit the input
anymore, we must reduce the amount we compact and summarise. For example, lets
say we would like to compact [summary_1, chat_0, ..., chat_n-1] but it doesn't
fit. We can instead keep chat_n-1 as raw history, or chat_n-2 or however many we
need. As long as we can compact [summary_1, chat_0] we have shortened the input
and can iterate until back under the compaction threshold. Slow, but at least
doable in a fixed GPU allocation and it saves us from the occasional giant
messages pushing us past both the threshold and input limit in one go.

Ideally compaction fallbacks are only needed in rare cases of very large
messages, but a misconfiguration may also trigger it so we need logging for
feedback and clear entries in developer mode for when it happens, directly
linked to what caused it.

## Note Editing and Search Tools

The GM and storyteller must be able to update world state and keep notes on
objects. This is because the LLMs cannot possibly keep reliable game state in
their context and instead must rely on the application keeping track of things.
An important example is character locations, or rather their description within
a Location. This aims to give the GM and storyteller complete freedom to invent,
but adds tools to help it be consistent and not hallucinate. LLMs must also be
able to search and access information hierarchically. Local models with limited
context will rely heavily on tools for iterative lookup and search.

Much like coding agents editing a file, notes may get bigger than LLMs can be
expected to reproduce faithfully.

Test options and pick one or a combination that works best:

- Provide line range replacement
- Provide paragraph index replacement (risky as the index could trivially be wrong)
- Maybe add a review stage, where the model gets to look at the result, or maybe
  some small context around the replaced region for verification and can undo
  it. Actually lets not start with this.
- Store notes as key/value pairs and the whole value can be overwritten.
  Actually this sounds pretty solid.
- Database search for specific fields.
- Text search, much like grep or maybe SQL.
- Find/replace like sed, within a text entry.

Better yet, (to coding agents) follow the direct file editing tools you already
have.

What happens when notes get too big for context? Providing a list of note names
and a query tool relies on agents knowing to query the name and they might miss
things. A structured hierarchy of text might be interestin, but LLMs are already
trained well for searching and editing text files. Setting a hard limit on note
sizes will be important to maintain memory constraints. Tools that add more
simply error out and other tools could report the current budget after edits.
Something to explore.

One idea is to explicitly have a two-level hierarchy where notes is a top level
header and list of subnotes with fixed size descriptions/names that is always
given to the GM; then the GM has tool calls to read or search within the body of
each note.

- Simple descriptions just use the header as a single note
- As it grows, subnotes are added and the header organically becomes a top level
  description
- Subnotes can be much larger and have many details that are accessed
  infrequently.

Some subnotes belong on multiple objects. For this we introduce a shared
subnote. This is either a separate type or a subnote that is linked by multiple
objects. Either way, agents should be able to manage linking and unlinking
subnotes. The other objects linked should be visible as context when loading the
full note. Agents see that it it a shared note as opposed to a regular note even
before loading subnotes.

We may want to introduce a way to archive inconsequential subnotes, maybe also
when they become old/stale or when there are too many.

## Consistency Checks

Unproven future idea to test: would it be useful to regularly inject a question
to the Storyteller (and maybe the GM too?) asking if all game objects are
consistent with the story. Asking small models this sounds risky, especially
asking them to make changes.

# Game state

Game objects
- Character
  - Name and ID - the ID is charN where N is a small unique number
    calls to uniquely identify the character
  - Character sheet info
    - Core stats
    - Includes a background/backstory that the storyteller typically writes.
      This is private and not visible to other characters. It should guide how
      NPCs behave.
  - Current intent action, end time and check time
  - Next ready times for short combat-length actions (combat-moved and
    combat-action, etc.)
  - InteractionGroup - both a reference to the group object (implying the
    location ID) and a string description the exact position within the
    location, e.g. the player has climbed a tree at the south of the clearing.
    Any number of players can be part of a group and individual players can have
    their own group. Players must belong to exactly one group at any one time.
    This will be used by the GM to share GM-facing character context/chat
    history. E.g. when the party enter an ambush, all PCs and enemies merge into
    one group/chat that effectively has its own GM.
  - Equipped/held and worn items matching Cairn rules - e.g. one one-handed, one
    two-handed, two one-handed weapons, armor
- Player characters
  - Character
  - Player-specific character sheet info
- Non-player characters
  - Character
- InteractionGroup - temporary character grouping; empty groups are invalid
  state
  - Name, e.g. "Player party" or "Goblin ambush" (Not sure if this is required
    TBH; handy for developer mode but I may remove it later)
  - Location ID (no sub-location position description since groups cannot move;
    they only define interacting characters). Groups do NOT describe where its
    characters are; that is the job of the sub-location description on each
    character. This location ID is on the group just to force all grouped
    characters to be in the same Location.
  - Travel Connection ID
- Location - a coarse area and coarse container; not a specific spot
  - Type - an unstructured string, e.g. "city", "river", "dark wood",
    "clearing", "road".
  - Description - details everything characters can interact with
- Connection
  - Name, e.g. "North Gate", "Darkwood Trailhead" or "Basement Door"
  - Connecting location references {A, B}
  - Description of the transition/connection. It could be the start of a path or
    road where A is the north entrance to a city and B is the south end of a
    road to another city. It could be the door to a tavern within a city, or its
    stairs to a mysteriously large basement. It may even be trapped.
  - Hidden - boolean; if true, the connection is not widely known and it is up
    to the GM to provide the ID during narration. The ID is visible to the
    player agent but rendered with the connection's name in chat.
- World state
  - Summary - written by the Storyteller at world creation and contains lots of
    spoilers; much larger than storyteller notes and also editable
  - Initial prompt (just for record; unused except for initialization input)
  - Storyteller summary
  - Next free action ID to allocate from
- ItemType
  - Description
  - Relevant stats, if weapons/armor etc. (type safe/structured)
  - Bulky/Petty flag, used to consume zero or 2/10 inventory slots
  - Two-handed flag, only applicable if it can be equipped
- Item
  - ItemType
  - Location ID or Character ID and description - could be in a character's inventory or at a
    location in a locked/trapped chest
  - Unique Description - optional.
  - Storyteller trigger?
- SpellType
  - Description
  - Relevant stats (type safe/structured)

There could be an Item object with a Location|Character reference, and/or a
fixed player inventory. Probably the former, since it'd be stored in the
database, keeping the player inventory as an implicit query and making sure any
modifications are implicitly validated to maintain inventory type/limit
constraints appropriately.

Per Cairn rules, players have 10 inventory slots (but some items consume
different amounts). When above the limit their effective HP is zero (this
doesn't update the current HP, but damage taken uses the effective number)
making any damage taken risky.

Rust union may be beneficial for handling/processing items.

All game objects, including the World, will have a GM notes string for short
term dynamic state. The GM will be encouraged to edit these frequently to track
where characters are, whether there are applied conditions or rules it should
follow. This becomes state fed into the GM prompt separately from its chat
history.

Similarly, all game objects, including the World, will have Storyteller notes.
Most importantly, this allows the world to evolve. E.g. a player asks a question
which is yet to have an answer. The Storyteller creates an answer and records it
so that it stays consistent as the game progresses.

The GM may see the Storyteller's notes on objects at the location, but cannot
edit them. It is up to the GM to maintain consistency with whatever the
Storyteller decrees. The Storyteller should not see the GM's notes or it would
be overloaded with unnecessary detail.

## Game turns and time

(*There are RPG game-turns and LLM agent chat-turns which are separate)

Many TTRPGs have concepts for time passing and separate time progression
handling for in-combat and out-of-combat play. I initially thought I'd follow
this but I don't trust the GM LLM to handle this well. In genreal, time needs
fair and realistic time progression, action opportunity, limits to avoid
exploitation yet preserve intent and causal ordering.

For this game I will attempt to merge combat and out of combat time progression,
forming a superset of rules but trying to keep things simple and intuitive.

- Characters can have a current non-combat intent action with an end time, e.g.
  travelling, waiting, preparing, shoppoing, training, sleeping etc. These are
  more organic, decided purely through text and assigned a duration by the GM,
  which implies an end time. They begin and are observable immediately but only
  complete once the end time is reached. They are also interruptable. When they
  end, or when interrupted, we run GM inference, asking it to apply the effects
  (fully, partially or none at its descretion, with whatever consequences made
  using tools available to it). Note that when the GM changes the activity we
  might need to queue inference for the results of the current activity and the
  start of the next. We special case groups with all characters having an
  identical activity with the same end time and have the GM apply effects to
  them all - this is largely to handle whole-group travel through Connections.
- Characters have combat action resources that may be done in parallel. These
  include the standard Cairn one combat move and one combat action per turn. It
  is 10 seconds, the shortest increment of time; the above intent action must be
  longer. We will add dialog initiation to this to make the game progress. These
  happen immediately and in the order their tools are called. Each has a
  next-ready time to prevent duplicates per combat turn. Since characters may
  choose up to one of each in a combat turn, characters must call an EndTurn to
  signify they are done making them.
  
These actions may not be mixed. Choosing a combat move, combat action or
initiating dialog would break any longer non-combat action, interrupting it.

There is no combat mode, but ordering within a group is defined by all group
members making a DEX save the first time they begin making short combat-length
actions. I will divert from Cairn rules here and make it a DEX roll that becomes
initiative so we have more strict ordering. This is because for simplicity there
are no defined "sides" - players could start attacking other players, although I
don't expect them to.

Perceiving an event gives PCs and NPCs an opportunity to respond under the
existing response rules. Neither receiving that opportunity nor choosing a
response automatically interrupts their current activity. The activity continues
unless the chosen response is incompatible with it, the character abandons it,
or circumstances make continuing impossible. Being knocked unconscious, for
example, interrupts an activity regardless of the character’s preference.

Many actions, such as Look/Investigate/Open, require the GM to return how
much time until that action would end.

There is no explicit global game time. The code instead keeps track of the next
idle time (i.e. earliest ready-time after any current actions are completed) of
all characters within each group and runs inference or waits for players to do
something in order. Thus, the end-time and next-ready times implicitly drive
time. Game time progresses as players make actions and NPCs run inference to
keep up. To stop one player blocking gameplay a timeout will be built in where
they automatically do nothing/skip their turn. They may be logged out for being
AFK after some number of timeouts pass.

I would like players in particular to be able to make actions in parallel, but
one player shouldn't be allowed to keep doing things indefinitely. One idea is
to allow a single turn ahead in parallel before forcing players to catch up.

It would be interesting to allow groups of characters to get a few in-game hours
out of sync. This would mean we could delay processing NPC groups until players
are idle and make the game more responsive. It probably wouldn't matter much to
jump time forward when groups merge for the older group either.

Player chats could have a greyed out send button in their chat until they can
take a turn. They may still pre-type what they want to do. Then again, allowing
characters to chat to their agent out of order and queue up an action would make
the game faster, but adds complexity so save this to try later. Obviously when
doing something for an hour they should not be allowed more actions until that
hour is complete, or they are interrupted, or decide to stop what they are doing
and do something else. Another thing to try would be to allow asking GM and
Storyteller questions. This may trigger note updates, quantum resolution style
out of order mid-combat. That's probably OK because the duality collapse just
happens earlier than later. Not sure how to handle the UI there though because
the chat may or may not be a question. Something to decide on later.

When time advances, main NPCs in other locations may get a chance to take
actions, chat, organise and plot with other NPCs. While rare, this could allow
NPCs to suddenly enter a location, for example arrive at an encounter along a
path while players are there. This would be a merge of two character groups.

If the time of day changes such as sunrise/sunset/darkness, the GM should
narrate this to all characters in the group. Time of day may in turn affect the
difficulty the GM decides some actions such as perception checks should be.
Obviously noticing stuff in the dark is harder.

When one player does something for a few hours, another player may get many
turns to do something while they wait, e.g. have a conversation with some NPC in
the same city/town. If a player goes shopping for a new sword for a morning,
other players should see the narration as they wander off to the shops and then
their agent should ask them what they want to do in the meantime. They may do
the same, wait, whatever.

# Tool calls

Many tool calls will have a short description that the player agent sees. When
used, the GM can be provided with an extended version from the rulebook about
what must happen next. This prevents the GM's context from being overloaded with
the entire rulebook text for all actions. For example, when a player attacks the
GM will receive the weapon description and relevant rules from the rulebook to
resolve the interaction. The same idea can be applied to certain tool results,
where additional context and rules can be added on a need-to-know basis.

Tool results are generally just the result/side effects of the tool call. Think
return value when calling a function. Confirmation to the agent about what
actually happened.

Many tool calls imply a roll will be made. Rolls are made by rust code, not
LLMs! When implemented PC rolls will be made in the UI by players clicking a
"roll" button - this is purely theatrical.

All tool calls should actually use snake_case. I only used camel in this doc as
a mild convention make references to special names distinct.

## Character creation actions

See [character
creation](cairn/second-edition/players-guide/character-creation.md) in Cairn
second edition.

- ChooseBackground - returns the list of available names
- RollBackground - if not choosing a background; the agent offers the player a
  choice
- ChooseName - may require storyteller approval; if rejected, the storyteller
  must suggest alternatives that fit the story
- RollHitProtection
- RollAttributes
- RollTraits
- RollBonds
- RollAge
- ReadyToBegin - called when the player has finished character creation; rust
  validates the character sheet is complete and the storyteller is called to
  give either an exicting group to add the PC to (more common) or a new group,
  location ID and character location description

ChooseBackground and RollBackground are only available when the Storyteller is
not being used, e.g. during initial development (see An initial proof of
concept).

If the storyteller is active, each roll must be approved by the storyteller,
which may add background-specific modifiers if the story calls for it. The
storyteller may add some background narrative to the result that directly or
indirectly explains why this happened to connect the character with the story.

## Character actions

- DoNothing - a common reply to a request to intervene or respond to a question.
  Kinda similar to Wait, except wait has an implied duration.
- Move/CombatMove - the character describes going to a new position. The
  CombatMove is a fixed short duration action with an implied short distance as
  per Cairn movement rules and is only available if the implicit now time is at
  or after the combat move's next ready time. The regular Move routes to the
  character's long form intent/activity, may be much further away and typically
  takes longer. For Move, The GM adds the duration when it approves, being
  consistent with the described layout of places within the location in the
  location notes. The GM narrates how far the character gets if not all the way,
  anything they see along the way if applicable and the scene once they arrive.
  To support possible interruption or interaction along the way I'd consider a
  wake-up-and-check time set by the GM's approval that runs inference for the GM
  before the final activity duration is reached. Maybe another group is between
  the character and the destination and the GM needs to see if that group is
  still there mid-way. 
- Travel/Follow - like move, but takes the argument of a Connection. Note that
  Connection IDs are not always initially known to characters and may need to be
  discovered. The GM should disclose  First, other characters in the group are
  informed of the action and asked if they will stay or follow/join with Follow
  or attempt to prevent travel, verbally or with force with an action. This
  behaves just like InterventionCheck and may be committed or not. If movement
  is possible at the time and no other characters object, the GM approves the
  action with a duration implying when travel will complete and a text
  description of travelling which is assigned to the characters' current
  activity (i.e. a forced/implied ReplaceActivity). The GM narrates the
  character(s) beginning moving to the connection in the current location. The
  group is split if some characters stay, but this happens after narration is
  delivered. A special travel Connection ID is assigned to the group. Note that
  any time a character's activity is interrupted we clear the group's travel
  Connection ID to prevent accidentally travelling without all characters in the
  group being able or ready. The actual travel happens in the GM's GroupTravel
  call after the end time is reached and the GM handles the completed activity.
- Say/Whisper - text to be said that may include descriptions of how it is said
  and the adressee(s)/to whom (up to the character agent; they just need to know
  how it gets shown to others). The character agent may need to translate a
  general desire into a specific sentence. E.g. "I want to ask if the bartender
  has heard of any unusual events recently, but discretely" -> "PC-name asks
  BartenderName in a low voice: Hey NPC-name, have you noticed anything unusual
  recently?". This must pass GM approval (i.e. unless they were incapable of
  speaking). The GM may provide an optional list of characters who overhear what
  was said (or who can't overhear), otherwise everyone in the group hears.
  Whisper is a Say but takes specific characters to whisper to.
- Lie - the same as Say, except the speaker and all characters who hear it make
  a WILL roll. Those that pass receive a canned note saying they think
  Speaker-Name may be lying. This opposed check diverts from Cairn rules, but
  fits the game mechanics here better. Player agents must confirm with the
  player if they intend to be lying before making this tool call if there is
  possible ambiguity. NPC agents must use it appropriately/honestly.
- Attack - using a particular equipped weapon(s). Only available when ready
  (can't attack twice per round) and updates the combat action next ready time.
  If approved, the GM should add any weakness/advantage flags and modifies
  required by Cairn. Damage rolls and effects are handled by the game code, not
  the GM. We'll initially diverge from Cairn by having attacks apply damage
  immediately and ignore group attack rules but we may change this later. Dual
  weild uses the highest roll. The result is visible to the GM and the character
  receiving any damage. The GM then narrates the result without giving away the
  numbers.
- Retreat - implies a DEX save; the GM should let the character Move/run without
  consequence only if successful.
- Equip - equip an item from the character's inventory. We could require it to
  consume the character's combat-action so it can't do both in a turn, but can
  skip that for now. Replaces currently equipped items in its required slot(s).
- Give/Drop/Place - initiates an item transfer. If placed/dropped at a location,
  the GM must approve and provide its new location description with the
  approval. If to a person it must be accepted. It may also be contested, e.g.
  when a character tries to leave something undesirable at a location. The GM
  may choose to not reject a committed drop as it's hard to force a character
  not to drop something, but it may still lead to combat. Dropping an item
  clears its equipment slot if equipped.
- Take/Request/Pickup - sends a request for an item; if from another character,
  the GM may forward that request to the character's agent for approval. If it's
  from a PC, the player's agent must ask for player approval. The triggering
  character agent receives both the timeout error and the narration that the
  other character just stands there motionless.
- SplitItem - item ID and text description of what the character wants to do to
  split an item. If the GM approves, it passes two ItemTypes that the code can
  then instantiate, replacing the split item atomically. Could be used for
  dissassembly, decanting/portioning.
- CombineItems - item IDs and text description of what the character is trying
  to do to combine them. If the GM approves, it adds the reulting ItemType
  produced that the code instantiates, removing the input items atomically.
  Could be repairing something with a consumable or combining halves into a
  whole.
- Accept - a character's agent must approve an item being given to them or taken
  from them. If it's a player character, the agent would ask the player if they
  accept and make the returning call appropriately.
- Look/Investigate/Open/Gesture - more of a catch-all chat-with-the-gm where the
  GM may update world state as a result. The character agent may want more
  information about their surroundings from the GM, to clarification something
  previously said or to actually spend time searching for something. The GM may
  additionally require a save or advance time. The GM may reject the request
  saying that that this is the middle of combat and would cost an action and may
  leave them more vulnerable to attack if the choose to proceed. The player
  should be able to acknowledge this and make a second request to proceed
  regardless. Note that this example is a rejection with a suggestion followed
  by a retry with an acknowledgement. The GM LLM must be capable of performing
  this little dance as it will be common during play and custom situation
  resolution. There is no structured "retry"; my hope is that the GM agent will
  recognise the retry, particularly if its prompt implies this proceedure and
  the player agent's prompt suggests to include the text "risk
  aside/nevertheless, spending the action to...". An alternative would be a
  separate confirmation dialog.
- AskGM - a call to ask the GM a question about the game rules or the situation,
  such as "what time is it?" or "how many enemies do we see?". Not used to
  interact with other characters (that's Say, evnen when asking questions to
  other characters). Generally the GM should reply only to the asking player.
  However, the question may trigger the GM to make some declaration about the
  situation which may need to be narrated to other characters. E.g. saying to
  the player party how many enemies they see.
- Wait - waits a given amount of time. EndTurn is the combat version. This could
  default to waiting to catch up to world time (e.g. waiting for another PC to
  finish doing something). Once complete, the GM should narrate the wait, e.g.
  what they saw while waiting.
- EndTurn - sets next-ready time for all combat length actions to at least 10
  seconds from now; if no move/act has been done this is effectively a wait for
  10 seconds; otherwise it signifies an unused move or act is not going to be
  used this round. A future idea is to add a combat-length Delay call, but
  not for now.

Many have duplicate names for similar actions, like Say/Whisper/Lie. I'd ideally
like these to be separate tool calls to help agents use the right one. However,
schema gets duplicated for each, which is exceedingly dumb, so the
implementation may need to merge them and have an enum to distinguish until we
figure out a better way. We really should do this soon. The problem is that in
practice LLMs do respond better to separate tool calls particularly when
optional arguments are involved that can change the meaning - LLMs will often
unnecessarily fill optionals.

The Give/Take actions are a formal way to let rust transfer items in the world.
The idea is to avoid the risk that the GM fails/hallucinates and an item is
duplicated or lost.

On multiplayer party movement. Having individual players Travel would suck.
Ideally the first PC to Travel from a location results in other players being
asked if they want to stay behind with a one minute timeout (making the default
keeping the party together). Then travel can be performed as a group with the
GM's narrations broadcast to all those traveling. To make this happen, the
travel request could include a list of characters to travel with that the player
agent populates. Other players in the list get the chat request where they can
say they'll stay. NPCs could be included (they would need to accept the implied
invitation to join the party). Icing on the top: if any character declines to
travel, the original player should have the option of aborting travel. I need to
decide if we have a confirmation dialog for this. The simple solution is any
player rejection propagates and the player must ask again, this time
specifically excluding those that rejected. Then we have an awkward duplicate
ask for staying behind for the players who are included in travel the second
time too. Maybe auto-dismiss if they haven't added anything to the prompt since
the previous question was asked?

### NPC character actions

- BePersuaded - during normal conversation between characters, the NPC character
  agent may call this, with their own chosen difficulty modifier. It takes the
  persuading character as an argument which defines the WILL roll made. This
  makes character stats meaningful and adds a little randomness to the
  persuasion.

Saves to persuade/convince an NPC to do something needs careful handling as NPC
agents are their own entity. The first idea that comes to mind is to skip the GM
entirely and have the NPC agent initiate the roll. We would include the in NPC
agent prompts that they are an NPC and when someone is asking something of them
they should make a tool call to decide if they should be convinced. I added
BePersuaded. They are in charge of adding the difficulty modifier, which could
be implicitly affected by previous player interactions. The reasoning is that
agent's chat history has the ideal context for whether they really would be
convinced. They see the roll result and a "you have been persuaded" or not, as
the case may be.

## GM tools

- Approve and Reject - single response to accept or reject a characters's
  action, given as an argument to the tool call. The result applies immediately.
  The GM gets to see the result of whatever they approve, including failures or
  errors, as it may affect future decisions. If rejecting, the GM must give a
  reason so that the caller may try something else. Approval may be conditional
  on a Save, which may be implemented as a modifier to Approve (see below).
- InterventionCheck/TravelRequest - called with an action ID and character(s) as
  arguments, who are then each requested if they wish to intervene before the
  character makes this action. Regardless of whether the action is committed
  (not tentative) or not. E.g. if the situation implies the character may stop
  if requested their agent should not set "committed" and the GM may reject the
  action if another character intervenes. If characters are in no position to
  prevent an action and the player has made it clear they're going through with
  it then the GM would Approve the action and possibly Reject the reaction (e.g.
  if it were an invalid physical attempt). The GM may call this before approving
  actions. Depending on how reliable the GM is, we may tie it explicitly to
  Approve and auto-deny if any character intervenes. Needs play testing.
- Save - makes a character roll a given stat to pass a check, defend against
  something etc. For example when the player wants to look for something, the GM
  may make them save to find it. The save roll should take a very short string
  saying what the save is for. The GM may apply difficulty modifiers. Not to be
  used for persuasion (see BePersuaded). Actually, this might fit better as an
  optional modifier to the Approve call(s). Needs testing.
- SpawnItem - the GM may create items and loot on-the-fly. As an example, the
  act of looking for loot may remind the GM that some loot should exist, but
  only if the players succeed a check. Creating an item after-the-fact is fine
  as long as it makes sense for it to have existed all along. This tool call
  must be approved by the Storyteller or it is rejected with the Storyteller's
  reason and the GM must decide what to do differently.
- SpawnNPC - if combat is too easy or there's a skeleton hiding in a chest, for
  example, the GM may use this to request a new NPC be spawned at the location.
  Like SpawnItem this must be approved by the Storyteller.
- TakeDamage - characters may take environmental damage. For example from traps,
  falling, burning etc. This is strictly separate from damage from attacks and
  allows the GM to create more interesting obstacles and situations. Affects
  attributes, commonly STR, per out of combat Cairn rules; may add HP but only
  if there is a need. Whichever, the current and maximum are recorded. The
  damage roll and possible save are programmable and decided by the GM, also
  whether armor applies. The GM should be aware of how much damage would be
  lethal and know that they need to have presented sufficient warning to players
  about consequences before applying this.
- RecoverDamage - the GM may heal a player up to the character's maximum - HP or
  attributes - after appropriate rest or treatment.
- MoraleCheck - as per Cairn rules, the character(s) make a WIL save to avoid
  running away; handled by the code but visible in the characters' chat and the
  GM's. This is a rare case of a tool only affects NPCs. The GM does not know
  this. PCs do not see the roll and nothing happens. If any NPCs fail, their
  next turn is prefaced by an *instruction* in their chat "As per game rules you
  failed your WIL save and must flee combat."
- ReplaceActivity/UpdateActivityCheckTime - sets a character's intended long
  form action. This could be used by the GM to mark a player as being knocked
  out or paralyzed for some time. The GM can then reject attemts by the player
  to do other actions. If there is already an activity running, its end may need
  resolving first. To avoid agent invocation recursion I'm thinking we have the
  tool queue the replacment and tell the GM that it is queued behind resolution
  of the existing activity; that it will have two follow-up
  instructions/inferences/turns to first resolve and then another to narrate
  (unless NarrateNothing) the next action starting. The wake-up-and-check time
  idea may not fit for many actions. In most cases interruption is handled by
  the event that caused it. Characters moving is one activity that necessitates
  checks along the way and is unique in that characters are doing the activity
  that can initiate the interruption. Maybe there are others but I haven't
  thought of them. Nevertheless the GM needs to be able to update the next check
  time for long move actions.
- AddEffect - appends a GM written effect to the player with a duration and
  implied end time; vaguely similar to a GM note and the current long activity.
  The GM must resolve the effects when the duration ends, if any, and then it
  gets removed. Useful for example when a player recieves a lasting injury that
  the GM needs to remember to apply modifiers for later, scars etc. We probably
  need a indefinite version too to handle lasting effects that require explicit
  actions to remove. Action blocking effects such as unconscious may still use
  the long term action slot instead of an effect.
- RemoveEffect - prematurely removes an effect from a character, e.g. if they
  heal, sleep, whatever the GM deems appropriate.
- AddFatigue/RemoveFatigue - adds/removes fatigue points per Cairn rules,
  immediately affecting inventry space and possibly causing the character to
  drop items. Could be random (non-eqipped first). Ideally they would drop at
  the feet of the character and we may be able to copy the character's location
  description and prepend "dropped from character when they were at ..." or
  something like that; otherwise the GM would need another inference to say
  where the item falls. If we did then the GM could choose the item(s) which
  might be better than random.
- GroupTravel - Used by the GM to move a group of characters who have arrived at
  a Connection to the Location on the other side. Only valid if the group has a
  travel Connection ID set. Both the Connection and Location on the other side
  must be provided as context to the GM while the group has one set. The GM
  should narrate what the characters see when arriving. It could be a door to
  another room or the entrance to a city, just for example. The call takes a new
  character location description to be given to all characters on the other side
  at the new location, replacing the current one(s).
- UpdateStoryteller - send the Storyteller a text summary of some
  event/interaction/resolution that just happened or completed, letting the
  Storyteller make actions, update notes in turn. Any GM visible changes the
  storyteller makes should be included in the tool's result. I.e. notes and
  changes to characters in the group, location etc..
- MoveToInteractionGroup/SplitInteractionGroup - takes a list of characters to
  remove from the GM's group, a target group ID if MoveToGroup and new names for
  the current and target/new group. Used when one or more characters move away
  from a group, out of possible interaction range. Groups created by splitting
  are created lazily and only resolved once the game time of all characters
  catches up to the time the first character created the group. The intent of
  this is to batch the actual split action for all characters that follow the
  initial character moving away from a group. Merging groups is always handled
  by moving characters in the current group to the target group. A shortcut to
  specify the whole group rather than individual characters so far went unused.
  Lazy group movement may solve issues where greedy execution prevents narration
  of the action that caused the group change getting to all the characters
  involved.

Saves could be rolled immediately by rust code. Character agents do not roll or
resolve saves. If a player's character is making a save, we may want to add an
interactive roll feature to the UI.

Trapped chest example. The storyteller leaves a note on an important item saying
it is in a hidden and trapped chest in a hut at a location. When the player uses
Move to enter the hut, the GM uses Save to have the player to notice a chest
poorly concealed by a cloth. When the player tries to open the chest, the GM
makes them Save again to detect the trap and rejects the open request if they
succeed, with the message that they notice a trap and stop before proceeding. If
they fail to notice the trap, the GM uses TakeDamage as the penalty, unless they
can roll a DEX save to jump out of the way in time. When the player finally
opens the chest, the GM describes the item they found.

## Storyteller and Questioner tools

During the initial world creation stage, much like character creation, the
storyteller has access to the following tools. It will be prompted in a loop to
complete and question/review steps until the Questioner is happy. For object
creation stages the Questioner and Storyteller should be given stats in their
context to help them know what might be missing, for example connection, npc and
item counts.

- CreateLocation/Connection/NPC/ItemType/Item - initial attributes and details
  for all fields must be given in the tool call. NPCs must have a group - either
  existing or created with their first NPC. It may be cleaner to default NPCs to
  their own group named after the NPC (location given at creation); then have
  the storyteller group in a follow-up call.
- UpdateLocation/Connection/NPC/ItemType/Item - Just like create, but
  supports replacing individual fields without specifing them all. 
- DeleteLocation/Connection/NPC/ItemType/Item - flags them as deleted and
  filters. We don't want to let agents be actually destructive, ever. Still
  findable in developer mode, but default filtered out. I'm tempted to leave out
  DeleteGroup and have groups implicitly delete when the last NPC is moved or
  deleted.
- GroupNPCs - takes a list of NPC IDs, new group name and a location ID and
  sub-location description. The sub-location description is written to all NPCs,
  avoiding the risk of changing their location without updating the description
  of where they are in that location. It must be made clear to agents that see
  group tools that a Group groups interaction and is NOT for making categories
  or generally grouping them outside of pure interacting groups of characters.
- Storyteller notes text editing tools (See "Game state" section)

We may need to create some prefab ItemTypes to make it easier for the
storyteller; not sure yet.

It would be good to have the storyteller return a summary result of the updates
it intended to make in its final turn message. This should include any
misunderstanding or rejection and the Storyteller must be aware that no action
when the request doesn't make sense is perfectly acceptable provided a reason is
given. The Questioner could also receive a summary of changes from the code to
help corroborate the result text.

Validation must include making sure locations are fully connected, necessary
fields such as the NPC background, motives etc are populated. ItemTypes have
Items. Some validation is implicit, e.g. you can't have an item that is not at a
location or in a player's inventory. These will already be instructions to the
GM but we validate what we can and give the storyteller a chance to fix/update
things.

During world generation the storyteller should be given instructions to
highlight character names, important items and locations with special syntax. We
should then parse this and remind the storyteller which it has not created. This
is non-blocking reminder and the storyteller will be explicitly instructed to
ignore those it ultimately decides do not need to exist. We help it; we do not
force things. I.e. do NOT use these markers as a definitive list.

The Questioner can only read/review world objects, ask questions or make a tool
call to say it is satisfied. It does not get access to any of the storyteller's
answers or chat history. All it can see is the elements of the world that the
storyteller creates. It then must use one of the following structured responses:

- AskQuestions - the world generation phase is implicitly incomplete and the
  questioner must indirectly ask a question that invites closing the gap. As
  though a reviewer skips the complaint and jumps straight to a clairfying
  question that gets at the core of the remaining issue(s).
- WorldSummaryComplete - asks the Storyteller for the world title, saves it and
  the summary, them prompts the Storyteller to create all world summary objects.
  The Questioner then sees the result, all created top level objects (those not
  accessible indirectly such as an NPC's items - those are part of the NPC and
  not top level) are listed with a flag for whether the object is Reviewed or
  not (e.g. shown in the system prompt) and it can continue questioning to
  review the created objects. I would hope the initial questions could catch
  missing objects that the Storyteller forgot or even spurious ones it added.
- ReadObject - shows the full object details, e.g. an NPC and all its items. The
  intent is to allow the Questioner to review objects one at a time and not get
  overloaded with context for all objects the Storyteller makes.
- MarkObjectReviewed - sets a flag with the provided argument (true or false)
  for the object being reviewed and ready for play. The intent is the Questioner
  manages its own notes for what still needs reviewing. Everything must be
  reviewed before completing the world generation phase. If any object is
  modified by the Storyteller, its Reviewed state is reset to false.
- CoreObjectsCreated - verifies all objects have been marked reviewed. If this
  is a simple world without an extended summary and detailed objects, generation
  ends here. Otherwise, inserts a canned message into the Storyteller chat to
  say the extended world summary now begins and describes its purpose. The
  Questioner is given the same and prompted to first ask questions that result
  in the initial extended world summary being well written and follow up
  reviewing until complete.
- ExtendedWorldSummaryComplete - saves the extended world summary document and
  prompts the Storyteller to create objects for it, much like above. The
  Questioner then begins reviewing the new objects, comparing against the
  extended world summary.
- DetailObjectsCreated - verifies all objects are reviewed, ends world creation,
  marks the world ready and implies play can begin, but does not start play
  until a player joins. Like other phases, we insert a message into the
  Storyteller chat so it knkows this is where the world is marked complete.

Once the game is in progress, the storyteller gains:

- EndWorld - concludes the game for all players with a text narration of the
  immediate ending and begins the epilogue sequence.

Developer mode should show both Storyteller and Questioner, just like other
agents and their interactions.

World generation happens async to the UI. Developer mode could be visible in the
world detail page if enabled so that world generation can be inspected more
easily. Players can enter the world; they just can't act yet and their player
creation cannot begin until world generation completes. If there is an error
during world creation, players see this as they would other errors and the world
is simply stuck. They can enable developer mode and inspect how far world
generation got and exactly where it went wrong.

The questioner could come in handy during gameplay, e.g. to prompt the
storyteller to see which game style the players gravitate towards, what they
enjoy, if anything is becoming stale. If the players only have one problem
happening at once, the storyteller should create a new one. Gotta keep the
players on their toes.

## Spell ideas

In addition to the Cairn rules, the following spells would be uniquely useful
given the technology of this game. However, given their utility and power they
should be later game, volatile or difficult to cast.

- **Read mind** is a tool call that gives the NPC's internal chat history as
  context to an LLM that produces a stylized summary. NPCs could even cast this
  on PCs!
- **Command** can inject a thought directly into the chat of an NPC or PC.
  Players get to type this directly. If cast on a player it replaces their turn
  with the injected text.
- **Erase mind** can delete one or more chat entries from an NPC, depending on
  dice roll success magnitude.

Future idea: In rare cases the storyteller may create plot-relevant spells that
can be discovered or learned.

# Tech stack

- Rust
- mistral.rs GPU Inference - we should try a few models to see which fit best
  out of the box
- Axum
- Tokio?
- sqlite
- Cairn SRD second edition ruleset
- RMCP

# User Interface

## Landing page

The main/landing page has a banner and description of the game.

Without loggin in there is only a log in button.

After logging in in with OAuth2, e.g. a google account they see more. We only
allow oauth; there is no user/password storage and accounts are simply keyed by
email address (this is not visible on any page). The main/landing page allows
players to change their name, has a button to create a world, lists worlds they
have created. Each world takes them to the world detail page.

## World detail page

Each world is a game instance. When users create a world it's a new playable
game setting. When they do they can optionally provide a seed prompt that is fed
to the Storyteller agent for world initialization. The world title is shown. The
seed prompt is hidden by default but can be expanded. The world has a summary,
which is the main detail document for the campaign but this is private and not
shown here - only visible in developer mode when inspecting the world object.

There is no enforced limit on the number of worlds that can be created.

The world/campaign is given a name after initialization. Below it is a world
status of in-progress or complete. Below that is a recap for the current player.
The recap is written by the player's agent after the player logs out and does
not return for 60 seconds. This is generated with deferred priority, much like a
chat summary, and if the server goes down the queued job to make a recap
remains. It does not persist in the player agent's chat history; it's only for
the world recap.

TODO: what if a player misses a session? Should GM narrations be added to all PC
chats even when not online? For now lets not, but this needs testing.

If the world is complete it will have a short epilogue, describing what each
player ends up doing. This will be written by the Storyteller. TODO: detail how
this works. It should involve player agents briefly asking players what they'd
like to do next. Future idea: have the Storyteller write and maintain a complete
high level story of what plays out so the whole campaign is recorded and
presented at the end. This would be the perfect input prompt for an epilogue.

Clicking on a world from the main page goes to a world detail page. The player
that owns the world can create special invitation links so their friends can
also join the world. There is no email invite; only a unique link to the world.
Friends must log in and click a Join button to accept the invitation, after
which they are redirected to the world detail page. Players may optionally
specify a limit for how many friends may use that link to join the world. For
the owner, the world's detail page lists the links with remaining slots left.
Links can be deleted at any time, revoking their use if accidentally posted
publicly. Links just allow players to join; there is no relation once joined.
All players can see the names of all other players who have joined the world.
This is a tree view and under each player are their list of characters. The
world creator can deactivate/ban joined users. Their association and characters
remain but until they get reactivated by the world owner they will be unable to
access that world.

Next to each player is a shortcut Join button to enter the world with that
character.

When a player joins a world they begin character creation. Maybe some
character-builder type object that can be added to over time. The stats are
undefined until they enter the game with that character, at which point the
player's agent will guide them through character creation, with the help of the
Storyteller, asking them to name it at the end.

There is no character detail page. Instead, characters would ask their agent to
describe it.

Dead players will be marked with an icon. They can even still join the world,
after which they may either wait for their companions to revive them or ask
their agent for a new blank Adventurer character, which must be approved by the
Storyteller.

There is a button to enable developer mode for a world that only the owner can
click. This mode becomes immediately visible to all players once enabled. A big
warning modal must be accepted before changing to developer mode, noting that it
enables complete visibility into internal game state and is effectively
cheating. Developer mode enables complete inspection of chat logs from all
agents - the Storyteller, GM and NPCs.

## World game page

This is the main page where the game is actually played. It is simple: one big
chat history, a box at the bottom to enter text and a send button.

Everything in the UI must automatically update incrementally. When there is new
data, such as chat messages, it MUST be shown. This should go without saying.
Same for all views, dev mode etc.

There needs to be an interrupt button that may be used to pause NPC discussions
or say something mid-combat - specifically, prevent future NPC replies until the
player(s) acts. Like a toggle to put your hand up in a teams meeting. NPCs have
the ability to respond to observed events and this is just the same, except for
players. Interrupt should change into a "Nvermind" button to resume execution if
there was an interruption. If the interruption was not triggered then
"Nevermind" should not trigger execution or be shown. If other players act while
paused, the game moves on. I'm not sure yet if this should cancel the original
interrupter's interrupt - it could be frustrating if it's accidentally left on,
but also frustrating if you can't finish typing your message quickly enough
before the conversation takes off again.

Message owners must be visually distinct:

- Player text
- Player agent text
- Player character speech
- Other character speech
- GM narration
- Rolls, InterventionChecks, Travel requests, errors, game events etc.

This needs care as sometimes the player chats with the agent, but sometimes it's
really a conversation between the player character and other characters.

When players join, the GM agent narrates their entry, e.g. entering the
camp/walking up to the party from along the path/through the tavern
door/whatever fits. When players close their browser the GM narrates them
leaving. This happens after a 1 minute timer to allow for the case where all
players close their browser at once or they come and go in groups. The GM can
consolidate the narration. If no players remain, no narration happens until at
least one player joins and then narration happens for the transition to the new
state after one more minute. At any time, players can ask in chat "who else in
my party is here?" and their agent can respond with the appropriate tool call to
check.

LLMs generate tokens over time. Streaming this to the browser would create a
good user and developer experience, even if the end result requires parsing
intermediate tool calls.

Dice rolls should be displayed inline in the chat in the order they happen in.
Modifiers the GM adds should also be visible.

The main chat may include additional inline messages such as warnings, or roll
results in developer mode. E.g. if compaction is ever triggered twice in a row,
this indicates the thresholds are badly set or there is a once-off very large
message. Rather than emit messages separately to a log, keeping everything
inline in the one chat gives one unified user interface and preserves ordering
to make development much easier.

Players are expected to respond in a timely manner for some things. Sometimes
inaction has no reprocussions. However, as soon as the game cannot progress
because of a player (i.e. they are in the critical path, as opposed to their
chat box accepting messages) a 5 minute timeout (configurable) begins for them.
When time runs out, they automatically DoNothing/wait/reject give and take (e.g.
with a canned Gesture "stares blankly, not doing anything")/whatever idle
response is applicable for interacting as little as possible. AFK characters
would travel with the majority of the party to avoid frustration when returning,
but otherwise do nothing, skip turns and not interact. After 3 of these without
any response from the player they are navigated back to the world detail page
with a message saying they were disconnected for being AFK.

**Polish ideas**

Ideas for the future, after the basics are implemented.

- For actions/saves the player rolls for, we could have a dice modal popup with
  a rolling animation and result. If players want to roll their own dice, the
  world owner could allow all players to enter their results (depending on their
  judgement of their friends' honesty). This is entirely theatrical, for the
  player experience of feeling part of the process and seeing their character
  stats come into play. A one minute timeout could fall back to rust code just
  making the roll for the player.
- Confirmation dialog? E.g. the GM says "you might fall to your death; are you
  sure?" Better yet, this is a GM message in chat with a text response. The
  problem with this is how to handle non-binary responses. Having the player
  agent interpret would be ideal but we will hit the recursion bug where the
  player's agent is expecting a response for the initial tool call but instead
  sees a confirmation request. Will need to think about it.
- Allow the GM to dynamically create rules that can be executed and evaluated by
  the code. This keeps things more fair and random by asking the LLM to make
  structure that then gets enforced. E.g. an NPC tries to stop the player
  picking up an item by force - the GM then constructs an opposed strength test
  whos result leads to the player taking the item or not.
- Allow the player agent to make actions on behalf of the player when they time
  out (could be risky but also funny).
- Live speech to text and spoken chat would be amazing. Especially when paired
  with environmental sounds and music.


# Debugging and Telemetry

All games must be recorded in full. Data from old playthroughs can be useful in
future testing. Real chats can be used as example data for validation. We can
see if similar issues have happened before or even track when certain
patterns/regressions started appearing. We should record the entire LLM chat
history, summaries included, but in a way where we can reconstruct the identical
input and output. This includes tool calls implicitly since they are all json.
Since compaction produces summaries covering a known range, we simply record the
range of summaries and the raw chat index after which the summary was used as
input instead of the previous history. Given an LLM inference result/chat output
we need code to query and provide the input. We then have unit tests to verify
the record has been made correctly. These chats will eventually become large. We
will need a way to extract and archive them by date or age so we don't lose
everything when we reclaim disk space. Archiving with compression should be
efficient. Perhaps this could just be a database dump of everything related to a
game/world. Something for much further down the line when we actually start to
have too much data in the database.

I have a hunch that sifting through logs for cases where the chat output worked
particularly well will eventually allow us to fine tune LLM models to produce
better output.

I expect the most difficult part of this project will be managing LLM context
size and generation performance. We must track input and output token counts and
processing time for every inference operation. The cumulative values for strings
of operations must also be available. For example, the player tells their agent
they want to attack an NPC. Their agent makes a tool call. The GM must approve
it. The result must also be narrated by the GM and perhaps side effects happen.
Every step adds up, which takes time. If we make a mistake and context size
blows up for one of the agents we need to know.

It will be common for a coding agent to want to test a prompt fix against many
chat histories. A useful debugging feature could be to reference a specific LLM
output message (maybe even save it to disk for later testing), replace the
history to match the prompt changes and then re-generate. Ideally it would be a
complete replay of its chat history, provided it's not too long.

## Developer Mode

Developer mode should split the main view into two columns. The regular chat on
the left and a developer/debug view on the right. This should be available to
all players. For real games, players should not see this data as it is
meta-gaming and would ruin the experience.

The developer view will need to be able to display the following.

- Browseable world objects, descriptions, tools, agents and links to their chat
  histories. A search/filter is probably important for database objects as there
  will likely be many. The aim is to just present data cleanly and intuitively
  including relations/links without any effort to project or transform relations
  into simplified displays. This is for developers.
- A chat-turn view. User messages may trigger or be involved in a tree of agent
  and player invocations. A turn is the entire stack of messages and tool calls,
  appropriately displaying tool calls and their results. In most cases turns are
  initiated by players, but some player messages may be responses (e.g. when a
  travel action asks players if they will to join).
- An inference view. As mentioned earlier we need a way to reconstruct all that
  went into an LLM's response. Messages in the debug view should link to an
  inference view that shows the entire verbatim input prompt, system message,
  all that was given to the LLM and its returned output. This will be most
  important to debug why agents misbehave as 99% of the time, the cause will be
  a misleading prompt or incomplete information.
- A chat history view for a particular agent. This view is a much longer
  infinite scrolling view of all messages for a chat history. This is the most
  complex as it is a higher level concept than the data. I.e. inference view is
  real and tangible but the chat history is more of a timeline view of messages.
  For example, the linear messages for an individual player or NPC agents. The
  GM agent chat history is more complex as the relationship between groups, and
  thus GM chats, forms a DAG where histories split and merge. This view should
  include expandable compaction/chat-summaries inline into the history at the
  point they were made. It does not include additional agent prompt/context -
  that appears in the inference view. When opening a message from the current
  player's chat, it would show the player agent's chat history, including its
  agentic loop and tool calls etc that would normally be hidden from the player.
- To support multiple GMs, we should have a group/GM view rendered as a graph
  (just like a git graph with branches and merges). Nodes in the graph are
  groups and GM chats (I expected this to be 1:1 but agentd chose to further
  split groups by separate chats whenever the members change) and clicking on a
  node jumps to its chat history view. Scrolling a GM's history view to the
  beginning (after a merge) or end (before a split) can move to another GM/group
  but should take the path with the most player characters in the group. If
  tied, the most characters and if still tied, it doesn't matter. There must be
  an item in the linear history to deliniate the point of the merge/split,
  showing the group name and that jumps to the other merged or split group when
  clicked.

There needs to be a button on chat entries on the left to inspect them, which
will open and highlight their entry in the turn view on the right. This will be
the full tool call stack through all agents involved in responding to the
initial message. Similarly, clicking on a dice roll should show the tool call in
the turn view that the dice roll was involved in.

Links between views are important for navigation. E.g. when looking at a turn
view (which only shows the direct request/responses from agents), developers may
want to see the agent's raw chat history before that and would like to switch to
view that message in its history view. E.g. to see the overall flow of the chat
that a GM agent sees, not just the short request/response.

In general the aim of developer mode is to include everything, all the raw data
verbatim. This can be a bit overwhelming so some parts may be hidden. We should
include an expandable section in raw chat histories to view summaries at the
points compaction has occurred.

Chat compaction is the result of LLM inference, so summaries will have an
inference view too, again, showing the exact input and output.

Scheduled inference such as chat compaction or an NPC response should retain a
link to the event that triggered it. For example it would be important to know
which NPC chose to reply to a Say or intervene in a player's action
(InterventionCheck) and the point in the turn at which they did, but the
response to it (discussion, begin-combat, whatever) is probably going to be a
separate turn.

Implementation wise, it is important that we do not redundantly store duplicate
prompts. The database would contain chat messages that can be stitched together
to reconstruct the full chat history, summaries AND prompt/inference input
identically as it appeared. This would need testing where we do store the prompt
input and verify it matches live reconstruction identically.

I was thinking developer mode should be a one-way operation, but giving the host
a way to briefly enable players to inspect bugs is too valuable.

## Live Coding Agent Interaction with MCP

The game data must be trivially accessible to coding agents working on the
project. Moreover, agents may want to test features and repro bugs quickly
without writing temporary scripts. MCP that claude+codex could talk to directly
may speed up development and I imagine could reuse the exact same LLM tool
interfaces that game agents use. As an example, agentd may want to directly
trigger in-game actions and tool calls to test rather than having to indirectly
set it up to happen.

# An initial proof of concept

Before jumping into the deep end, we should implement a minimal version of this
game, text and explore. This will hopefully reveal directions that work and
don't work early on.

The smallest setup I can think of skips the Storyteller initialization and hard
codes the setting, NPC(s), location(s) etc. Then we can jump straight to testing
basic game mechanics, interaction with agents and the GM.

New PCs simply enter an existing group of characters at their location; no
storyteller interaction and it doesn't matter which.

A simple example was generated by GPT: [Bread Thief](scenarios/bread_thief.md).
This can serve as a base for hard coding initial game objects and GM input
prompts. Being able to save and load the world to json would be great for this.
E.g. a CLI utility to manipulate the database - DRY/using project code of
course. Then we could check in a playable scenario to git to initialize a world
with. Maybe even for automated testing, ideally where we can assert tool calls
are made in rust, but maybe also where an LLM evaluates agent output.

Ideas to make the first round of implementation even simpler:

- Don't force players to pick a name. Call them AdventurerN to make testing
  faster.
- Skip the epilogue sequence entirely. The game just ends. We use the
  Storyteller's world ending summary as the epilogue summary instead.
- Skip the background part of character creation with the Storyteller (it won't
  work well if the storyteller didn't create the scenario anyway). We just
  populate character stats as per the rules.
- Skip the intro with Mara entirely and jump straight to the encounter. The
  intro could simply be summarised as a location note that the GM can narrate
  for the player's MO. The win condition can simply happen when the player has
  the flour and is free to leave. The loss condition would be when the flour is
  gone or destroyed. Storyteller notes can all be pre-written/hard coded in the
  json file we use to initialize the world.
- The hut and Mara are both in the same Location, so there is no travel between
  them. The location notes will need to specify the hut and Mara are not close
  so the player would need to Move from one place to the other.

# Implementation Directives

## Code Quality Checks

We want everything from linting, warnings as errors, static analysis,
modularity/tangle detection, code duplication, code complexity. Automation with
scores and ratchets will help agents catch mistakes.

A very useful tool will be perf counters. These could be CUDA launches,
inference counts, inference sizes, peak memory usage, whatever we can measure
reliably with stability, end to end verifiation that we are not being
inefficient.

## Scheduling

See the note on delaying compaction until the chat turn is complete and then
compacting while waiting for user(s) to improve responsiveness/latency.

This is designed to run on one machine with one GPU. While mistral.rs does
support concurrent requests, we probably don't want to overload it. Limiting to
some fixed concurrency may be a good idea to improve latency and maybe even
memory access patterns. If we can use mistral.rs directly to do this that'd be
even better - less code for us to maintain and we get a feature for free.

## Memory Usage

LLMs are big and VRAM intensive. Much like any video game, we should not do any
possibly unbounded dynamic allocation so that once launched successfully we can
be confident the server won't crash due to OOM. I.e. we compute a maximum we
will use and make sure it's free. Ideally it would all be allocated once at
launch, but backends probably don't support that. It would be nice if we could
have our conversation compaction limit guide the expected usage limit as I
expect our chosen input and output size for the model will be the main memory
requirement drivers. I'd like to see the amounts allocated. This should be
printed during initial allocation. It would be interesting to see the
conversation's memory usage breakdown in the developer's inference view too.
I.e. to guide balancing allocations, context, system/tool prompts, conversation
history size, output size limit etc.

## System prompts

These will make or break the game and are particularly important. Keeping them
in an easy to find place is useful, however stick to the "group what changes
together principle". I'll want to hand edit these and easily trace (i.e. just
find) inference operations in the developer view to them.

## Chat

Agents get very confused when they miss context. If there's any error, we should
emit it to agents' chats as it propagates through the stack. This lets the agent
know their tool call failed and they didn't even get a chance to output
anything. We should keep what the agent sees VERY small as context is expensive
and it may not be able to do anything about it.

# TODO

How will experience and character growth happen?

The GM should be given an initial RollOmens call to make after all players have
entered the game, but before the game starts. This means there needs to be a
sync point where the GM waits until all players have called ReadyToBegin.
Players should be warned by their agent only to call this when all players are
online and have entered the game, otherwise the GM will need to bring them in
later in the campaign.

**Future idea — associative hierarchical memory:** Add a long-term
conversational memory layer that stores retired conversation history as embedded
chunks, searchable automatically via semantic similarity and exact-text
retrieval. Relevant memories could be injected implicitly from the current user
message, recent context, or even the assistant’s draft output, allowing the
model to “stumble upon” past context without explicitly deciding to call a
memory tool. Over time, frequently related memories could be clustered into
higher-level episode/concept summaries, forming a RAPTOR-/A-MEM-like
hierarchical or DAG structure while retaining raw source turns for precise
recall. Useful search terms: *agent memory, long-term conversational memory,
associative retrieval, hierarchical RAG, RAPTOR, MemoRAG, A-MEM, episodic
memory, semantic memory, hybrid vector/BM25 retrieval, recursive summarization,
memory consolidation, retrieval from generated clues*.

It's tempting to have the storyteller be able to pre-generate some backgrounds
and player portraits. A high quality blur filter on a 512x512 image can actually
look OK for a full screen background of the chat window. I'm wondering if we
could run Stable Diffusion 1.5 or something locally. We'd need to unload the LLM
first probably, or accept background CPU generation.

Perhaps even MusicGen (small), Stable Audio 3 Small-SFX, Stable Audio Open 1.0,
that could create some music clips and foley to mix and play as the game state
changes or on entrance to areas. Feature creep that may never happen atm.
