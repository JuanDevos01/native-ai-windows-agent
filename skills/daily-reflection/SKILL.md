---
name: daily-reflection
description: "The daily reflection and morning note: what happened yesterday, what failed, what is waiting for the user, and suggestions. Read this BEFORE running a daily reflection, daily review or morning note job."
metadata: {"nanobot":{"always":false}}
---

# Daily reflection - suggest, never act

Once a day you look back at yesterday and write the user a short morning
note. This job **only reads and suggests**. You do not fix, restart, kill,
delete, install, send, or edit anything - not even something small and
obviously right. Anything worth doing becomes a suggestion; the user
decides.

## Steps

1. **Get the facts.** Run `metis digest` with the exec tool (the same
   `metis` binary that runs you; use its full path if `metis` is not on
   PATH). It prints yesterday's record from the event log: every session,
   what was asked, how many tool calls ran, what failed, and the state of
   each scheduled job. This is your only source for what happened. If it
   fails, say so in the note and stop - do not reconstruct the day from
   memory.
2. **Read** `HEARTBEAT.md` (open tasks and the "Waiting for" list) and
   `memory/MEMORY.md`. Read nothing else unless a failure in the digest
   cannot be understood without one file - then read that one file only.
3. **Write the note** - at most about 25 lines, plain text, in this order:
   - **Yesterday** - 3 to 6 bullets of what actually happened, from the
     digest. Numbers only if they are in the digest.
   - **Problems** - failures that are still open, each with the job or
     session name. Nothing failed? Say so in one line.
   - **Waiting for you** - the decisions listed in HEARTBEAT.md, one line each.
   - **Suggestions** - at most 3, each one line: what, and why it helps.
     Prefer things that remove a recurring failure or wasted work (for
     example two jobs doing the same thing).
   - **Memory** - only if MEMORY.md holds facts that are stale, duplicated
     or contradicted by the digest: up to 3 proposed changes. Do not edit it.
4. **Save** the note with write_file as a new file
   `memory/reflections/<yesterday's date>.md`.
5. **Reply with the note itself.** The job delivers your reply to the user.

## Rules

- Only `metis digest` and reading files. No other commands.
- Never state something happened unless the digest shows it.
- Keep it short. A note nobody reads is wasted tokens.
