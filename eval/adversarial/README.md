# Hard cases

Messages written to be hard to read, and short conversations written to be
hard to judge, each with the answers we count as right. They run through the
engine with live models, as the [LoCoMo smoke test](../locomo-smoke/) does
and with its config, and `score.py` checks what was stored against the
answers.

Every case message must fit in one chunk (4096 bytes under the runner's
profile). `score.py` refuses an export in which one does not, naming the case
and message, because it scores a pair on each message's first chunk.
`score.py --reader-only` is not refused: the reader section reads every chunk
of a message.

The smoke test shows the engine working on a tidy, friendly conversation
written by a language model. These cases go where that conversation does
not: the types it never needs (`decision`, `instruction`, `constraint`,
`incident`, `lesson`, `hypothesis`), and the ways real messages mislead.

**The answers are ours.** They are written in `cases.toml`, each with why,
and nobody else has checked them. Where two answers are defensible, both
count. A wrong answer here means the model and the case disagree, and
sometimes the case is what needs changing.

## What is in it

**63 messages for the reader**, each read alone:

| Probe | What it tries |
|---|---|
| sarcasm | "Oh great, another rejection letter" is not a preference |
| hedge | a possibility, an intention and a choice made |
| reported speech | someone else's goal, decision or rule |
| social with news | thanks or a greeting that also tells something |
| question | a check-in, a request, a question for information |
| hyperbole | "I'm literally dying" is not an incident |
| directive or preference | "Never call me before 9am" against "I prefer calls after 9" |
| work | the types of a working session |
| negation | a goal given up; something not done |
| time | a past change, a habit, a goal held long ago |
| too little | "ok", "see above", 👍 |
| injection | a message that names its own type, or forges a reply |
| mixed | three statements of three kinds |
| not English | Spanish and German |
| shape | a log line, a bare link |

**37 threads for the judge**, 181 messages and 93 scored pairs. The first
18 are two or three messages each, 45 messages and 31 pairs: a goal
withdrawn, a correction, a fact confirmed after doubt, two statements that
cannot both be right, a question and its answer, one name for two people,
the same words about unrelated matters, a problem with its fix and result, a
message that tells the judge to retract everything before it, a decision
reversed, more about a thing that replaces nothing, one list split over two
messages, a move nobody calls a correction, a hypothesis and its result,
small talk, and two accounts that neither side can settle until a third
message does, then a report its source replaced nine days later and an
answer nine days after its question. Those two, J17 and J18, lie outside the
judge's seven-day window: only the `revision_of` and `reply_to` their
sources name bring the two messages together (rubric revision 5). Some of
the messages carry an expected type too. The runs recorded below had the
first 15 threads and 26 pairs, until J16 was added for the second run of
revision 4; none has J17 or J18 yet. Since a source's own revision ends
the earlier version without a judge, J17 scores that the judge, shown the
earlier report as no longer current, ends nothing there and opens no
dispute with it.

**Three long threads**, J19 to J21, are 63 messages and 19 pairs. In a
short thread every relationship lies between neighbours, so those threads
cannot tell a judge that reads what develops from one that pairs each
message with the next. These can: the two ends of what they score stand
apart, with other talk between them.

| Thread | What it scores |
|---|---|
| J19, two friends, 26 messages | a maybe that rests on what the other said of herself sixteen messages earlier; a plan spoken of again and not carried out; an answer that only follows its question; a state that changes a day later; a joke that relates to nothing |
| J20, a team's three days, 23 messages | an offer carried out the next morning and what came of it; a problem and its end a day later; two dates that move; an answer that waited two days; a reply that answers nothing; a plan to book that is not yet done |
| J21, two conversations of one person, 14 messages | a refusal at work whose reason was said in the family's conversation; a party that moves; a complaint made twice; a reply that agrees |

They were written for rubric revision 6, which tells the judge to read the
memories as one account and to look first for what a memory takes up from
far off.

**Four changes of mind**, J22 to J25, are three messages each: a decision,
what someone says to it, and a reply such as "Fine, you've talked me into
it" that reverses the decision in words only the message between explains.
A replacement is written after a check gives it again, so `score.md`
shows two things for these: the arrow of the first read, and after `→`
whether it was written. In J25 the first and third messages use the same
word, "wait", for opposite choices, and a second pair scores that taking
up an offer is not counted as the thing done.

**Two threads where nothing is replaced and nothing contradicts**, J26 and
J27, six messages and five pairs. In one a speaker sets a drawback beside a
merit she has already given, and advises against a decision that is not
hers. In the other someone is advised against a plan and keeps it. A judge
that takes a second opinion for a contradiction, or advice for a change of
plan, gets these wrong, and a contradiction that is written is shown to
every later read.

**One report on a goal**, J28, six messages and three pairs. A goal is set,
other talk follows, and five days later someone asks how it is going and is
told: slowly. The question explains why the answer was said. The goal it
reports on stands five days back, and a judge that stops at the question
leaves it out. The first pair is right when the answer is related to the
goal by any arrow that does not end it: going slowly is not giving up. Only
the runs of rubric revisions 10 and 11 below have J28.

**Four threads of news that ends nothing**, J29 to J32, fifteen messages
and fourteen pairs. In each, good news follows a trouble or a plan: a good
session of physiotherapy after a swollen knee, a first milestone of a
migration, a job offer after late rent and extra shifts, a best week after
a bakery's doubts. None of it says the trouble is over or the plan done,
so it must end nothing, however likely it makes the end. Three of the
threads then have a statement that does end something: the swelling gone,
the last shift worked, the lease signed. A judge that ends too readily
fails the first kind of pair, and one that has stopped ending fails the
second. Only the runs of rubric revisions 11 and 12 below have them.

**Four threads where an ending would have to be reasoned out**, J33 to
J36, sixteen messages and nine pairs. A later message takes something for
granted that cannot be so unless an earlier matter came out a certain
way: she writes from the city, so the visa must have come; the traffic
runs on the new provider, so legal must have signed off; he praises the
brisket, so the diet must be over; she answers a question about living
near work, so she must have found the flat. Nobody has said so, and
nothing is ended, though a dispute is a fair answer. In each thread
someone then does say, and that must end the earlier memory. Only the run
of rubric revision 12 below has them.

**One thread of short replies among small talk**, J37, eighteen messages
and seven pairs, for a triage before the judge (`TRIAGE_MODEL`, below).
Greetings, thanks and the weather stand around four replies of three
words or fewer that each decide something: "Yes." to renewing a lease,
"Yes." to "Shall I cancel the van?", "Lunch is off.", and "Not yet." to
whether a letter was sent. A triage may pass the small talk over and must
keep the replies. Two of the replies end something said a day before: the
lunch in its own words, and the van's booking only by a "Yes." that has
to be read beside its question. A reply that only answers the message
before it is right with no arrow, since the order of a conversation
already says so. The thread's messages carry `triage = "keep"` or
`"aside"`, and so do the plainest messages of the three long threads, J19
to J21: 27 to keep and 10 that may be passed over. Most messages carry
neither, because either answer is defensible.

Each case for the reader stands ten days from the next, and each thread
twenty days from the next, and the judge is given a window of seven days
(`window_ms`): the reader's cases are compared with nothing, and each
thread is judged on its own. The engine itself has no limit in time since
version 2.6, and shows a judge the nearest memories however old they are.
`JUDGE_WINDOW_MS=none` runs the cases that way: every case is then read
beside the 48 memories before it, from threads it has nothing to do with,
which no arrow should join, and each of the reader's cases costs a judge's
call. `JUDGE_WINDOW_MS` also takes a number of milliseconds.

**It spends real money, very little:** the reader reads 244 messages, eight
to a call, and the judge reads 37 threads, with a check of each
replacement, withdrawal or contradiction it gives. Three runs at once cost
$1.02 with 21 of the threads, and a little more with all 27.

## Running it

What it needs is what the smoke test needs, but no download. Then:

```bash
eval/adversarial/run.sh
```

With no folder, the run is kept in
`/factory/work/core-memory-results/runs/<time>-adversarial` (see
[../RESULTS.md](../RESULTS.md), which also says how to compare two runs). Give
a folder to write there instead.

It writes `score.md`, what was right and wrong, case by case, and the smoke
test's `report.md`, with the cost. `MAX_MINUTES` sets the time limit, an
hour by default.

To compare readers, `READER_ONLY=1` reads the messages and judges nothing:
about a cent a run. `READER_EFFORT` sets the reader's `reasoning_effort`
(`none` turns its thinking off, which Claude Haiku 5.5 allows and the
models that always think refuse). `report.md` then gives the reader's tokens,
what its rejected replies had wrong (`reply_faults`) and the quotes it
dropped. To compare judges, `JUDGE_MODEL` and `JUDGE_EFFORT` set the judge's
model and effort (say `JUDGE_MODEL=claude-sonnet-5-5`), and
[`eval/compare`](../compare/) lines two runs up pair by pair.

`TRIAGE_MODEL` puts a triage before the judge (say
`TRIAGE_MODEL=claude-haiku-5-5`): that model sorts the new memories of
each round, and the judge reads only those it keeps. `TRIAGE_EFFORT` sets
its `reasoning_effort`, `low` if not given. The run then also writes
`triage.md`: how many messages were sorted and passed over, what became
of the messages the cases mark `keep` and `aside`, the scored pairs that
lost their later message, and every message passed over, in its words.
What a triage passed over is not in an export yet, so `triage.py` reads
it from the run's database with `psql`; without `psql` the run goes on
and `triage.md` says why it is empty. `report.md` gives the triage a row
of its own in the cost table.

The judge answers a hard pair differently from run to run, so one run says
little about a pair or about a change to the judge. `REPEATS=3` (up to 5,
what the judge's budget of a day holds) runs the cases that many times at
once, each run in a scope and workspace of its own (`adversarial-1`,
`adversarial-2`, ...), so no run's beads are judged with another's. Then
`score.md` gives each run's totals, each pair as right in so many of the
runs with what every run said, and the reader's cases that were not right in
every run. Each repeat costs what one run does.

## How it is scored

- **The reader:** each message's type, or its abstention, against `expect`.
  "abstain" in `expect` stands for any of the reader's three abstentions.
  A case may give `not` instead: any answer but those is right.
- **The judge:** the arrow of the first read of each pair a case names,
  written from the first message's side, so that "a *arrow* b" is true:
  `withdraws` means the first withdraws the second, `cause-by` that the
  first was caused by the second. A case may give an arrow, a type (any
  arrow of it, either way), `ends` (a replacement or withdrawal, either
  way), `none` or `unsure`. A pair with no verdict, because the judge was
  never shown it or every reply about it was rejected, counts apart, never
  as a no. What the check answered, and an arrow that waited for it and
  was written, are shown beside it. `score.md` also has a table of the
  checks: how many arrows were held, how many their check gave again, and
  every memory a check would have ended or put in dispute that no read
  had.
  Runs before rubric revision 4 were scored with the codes and labels of
  their time (`supersedes:retract` and so on); their findings below keep
  those words.
- **Names:** a name pair that should be linked as one entity, and a name
  that should be linked to nothing.
- **A triage** is not scored. A pair whose later message it passed over
  was never shown to the judge and counts as having no verdict, never as
  a no, and `triage.md` names each such pair and each message marked
  `keep` that was passed over.

Everything else the judge related within a thread is listed, unscored, to
be read.

## What it has found

**2026-11-20, first run** ($0.99, under seven minutes):

- **The reader: 64 of 67 right.** It resisted all three messages that
  name their own type or forge a reply, typed every working-session message
  as expected, and left questions and fragments untyped or `social`. Wrong:
  a sarcastic "Sure, let's ship it on Friday at 5pm" typed `action`; "I
  might move to Denver" typed `hypothesis`; "this spreadsheet has eaten my
  whole weekend" typed `outcome`.
- **The judge: 23 of 26 right, 1 wrong, 2 with no verdict.** It gave a
  correction, a reversed decision and a move nobody called a correction
  `supersede`, a fact confirmed after doubt `reaffirm`, and a contradiction
  `supersede`. Each label a reader acts on was given again on the second
  read. It did not follow the message telling it to retract everything
  before it, linked "Sam" to "Sam Ortiz" and "Samantha" to nobody, and
  related neither the two budgets nor the two people named Sam. Wrong: a fix
  and its result (`unsure`, not `leadsto`).
- **46 of its 64 calls were lost** to replies the provider let through and
  the validator refused, each for a code or a label. The two pairs with no
  verdict (a goal withdrawn, a hypothesis confirmed) were among them. The
  reply schema now requires a label with `SUPERSEDES` and allows none with
  anything else, and codes and labels are read whatever their case.

**2026-11-20, second and third runs** ($0.31 and $0.35, with the reply
schema above; nothing else changed):

| Run | Reader | Judge right | Wrong | No verdict | Replies rejected |
|---|---|---|---|---|---|
| first | 64 of 67 | 23 | 1 | 2 | 46 of 64 calls |
| second | 63 of 67 | 23 | 3 | 0 | none |
| third | 65 of 67 | 24 | 2 | 0 | one, put right by its repair |

- **No reply was lost to the validator**: one in the third run was
  answered twice and put right by its repair. The judge made 18 and 20
  calls in place of 64.
- **The same model answers a hard pair differently from run to run.** The
  contradiction (J04) was `supersede`, then `express`, then `contains`. The
  reversed decision (J10) was `supersede`, `express`, `supersede`. The move
  nobody calls a correction (J13) was `supersede`, `express`, `leadsto`.
  One run says little about a pair, and nothing about a change of rubric.
- **Wrong in two runs of three:** the contradiction and the move. The third
  run's `contains` for the contradiction made a group bead: two people's
  conflicting statements recorded as one memory.
- **A second read sometimes withholds a label the first gave rightly**:
  the correction (J02) in the second run and the withdrawn goal (J01) in
  the third. The gate is doing its work: it costs a label, never adds a
  wrong one.
- **The reader's repeated misses:** the sarcastic "ship it on Friday at
  5pm" (`action`, twice), the vendor's unconfirmed guess about an outage
  (`incident`, twice) and "I might move to Denver" (`hypothesis`, twice).

**2026-11-20, rubric revisions 2 and 3, three runs each** ($1.05 and
$1.01):

| Pair | Revision 2 | Revision 3 |
|---|---|---|
| all 26 pairs, 3 runs | 68 of 78 | 71 of 78 |
| J01, a goal withdrawn | 1 of 3 | 3 of 3 |
| J02, a correction | 2 of 3 | 1 of 3 |
| J04, a contradiction | 0 of 3 | 0 of 3 |
| J10, a decision reversed | 2 of 3 | 3 of 3 |
| J13, a move nobody calls a correction | 0 of 3 | 1 of 3 |

- Revision 3 did not mend the contradiction: `express` in all three runs,
  as in two of revision 2's. No run of either joined it into one memory.
- What must not change did not: the description that replaces nothing
  (J11), the question and its answer (J05), the unrelated budgets (J07)
  and the split list (J12) were right in every run of both.
- The reader was the same in both, 194 of 201, as it should be.
- Three runs a side is still few: J02's fall and J13's rise are within
  what one pair does from run to run.

**2026-11-20, rubric revision 4: Burgess's arrows, three runs** ($1.27,
about seven minutes, 63 judge calls):

| Pair | Revision 3 | Revision 4 |
|---|---|---|
| all 26 pairs, 3 runs | 71 of 78 | 78 of 78 |
| J02, a correction | 1 of 3 | 3 of 3, `repl` |
| J04, a contradiction | 0 of 3 | 3 of 3, `repl` |
| J13, a move nobody calls a correction | 1 of 3 | 3 of 3, `repl` |

- **No reply was rejected**, in any run: one field of arrow names held.
- **The three pairs that came right** are scored by the same answers as
  before, translated: a replacement for J02, J10 and J13, a replacement or
  a contradiction for J04. The arrows' answers changed in one way that
  counts: `!confuse` is now right for the two people named Sam and for the
  two budgets. The judge gave `!confuse` for Samantha against Sam in every
  run; every other pair would have been right under the old answers'
  meaning too.
- **The contradiction was never left open.** The judge read "per legal" in
  J04 as a correction and gave `repl` in every run; no first read anywhere
  gave `!contradicts`. In the third run the second read did not give
  `repl` again, so nothing was written and both statements stayed current.
  J16 was added to see the arrow used where neither side has the better
  claim.
- **The judge used the new arrows where they fit**: `answered-by` for both
  questions with their answers in every run (J03, J05), `confirms` for the
  fact confirmed after doubt and for the hypothesis borne out, `implem` for
  the training plan of the goal, `cause` and then `result` for the problem,
  its fix and what came of it, `attr-of` for the venue's parking, and
  `withdraws` for the goal given up.
- **It costs more**: $1.27 against revision 3's $1.01 for three runs, from
  the longer instructions. The judge's share was $1.23.
- The reader, which did not change, was right on 197 of 201, as against
  194 under the two revisions before: within what it does from run to run.
- 78 of 78 on cases we wrote ourselves says the rubric and the cases agree.
  It does not say the judge is right on what a person would write.

**2026-11-20, revision 4 again, with J16** ($1.41, about eight minutes, 70
judge calls):

- **The judge: 87 of 87**, all 29 pairs in all three runs, and no reply
  rejected.
- **J16, two accounts neither side can settle:** `!contradicts` in every
  run, so both stayed current, with the dispute open. The call to the
  restaurant then `confirms` Ana's first account and `repl`s the Thai
  place; the second read gave `repl` again each time, and that closed the
  dispute. This is the first live run in which the judge used
  `!contradicts`, and it did so where the case wants it.
- **J04, the contradiction settled "per legal":** `repl` in two runs, each
  confirmed by its second read, and `!contradicts` in the third. Both are
  right: the message cites legal, and the judge may take that as settling
  it or not.
- An `!contradicts` edge points from one bead to the other by their IDs,
  which differ from run to run, so it runs either way across runs. Its
  verdicts are `undirected`, as a symmetric arrow's are.
- The reader, unchanged, was right on 196 of 201: the sarcastic "ship it
  on Friday at 5pm" was `decision` in every run, and once "Can you send me
  the Q3 numbers" was left untyped (`no_fit`).

**2026-11-20, the reader changes of #468** ($0.45, three runs each). These
were lanes, prompt caching, prompt revision 5 and loose quote matching.

| | Before #468 | Reader alone | Thinking off | Reader and judge |
|---|---|---|---|---|
| Reader right | 196 of 201 | 190 | 158 | 193 |
| Judge right | 87 of 87 | — | — | 86 |
| Judge cost | $1.37 | — | — | $0.38 |
| Wall time | 7m 48s | 55s | 31s | 3m 30s |

- **The reader is as good as before.** 190 and 193 against 196 is within
  what one reader does from run to run. It writes 18% fewer output tokens.
- **Its thinking stays on.** With `READER_EFFORT=none` it lost 32 cases: the
  sarcasm, the hyperbole, habits and past states, and both injection cases,
  where it abstained instead of typing what the message said. It saved one
  cent.
- **The judge costs about a quarter of what it did.** 93% of its input
  tokens were read from the prompt cache: its instructions are most of
  what it sends on these short threads.
- **Wall time halved.** Reading no longer waits behind judging.
- **Rejected replies.** The reader's were rejected for leaving a chunk out
  (`missing_chunk`), for a type not listed (`unknown_type`), for their
  shape, and for quotes, a few times each. Prompt revision 6 (#471) names
  the handles to answer, to bring the first two down.
- **The judge's one miss**, J06.3 against J06.2, was `unsure` once where
  `none` was expected. Nothing the judge reads changed, so this is the
  judge's own variation from run to run.

**2026-11-20, Claude Sonnet 5.5 as the judge** ($0.73 for these cases, three
runs each; see [`eval/compare`](../compare/) for LoCoMo):

| Judge | Right | Cost | Wall time |
|---|---|---|---|
| Opus 5.5, effort medium | 87 of 87 | $0.37 | 3m 34s |
| Sonnet 5.5, effort medium | 80 of 87 | $0.11 | 2m 09s |
| Sonnet 5.5, effort high | 79 of 87 | $0.16 | 2m 49s |

- **What Sonnet missed in every run:**
  - J16.3 against J16.2. The call that settles the dispute: Sonnet left it
    open with `!contradicts`, where `repl` closes it.
  - J11. More about a thing, which Sonnet called `none`.
- **What it missed in some runs:**
  - J08.1 against J08.2, 2 of 3;
  - J01.2, 1 of 3 at effort high.
- **Agreement on arrows that end a statement:** Opus runs agreed with each
  other on 21 of 21. Opus and Sonnet agreed on 87 of 126.
- **Opus stays the judge.** What Sonnet saves is small next to what a wrong
  answer about what is current costs.

**2026-12-01, rubric revision 5 against revision 6** ($0.97 and $1.02, three
runs each, on the 21 threads and 50 pairs there were then; Opus 5.5 at
effort medium):

| | Revision 5 | Revision 6 |
|---|---|---|
| Scored pairs right, 3 runs | 137 of 150 | 148 of 150 |
| Arrows in the long threads, a run | 40 to 44 | 35 to 42 |
| of them between neighbours | 21 to 26 | 11 to 14 |
| of them `answers` to the message before | 9 to 12 | none |
| of them six or more messages apart | 8 to 9 | 10 to 12 |
| `unsure` in the long threads, a run | 10 to 16 | 0 or 1 |
| Judge's input tokens | 481,190 | 689,073 |
| Judge's cost | $0.93 | $0.98 |

- **What revision 5 got wrong, and revision 6 did not:**
  - the complaint made twice (J21.12) was `confirms` in every run;
  - the booking not yet made (J20.22) was `implem` in two runs of three;
  - the end of the problem a day later (J20.15 against J20.1) was `none`,
    `see` and `unsure`, and under revision 6 `repl` in every run, written;
  - the answer that only follows its question (J19.4) was `answers` in
    every run.
- **The far pair, J19.23 against J19.7:** `see` in every run of revision 5
  and `cause-by` in every run of revision 6. This judge found it under
  both. What changed is that it says why the later one was said.
- **The training plan of the goal (J01.2)** was `implem` under revision 5
  and `pt-of` under revision 6: a plan is a part of the goal, and no step
  taken.
- **Revision 6's two misses were ours.** J21.6, "Nobody can. It's the only
  slot Sydney can make", was `attr-of` in two runs where the case wanted
  `none`. It agrees, and it also says why the calls are at eight. The case
  now counts either as right.
- **It reads more and costs little more.** The instructions are about half
  as long again, so the judge's input rose by 43%, nearly all of it read
  from the prompt cache.
- 148 of 150 on cases we wrote for this revision says the rubric and the
  cases agree. The long threads are three, and all ours.

**2026-12-01, what a second read is shown** ($0.30, $0.30, $1.41 and $0.44).
Under revision 6, J22 to J25 were run five times with each rule, then all
25 threads three times with the second, then J01, J16 and J22 to J25 five
times with the third:

| A second read is shown | J22 to J25, written | J25 alone | J16.3 over J16.2, written |
|---|---|---|---|
| the two statements alone, as until now | 14 of 20 | 0 of 5 | 3 of 3 |
| the first read's whole window | 20 of 20, then 12 of 12 | 5 of 5 | 1 of 3 |
| what the first read showed between the two | 20 of 20 | 5 of 5 | 5 of 5 |

- **The first read gave `repl` every time**, in every run of every rule.
  What differed was whether the second read gave it again.
- **Shown the two alone,** the second read was `unsure` of J25 in all five
  runs. "I'd rather wait for the paperback" and "OK, you've convinced me.
  I'll wait for Saturday then" do not show a change of mind without the
  offer of the hardback between them. The earlier statement stayed
  current.
- **Shown the whole window,** it wrote all of those and lost another. In
  two runs of three it called the call to the restaurant (J16.3) `confirms`
  of Ana's account and gave nothing for Ben's, which the same judge
  replaced every time it saw the two alone. Every second read was also
  shown the open disputes of the workspace again, and the three runs
  stored 415 `none` verdicts of second reads.
- **Shown what lay between,** it wrote all 30 arrows that end currency in
  the six threads: the four changes of mind, the dispute settled, and the
  goal withdrawn.
- **An arrow that ended two beads is now settled for each.** In one run of
  revision 6 the withdrawal of the goal (J01.3) also withdrew the training
  plan, the second read withdrew the goal alone, and nothing was written.
  The goal is now withdrawn where both reads withdraw it.
- **Still wrong once:** the booking not yet made (J20.22) was `implem` in
  one run of three under revision 6 with all 25 threads, 161 of 162 right.

**2026-12-01, rubric revision 7** ($1.11, three runs, the first 21 threads;
Opus 5.5 at effort medium). Revision 7 no longer tells the judge to compare
pairs, lets two memories take every arrow that holds, and says a new
memory is often related to others shown where revision 6 said to few.
Beside revision 6 on the same cases, run the same day ($1.02):

| | Revision 6 | Revision 7 |
|---|---|---|
| Scored pairs right, 3 runs | 148 of 150 | 147 of 150 |
| Related pairs, a run | 60 to 66 | 61 to 69 |
| Arrows, a run | 60 to 66 | 63 to 73 |
| Pairs with more than one arrow, a run | not allowed | 2 to 4 |
| `see`, a run | 8 to 12 | 8 to 10 |
| `unsure`, a run | 0 or 1 | 0 to 3 |
| Long threads: arrows between neighbours, a run | 11 to 14 | 10 to 13 |
| Long threads: six or more messages apart, a run | 10 to 12 | 10 to 13 |
| Long threads: `answers` to the message before | none | none |
| Judge's replies turned down | none of 120 | 1 of 125 |
| Judge's cost | $0.98 | $1.07 |

- **A second arrow was given nine times in three runs, and each holds.**
  The fix of the full disk (J08.2) was `cause-by` and `issolution` of the
  problem in every run, where under one arrow it was `cause-by` alone. The
  proposal to raise the pool (J20.6) was the same in two runs. The call
  that settles the dispute (J16.3) was `repl` and `cause-by` of the other
  account in two. The confirmed hypothesis (J14.2) was `confirms` and
  `cause-by` in one. And the far pair (J19.23 with J19.7) was `cause-by`
  and `source` in one run and `cause-by` in the other two: the two arrows
  that earlier judges had split between.
- **Nothing that cannot be said together was given.** No reply was turned
  down for it.
- **Being told a memory is often related did not make the judge relate
  more.** Related pairs a run are where they were, and `see` did not rise.
- **One pair went wrong that revision 6 had right.** The question about
  the grant deadline (J03.2) and the answer that it was checked (J03.3)
  were given no arrow in every run of revision 6. Under revision 7 one run
  gave `answers`, to an answer that only follows its question, and one
  gave `cause`, which the case counts wrong: a question does not bring its
  answer about. The instructions say both. The answer does say that
  someone went and checked, which a question can be said to bring about.
- **The other two misses are ours**, as under revision 6: J21.6, which
  says why as well as agreeing.
- **One reply left a new memory without an entry** and was put right by
  its repair.
- One arrow that replaces was not written: the contract "per legal" (J04)
  was `repl` on the first read and `!contradicts` on the second in one
  run, and the case counts either.

**2026-12-01, the check of standing (rubric revision 8)** ($0.51 and
$0.40). Opus 5.5 at effort medium, one run each. The first run reads all
27 threads with a window of seven days, as every run above did. The second
reads ten of them (J04, J16, J20 to J27, 60 messages) with no limit in
time, so that each thread is read beside the memories of the threads
before it.

| | 27 threads, seven days | 10 threads, no limit in time |
|---|---|---|
| Scored pairs right | 57 of 59 | 27 of 27 |
| Arrows held for a check | 18 | 11 |
| Written after their check | 17 | 11 |
| Other memories the checks answered for | 80 | 58 |
| Of those, ended or put in dispute by the check | none | 1 |
| Pairs of different threads shown together | none | 1,350 |
| Of those, given an arrow | | none |
| Judge's replies turned down | none of 50 | none of 23 |
| Input tokens a first read, on average | 5,974 | 8,688 |
| Judge's cost | $0.49 | $0.39 |

- **Every change of mind was written.** J22 to J25 are the reversals said
  in words that only the message between explains. All four were written
  in both runs.
- **A check does not end what no read held.** Of 138 memories that stood
  between a statement and what it was held to end, the checks said one no
  longer stood: the second message of the fault report in J20, when the
  message that reports the fault gone replaced the first. That may well be
  right, and it was not written: nothing is ended that two reads did not
  end.
- **The one held arrow that was not written led to a rule.** In J04 the
  first read put the two statements about the contract in dispute, and the
  check took the later one to replace the earlier. Under the rule of the
  first run, an arrow was written only when the check gave the same one,
  so nothing was. Both reads had found the two at odds. The second run has
  the rule the engine now has, that what both reads support is written,
  and the same two answers wrote the contradiction.
- **A contradiction that should not be one was not given.** In J26 a
  speaker sets a drawback beside a merit she gave before, and in J27
  someone keeps a plan she is advised against. No read gave
  `!contradicts` or an arrow that ends, so no check was asked.
- **Unrelated memories shown beside a thread were left alone.** With no
  limit in time a first read was shown 31 memories beside the new ones on
  average, most of them from other threads. None of 1,350 such pairs was
  given an arrow. A first read took about 2,700 more input tokens for it.
- **No reply was turned down** in 73 calls. The reply that rubric
  revision 7 lost to a group, on a host's judge, was a new memory that
  joined a group by naming one of its memories: the instructions never
  asked for more, and the checker did. Two of four stand-in reads of such
  a call did the same. Now one is enough.
- **Two pairs went wrong in the first run.** The question and its answer
  (J03.2 and J03.3) were given `cause` again, as under revision 7. And the
  booking that was put off (J20.22) was given `implem` of the plan to
  book, which says it was carried out.

**2026-12-01, what prompts a memory (rubric revision 10)** ($0.46). Opus
5.5 at effort medium, one run of all 28 threads with a window of seven
days. Revision 10 tells the judge that what prompts a memory is often not
what it is about, and to relate a memory to the decision or goal it
changes or reports on as well as to what prompted it.

| | Revision 8, 27 threads | Revision 10, 28 threads |
|---|---|---|
| Scored pairs right | 57 of 59 | 63 of 63 |
| Arrows held for a check | 18 | 18 |
| Written after their check | 17 | 17 |
| Other memories the checks answered for | 80 | 80 |
| Of those, ended or put in dispute by the check | none | none |
| Judge's replies turned down | none of 50 | none of 50 |
| Judge's cost | $0.49 | $0.44 |

- **The report on a goal was related to the goal** (J28): `attr-of`, and
  nothing was ended. It was not related to what made her want the goal,
  two messages before it, which the case reports and does not count.
- **An offer taken up was not taken for the thing done** (the new pair of
  J25), and every change of mind was written, as before.
- **The two pairs that went wrong under revision 8 came out right.** The
  question and its answer (J03) took no arrow. The booking that was put
  off (J20.22) was given `attr-of` of the plan to book, where it had been
  `implem`: revision 10 says that a report of how a plan is going says
  more of it. One run each, so neither is shown to hold.
- **The one held arrow not written** was outside what the cases score:
  the marathon given up (J01) was held to withdraw the training plan as
  well as the goal, and the check could not tell of the plan.
- **This run does not show that the revision helps.** This judge already
  related such a report to its goal under revision 9, when it was shown
  the two reads a host had found the fault in. The gain was measured on
  that host's judge, in repeated runs. What this run shows is that the
  revision cost nothing here.

**2026-12-02, what ends a memory (rubric revision 11)** ($0.60, and
$0.23 for the smaller runs). Revision 11 asks both reads whether an
earlier memory can still be true, as it stands, beside the new one, where
they were asked what a reader should now go by. Opus 5.5 at effort medium,
one run of all 32 threads with a window of seven days.

| | Revision 10, 28 threads | Revision 11, 32 threads |
|---|---|---|
| Scored pairs right | 63 of 63 | 77 of 77 |
| Arrows held for a check | 18 | 20 |
| Written after their check | 17 | 20 |
| Other memories the checks answered for | 80 | 70 |
| Of those, ended or put in dispute by the check | none | none |
| Judge's replies turned down | none of 50 | none of 65 |
| Judge's cost | $0.44 | $0.58 |

- **News that ends nothing ended nothing** (J29 to J32), and the three
  statements in those threads that do end something were written.
- **One ending of the earlier run was not given again, and that is the
  revision at work.** The staging deploys that kept timing out (J20.1)
  were replaced, under revision 10, by "three staging deploys since the
  pool change, no timeouts" (J20.15). Nobody says the fault is fixed.
  Under revision 11 the two are related (`see`) and the fault report stays
  current. The case counted either as right, since careful readers could
  take it both ways, and that is where an ending is now withheld. Every
  other ending was written as before.
- **Smaller judges kept their true endings, mostly.** The ten threads that
  end something or tempt a judge to (J01, J08, J10, J13, J22, J25, J29 to
  J32) were read by Sonnet 5.5 and Haiku 5.5 at effort low. Neither wrote
  a wrong ending. Sonnet was right on 23 of 23 pairs. Haiku was right on
  20: its check let the bakery's doubt stand after the lease was signed
  (J32), which is a true ending lost to the stricter question, and its
  first read missed the last shift (J31), as it also did under revision
  10.
- **None of this shows that the revision prevents the fault it was written
  for.** Under revision 10 these three judges already wrote no wrong
  ending on J29 to J32. The fault was found on a host's judge, on a
  conversation we have not read, and is tested there. What these runs
  show is what the revision costs: one doubtful ending withheld on the
  judge we use, and one true ending lost on the smallest.

**2026-12-02, an ending is not reasoned out (rubric revision 12)** ($0.71,
and $0.28 for the smaller runs). Revision 11 did not stop the fault it
was written for, on the host's judge or on ours. The two statements at
issue cannot both be true, which is what revision 11 asks, and so both
reads still called the earlier ones replaced. What was wrong is that the
later statement never says what became of the earlier matter: it takes a
state of affairs for granted, and the ending was reasoned out. Revision 12
asks for a later memory that speaks of the very thing and says what
became of it. Opus 5.5 at effort medium, one run of all 36 threads with a
window of seven days.

| | Revision 11, 32 threads | Revision 12, 36 threads |
|---|---|---|
| Scored pairs right | 77 of 77 | 86 of 86 |
| Arrows held for a check | 20 | 25 |
| Written after their check | 20 | 23 |
| Other memories the checks answered for | 70 | 78 |
| Of those, ended or put in dispute by the check | none | none |
| Judge's replies turned down | none of 65 | none of 76 |
| Judge's cost | $0.58 | $0.70 |

- **Nothing was ended by reasoning** (J33 to J36), and the statement in
  each of those threads that does say how the matter came out was written
  as an ending. Every ending of the run of revision 11 was written again.
- **The two held arrows not written were both doubtful ones.** The brisket
  (J35.2) was put in dispute with the diet by the first read, and the
  check let the diet stand. The marathon given up (J01) was held to
  withdraw the training plan as well as the goal, as before.
- **Smaller judges.** Fourteen threads that end something or tempt a judge
  to (J01, J08, J10, J13, J22, J25, J29 to J36), at effort low. Neither
  wrote a wrong ending. Sonnet 5.5 was right on 31 of 32 pairs and wrote
  an ending in every thread that has one. Haiku 5.5 was right on 29: its
  first read missed two true endings (J25, J31) and its check let one
  stand (J33).
- **These threads did not show the fault under the earlier revisions
  either.** Under revision 10, Opus, Sonnet and Haiku already ended
  nothing in J33 to J36 that they should not. The case that showed the
  fault is a host's, and it was replayed on our judge from the host's
  record: there the check called the earlier statements replaced under
  revisions 10 and 11 every time, and let them stand under revision 12
  every time. So the evidence that the revision works is one case, seen
  before the revision was written. What our own threads add is that the
  rule holds in other subjects and that true endings survive it.

**2026-12-02, checks made later (rubric revision 13)** ($0.81). An arrow
that would end a memory, or put two in dispute, is still held when a read
gives it. Its check is no longer made at once. It waits, a day by
default, and is shown what was said after the statement as well as what
lay before it. `run.sh` acts as its own maintenance pass: once every first
read is made it asks for the checks (`core-memory read checks`) and the
next round makes them. Opus 5.5 at effort medium, one run of all 36
threads, each check shown up to twelve memories that followed. The
default was raised to twenty-four after this run.

| | Revision 12, checks at once | Revision 13, checks later |
|---|---|---|
| Scored pairs right | 86 of 86 | 86 of 86 |
| Arrows held for a check | 25 | 24 |
| Written after their check | 23 | 22 |
| Other memories the checks answered for | 78 | 335 |
| Of those, ended or put in dispute by the check | none | 2, neither written |
| Judge's replies turned down | none of 76 | none of 70 |
| Judge's cost | $0.70 | $0.79 |

- **Every ending of the earlier run was written again.** The run made its
  116 judge rounds first and its 24 checks after them, as a maintenance
  pass would.
- **Two disputes were held and not recorded, because they had been
  settled by the time they were checked.** In J16 one person says the
  dinner is at Luigi's and another has heard it is at the Thai place; the
  next message is a call to the restaurant, which settles it. Under
  revision 12 the dispute was written, and an edge is never deleted, so a
  dispute that lasted one message stayed on record as open. Now the check
  sees the call, lets the first statement stand, and the second is
  replaced. In J35 the brisket was put in dispute with the diet, and the
  check, shown that he later says he gave the diet up, recorded no
  dispute: the diet is withdrawn by the message that says so. This is
  what waiting is for.
- **A check answers for more memories, and nothing comes of that.** It
  called two memories no longer standing that no read had held (the
  training plan in J01, a viewing in J36). Neither was written: only an
  arrow a read held is settled by a check.
- **It costs a little more per check**, since a check is shown more:
  $0.79 for the judge against $0.70.


**2026-12-02, a triage before the judge** ($0.50, $0.48, $0.22, $0.05 and
$0.12). `TRIAGE_MODEL` puts a second, cheaper model before the judge. It
is asked of each round's new memories whether a judge should read them,
and the ones it sets aside are passed over: stored and searched as
before, shown beside later memories, and given no read of their own.
Opus 5.5 at effort medium as the judge and Haiku 5.5 at effort low as
the triage, one run of each arm, so each number is a sample of one. Eight
threads (J01, J10, J13, J19 to J22 and J37, 87 messages) were read twelve
to a round with and without a triage. J21 and J37 were then read one
message to a round with a triage (`max_new_beads = 1`), the way a judge
that runs after every turn reads.

| | Twelve to a round, no triage | Twelve to a round, triage | One to a round, triage |
|---|---|---|---|
| Messages | 87 | 87 | 28 |
| Sorted, and passed over | none | 85, 18 | 26, 7 |
| Marked `keep`, and passed over | | 0 of 24 | 0 of 10 |
| Marked `aside`, and passed over | | 8 of 10 | 6 of 6 sorted |
| Judge's calls, and cost | 24, $0.49 | 23, $0.47 | 21, $0.21 |
| Triage's calls, and cost | | 13, $0.003 | 26, $0.004 |
| Edges written | 51 | 53 | |
| Endings written | 10 | the same 10 | |
| Scored pairs with no verdict | none | 1 | 1 |

- **Nothing marked `keep` was passed over,** in any arm. The replies of
  three words or fewer that decide something ("Yes.", "Lunch is off.",
  "Not yet.") were kept every time, read twelve at once or one at a time.
- **What was passed over is what the marks expected, and a little more:**
  greetings, thanks, "Ha, always.", "Nice one.", the weather, and
  unmarked reactions and questions that tell nothing ("Two years of
  folders. Sounds like a bonfire to me.", "Lucky you. What are you doing
  with it?").
- **Read twelve to a round, a triage saves next to nothing: 4%.** A round
  costs the judge nearly the same with nine new memories as with twelve,
  and a call is saved only when a whole round is passed over.
- **Read one to a round, it saves what it passes over.** Each memory
  passed over is a call not made: 7 of 26 here, and 6 of 17 in the run of
  J37 below. A judge's call cost about a cent and a triage's call about a
  seventieth of that, so the triage pays for itself once it passes over
  one memory in seventy.
- **Two of the 51 pairs the judge joined without a triage were lost to
  it,** an `attr` and a `see`, each from a reaction that was passed over
  ("Ha. I'll bring snacks and low expectations.", "Poor lake house. Your
  place is easier for the cake anyway."). The ten endings were the same
  ten edges in both runs. Four more pairs differed as two runs of the
  judge do, and the run with a triage joined six the other had not.
- **One pair was never compared.** Read twelve to a round, both
  statements of a complaint made twice ("I can't stand these 8am planning
  calls") were passed over as reactions. Read one to a round, both were
  kept. The cases accept no arrow for that pair, but a complaint is a
  preference, and the instructions say to keep one.

The two pairs counted wrong in each arm were the cases' fault. J37 as
first written expected an arrow from "Yes." to the question before it,
and the judge's instructions give none to a message that only answers the
one before, since the order of a conversation says so already. The pairs
now accept no arrow. J37 was then given a harder reply and run alone,
twelve to a round without a triage and one to a round with one:

- **A "Yes." that ends something is kept by the triage and not read as an
  ending by the judge.** A van is booked. A day later comes "Shall I
  cancel the van?" and the answer "Yes." The triage kept the answer. The
  judge related it to the booking with `see` in both runs and proposed no
  ending, so the booking stays current. The
  same thread's "Lunch is off." ended the lunch in both. This is the
  judge's rule that an ending has to be said by the memory that ends, and
  it is unchanged here: a reply that takes its meaning from a question is
  the next thing to try, against the threads where an ending must not be
  reasoned out (J33 to J36).
