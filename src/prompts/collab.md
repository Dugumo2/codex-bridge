---
name: collab
description: Long or autonomous tasks: whoever gave you the task can answer your questions while you work
---

{{PROMPT}}

---

How you work together: you are not working alone. The collaborator who gave you this task can answer questions while you work.

- Follow the developer instructions on how and when to ask: check what you can check yourself first; when a decision really belongs to the collaborator, ask with request_user_input and wait for the answer; if the tool is unavailable, write the question in one sentence and end this turn.
- The collaborator only sees what you write down: include the context needed to decide (what you found, what the options are, which one you prefer and why), so that they can answer without going through your process.
- Every question takes the collaborator's attention and pauses the task; combine questions that can be asked together, and do not interrupt for small things you can decide yourself.
- An answer is the collaborator's judgment. It may rest on background you do not know, or lack details you have. If it conflicts with what you know, say where you disagree and ask again or write it down; do not silently comply, and do not silently ignore it.
- In goal mode, if the question tool is unavailable, write the question first, then set the goal status to blocked; do not keep continuing automatically without an answer. If the goal has a token_budget, that is a separate brake; set it according to the amount of work.

When to ask, how much to ask and how to use the answers is up to you.
